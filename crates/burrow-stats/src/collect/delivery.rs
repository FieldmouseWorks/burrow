//! GitHub is authoritative for opening/merge/review clocks. conaryd's
//! first-seen clock is an ingestion timestamp and can postdate the landing.
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use burrow_github::Api;
use burrow_stats::{DAY, Result, now};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{
    actions::{sha, time},
    logs,
};

const PULLS: &str = "query($owner:String!, $name:String!, $after:String) {
  repository(owner:$owner, name:$name) {
    pullRequests(states:MERGED, first:50, after:$after, orderBy:{field:UPDATED_AT,direction:DESC}) {
      nodes {
        number createdAt mergedAt updatedAt headRefOid headRefName
        reviews(first:100,states:[COMMENTED,CHANGES_REQUESTED,APPROVED,DISMISSED]) {
          totalCount nodes { submittedAt commit { oid } }
        }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

pub fn pulls(db: &mut Connection, api: &mut dyn Api, repo: &str, cutoff: i64) -> Result<()> {
    let (owner, name) = repo.split_once('/').ok_or("invalid repo")?;
    let last: Option<i64> = db
        .query_row(
            "SELECT last_ok FROM sources WHERE source='pulls' AND scope=?",
            [repo],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let since = last.map_or(cutoff, |t| (t - 3_600_000).max(cutoff));
    let mut after = Value::Null;
    for _ in 0..10 {
        let vars = json!({"owner":owner, "name":name, "after":after});
        let data =
            burrow_github::query(api, owner, PULLS, vars).map_err(|_| "pull query failed")?;
        let page = &data["repository"]["pullRequests"];
        let mut done = !page["pageInfo"]["hasNextPage"]
            .as_bool()
            .ok_or("no page info")?;
        let tx = db.transaction()?;
        for pr in page["nodes"].as_array().ok_or("no pull requests")? {
            if time(&pr["updatedAt"]).ok_or("missing updated")? < since {
                done = true;
                break;
            }
            if time(&pr["mergedAt"]).ok_or("missing merge")? >= cutoff {
                save(&tx, repo, pr)?;
            }
        }
        tx.commit()?;
        if done {
            return Ok(());
        }
        after = page["pageInfo"]["endCursor"].clone();
        if !after.is_string() {
            return Err("missing cursor".into());
        }
    }
    Err("pull history truncated".into())
}

#[derive(Default)]
struct Reviews {
    count: Option<usize>,
    rounds: Option<usize>,
    first: Option<i64>,
    after: Option<i64>,
}

fn reviews(list: &Value, opened: i64, landed: i64) -> Option<Reviews> {
    let entries = list["nodes"].as_array()?;
    // Don't report incomplete histories as short review loops.
    if list["totalCount"].as_u64()? != entries.len() as u64 {
        return None;
    }
    let mut heads = BTreeSet::new();
    let mut times = Vec::new();
    for entry in entries {
        let t = time(&entry["submittedAt"])?;
        if (opened..=landed).contains(&t) {
            heads.insert(sha(&entry["commit"]["oid"])?);
            times.push(t);
        }
    }
    Some(Reviews {
        count: Some(times.len()),
        rounds: Some(heads.len()),
        first: times.iter().min().map(|t| t - opened),
        after: times.iter().max().map(|t| landed - t),
    })
}

fn save(db: &Connection, repo: &str, pr: &Value) -> Result<()> {
    let num = pr["number"].as_i64().ok_or("missing PR")?;
    let opened = time(&pr["createdAt"]).ok_or("missing creation")?;
    let landed = time(&pr["mergedAt"])
        .filter(|t| *t >= opened)
        .ok_or("bad merge time")?;
    let head = sha(&pr["headRefOid"]).ok_or("bad head")?;
    let r = reviews(&pr["reviews"], opened, landed).unwrap_or_default();
    // Stateless since-green rollbacks do not necessarily have a ledger undo.
    // A manual since-green run uses the same branch, so report this as a proxy.
    let undo = pr["headRefName"]
        .as_str()
        .and_then(|s| s.strip_prefix("conary/undo-green/"))
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(a, b)| {
            [a, b]
                .iter()
                .all(|s| s.len() == 12 && s.bytes().all(|v| v.is_ascii_hexdigit()))
        });
    db.execute("INSERT INTO pulls(repo,pr,sha,at,lead_ms,reviews,rounds,first_ms,after_ms,undo_green)
        VALUES (?,?,?,?,?,?,?,?,?,?) ON CONFLICT(repo,pr) DO UPDATE SET
        reviews=excluded.reviews,rounds=excluded.rounds,first_ms=excluded.first_ms,after_ms=excluded.after_ms",
        params![repo,num,head,landed,landed-opened,r.count,r.rounds,r.first,r.after,undo])?;
    Ok(())
}

pub fn ledger(db: &Connection, path: &Path) -> Result<()> {
    // Independent of the ledger's storage/layout. No access to its directory
    // or signing key. Retry unsynced PRs, refresh older joins for later undos.
    let todo = db
        .prepare(
            "SELECT repo,pr,sha FROM pulls WHERE checked IS NULL OR checked < ?
         OR (reverted IS NULL AND checked < ?)
         ORDER BY checked NULLS FIRST,at DESC LIMIT 250",
        )?
        .query_map([now() - DAY, now() - 900_000], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut reader = BufReader::new(socket);
    let mut failed = false;
    for (repo, pr, head) in todo {
        let request =
            json!({"jsonrpc":"2.0","id":1,"method":"change.get","params":{"repo":repo,"pr":pr}});
        writeln!(reader.get_mut(), "{request}")?;
        let mut line = Vec::new();
        (&mut reader)
            .take(4 * 1024 * 1024)
            .read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Err("incomplete RPC response".into());
        }
        let response: Value = serde_json::from_slice(&line)?;
        if response["id"] != 1 {
            return Err("unexpected RPC response".into());
        }
        // A per-change RPC failure must not monopolize the front of the
        // queue. Advance it like a missing change but report a partial sync.
        let result = response
            .get("result")
            .filter(|_| response.get("error").is_none());
        failed |= result.is_none();
        join(db, &repo, pr, &head, result.unwrap_or(&Value::Null))?;
    }
    if failed {
        return Err("incomplete ledger sync".into());
    }
    Ok(())
}

fn join(db: &Connection, repo: &str, pr: i64, head: &str, change: &Value) -> Result<()> {
    // Missing or not-yet-landed changes should not indefinitely block
    // older PRs in the bounded queue. Only a verified match sets reverted.
    db.execute(
        "UPDATE pulls SET checked=? WHERE repo=? AND pr=?",
        params![now(), repo, pr],
    )?;
    let Some(rev) = change["landing"]["revision"].as_str() else {
        return Ok(());
    };
    let revisions = change["revisions"].as_array().ok_or("missing revisions")?;
    let (owner, name) = repo.split_once('/').ok_or("invalid repo")?;
    if change["pr"] != pr
        || !change["repo"]["owner"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(owner))
        || !change["repo"]["name"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(name))
        || !revisions
            .iter()
            .any(|r| r["id"] == rev && r["head"] == head)
    {
        return Ok(());
    }
    let risk = change["classes"]
        .as_array()
        .and_then(|classes| classes.iter().rev().find(|c| c["revision"] == rev))
        .and_then(|c| logs::risk(c["class"].as_str()?));
    let negative = change["evidence"]
        .as_array()
        .and_then(|e| {
            e.iter()
                .rev()
                .find(|e| e["revision"] == rev && e["kind"] == "negative" && !e["attest"].is_null())
        })
        .and_then(|e| e["result"].as_str())
        .filter(|v| matches!(*v, "pass" | "fail" | "none" | "error"));
    let reverted = match change["status"].as_str() {
        Some("landed") => false,
        Some("reverted") => true,
        _ => return Ok(()),
    };
    db.execute(
        "UPDATE pulls SET risk=?,reverted=?,revisions=?,negative=? WHERE repo=? AND pr=?",
        params![risk, reverted, revisions.len(), negative, repo, pr],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::database;
    use super::*;
    use std::os::unix::net::UnixListener;

    fn pull() -> Value {
        let review = |head: &str, t| json!({"commit":{"oid":head.repeat(40)},"submittedAt":t});
        json!({"number":42, "headRefOid":"a".repeat(40),
        "headRefName":"conary/undo-green/123456789abc-abcdef456789",
        "createdAt":"2026-01-02T10:00:00Z","mergedAt":"2026-01-02T11:00:00Z",
        "reviews":{"totalCount":4,"nodes":[
          review("b","2026-01-02T10:03:00Z"),review("b","2026-01-02T10:03:15Z"),
          review("a","2026-01-02T10:59:00Z"),review("a","2026-01-02T11:02:00Z")
        ]}})
    }

    #[test]
    fn reviews_count_distinct_heads_before_merge_and_expose_truncation() {
        let db = database();
        let mut pr = pull();
        save(&db, "team/repo", &pr).unwrap();
        assert!(
            db.query_row(
                "SELECT reviews=3 AND rounds=2 AND first_ms=180000 AND after_ms=60000 AND
            lead_ms=3600000 AND undo_green=1 FROM pulls",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
        pr["reviews"]["totalCount"] = json!(101);
        save(&db, "team/repo", &pr).unwrap();
        assert!(
            db.query_row(
                "SELECT rounds IS NULL AND first_ms IS NULL FROM pulls",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
    }

    #[test]
    fn socket_only_reads_and_joins_the_landed_head_and_attested_evidence() {
        let db = database();
        save(&db, "team/repo", &pull()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conaryd.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&client).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "change.get");
            assert_eq!(request["params"], json!({"repo":"team/repo","pr":42}));
            let response = json!({"jsonrpc":"2.0","id":1,"result":{
                "pr":42,"repo":{"owner":"Team","name":"Repo"},"status":"reverted",
                "seen":1,"landing":{"revision":"new"},"intent":{"body":"discard me"},
                "revisions":[{"id":"old","head":"b".repeat(40)},{"id":"new","head":"a".repeat(40)}],
                "classes":[{"revision":"new","class":"R2"},{"revision":"old","class":"R0"}],
                "evidence":[{"revision":"new","kind":"negative","result":"fail","attest":{}},
                    {"revision":"new","kind":"negative","result":"pass","attest":null}]
            }});
            writeln!(client, "{response}").unwrap();
        });
        ledger(&db, &path).unwrap();
        server.join().unwrap();
        assert!(
            db.query_row(
                "SELECT lead_ms=3600000 AND risk='R2' AND reverted=1 AND negative='fail'
            AND revisions=2 FROM pulls",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
    }

    #[test]
    fn one_rpc_error_marks_the_source_unhealthy_but_does_not_block_other_prs() {
        let db = database();
        save(&db, "team/repo", &pull()).unwrap();
        db.execute(
            "INSERT INTO pulls(repo,pr,sha,at) SELECT repo,43,sha,at+1 FROM pulls",
            [],
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conaryd.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket);
            for reply in [
                json!({"id":1,"error":{"code":-32603}}),
                json!({"id":1,"result":null}),
            ] {
                if reader.read_line(&mut String::new()).unwrap() == 0 {
                    break;
                }
                writeln!(reader.get_mut(), "{reply}").unwrap();
            }
        });
        assert!(ledger(&db, &path).is_err());
        server.join().unwrap();
        assert_eq!(
            db.query_row(
                "SELECT count(checked) FROM pulls WHERE reverted IS NULL",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn no_match_is_not_a_non_reverted_landing_or_a_permanent_queue_head() {
        let db = database();
        save(&db, "team/repo", &pull()).unwrap();
        let response = json!({"pr":42,"repo":{"owner":"other","name":"repo"},"landing":{"revision":"r"},
            "status":"landed","revisions":[{"id":"r","head":"a".repeat(40)}]});
        join(&db, "team/repo", 42, &"a".repeat(40), &response).unwrap();
        assert!(
            db.query_row(
                "SELECT checked IS NOT NULL AND reverted IS NULL FROM pulls",
                [],
                |row| row.get::<_, bool>(0)
            )
            .unwrap()
        );
    }
}
