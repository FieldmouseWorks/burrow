use super::*;

pub fn database() -> Connection {
    open(Path::new(":memory:"), true).unwrap()
}

#[test]
fn timers_and_listener_can_initialize_the_same_empty_database() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..6 {
        let path = dir.path().join(i.to_string());
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    let db = open(&path, true).unwrap();
                    status(&db, "startup", "", true).unwrap();
                });
            }
        });
    }
}

#[test]
fn prune_is_inclusive_at_start_and_cascades_through_jobs_and_timings() {
    let mut db = database();
    db.execute_batch(
        "
        INSERT INTO runs(repo,run,attempt,at) VALUES ('a/b',1,1,1),('a/b',1,2,2);
        INSERT INTO jobs(repo,run,attempt,job) VALUES ('a/b',1,1,11),('a/b',1,2,12);
        INSERT INTO phases(repo,job,seq) VALUES ('a/b',11,0),('a/b',12,0);
        INSERT INTO events(at) VALUES(1),(2);
        INSERT INTO cache(slot,at) VALUES(0,1),(0,2);
        INSERT INTO pressure(at) VALUES(1),(2);
        INSERT INTO pulls(repo,pr,at) VALUES('a/b',1,1),('a/b',2,2);",
    )
    .unwrap();
    prune(&mut db, 2).unwrap();
    for table in [
        "events", "cache", "pressure", "pulls", "runs", "jobs", "phases",
    ] {
        let sql = format!("SELECT count(*) FROM {table}");
        assert_eq!(
            db.query_row(&sql, [], |r| r.get::<_, i64>(0)).unwrap(),
            1,
            "{table}"
        );
    }
    assert_eq!(
        db.query_row("SELECT job FROM phases", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        12
    );
}

#[test]
fn failed_discovery_is_visible_even_when_sync_finishes_within_budget() {
    let mut db = database();
    let cfg: Config = serde_json::from_value(serde_json::json!({
        "db":"unused", "days":7,"users":[],"cacheSlots":0,"socket":"unused",
        "sadf":"unused","owners":["team"],"gh":"/no-such-gh","labels":[]
    }))
    .unwrap();
    actions::sync(&mut db, &cfg, 0).unwrap();
    for source in ["sync", "installation"] {
        assert!(
            !db.query_row("SELECT ok FROM sources WHERE source=?", [source], |r| r
                .get::<_, bool>(0))
                .unwrap()
        );
    }
}

#[test]
fn failures_preserve_last_known_success() {
    let db = database();
    status(&db, "actions", "a/b", true).unwrap();
    status(&db, "actions", "a/b", false).unwrap();
    assert!(
        db.query_row(
            "SELECT last_ok IS NOT NULL AND NOT ok FROM sources",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap()
    );
}

#[test]
fn noisy_local_commands_leave_room_for_other_sources() {
    let mut db = database();
    db.execute_batch(
        "WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<100005)
                      INSERT INTO events(at) SELECT i FROM seq",
    )
    .unwrap();
    prune(&mut db, 0).unwrap();
    assert_eq!(
        db.query_row("SELECT min(at) FROM events", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        6
    );
}
