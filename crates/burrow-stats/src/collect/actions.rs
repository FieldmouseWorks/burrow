//! Bounded incremental reads. Metadata is independent of the slower job and
//! log backfills. No network request is made inside a SQLite transaction.
use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use burrow_github::{Api, Gh, call, repo_name};
use burrow_stats::{Result, now, timestamp};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{Config, delivery, logs, program, status};

fn github(gh: &Path, until: Instant, owner: Option<&str>) -> Gh {
    Gh {
        program: Some(gh.into()),
        owner: owner.map(str::to_owned),
        until: Some(until.min(Instant::now() + Duration::from_secs(25))),
        ..Gh::default()
    }
}

fn get(api: &mut dyn Api, path: &str) -> Result<Value> {
    Ok(call(api, "GET", path, None, None)
        .map_err(|_| "GitHub unavailable")?
        .json()
        .map_err(|_| "invalid GitHub response")?)
}

pub fn time(v: &Value) -> Option<i64> {
    timestamp(v.as_str()?)
}

pub fn sha(v: &Value) -> Option<&str> {
    v.as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn active(api: &mut dyn Api, owner: &str, cutoff: i64) -> Result<BTreeSet<String>> {
    let mut repos = BTreeSet::new();
    for page in 1..=5 {
        let data = get(
            api,
            &format!("installation/repositories?per_page=100&page={page}"),
        )?;
        let installed = data["repositories"]
            .as_array()
            .ok_or("missing installation")?;
        for entry in installed {
            let full = entry["full_name"].as_str().ok_or("missing repo")?;
            if !repo_name(full) || !full.split_once('/').unwrap().0.eq_ignore_ascii_case(owner) {
                return Err("wrong installation".into());
            }
            if entry["archived"] == false
                && entry["disabled"] != true
                && time(&entry["pushed_at"]).is_some_and(|t| t >= cutoff)
            {
                repos.insert(full.to_ascii_lowercase());
            }
        }
        if installed.len() < 100 {
            return Ok(repos);
        }
    }
    Err("installation too large".into())
}

pub fn sync(db: &mut Connection, cfg: &Config, cutoff: i64) -> Result<()> {
    let gh = program(&cfg.gh)?;
    let until = Instant::now() + Duration::from_secs(300);
    let mut repos = BTreeSet::new();
    let mut healthy = true;
    for owner in &cfg.owners {
        let result = active(&mut github(gh, until, Some(owner)), owner, cutoff);
        healthy &= result.is_ok();
        status(db, "installation", owner, result.is_ok())?;
        if let Ok(found) = result {
            repos.extend(found);
        }
    }
    for repo in &repos {
        if Instant::now() >= until {
            break;
        }
        if runs(db, &mut github(gh, until, None), repo, cutoff, &cfg.labels).is_err() {
            healthy = false;
            status(db, "actions", repo, false)?;
        }
        let result = delivery::pulls(db, &mut github(gh, until, None), repo, cutoff);
        healthy &= result.is_ok();
        status(db, "pulls", repo, result.is_ok())?;
    }
    if let Some(path) = &cfg.conary {
        let result = delivery::ledger(db, path);
        healthy &= result.is_ok();
        status(db, "conary", "", result.is_ok())?;
    }
    backfill(db, gh, until, &repos, &cfg.labels)?;
    status(db, "sync", "", healthy && Instant::now() < until)
}

// One fresh page and one rotating historical page per active repository.
// Revisit history even after catching up to find late reruns of older runs.
fn runs(
    db: &mut Connection,
    api: &mut dyn Api,
    repo: &str,
    cutoff: i64,
    labels: &[String],
) -> Result<()> {
    let (next, mut etag, mut swept): (i64, Option<String>, i64) = db
        .query_row(
            "SELECT page,etag,swept FROM sources WHERE source='actions' AND scope=?",
            [repo],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .unwrap_or((1, None, 0));
    let mut cursor = 1;
    for page in [1, next.max(2)] {
        let url = format!("repos/{repo}/actions/runs?per_page=30&page={page}");
        let tag = if page == 1 { etag.as_deref() } else { None };
        let response = call(api, "GET", &url, None, tag).map_err(|_| "runs unavailable")?;
        if response.status == 304 && tag.is_some() {
            if next == 1 && now() - swept < 6 * 3_600_000 {
                break;
            }
            continue;
        }
        if page == 1 {
            // Only admit GitHub's weak hex digest, never an arbitrary header.
            etag = response
                .header("etag")
                .filter(|s| {
                    s.strip_prefix("W/\"")
                        .and_then(|s| s.strip_suffix('"'))
                        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                })
                .map(str::to_owned);
        }
        let data = response.json().map_err(|_| "invalid runs")?;
        let rows = data["workflow_runs"].as_array().ok_or("missing runs")?;
        let mut more = rows.len() == 30;
        let tx = db.transaction()?;
        for run in rows {
            if time(&run["created_at"]).is_some_and(|t| t < cutoff) {
                more = false;
            }
            if run["status"] == "completed" && time(&run["updated_at"]).is_some_and(|t| t >= cutoff)
            {
                save_run(&tx, repo, run, labels)?;
            }
        }
        tx.commit()?;
        if !more {
            cursor = 1;
            swept = now();
            break;
        }
        cursor = page + 1;
    }
    status(db, "actions", repo, true)?;
    db.execute(
        "UPDATE sources SET page=?,etag=?,swept=? WHERE source='actions' AND scope=?",
        params![cursor, etag, swept, repo],
    )?;
    Ok(())
}

fn conclusion(v: &Value) -> &'static str {
    match v.as_str() {
        Some("success") => "success",
        Some("failure") => "failure",
        Some("timed_out") => "timed_out",
        Some("cancelled") => "cancelled",
        Some("skipped") => "skipped",
        _ => "other",
    }
}

fn elapsed(start: &Value, end: &Value) -> Option<i64> {
    let delta = time(end)? - time(start)?;
    (delta >= 0).then_some(delta)
}

fn label<'a>(labels: &'a [String], raw: &str) -> Option<&'a str> {
    labels
        .iter()
        .find(|s| s.as_str() == raw)
        .map(String::as_str)
}

fn number(v: &Value) -> Result<i64> {
    v.as_i64()
        .filter(|n| *n > 0)
        .ok_or_else(|| "invalid id".into())
}

fn save_run(db: &Connection, repo: &str, r: &Value, labels: &[String]) -> Result<()> {
    let id = number(&r["id"])?;
    let attempt = number(&r["run_attempt"])?;
    let wf = number(&r["workflow_id"])?;
    let at = time(&r["updated_at"]).ok_or("invalid completion")?;
    let head = sha(&r["head_sha"]).ok_or("invalid sha")?;
    let name = r["path"]
        .as_str()
        .and_then(|s| s.strip_prefix(".github/workflows/"))
        .and_then(|s| s.strip_suffix(".yml").or_else(|| s.strip_suffix(".yaml")))
        .and_then(|s| label(labels, s));
    let result = conclusion(&r["conclusion"]);
    let mut wait = None;
    let mut run = None;
    if result != "skipped" {
        // A run's creation time is not a reliable resubmission timestamp.
        if attempt == 1 {
            wait = elapsed(&r["created_at"], &r["run_started_at"]);
        }
        run = elapsed(&r["run_started_at"], &r["updated_at"]);
    }
    if attempt > 100 {
        return Err("too many attempts".into());
    }
    for n in 1..attempt {
        db.execute(
            "INSERT OR IGNORE INTO runs(repo,run,attempt,workflow,label,sha,at)
           VALUES (?,?,?,?,?,?,?)",
            params![repo, id, n, wf, name, head, at],
        )?;
    }
    db.execute(
        "INSERT INTO runs(repo,run,attempt,workflow,label,sha,at,wait_ms,run_ms,result)
        VALUES (?,?,?,?,?,?,?,?,?,?) ON CONFLICT(repo,run,attempt) DO UPDATE SET
        at=excluded.at,wait_ms=excluded.wait_ms,run_ms=excluded.run_ms,result=excluded.result
        WHERE runs.result IS NULL",
        params![repo, id, attempt, wf, name, head, at, wait, run, result],
    )?;
    Ok(())
}

fn jobs(
    db: &mut Connection,
    api: &mut dyn Api,
    repo: &str,
    run: i64,
    attempt: i64,
    missing: bool,
    labels: &[String],
) -> Result<()> {
    let path = format!("repos/{repo}/actions/runs/{run}/attempts/{attempt}");
    if missing {
        let meta = get(api, &path)?;
        if meta["id"] != run || meta["run_attempt"] != attempt || meta["status"] != "completed" {
            return Err("unavailable attempt".into());
        }
        save_run(db, repo, &meta, labels)?;
    }
    let mut rows = vec![];
    for page in 1..=5 {
        let mut data = get(api, &format!("{path}/jobs?per_page=100&page={page}"))?;
        let total = data["total_count"].as_u64().ok_or("no job count")?;
        rows.append(data["jobs"].as_array_mut().ok_or("no jobs")?);
        if rows.len() as u64 == total {
            break;
        }
        if page == 5 || rows.len() != page * 100 {
            return Err("incomplete jobs".into());
        }
    }
    let tx = db.transaction()?;
    for j in rows {
        if j["run_id"] != run || j["run_attempt"] != attempt {
            return Err("wrong job attempt".into());
        }
        let job = number(&j["id"])?;
        let result = conclusion(&j["conclusion"]);
        let active = result != "skipped";
        let wait = active
            .then(|| elapsed(&j["created_at"], &j["started_at"]))
            .flatten();
        let duration = active
            .then(|| elapsed(&j["started_at"], &j["completed_at"]))
            .flatten();
        let raw = j["name"].as_str().ok_or("missing job name")?;
        // Dynamic matrix labels can contain PR text. Persist only approved
        // literals and a stable opaque series id, never a remote display name.
        let hash = Sha256::digest(raw.as_bytes());
        let series = format!("{:016x}", u64::from_be_bytes(hash[..8].try_into().unwrap()));
        let name = label(labels, raw);
        let pending = (active && logs::wanted(&j)).then_some(0);
        tx.execute(
            "INSERT INTO jobs(repo,run,attempt,job,name,series,wait_ms,run_ms,result,log_at)
             VALUES (?,?,?,?,?,?,?,?,?,?)",
            params![
                repo, run, attempt, job, name, series, wait, duration, result, pending
            ],
        )?;
    }
    tx.execute(
        "UPDATE runs SET jobs_at=NULL WHERE repo=? AND run=? AND attempt=?",
        params![repo, run, attempt],
    )?;
    tx.commit()?;
    Ok(())
}

fn backfill(
    db: &mut Connection,
    gh: &Path,
    until: Instant,
    repos: &BTreeSet<String>,
    labels: &[String],
) -> Result<()> {
    // Restrict both queues before applying the budget. A removed installation
    // can still have pending work in the retention window.
    let active = serde_json::to_string(repos)?;
    let todo = db
        .prepare(
            "SELECT repo,run,attempt,result IS NULL FROM runs
        WHERE jobs_at BETWEEN 0 AND ? AND repo IN (SELECT value FROM json_each(?))
        ORDER BY row_number() OVER (PARTITION BY repo ORDER BY at DESC), at DESC LIMIT 80",
        )?
        .query_map(params![now(), active], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (repo, run, attempt, missing) in todo {
        if Instant::now() >= until {
            break;
        }
        if jobs(
            db,
            &mut github(gh, until, None),
            &repo,
            run,
            attempt,
            missing,
            labels,
        )
        .is_err()
        {
            db.execute(
                "UPDATE runs SET failures=failures+1,jobs_at=iif(failures>=2,-1,?)
                WHERE repo=? AND run=? AND attempt=?",
                params![now() + 900_000, repo, run, attempt],
            )?;
        }
    }
    let todo = db
        .prepare(
            "SELECT repo,job FROM jobs WHERE log_at BETWEEN 0 AND ?
             AND repo IN (SELECT value FROM json_each(?)) ORDER BY job DESC LIMIT 30",
        )?
        .query_map(params![now(), active], |r| {
            Ok((r.get::<_, String>(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (repo, job) in todo {
        if Instant::now() >= until {
            break;
        }
        if logs::fetch(db, &github(gh, until, None), &repo, job).is_err() {
            db.execute(
                "UPDATE jobs SET failures=failures+1,log_at=iif(failures>=2,-1,?)
                WHERE repo=? AND job=?",
                params![now() + 900_000, repo, job],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::database;
    use super::*;
    use burrow_github::fake::{Fake, ok};
    use serde_json::json;

    const REPO: &str = "team/project";
    const START: &str = "2026-01-02T00:00:10Z";
    const END: &str = "2026-01-02T00:01:00Z";

    fn run(n: i64) -> Value {
        json!({"id":11,"workflow_id":9,"head_sha":"a".repeat(40),
            "path":".github/workflows/ci.yml","run_attempt":n,"status":"completed",
            "created_at":"2026-01-02T00:00:00Z","run_started_at":START,
            "updated_at":END,"conclusion":if n==1 {"failure"} else {"success"},
            "display_title":"sensitive-placeholder"})
    }

    #[test]
    fn old_installations_cannot_starve_the_current_backfill() {
        let mut db = database();
        for i in 0..90 {
            let repo = format!("other/repo-{i}");
            save_run(&db, &repo, &run(1), &[]).unwrap();
        }
        save_run(&db, REPO, &run(1), &[]).unwrap();
        db.execute("UPDATE runs SET at=0 WHERE repo=?", [REPO])
            .unwrap();
        db.execute_batch(
            "INSERT INTO jobs(repo,run,attempt,job,log_at)
              SELECT repo,run,attempt,at+1,0 FROM runs",
        )
        .unwrap();
        // A missing gh program makes every attempt visible as a retry.
        backfill(
            &mut db,
            Path::new("/no-such-gh"),
            Instant::now() + Duration::from_secs(3),
            &BTreeSet::from([REPO.into()]),
            &[],
        )
        .unwrap();
        for table in ["runs", "jobs"] {
            let sql =
                format!("SELECT sum(failures),sum(failures) FILTER(WHERE repo=?) FROM {table}");
            let attempts: (i64, i64) = db
                .query_row(&sql, [REPO], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert_eq!(attempts, (1, 1));
        }
    }

    #[test]
    fn unchanged_pages_reuse_validator_and_reruns_recover_prior_attempts() {
        let mut db = database();
        let mut api = Fake::default();
        let tag = format!("W/\"{}\"", "a".repeat(64));
        api.on(
            "GET",
            "repos/team/project/actions/runs?",
            vec![
                ok(200, json!({"workflow_runs":[run(2)]}), &[("ETag", &tag)]),
                ok(304, Value::Null, &[]),
            ],
        );
        let labels = ["ci".into()];
        runs(&mut db, &mut api, REPO, 0, &labels).unwrap();
        runs(&mut db, &mut api, REPO, 0, &labels).unwrap();
        assert_eq!(api.asked[1].3, Some(tag));
        let path = "repos/team/project/actions/runs/11/attempts/1";
        api.on(
            "GET",
            &format!("{path}/jobs"),
            vec![ok(200, json!({"total_count":0,"jobs":[]}), &[])],
        );
        api.on("GET", path, vec![ok(200, run(1), &[])]);
        jobs(&mut db, &mut api, REPO, 11, 1, true, &labels).unwrap();
        save_run(&db, REPO, &run(2), &labels).unwrap();
        let rows = db
            .prepare("SELECT label,result,wait_ms,run_ms,jobs_at FROM runs ORDER BY attempt")
            .unwrap()
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("ci".into(), "failure".into(), Some(10_000), 50_000, None),
                ("ci".into(), "success".into(), None, 50_000, Some(0))
            ]
        );
    }

    #[test]
    fn incomplete_pages_retry_atomically_and_dynamic_names_never_reach_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stats");
        let mut db = burrow_stats::open(&path, true).unwrap();
        let mut api = Fake::default();
        let mut r = run(1);
        r["path"] = json!(".github/workflows/sensitive-placeholder.yml");
        save_run(&db, REPO, &r, &[]).unwrap();
        let j = json!({"id":22,"run_id":11,"run_attempt":1,"name":"gate (sensitive-placeholder)",
            "created_at":"2026-01-02T00:00:02Z","started_at":START,"completed_at":END,
            "conclusion":"success","runner_name":"sensitive-placeholder","steps":[{"name":"Plan and judge negative run"}]});
        api.on(
            "GET",
            "repos/",
            vec![
                ok(200, json!({"total_count":2,"jobs":[j]}), &[]),
                ok(200, json!({"total_count":1,"jobs":[j]}), &[]),
            ],
        );
        assert!(jobs(&mut db, &mut api, REPO, 11, 1, false, &[]).is_err());
        assert_eq!(
            db.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
        jobs(&mut db, &mut api, REPO, 11, 1, false, &[]).unwrap();
        assert!(
            db.query_row(
                "SELECT name IS NULL AND wait_ms=8000 AND run_ms=50000 AND log_at=0 FROM jobs",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let raw = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!String::from_utf8_lossy(&raw).contains("sensitive-placeholder"));
        }
    }

    #[test]
    fn discovery_is_scoped_to_active_installations() {
        let mut api = Fake::default();
        api.on(
            "GET",
            "installation/",
            vec![ok(
                200,
                json!({"repositories":[
                    {"full_name":"Team/Project","archived":false,"pushed_at":END},
                    {"full_name":"Team/old","archived":false,"pushed_at":START},
                    {"full_name":"Team/retired","archived":true,"pushed_at":END}
                ]}),
                &[],
            )],
        );
        assert_eq!(
            active(&mut api, "Team", timestamp(END).unwrap()).unwrap(),
            BTreeSet::from([REPO.to_owned()])
        );
        assert!(active(&mut api, "other", 0).is_err());
    }
}
