use super::*;
use std::path::Path;

fn opts(args: &[&str]) -> Options {
    let mut o = options(args.iter().map(|s| s.to_string())).unwrap();
    o.since = 10;
    o.until = 100;
    o
}

fn database() -> Connection {
    open(Path::new(":memory:"), true).unwrap()
}

fn run_report(args: &[&str]) -> Value {
    let db = database();
    db.execute_batch(
        "
        INSERT INTO runs(repo,run,attempt,workflow,label,sha,at,wait_ms,run_ms,result) VALUES
          ('team/app',1,1,7,'ci','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',10,3,200,'failure'),
          ('team/app',1,2,7,'ci','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',12,NULL,400,'success'),
          ('team/app',2,1,7,'ci','bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',20,8,100,'success'),
          ('team/app',3,1,7,'ci','cccccccccccccccccccccccccccccccccccccccc',30,NULL,NULL,'skipped'),
          ('team/app',4,1,7,'ci','dddddddddddddddddddddddddddddddddddddddd',100,1,600,'failure'),
          ('team/alt',5,1,7,'ci','aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab',11,0,500,'failure');
        INSERT INTO jobs(repo,run,attempt,job,name,series,wait_ms,run_ms,result) VALUES
          ('team/app',1,1,41,'test','t',3,20,'failure'),
          ('team/app',1,2,42,'test','t',4,10,'success'),
          ('team/app',2,1,43,'test','t',1,5,'success'),
          ('team/app',2,1,44,'bench','b',NULL,NULL,'skipped');
        INSERT INTO phases(repo,job,seq,phase,ms,verdict,pr,risk) VALUES
          ('team/app',41,0,'judge',20,'pass',NULL,NULL),
          ('team/app',42,0,'judge',10,'fail',NULL,NULL),
          ('team/app',43,0,'gate',5,'blocked',22,'R1');
        INSERT INTO pulls(repo,pr,sha,at,lead_ms,reverted,checked,risk,undo_green) VALUES
          ('team/app',21,'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',35,3000,1,75,'R2',0),
          ('team/app',22,'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',37,2000,NULL,85,NULL,1);",
    )
    .unwrap();
    report(&db, &opts(args)).unwrap()
}

#[test]
fn separate_attempts_from_logical_runs_and_ignore_skips_and_missing_waits() {
    for name in ["ci", "jobs"] {
        let result = run_report(&[name, "--repo", "Team/App"]);
        let records = result[if name == "ci" { "workflows" } else { "jobs" }]
            .as_array()
            .unwrap();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r["attempts"], 3);
        assert_eq!(r["runs"], 2);
        assert_eq!(r["failure_pct"], 33.33);
        assert_eq!(r["rerun_pct"], 50.);
        assert_eq!(r["flake_proxy_pct"], 50.);
        assert_eq!(r["p50_ms"], if name == "ci" { 200. } else { 10. });
        assert_eq!(r["p95_ms"], if name == "ci" { 400. } else { 20. });
        assert_eq!(r["slowest_run"], 1);
        assert_eq!(r["slowest_attempt"], if name == "ci" { 2 } else { 1 });
        if name == "jobs" {
            assert_eq!(r["slowest_job"], 41);
        }
        assert_eq!(r["queued"], if name == "ci" { 2 } else { 3 });
    }
}

#[test]
fn a_later_attempt_is_a_workflow_rerun_even_if_the_first_aged_out() {
    let db = database();
    db.execute_batch(
        "INSERT INTO runs(repo,run,attempt,workflow,at,result)
                      VALUES ('team/project',1,2,7,12,'success')",
    )
    .unwrap();
    let r = report(&db, &opts(&["ci"])).unwrap();
    assert_eq!(r["workflows"][0]["reruns"], 1);
    assert_eq!(r["workflows"][0]["recovered"], 0);
}

#[test]
fn comparison_scopes_all_reports_and_rejects_ambiguous_or_unknown_sha() {
    let r = run_report(&["compare", "aaaaaaa", "bbbbbbb", "--repo", "team/app"]);
    for key in ["coverage", "workflows", "jobs", "phases"] {
        assert_eq!(r[key][0]["side"], "before");
        assert_eq!(r[key][1]["side"], "after");
        assert_eq!(r[key][1]["sha"], "b".repeat(40));
    }
    assert_eq!(r["coverage"][0]["attempts"], 2);
    assert_eq!(r["coverage"][1]["attempts"], 1);
    let db = database();
    db.execute_batch(
        "INSERT INTO runs(repo,run,attempt,at,sha,result) VALUES
      ('a/b',1,1,11,'aaaaaaa1','success'),('a/b',2,1,11,'aaaaaaa2','success')",
    )
    .unwrap();
    let o = opts(&["ci", "--repo", "a/b"]);
    assert!(resolve(&db, &o, "aaaaaaa").is_err());
    assert!(resolve(&db, &o, "bbbbbbb").is_err());
}

#[test]
fn reject_windows_outside_the_timestamp_range() {
    assert!(options(["--since", "1000000000d"].into_iter().map(String::from)).is_err());
}

#[test]
fn judge_fail_is_a_catch_and_unknown_ledger_matches_do_not_dilute_reverts() {
    let timings = run_report(&["phases"]);
    assert_eq!(timings["phases"][0]["phase"], "judge");
    assert_eq!(timings["phases"][0]["slowest_job"], 41);
    assert_eq!(timings["phases"][0]["catch_pct"], 50.);
    assert_eq!(timings["phases"][0]["judged"], 2);
    let result = run_report(&["delivery"]);
    let r = &result["delivery"][0];
    assert_eq!(r["ledger_joined"], 1);
    assert_eq!(r["revert_pct"], 100.);
    assert_eq!(r["catch_pct"], 100.);
    assert_eq!(r["judged"], 1);
    assert_eq!(r["gate_classified"], 1);
    assert_eq!(r["r1"], 1);
    assert_eq!(r["r2"], 1);
    assert_eq!(r["auto_undo_proxy_pct"], 50.);
}

#[test]
fn cache_deltas_exclude_baselines_counter_resets_and_daemon_restarts() {
    let db = database();
    db.execute_batch(
        "INSERT INTO cache VALUES
      (0,9,1,1,2,1,30,99),(0,10,1,100,50,5,50,99),(0,20,1,110,52,7,60,99),
      (0,30,1,5,1,8,71,99),(0,40,2,88,44,33,81,99),(0,50,2,93,47,38,86,99);
      INSERT INTO events VALUES (11,'heavy',35,NULL,75),(12,'heavy',2,123,75);",
    )
    .unwrap();
    let r = report(&db, &opts(&["host"])).unwrap();
    let cache = &r["cache"][0];
    assert_eq!(cache["hits"], 15);
    assert_eq!(cache["misses"], 5);
    assert_eq!(cache["evictions"], 7);
    assert_eq!(cache["hit_pct"], 75.);
    assert_eq!(cache["bytes"], 86);
    assert_eq!(r["commands"][0]["timeouts"], 1);
    assert_eq!(r["commands"][0]["failed"], 1);
    assert!(r["pressure"][0]["cpu_mean_pct"].is_null());
}

#[test]
fn reader_cannot_create_or_mutate_a_live_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    assert!(open(&path, false).is_err());
    assert!(!path.exists());
    let writer = open(&path, true).unwrap();
    let reader = open(&path, false).unwrap();
    writer
        .execute("INSERT INTO events VALUES(11,'switch',NULL,42,0)", [])
        .unwrap();
    assert!(reader.execute("DELETE FROM events", []).is_err());
    let r = report(&reader, &opts(&["overview"])).unwrap();
    assert_eq!(r["commands"][0]["run_p95_ms"], 42.);
}
