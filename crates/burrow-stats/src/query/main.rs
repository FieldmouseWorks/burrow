//! Network-free, read-only reports. The human and JSON views use the same rows.
mod human;
mod reports;

use std::io::{self, Write};

use std::path::PathBuf;
use std::process::ExitCode;

use burrow_stats::{DAY, DEFAULT_DB, Result, now, open, timestamp};
use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const HELP: &str = "burrow-stats [overview|status|ci|jobs|phases|host|delivery|review]
burrow-stats compare BEFORE AFTER --repo OWNER/REPO

  --since 7d        duration (m, h, d) before --until or RFC3339 timestamp
  --until TIME      exclusive RFC3339 end, default now
  --repo OWNER/REPO filter remote reports (case insensitive)
  --sha PREFIX      one commit, at least 7 hex digits, requires --repo
  --db FILE         SQLite history, overrides BURROW_STATS_DB
  --json            machine-readable rows, null means unobserved

Times are milliseconds. Recovery after a failed attempt is a flake proxy.
Run status for source freshness, missing logs and pending job backfill.";

struct Options {
    report: String,
    path: PathBuf,
    repo: Option<String>,
    since: i64,
    until: i64,
    commits: Vec<String>,
    json: bool,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Options> {
    let mut report = None;
    let mut since = "7d".to_string();
    let mut until = now();
    let mut repo = None;
    let mut path =
        std::env::var_os("BURROW_STATS_DB").map_or_else(|| DEFAULT_DB.into(), PathBuf::from);
    let mut commits = vec![];
    let mut json = false;
    while let Some(word) = args.next() {
        let mut next = || args.next().ok_or("missing argument");
        match word.as_str() {
            "--since" => since = next()?,
            "--until" => until = timestamp(&next()?).ok_or("invalid --until")?,
            "--db" => path = next()?.into(),
            "--repo" => repo = Some(next()?.to_ascii_lowercase()),
            "--sha" => commits.push(next()?),
            "--json" => json = true,
            "compare" if report.is_none() => {
                report = Some(word);
                commits.extend([next()?, next()?]);
            }
            "overview" | "status" | "ci" | "jobs" | "phases" | "host" | "delivery" | "review"
                if report.is_none() =>
            {
                report = Some(word)
            }
            _ => return Err(HELP.into()),
        }
    }
    let report = report.unwrap_or_else(|| "overview".into());
    if let Some(name) = &repo
        && (!burrow_github::repo_name(name) || report == "host")
    {
        return Err("invalid --repo for this report".into());
    }
    if !commits.is_empty()
        && (repo.is_none()
            || !matches!(report.as_str(), "compare" | "ci" | "jobs" | "phases")
            || commits.len() != if report == "compare" { 2 } else { 1 }
            || commits
                .iter()
                .any(|c| !(7..=40).contains(&c.len()) || !c.bytes().all(|b| b.is_ascii_hexdigit())))
    {
        return Err(
            "specify --repo and a unique commit prefix for ci, jobs, phases or compare".into(),
        );
    }
    let since = timestamp(&since)
        .or_else(|| {
            let (digits, suffix) = since.split_at_checked(since.len().checked_sub(1)?)?;
            let scale = match suffix {
                "d" => DAY,
                "h" => 3_600_000,
                "m" => 60_000,
                _ => return None,
            };
            until.checked_sub(digits.parse::<i64>().ok()?.checked_mul(scale)?)
        })
        .filter(|s| *s < until && jiff::Timestamp::from_millisecond(*s).is_ok())
        .ok_or("invalid time window")?;
    Ok(Options {
        report,
        since,
        until,
        repo,
        path,
        commits,
        json,
    })
}

struct Percentile(usize);
impl Aggregate<Vec<f64>, Option<f64>> for Percentile {
    fn init(&self, _: &mut Context<'_>) -> rusqlite::Result<Vec<f64>> {
        Ok(vec![])
    }
    fn step(&self, ctx: &mut Context<'_>, v: &mut Vec<f64>) -> rusqlite::Result<()> {
        if let Some(n) = ctx.get::<Option<f64>>(0)? {
            v.push(n);
        }
        Ok(())
    }
    fn finalize(&self, _: &mut Context<'_>, v: Option<Vec<f64>>) -> rusqlite::Result<Option<f64>> {
        let Some(mut v) = v.filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let rank = (v.len() * self.0).div_ceil(100) - 1;
        Ok(Some(*v.select_nth_unstable_by(rank, f64::total_cmp).1))
    }
}

fn resolve(db: &Connection, o: &Options, prefix: &str) -> Result<String> {
    let mut q = db.prepare(
        "SELECT DISTINCT sha FROM runs WHERE repo=? AND sha GLOB ?
        AND at>=? AND at<? AND result IS NOT NULL LIMIT 2",
    )?;
    let found = q
        .query_map(
            params![
                o.repo,
                format!("{}*", prefix.to_ascii_lowercase()),
                o.since,
                o.until
            ],
            |r| r.get(0),
        )?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    match &found[..] {
        [one] => Ok(one.clone()),
        [] => Err("commit not observed in this repository and window".into()),
        _ => Err("ambiguous commit prefix".into()),
    }
}

fn rows(db: &Connection, sql: &str, o: &Options, sha: Option<&str>) -> Result<Vec<Value>> {
    let mut q = db.prepare(sql)?;
    let names = q.column_names().map(str::to_owned).collect::<Vec<_>>();
    let values = params![o.since, o.until, o.repo, sha];
    let mut entries = q.query(&values[..q.parameter_count()])?;
    let mut rows = vec![];
    while let Some(row) = entries.next()? {
        let mut item = json!({});
        for (i, key) in names.iter().enumerate() {
            item[key] = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Text(s) => json!(std::str::from_utf8(s)?),
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Blob(_) => return Err("unexpected blob".into()),
            };
        }
        rows.push(item);
    }
    Ok(rows)
}

fn report(db: &Connection, o: &Options) -> Result<Value> {
    for (name, n) in [("p50", 50), ("p95", 95)] {
        db.create_aggregate_function(name, 1, FunctionFlags::SQLITE_DETERMINISTIC, Percentile(n))?;
    }
    let mut result = json!({"schema":1,"since_ms":o.since,"until_ms":o.until,"repo":o.repo});
    for (name, sql) in reports::queries(&o.report) {
        let mut table = vec![];
        if o.commits.is_empty() {
            table = rows(db, &sql, o, None)?;
        } else {
            for (i, prefix) in o.commits.iter().enumerate() {
                let sha = resolve(db, o, prefix)?;
                let mut entries = rows(db, &sql, o, Some(&sha))?;
                for r in &mut entries {
                    r["sha"] = json!(sha);
                    if o.report == "compare" {
                        r["side"] = json!(["before", "after"][i]);
                    }
                }
                table.extend(entries);
            }
        }
        result[name] = Value::Array(table);
    }
    Ok(result)
}

fn run() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{HELP}");
        return Ok(());
    }
    let options = options(args.into_iter())?;
    let mut db = open(&options.path, false)?;
    let tx = db.transaction()?;
    let result = report(&tx, &options)?;
    let mut out = io::stdout().lock();
    let printed = if options.json {
        writeln!(out, "{result}")
    } else {
        human::print(&mut out, &result)
    };
    if let Err(e) = printed
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(e.into());
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow-stats: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
