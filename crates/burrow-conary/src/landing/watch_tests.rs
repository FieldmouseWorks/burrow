use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use burrow_settings::landing::{Holding, Owner, Record};
use burrow_settings::pipeline::{Level, seed};
use conary_core::op::Repo;
use conary_github::flow::{
    Door, Job, JobState, Level as PriorityLevel, Memory, Next, OwnerNotice, Pause,
    Record as FlowRecord, Request, Revision, Scope, Stage, Step, Subject, Wait, WaitOn,
    jobs::{Purpose, Sent, Work},
};

use crate::landing::kick::{KickConfig, Outcome};
use crate::landing::watch::{
    UNSTABILIZED_EXIT_CODE, WatchConfig, WatchError, WatchFile, project, run_at,
};

const NOW: u64 = 1_800_000_000;

struct Fixture {
    dir: tempfile::TempDir,
    settings: burrow_settings::Config,
    watch_cfg: WatchConfig,
}

impl Fixture {
    fn new(allowed: &[&str], conaryd_held: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = |name: &str| dir.path().join(name);
        let pipeline = p("pipeline.json");
        seed(&pipeline, Level::Jobs).unwrap();
        let record_path = p("owners.json");
        let mut record = Record::default();
        for repo in conaryd_held {
            record.repos.insert(
                repo.to_ascii_lowercase(),
                Holding {
                    owner: Owner::Conaryd,
                    to: None,
                    generation: 1,
                    since: 100,
                },
            );
        }
        record.write(&record_path).unwrap();

        let settings = burrow_settings::Config {
            overlay: p("overlay.json"),
            allowed: allowed.iter().map(|s| (*s).to_owned()).collect(),
            landing_record: Some(record_path),
            conaryd: conaryd_held.iter().map(|s| (*s).to_owned()).collect(),
            pipeline,
            ..Default::default()
        };
        let settings_file = p("settings.json");
        fs::write(&settings_file, serde_json::to_vec(&settings).unwrap()).unwrap();

        let data = p("flow-data");
        fs::create_dir_all(&data).unwrap();
        let watch_cfg = WatchConfig {
            settings: settings_file,
            data,
            watch: p("out/watch.json"),
            owner_notices: p("out/owner-notices.json"),
            kick_handler: "conary-flow".into(),
            watchdog_kick: None,
            flow_configs: None,
        };
        Self {
            dir,
            settings,
            watch_cfg,
        }
    }

    fn write_open(&self, repo: &str, at: u64, prs: &[u64]) {
        let dir = self.repo_dir(repo);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("open"),
            serde_json::json!({ "at": at, "prs": prs }).to_string(),
        )
        .unwrap();
    }

    fn write_pr(&self, repo: &str, pr: u64, rec: &FlowRecord) {
        let dir = self.repo_dir(repo);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{pr}.json")),
            serde_json::to_vec(rec).unwrap(),
        )
        .unwrap();
    }

    fn repo_dir(&self, repo: &str) -> PathBuf {
        let parsed: Repo = repo.parse().unwrap();
        self.watch_cfg.data.join("flow").join(parsed.canonical())
    }
}

fn base_next(stage: Stage, step: Step, description: &str) -> Next {
    Next {
        stage,
        step,
        description: description.into(),
        wait_until: None,
        overdue_at: None,
        queued: None,
        proof: None,
        deadline: None,
        wait_on: None,
        on_usage: false,
        owner_notice: None,
        switches: Vec::new(),
        priority: PriorityLevel::Medium,
        degraded: Vec::new(),
        recovery: None,
        owner: None,
    }
}

fn waiting_record(
    head: &str,
    stage: Stage,
    wait_on: Option<WaitOn>,
    description: &str,
    since: u64,
    due: u64,
    on_usage: bool,
) -> FlowRecord {
    let mut next = base_next(stage, Step::Wait { until: None }, description);
    next.overdue_at = Some(due);
    next.wait_on = wait_on;
    next.on_usage = on_usage;
    FlowRecord {
        memory: Memory {
            head: head.into(),
            seen: since,
            wait: Some(Wait {
                head: head.into(),
                base: "main".into(),
                stage,
                description: description.into(),
                failure: None,
                since,
                due,
            }),
            ..Default::default()
        },
        decision: Some(next),
        ..Default::default()
    }
}

fn queued_record(head: &str, since: u64) -> FlowRecord {
    let mut queued_next = base_next(
        Stage::Ci,
        Step::Wait { until: None },
        "Waiting for CI runner",
    );
    queued_next.queued = Some(since);
    FlowRecord {
        memory: Memory {
            head: head.into(),
            seen: since,
            wait: Some(Wait {
                head: head.into(),
                base: "main".into(),
                stage: Stage::Ci,
                description: "Waiting for CI runner".into(),
                failure: None,
                since,
                due: u64::MAX,
            }),
            ..Default::default()
        },
        decision: Some(queued_next),
        ..Default::default()
    }
}

fn spawn_kick_listener() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let kicks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = kicks.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).unwrap_or(0);
            let first = String::from_utf8_lossy(&buf[..n])
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned();
            seen.lock().unwrap().push(first);
            let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (port, kicks)
}

fn owner_judge_record(pr: u64, scope: &str, marker: &str, since: u64) -> FlowRecord {
    let mut next = base_next(
        Stage::Owner,
        Step::ListOwner(Door::Judge),
        "The judge sent it to the owner",
    );
    next.owner = Some(Request {
        key: Subject {
            door: Door::Judge,
            repo: "sam/app".into(),
            pr,
            scope: scope.into(),
        },
        since,
        prs: BTreeSet::from([pr]),
        marker: Some(marker.into()),
        reason: Some("modifies landing policy".into()),
        listed: true,
    });
    FlowRecord {
        memory: Memory {
            head: "head1".into(),
            seen: since,
            ..Default::default()
        },
        decision: Some(next),
        ..Default::default()
    }
}

#[test]
fn overdue_pr_projects_with_deadline_kick_and_excludes_queued_and_closed() {
    let fx = Fixture::new(&["sam/app", "sam/other"], &["sam/app"]);
    fx.write_open("sam/app", NOW - 30, &[7, 8, 9]);

    // PR #7: overdue CI wait.
    fx.write_pr(
        "sam/app",
        7,
        &waiting_record(
            "abc123",
            Stage::Ci,
            Some(WaitOn::Steward),
            "Waiting for CI: check",
            NOW - 7200,
            NOW - 120,
            false,
        ),
    );
    // PR #8: cleared Renovate major waiting to merge (burrow#1521).
    fx.write_pr(
        "sam/app",
        8,
        &waiting_record(
            "def456",
            Stage::Merge,
            Some(WaitOn::Steward),
            "Ready to merge",
            NOW - 4000,
            NOW - 60,
            false,
        ),
    );
    // PR #9: all CI checks queued for a runner (burrow#1047) -> overdue_at is None.
    fx.write_pr("sam/app", 9, &queued_record("ghi789", NOW - 50_000));
    // PR #10: closed PR whose record file still sits on disk.
    fx.write_pr(
        "sam/app",
        10,
        &waiting_record(
            "old000",
            Stage::Merge,
            Some(WaitOn::Steward),
            "Stale closed PR",
            NOW - 9000,
            NOW - 5000,
            false,
        ),
    );
    // sam/other: NOT held by conaryd, even if stale files exist.
    fx.write_open("sam/other", NOW - 30, &[1]);
    fx.write_pr(
        "sam/other",
        1,
        &waiting_record(
            "zzz",
            Stage::Ci,
            Some(WaitOn::Steward),
            "Unheld repo PR",
            NOW - 9000,
            NOW - 5000,
            false,
        ),
    );

    let (watch, notices) = project(&fx.watch_cfg, NOW).unwrap();
    assert!(notices.notices.is_empty());
    assert_eq!(
        watch.items.keys().collect::<Vec<_>>(),
        ["sam/app#7", "sam/app#8"]
    );

    let pr7 = &watch.items["sam/app#7"];
    assert_eq!(pr7.repo, "sam/app");
    assert_eq!(pr7.due, Some((NOW - 120) as f64));
    assert_eq!(pr7.since, (NOW - 7200) as f64);
    assert_eq!(pr7.kick.as_deref(), Some("conary-flow/sam/app"));
    assert_eq!(
        pr7.link.as_deref(),
        Some("https://github.com/sam/app/pull/7")
    );
    assert_eq!(pr7.wait.as_deref(), Some("checks"));
    assert_eq!(pr7.wait_on, ["checks:sam/app@abc123"]);
    assert_eq!(pr7.paused, None);

    let pr8 = &watch.items["sam/app#8"];
    assert_eq!(pr8.due, Some((NOW - 60) as f64));
    assert_eq!(pr8.kick.as_deref(), Some("conary-flow/sam/app"));
    assert_eq!(pr8.wait.as_deref(), Some("merge"));
    assert_eq!(pr8.wait_on, ["merge:sam/app#8"]);
}

#[test]
fn paused_repo_in_settings_or_conary_flow_is_never_overdue() {
    let fx = Fixture::new(&["sam/a", "sam/b"], &["sam/a", "sam/b"]);
    for repo in ["sam/a", "sam/b"] {
        fx.write_open(repo, NOW - 30, &[5]);
        fx.write_pr(
            repo,
            5,
            &waiting_record(
                "aaa",
                Stage::Ci,
                Some(WaitOn::Steward),
                "Waiting for CI",
                NOW - 9000,
                NOW - 3000,
                false,
            ),
        );
    }
    // sam/a paused in settings; sam/b paused via conary-flow repo pause.
    fx.settings
        .command(&["pause".into(), "sam/a".into()], "test")
        .unwrap();
    let repo_b: Repo = "sam/b".parse().unwrap();
    conary_github::flow::pause::pause(
        &fx.watch_cfg.data,
        &repo_b,
        &Pause {
            scope: Scope::Repository,
            reason: "maintenance".into(),
            at: NOW - 60,
        },
    )
    .unwrap();

    let (watch, notices) = project(&fx.watch_cfg, NOW).unwrap();
    assert!(notices.notices.is_empty());
    for (key, expected_reason) in [
        ("sam/a#5", "the settings to let sam/a's work move"),
        (
            "sam/b#5",
            "conary-flow's repository pause to lift (maintenance)",
        ),
    ] {
        let entry = &watch.items[key];
        assert_eq!(entry.due, None, "{key} must have no deadline while paused");
        assert_eq!(entry.kick, None, "{key} must have no kick while paused");
        assert_eq!(entry.paused.as_deref(), Some(expected_reason));
    }

    // Machine-wide pause also marks every held repo paused.
    conary_github::flow::pause::resume(&fx.watch_cfg.data, &repo_b).unwrap();
    conary_github::flow::pause::pause_machine(
        &fx.watch_cfg.data,
        &Pause {
            scope: Scope::Machine,
            reason: "pipeline off".into(),
            at: NOW - 10,
        },
    )
    .unwrap();
    let (watch, notices) = project(&fx.watch_cfg, NOW).unwrap();
    assert_eq!(watch.items["sam/b#5"].due, None);
    assert_eq!(watch.items["sam/b#5"].kick, None);
    assert_eq!(
        watch.items["sam/b#5"].paused.as_deref(),
        Some("conary-flow's machine pause to lift (pipeline off)")
    );
    assert!(notices.notices.is_empty());
}

#[test]
fn owner_requests_join_on_subject_key_and_kicks_only_on_change() {
    let mut fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let (port, kicks) = spawn_kick_listener();
    fx.watch_cfg.watchdog_kick = Some(format!("http://127.0.0.1:{port}/kick/watchdog"));

    let mut no_rev = base_next(
        Stage::Review,
        Step::Wait { until: None },
        "Waiting for review",
    );
    no_rev.owner_notice = Some(OwnerNotice::NoReviewer);
    let no_rev_rec = FlowRecord {
        memory: Memory {
            head: "head2".into(),
            seen: NOW - 4000,
            ..Default::default()
        },
        decision: Some(no_rev),
        ..Default::default()
    };

    fx.write_open("sam/app", NOW, &[12, 13]);
    fx.write_pr(
        "sam/app",
        12,
        &owner_judge_record(
            12,
            "intent-sha-stable",
            "<!-- conary-owner:v1 head1 -->",
            NOW - 500,
        ),
    );
    fx.write_pr("sam/app", 13, &no_rev_rec);

    let first = run_at(&fx.watch_cfg, NOW).unwrap();
    assert!(first.watch_changed && first.notices_changed);
    assert_eq!(first.notices.notices.len(), 2);
    let door_key = first
        .notices
        .notices
        .keys()
        .find(|k| k.starts_with("door:judge:sam/app#12:"))
        .unwrap()
        .clone();
    assert_eq!(
        first.notices.notices[&door_key].detail.as_deref(),
        Some("modifies landing policy")
    );
    assert_eq!(
        first.notices.notices[&door_key].marker.as_deref(),
        Some("<!-- conary-owner:v1 head1 -->")
    );
    assert!(
        first
            .notices
            .notices
            .contains_key("notice:no_reviewer:sam/app#13")
    );
    for path in [&fx.watch_cfg.watch, &fx.watch_cfg.owner_notices] {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644, "{}", path.display());
    }
    assert_eq!(kicks.lock().unwrap().len(), 1);

    // Repeating at the same timestamp with unchanged state does not re-kick.
    let second = run_at(&fx.watch_cfg, NOW).unwrap();
    assert!(!second.watch_changed && !second.notices_changed);
    assert_eq!(kicks.lock().unwrap().len(), 1);

    // New head preserving FP10 scope joins on the exact same key with updated marker.
    fx.write_pr(
        "sam/app",
        12,
        &owner_judge_record(
            12,
            "intent-sha-stable",
            "<!-- conary-owner:v1 head2 -->",
            NOW - 500,
        ),
    );
    let third = run_at(&fx.watch_cfg, NOW + 120).unwrap();
    assert!(third.notices_changed);
    assert_eq!(third.notices.notices.len(), 2);
    assert_eq!(
        third.notices.notices[&door_key].marker.as_deref(),
        Some("<!-- conary-owner:v1 head2 -->")
    );
    assert_eq!(kicks.lock().unwrap().len(), 2);
}

#[test]
fn unreadable_pause_file_fails_closed_without_clobbering_watch_file() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    fx.write_open("sam/app", NOW, &[7]);
    fx.write_pr(
        "sam/app",
        7,
        &waiting_record(
            "abc",
            Stage::Ci,
            Some(WaitOn::Steward),
            "Waiting for CI",
            NOW - 7200,
            NOW - 100,
            false,
        ),
    );
    run_at(&fx.watch_cfg, NOW).unwrap();
    let before: WatchFile =
        serde_json::from_slice(&fs::read(&fx.watch_cfg.watch).unwrap()).unwrap();

    fs::write(fx.repo_dir("sam/app").join("pause"), "{corrupt").unwrap();
    let err = run_at(&fx.watch_cfg, NOW + 60).expect_err("corrupt pause must fail closed");
    assert!(
        matches!(err, WatchError::Permanent(_)) && err.exit_code() == 1,
        "permanent decode failure must exit 1, not UNSTABILIZED_EXIT_CODE: {err:?}"
    );
    let after: WatchFile = serde_json::from_slice(&fs::read(&fx.watch_cfg.watch).unwrap()).unwrap();
    assert_eq!(before, after);
}

#[test]
fn kick_enforces_pipeline_layer_ownership_pause_and_runs_cn() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let fake_cn = fx.dir.path().join("cn");

    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    let app_cfg = flow_configs.join("sam/app.json");
    fs::write(&app_cfg, "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fake_cn.clone(),
        events: fx.dir.path().join("missing-events.json"),
        policy: policy.clone(),
        anchor_repo: Some("sam/homelab".into()),
        pipeline: fx.settings.pipeline.clone(),
    };

    let calls: std::cell::RefCell<Vec<(PathBuf, Vec<String>)>> =
        std::cell::RefCell::new(Vec::new());
    let invoke = |program: &Path, args: &[std::ffi::OsString]| {
        calls.borrow_mut().push((
            program.to_path_buf(),
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
        ));
        Ok(())
    };

    // Below `train`: skipped with zero cn calls.
    seed(&kick_cfg.pipeline, Level::Off).unwrap();
    assert_eq!(
        crate::landing::kick::run_with(&kick_cfg, "sam/app", invoke).unwrap(),
        Outcome::BelowLayer
    );
    assert!(calls.borrow().is_empty());

    // At `train`, paused in settings: skipped.
    seed(&kick_cfg.pipeline, Level::Train).unwrap();
    fx.settings
        .command(&["pause".into(), "sam/app".into()], "test")
        .unwrap();
    assert!(matches!(
        crate::landing::kick::run_with(&kick_cfg, "sam/app", invoke).unwrap(),
        Outcome::Skipped(_)
    ));
    assert!(calls.borrow().is_empty());

    // Unpaused in settings, paused in conary-flow: skipped.
    fx.settings
        .command(&["allow".into(), "sam/app".into()], "test")
        .unwrap();
    let repo: Repo = "sam/app".parse().unwrap();
    conary_github::flow::pause::pause(
        &kick_cfg.watch.data,
        &repo,
        &Pause {
            scope: Scope::Repository,
            reason: "hold".into(),
            at: NOW,
        },
    )
    .unwrap();
    assert!(matches!(
        crate::landing::kick::run_with(&kick_cfg, "sam/app", invoke).unwrap(),
        Outcome::Skipped(_)
    ));
    assert!(calls.borrow().is_empty());

    // Unpaused and held by conaryd: invokes `cn flow kick` and refreshes watch.json.
    conary_github::flow::pause::resume(&kick_cfg.watch.data, &repo).unwrap();
    assert_eq!(
        crate::landing::kick::run_with(&kick_cfg, "sam/app", invoke).unwrap(),
        Outcome::Kicked
    );
    let calls = calls.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, fake_cn);
    let ran = calls[0].1.join(" ");
    assert!(
        ran.contains("flow kick sam/app --data")
            && ran.contains(&app_cfg.display().to_string())
            && ran.contains(&policy.display().to_string())
            && ran.contains("--anchor-repo sam/homelab"),
        "{ran}"
    );
    assert!(Path::new(&kick_cfg.watch.watch).exists());
}

#[test]
fn mid_pass_input_mutation_re_reads_and_kicks_once_after_convergence() {
    let mut fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let (port, kicks) = spawn_kick_listener();
    fx.watch_cfg.watchdog_kick = Some(format!("http://127.0.0.1:{port}/kick/watchdog"));

    // Pass 0 starts with only PR #10 (queued CI: no watch item, no owner notice).
    fx.write_open("sam/app", NOW - 30, &[10]);
    fx.write_pr("sam/app", 10, &queued_record("head10", NOW - 600));
    fs::write(fx.watch_cfg.data.join("events.json"), r#"{"pass":1}"#).unwrap();

    let mut passes = 0usize;
    let out = crate::landing::watch::run_at_with_hook(&fx.watch_cfg, NOW, |pass| {
        passes += 1;
        if pass == 0 {
            // Simulate conaryd finishing a pass while `conary-flow-watch` is
            // already running: `events.json`, `open`, PR #11 (overdue wait),
            // and PR #12 (owner judge request) update before the oneshot exits.
            fx.write_open("sam/app", NOW - 5, &[10, 11, 12]);
            fx.write_pr(
                "sam/app",
                11,
                &waiting_record(
                    "head11",
                    Stage::Review,
                    Some(WaitOn::Steward),
                    "Waiting on reviewer",
                    NOW - 3_600,
                    NOW - 60,
                    false,
                ),
            );
            fx.write_pr(
                "sam/app",
                12,
                &owner_judge_record(12, "scope-mid-pass", "marker-mid", NOW - 120),
            );
            fs::write(fx.watch_cfg.data.join("events.json"), r#"{"pass":2}"#).unwrap();
        }
    })
    .unwrap();

    assert_eq!(passes, 2, "must re-read once after mid-pass mutation");
    assert!(out.watch_changed);
    assert!(out.notices_changed);
    assert!(
        out.watch.items.contains_key("sam/app#11"),
        "final watch projection must include PR #11: {:?}",
        out.watch.items.keys().collect::<Vec<_>>()
    );
    assert_eq!(out.notices.notices.len(), 1);

    // Persisted files on disk carry the converged final state.
    let on_disk_watch: WatchFile =
        serde_json::from_slice(&fs::read(&fx.watch_cfg.watch).unwrap()).unwrap();
    let on_disk_notices: crate::landing::watch::OwnerNoticesFile =
        serde_json::from_slice(&fs::read(&fx.watch_cfg.owner_notices).unwrap()).unwrap();
    assert!(on_disk_watch.items.contains_key("sam/app#11"));
    assert_eq!(on_disk_notices.notices.len(), 1);
    assert_eq!(
        kicks.lock().unwrap().len(),
        1,
        "watchdog kick fires once after convergence"
    );
}

#[test]
fn input_fingerprint_tracks_sqlite_flow_db_and_wal() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let db = fx.watch_cfg.data.join("flow.db");
    let wal = fx.watch_cfg.data.join("flow.db-wal");

    fs::write(&db, b"sqlite-v1").unwrap();
    let base = crate::landing::watch::input_fingerprint(&fx.watch_cfg);

    fs::write(&wal, b"wal-frame-1").unwrap();
    let with_wal = crate::landing::watch::input_fingerprint(&fx.watch_cfg);
    assert_ne!(
        with_wal, base,
        "writing flow.db-wal must change input_fingerprint"
    );

    fs::write(&db, b"sqlite-v2").unwrap();
    let with_db = crate::landing::watch::input_fingerprint(&fx.watch_cfg);
    assert_ne!(
        with_db, with_wal,
        "writing flow.db must change input_fingerprint"
    );
}

#[test]
fn unstabilized_inputs_past_max_passes_return_err_after_kicking_once() {
    let mut fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let (port, kicks) = spawn_kick_listener();
    fx.watch_cfg.watchdog_kick = Some(format!("http://127.0.0.1:{port}/kick/watchdog"));

    fx.write_open("sam/app", NOW - 30, &[10]);
    fx.write_pr("sam/app", 10, &queued_record("head10", NOW - 600));
    fs::write(fx.watch_cfg.data.join("events.json"), r#"{"pass":0}"#).unwrap();

    let mut passes = 0usize;
    let err = crate::landing::watch::run_at_with_hook(&fx.watch_cfg, NOW, |pass| {
        passes += 1;
        // Mutate inputs on every pass so the convergence loop exhausts MAX_PASSES.
        if pass == 0 {
            fx.write_open("sam/app", NOW - 5, &[10, 11]);
            fx.write_pr(
                "sam/app",
                11,
                &waiting_record(
                    "head11",
                    Stage::Review,
                    Some(WaitOn::Steward),
                    "Waiting on reviewer",
                    NOW - 3_600,
                    NOW - 60,
                    false,
                ),
            );
        }
        fs::write(
            fx.watch_cfg.data.join("events.json"),
            format!(r#"{{"pass":{}}}"#, pass + 1),
        )
        .unwrap();
    })
    .expect_err("exhausting MAX_PASSES without stabilizing must return Err");

    assert_eq!(passes, 8);
    assert!(
        matches!(err, WatchError::Unstabilized(_)) && err.exit_code() == UNSTABILIZED_EXIT_CODE,
        "exhaustion must return WatchError::Unstabilized (exit 75): {err:?}"
    );
    assert!(err.to_string().contains("8 projection passes"), "{err}");
    assert_eq!(
        kicks.lock().unwrap().len(),
        1,
        "already-written updates must still kick watchdog once"
    );
}

#[test]
fn refreshing_watch_at_with_unchanged_items_and_notices_kicks_watchdog() {
    let mut fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let (port, kicks) = spawn_kick_listener();
    fx.watch_cfg.watchdog_kick = Some(format!("http://127.0.0.1:{port}/kick/watchdog"));

    fx.write_open("sam/app", NOW - 30, &[10]);
    fx.write_pr("sam/app", 10, &queued_record("head10", NOW - 600));

    let first = run_at(&fx.watch_cfg, NOW).unwrap();
    assert!(first.watch_changed && first.notices_changed);
    assert_eq!(first.watch.at, NOW as f64);
    assert_eq!(kicks.lock().unwrap().len(), 1);

    // Later pass (e.g., recovering after the 120-minute stale-source window)
    // leaves `items` and `notices` identical while advancing `watch.at`: must
    // converge in a single pass and kick the watchdog so any stale-source
    // notice closes promptly.
    let mut passes = 0usize;
    let second = crate::landing::watch::run_at_with_hook(&fx.watch_cfg, NOW + 7_500, |_| {
        passes += 1;
    })
    .unwrap();
    assert_eq!(
        passes, 1,
        "advancing watch.at must not disturb convergence stabilization"
    );
    assert!(!second.watch_changed && !second.notices_changed);
    assert_eq!(second.watch.at, (NOW + 7_500) as f64);
    assert_eq!(
        kicks.lock().unwrap().len(),
        2,
        "advancing watch.at must kick watchdog even when items and notices are unchanged"
    );
}

#[test]
fn closed_pr_and_old_job_files_do_not_churn_watch_fingerprint() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let repo_dir = fx.repo_dir("sam/app");
    fx.write_open("sam/app", NOW - 30, &[11]);
    fx.write_pr(
        "sam/app",
        11,
        &waiting_record(
            "head11",
            Stage::Review,
            Some(WaitOn::Steward),
            "Waiting on reviewer",
            NOW - 3_600,
            NOW - 60,
            false,
        ),
    );
    // Retained historical closed-PR record and old job file outside `open`.
    fx.write_pr("sam/app", 99, &queued_record("closed-head", NOW - 90_000));
    fs::write(repo_dir.join("99-1.job"), r#"{"old":true}"#).unwrap();

    let fp_before = crate::landing::watch::input_fingerprint(&fx.watch_cfg);
    let mut passes = 0usize;
    let out = crate::landing::watch::run_at_with_hook(&fx.watch_cfg, NOW, |pass| {
        passes += 1;
        if pass == 0 {
            // Mutate retained historical files outside `open` mid-pass.
            fx.write_pr("sam/app", 99, &queued_record("closed-head-2", NOW - 80_000));
            fs::write(repo_dir.join("99-1.job"), r#"{"old":"mutated"}"#).unwrap();
            fs::write(repo_dir.join("98-2.job"), r#"{"extra":"old"}"#).unwrap();
        }
    })
    .unwrap();
    let fp_after = crate::landing::watch::input_fingerprint(&fx.watch_cfg);

    assert_eq!(
        fp_before, fp_after,
        "historical closed-PR and old job files outside `open` must not affect input fingerprint"
    );
    assert_eq!(
        passes, 1,
        "mutating closed-PR / old job files must not trigger a watch re-read"
    );
    assert!(out.watch.items.contains_key("sam/app#11"));
    assert!(!out.watch.items.contains_key("sam/app#99"));
}

#[test]
fn unreadable_flow_record_preserves_prior_owner_notices_and_fails_closed_if_unreadable() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let repo_dir = fx.repo_dir("sam/app");
    fx.write_open("sam/app", NOW - 30, &[12, 13]);
    fx.write_pr(
        "sam/app",
        12,
        &owner_judge_record(
            12,
            "intent-sha-preserve",
            "<!-- conary-owner:v1 head12 -->",
            NOW - 500,
        ),
    );
    let mut no_rev = base_next(
        Stage::Review,
        Step::Wait { until: None },
        "Waiting for review",
    );
    no_rev.owner_notice = Some(OwnerNotice::NoReviewer);
    fx.write_pr(
        "sam/app",
        13,
        &FlowRecord {
            memory: Memory {
                head: "head13".into(),
                seen: NOW - 4000,
                ..Default::default()
            },
            decision: Some(no_rev),
            ..Default::default()
        },
    );

    let first = run_at(&fx.watch_cfg, NOW).unwrap();
    assert_eq!(first.notices.notices.len(), 2);
    let door_key = first
        .notices
        .notices
        .keys()
        .find(|k| k.starts_with("door:judge:sam/app#12:"))
        .unwrap()
        .clone();
    let original_notice = first.notices.notices[&door_key].clone();

    // PR #12's record becomes corrupted/unreadable while PR #13 clears its notice.
    fs::write(repo_dir.join("12.json"), "{corrupt").unwrap();
    fx.write_pr("sam/app", 13, &queued_record("head13", NOW - 10));

    let second = run_at(&fx.watch_cfg, NOW + 60).unwrap();
    let deg = &second.watch.items["sam/app#12"];
    assert_eq!(deg.wait.as_deref(), Some("degraded record"));
    assert!(
        deg.phase.contains("flow record unreadable"),
        "{}",
        deg.phase
    );
    assert_eq!(
        second.notices.notices.get(&door_key),
        Some(&original_notice),
        "prior owner notice for degraded PR #12 must be preserved"
    );
    assert_eq!(
        second.notices.notices.len(),
        1,
        "cleared notice for readable PR #13 should still clear"
    );

    // If persisted owner-notices.json itself is unreadable while a PR record is
    // degraded, fail closed so watchdog never receives an emptied notice file.
    fs::write(&fx.watch_cfg.owner_notices, "{corrupt-notices").unwrap();
    let err = run_at(&fx.watch_cfg, NOW + 120)
        .expect_err("must fail closed when prior owner notices cannot be read for degraded PR");
    assert!(
        matches!(err, WatchError::Permanent(_)) && err.exit_code() == 1,
        "{err:?}"
    );
    assert_eq!(
        fs::read_to_string(&fx.watch_cfg.owner_notices).unwrap(),
        "{corrupt-notices",
        "must not overwrite unreadable owner-notices.json with empty map"
    );

    // Once PR #12's record is readable again and cleared, notice clears cleanly.
    fx.write_pr("sam/app", 12, &queued_record("head12", NOW + 180));
    let third = run_at(&fx.watch_cfg, NOW + 180).unwrap();
    assert!(!third.watch.items.contains_key("sam/app#12"));
    assert!(third.notices.notices.is_empty());
}

fn sample_work(id: &str, state: JobState, path: PathBuf) -> Work {
    Work {
        purpose: Purpose::Judge,
        job: Job {
            id: id.into(),
            revision: Revision {
                head: "head11".into(),
                base: "main".into(),
                description: String::new(),
            },
            state,
            started: NOW - 1_000,
            repeated: false,
        },
        path,
        deadline: NOW + 1_000,
        posted: false,
        recipes: BTreeMap::new(),
        tree: None,
        slotless: false,
        sized: None,
        wait_cap: None,
        handed: Vec::new(),
        sent: Sent::default(),
    }
}

#[test]
fn completed_and_retired_flow_jobs_do_not_churn_watch_fingerprint() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let repo_dir = fx.repo_dir("sam/app");
    fs::create_dir_all(&repo_dir).unwrap();
    let done_job = repo_dir.join("11-1.job");
    let retired_job = repo_dir.join("11-2.job");
    let live_job = repo_dir.join("11-3.job");
    fs::write(&done_job, r#"{"done":1}"#).unwrap();
    fs::write(done_job.with_extension("wait"), r#"{"waited":1}"#).unwrap();
    fs::write(&retired_job, r#"{"retired":1}"#).unwrap();
    fs::write(retired_job.with_extension("wait"), r#"{"waited":1}"#).unwrap();
    fs::write(&live_job, r#"{"live":1}"#).unwrap();

    let mut rec = waiting_record(
        "head11",
        Stage::Fix,
        Some(WaitOn::Steward),
        "Waiting on fix",
        NOW - 3_600,
        NOW - 60,
        false,
    );
    rec.jobs = vec![
        sample_work("job-done", JobState::Done, done_job.clone()),
        sample_work("job-retired", JobState::Running, retired_job.clone()),
        sample_work("job-live", JobState::Running, live_job.clone()),
    ];
    rec.memory.retired_jobs.insert("job-retired".into());

    fx.write_open("sam/app", NOW - 30, &[11]);
    fx.write_pr("sam/app", 11, &rec);

    // Mutating completed or retired job/wait files must not change the
    // fingerprint or trigger a watch re-read.
    let fp_before = crate::landing::watch::input_fingerprint(&fx.watch_cfg);
    let mut passes = 0usize;
    let out = crate::landing::watch::run_at_with_hook(&fx.watch_cfg, NOW, |pass| {
        passes += 1;
        if pass == 0 {
            fs::write(&done_job, r#"{"done":2}"#).unwrap();
            fs::write(done_job.with_extension("wait"), r#"{"waited":2}"#).unwrap();
            fs::write(&retired_job, r#"{"retired":2}"#).unwrap();
            fs::write(retired_job.with_extension("wait"), r#"{"waited":2}"#).unwrap();
        }
    })
    .unwrap();
    let fp_after_history = crate::landing::watch::input_fingerprint(&fx.watch_cfg);
    assert_eq!(fp_before, fp_after_history);
    assert_eq!(passes, 1);
    assert_eq!(
        out.watch.items["sam/app#11"].wait_on,
        vec!["flow-job:sam/app#11:job-live".to_owned()]
    );

    // Mutating the active live job file DOES change the fingerprint and re-reads.
    let mut live_passes = 0usize;
    crate::landing::watch::run_at_with_hook(&fx.watch_cfg, NOW + 60, |pass| {
        live_passes += 1;
        if pass == 0 {
            fs::write(&live_job, r#"{"live":2}"#).unwrap();
        }
    })
    .unwrap();
    assert_ne!(
        fp_before,
        crate::landing::watch::input_fingerprint(&fx.watch_cfg),
        "live job mutation must change input fingerprint"
    );
    assert_eq!(live_passes, 2);
}

#[test]
fn kick_all_exercises_cn_flow_kick_and_never_refreshes_watch_on_failure() {
    let fx = Fixture::new(&["sam/app"], &["sam/app", "sam/paused"]);
    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    fs::write(flow_configs.join("sam/app.json"), "{}").unwrap();
    fs::write(flow_configs.join("sam/paused.json"), "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    // Seed a stale watch.json with an old timestamp.
    let stale_at = 1_000_000_000.0;
    fs::create_dir_all(watch_cfg.watch.parent().unwrap()).unwrap();
    fs::write(
        &watch_cfg.watch,
        serde_json::to_vec(&WatchFile {
            at: stale_at,
            items: BTreeMap::new(),
        })
        .unwrap(),
    )
    .unwrap();

    let kick_cfg = KickConfig {
        watch: watch_cfg.clone(),
        cn: fx.dir.path().join("cn"),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();

    // Failing flow kick must NOT advance `watch.at` (preserves stale-source escalation).
    let mut called = Vec::new();
    let err = crate::landing::kick::run_all_with(&kick_cfg, |_program, args| {
        called.push(
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" "),
        );
        Err("conary flow wedged".into())
    })
    .expect_err("failed cn flow kick must return Err");
    assert!(err.contains("sam/app: conary flow wedged"), "{err}");
    assert_eq!(
        called.len(),
        1,
        "only active unpaused repo is kicked: {called:?}"
    );
    assert!(called[0].contains("flow kick sam/app --data"), "{called:?}");
    let after_fail: WatchFile =
        serde_json::from_slice(&fs::read(&watch_cfg.watch).unwrap()).unwrap();
    assert_eq!(
        after_fail.at, stale_at,
        "failed stale-source kick must not fake-refresh watch.at"
    );

    // Succeeding flow kick advances `watch.at`.
    let outcome = crate::landing::kick::run_all_with(&kick_cfg, |_program, _args| Ok(())).unwrap();
    assert_eq!(outcome, Outcome::Kicked);
    let after_ok: WatchFile = serde_json::from_slice(&fs::read(&watch_cfg.watch).unwrap()).unwrap();
    assert!(
        after_ok.at > stale_at,
        "successful flow kick should refresh watch.at: {} > {stale_at}",
        after_ok.at
    );
}

#[test]
fn missing_owner_notices_stays_unwritten_while_pr_record_is_unreadable() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let repo_dir = fx.repo_dir("sam/app");
    fx.write_open("sam/app", NOW - 30, &[12]);
    // PR #12's flow record is corrupted while `owner-notices.json` is missing.
    fs::write(repo_dir.join("12.json"), "{corrupt").unwrap();
    assert!(!fx.watch_cfg.owner_notices.exists());

    let degraded = run_at(&fx.watch_cfg, NOW).unwrap();
    assert_eq!(
        degraded.watch.items["sam/app#12"].wait.as_deref(),
        Some("degraded record")
    );
    assert!(
        fx.watch_cfg.watch.exists(),
        "watch.json must still update with degraded-record stall"
    );
    assert!(
        !fx.watch_cfg.owner_notices.exists(),
        "missing owner-notices.json must NOT be fabricated while a PR record is unreadable"
    );
    assert!(!degraded.notices_changed);

    // Even while the repo is paused, a degraded pass must not recreate a
    // missing owner-notices.json.
    fx.settings
        .command(&["pause".into(), "sam/app".into()], "test")
        .unwrap();
    let degraded_paused = run_at(&fx.watch_cfg, NOW + 30).unwrap();
    assert!(!fx.watch_cfg.owner_notices.exists());
    assert!(!degraded_paused.notices_changed);
    fx.settings
        .command(&["allow".into(), "sam/app".into()], "test")
        .unwrap();

    // Once PR #12's record becomes readable again with no active owner notice,
    // owner-notices.json is written authoritatively so watchdog can clear alerts.
    fx.write_pr("sam/app", 12, &queued_record("head12", NOW + 60));
    let recovered = run_at(&fx.watch_cfg, NOW + 60).unwrap();
    assert!(!recovered.watch.items.contains_key("sam/app#12"));
    assert!(
        fx.watch_cfg.owner_notices.exists(),
        "owner-notices.json must be written once all open PR records are readable"
    );
    assert!(recovered.notices_changed);
    assert!(recovered.notices.notices.is_empty());
}

#[test]
fn per_repo_kick_honors_machine_pause_and_fails_closed_when_corrupt() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    fs::write(flow_configs.join("sam/app.json"), "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fx.dir.path().join("cn"),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();

    // Active machine-wide pause: per-repo kick skips without invoking cn.
    conary_github::flow::pause::pause_machine(
        &kick_cfg.watch.data,
        &Pause {
            scope: Scope::Machine,
            reason: "maintenance".into(),
            at: NOW,
        },
    )
    .unwrap();
    let mut called = 0usize;
    let outcome = crate::landing::kick::run_with(&kick_cfg, "sam/app", |_, _| {
        called += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        outcome,
        Outcome::Skipped("conary-flow machine is paused (maintenance)".into())
    );
    assert_eq!(called, 0);

    // Corrupt machine pause file: per-repo kick fails closed without invoking cn.
    fs::write(
        kick_cfg.watch.data.join("flow").join("machine.pause"),
        "{corrupt",
    )
    .unwrap();
    let err = crate::landing::kick::run_with(&kick_cfg, "sam/app", |_, _| {
        called += 1;
        Ok(())
    })
    .expect_err("corrupt machine.pause must fail closed");
    assert!(err.contains("machine pause"), "{err}");
    assert_eq!(called, 0);

    // Once machine pause is removed, per-repo kick runs normally.
    conary_github::flow::pause::resume_machine(&kick_cfg.watch.data).unwrap();
    let outcome = crate::landing::kick::run_with(&kick_cfg, "sam/app", |_, _| {
        called += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(outcome, Outcome::Kicked);
    assert_eq!(called, 1);
}

#[test]
fn kick_waits_for_held_repo_flow_lock_before_invoking_cn() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    fs::write(flow_configs.join("sam/app.json"), "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fx.dir.path().join("cn"),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();

    let repo_dir = fx.repo_dir("sam/app");
    fs::create_dir_all(&repo_dir).unwrap();
    let lock_path = repo_dir.join("lock");
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.lock().unwrap();

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        let _ = held.unlock();
        drop(held);
    });

    let mut called = 0usize;
    let outcome = crate::landing::kick::run_with(&kick_cfg, "sam/app", |_program, _args| {
        called += 1;
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        match f.try_lock() {
            Ok(()) => {
                let _ = f.unlock();
                Ok(())
            }
            Err(fs::TryLockError::WouldBlock) => {
                Err("cn: lock acquisition failed because the operation would block".into())
            }
            Err(fs::TryLockError::Error(e)) => Err(e.to_string()),
        }
    })
    .unwrap();
    releaser.join().unwrap();
    assert_eq!(outcome, Outcome::Kicked);
    assert_eq!(called, 1);

    // If the lock stays held past the bound, fail without invoking `cn`.
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.lock().unwrap();
    let mut called_when_held = 0usize;
    let err = crate::landing::kick::run_with_wait(
        &kick_cfg,
        "sam/app",
        std::time::Duration::from_millis(50),
        |_, _| {
            called_when_held += 1;
            Ok(())
        },
    )
    .expect_err("held lock past deadline must fail");
    let _ = held.unlock();
    assert!(err.contains("flow lock"), "{err}");
    assert_eq!(called_when_held, 0);
}

#[test]
fn kick_rechecks_safety_gates_after_lock_wait() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    fs::write(flow_configs.join("sam/app.json"), "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fx.dir.path().join("cn"),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();

    let repo_dir = fx.repo_dir("sam/app");
    fs::create_dir_all(&repo_dir).unwrap();
    let lock_path = repo_dir.join("lock");

    // Case 1: repo is paused in settings while kick waits on the flow lock.
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.lock().unwrap();
    let settings = fx.settings.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(80));
        settings
            .command(&["pause".into(), "sam/app".into()], "test")
            .unwrap();
        let _ = held.unlock();
        drop(held);
    });
    let mut called = 0usize;
    let outcome = crate::landing::kick::run_with(&kick_cfg, "sam/app", |_, _| {
        called += 1;
        Ok(())
    })
    .unwrap();
    releaser.join().unwrap();
    assert!(matches!(outcome, Outcome::Skipped(ref s) if s.contains("paused")));
    assert_eq!(called, 0);

    // Case 2: pipeline drops below `train` while kick waits on the flow lock.
    fx.settings
        .command(&["allow".into(), "sam/app".into()], "test")
        .unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    held.lock().unwrap();
    let pipeline = kick_cfg.pipeline.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(80));
        seed(&pipeline, Level::Off).unwrap();
        let _ = held.unlock();
        drop(held);
    });
    let outcome = crate::landing::kick::run_with(&kick_cfg, "sam/app", |_, _| {
        called += 1;
        Ok(())
    })
    .unwrap();
    releaser.join().unwrap();
    assert_eq!(outcome, Outcome::BelowLayer);
    assert_eq!(called, 0);
}

#[test]
fn kick_all_does_not_starve_later_repos_after_cn_runtime() {
    let fx = Fixture::new(&["sam/a", "sam/b"], &["sam/a", "sam/b"]);
    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    fs::write(flow_configs.join("sam/a.json"), "{}").unwrap();
    fs::write(flow_configs.join("sam/b.json"), "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fx.dir.path().join("cn"),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();

    let b_dir = fx.repo_dir("sam/b");
    fs::create_dir_all(&b_dir).unwrap();
    let b_lock = b_dir.join("lock");
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&b_lock)
        .unwrap();
    held.lock().unwrap();
    let (a_done_tx, a_done_rx) = std::sync::mpsc::channel();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let released_for_thread = Arc::clone(&released);
    let releaser = std::thread::spawn(move || {
        if a_done_rx.recv().is_ok() {
            // Hold the lock long enough for `sam/b` to pass pre-wait gates and
            // enter `wait_for_repo_lock`, leaving ample margin within 500ms.
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        released_for_thread.store(true, std::sync::atomic::Ordering::Release);
        let _ = held.unlock();
        drop(held);
    });

    // `sam/a` takes 550ms (> lock_wait 500ms), yet `sam/b` still gets its lock wait.
    let mut called = Vec::new();
    let mut a_done_tx = Some(a_done_tx);
    let outcome = crate::landing::kick::run_all_with_wait(
        &kick_cfg,
        std::time::Duration::from_millis(500),
        |_, args| {
            let repo = args[2].to_string_lossy().into_owned();
            if repo == "sam/a" {
                std::thread::sleep(std::time::Duration::from_millis(550));
                assert!(
                    !released.load(std::sync::atomic::Ordering::Acquire),
                    "sam/b/lock must stay held until after sam/a finishes"
                );
                if let Some(tx) = a_done_tx.take() {
                    let _ = tx.send(());
                }
            } else if repo == "sam/b" {
                assert!(
                    released.load(std::sync::atomic::Ordering::Acquire),
                    "sam/b must wait for sam/b/lock to be released"
                );
            }
            called.push(repo);
            Ok(())
        },
    )
    .unwrap();
    releaser.join().unwrap();
    assert_eq!(outcome, Outcome::Kicked);
    assert_eq!(called, vec!["sam/a", "sam/b"]);
}

fn kick_fixture_with_stale_watch(repos: &[&str], stale_at: f64) -> (Fixture, KickConfig) {
    let fx = Fixture::new(repos, repos);
    let flow_configs = fx.dir.path().join("flow-configs");
    for repo in repos {
        let path = flow_configs.join(format!("{repo}.json"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{}").unwrap();
    }
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    fs::create_dir_all(watch_cfg.watch.parent().unwrap()).unwrap();
    fs::write(
        &watch_cfg.watch,
        serde_json::to_vec(&WatchFile {
            at: stale_at,
            items: BTreeMap::new(),
        })
        .unwrap(),
    )
    .unwrap();

    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fx.dir.path().join("cn"),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();
    (fx, kick_cfg)
}

#[test]
fn kick_all_preserves_errors_when_machine_pauses_before_next_repo_wait() {
    let stale_at = 1_000_000_000.0;
    let (_fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/a", "sam/b", "sam/c"], stale_at);
    let mut called = Vec::new();
    let err = crate::landing::kick::run_all_with(&kick_cfg, |_, args| {
        let repo = args[2].to_string_lossy().into_owned();
        called.push(repo.clone());
        if repo == "sam/a" {
            conary_github::flow::pause::pause_machine(
                &kick_cfg.watch.data,
                &Pause {
                    scope: Scope::Machine,
                    reason: "maintenance".into(),
                    at: NOW,
                },
            )
            .unwrap();
            return Err("sam/a failed".into());
        }
        Ok(())
    })
    .expect_err("prior repo error must not be dropped when machine pauses mid-loop");
    assert_eq!(err, "sam/a: sam/a failed");
    assert_eq!(called, vec!["sam/a"]);
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert_eq!(
        after.at, stale_at,
        "watch.at must not advance after a failed repo when machine pauses mid-loop"
    );
}

#[test]
fn kick_all_preserves_errors_when_pipeline_drops_before_next_repo_wait() {
    let stale_at = 1_000_000_000.0;
    let (_fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/a", "sam/b", "sam/c"], stale_at);
    let mut called = Vec::new();
    let err = crate::landing::kick::run_all_with(&kick_cfg, |_, args| {
        let repo = args[2].to_string_lossy().into_owned();
        called.push(repo.clone());
        if repo == "sam/a" {
            seed(&kick_cfg.pipeline, Level::Off).unwrap();
            return Err("sam/a failed".into());
        }
        Ok(())
    })
    .expect_err("prior repo error must not be dropped when pipeline drops mid-loop");
    assert_eq!(err, "sam/a: sam/a failed");
    assert_eq!(called, vec!["sam/a"]);
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert_eq!(
        after.at, stale_at,
        "watch.at must not advance after a failed repo when pipeline drops mid-loop"
    );
}

#[test]
fn kick_all_preserves_errors_when_machine_pauses_during_next_repo_lock_wait() {
    let stale_at = 1_000_000_000.0;
    let (fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/a", "sam/b", "sam/c"], stale_at);
    let b_dir = fx.repo_dir("sam/b");
    fs::create_dir_all(&b_dir).unwrap();
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(b_dir.join("lock"))
        .unwrap();
    held.lock().unwrap();

    let (a_done_tx, a_done_rx) = std::sync::mpsc::channel();
    let data = kick_cfg.watch.data.clone();
    let releaser = std::thread::spawn(move || {
        if a_done_rx.recv().is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(80));
            conary_github::flow::pause::pause_machine(
                &data,
                &Pause {
                    scope: Scope::Machine,
                    reason: "maintenance".into(),
                    at: NOW,
                },
            )
            .unwrap();
        }
        let _ = held.unlock();
        drop(held);
    });

    let mut called = Vec::new();
    let mut a_done_tx = Some(a_done_tx);
    let err = crate::landing::kick::run_all_with(&kick_cfg, |_, args| {
        let repo = args[2].to_string_lossy().into_owned();
        called.push(repo.clone());
        if repo == "sam/a" {
            if let Some(tx) = a_done_tx.take() {
                let _ = tx.send(());
            }
            return Err("sam/a failed".into());
        }
        Ok(())
    })
    .expect_err("prior repo error must not be dropped when machine pauses during lock wait");
    releaser.join().unwrap();
    assert_eq!(err, "sam/a: sam/a failed");
    assert_eq!(called, vec!["sam/a"]);
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert_eq!(
        after.at, stale_at,
        "watch.at must not advance after a failed repo when machine pauses during lock wait"
    );
}

#[test]
fn kick_all_preserves_errors_when_pipeline_drops_during_next_repo_lock_wait() {
    let stale_at = 1_000_000_000.0;
    let (fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/a", "sam/b", "sam/c"], stale_at);
    let b_dir = fx.repo_dir("sam/b");
    fs::create_dir_all(&b_dir).unwrap();
    let held = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(b_dir.join("lock"))
        .unwrap();
    held.lock().unwrap();

    let (a_done_tx, a_done_rx) = std::sync::mpsc::channel();
    let pipeline = kick_cfg.pipeline.clone();
    let releaser = std::thread::spawn(move || {
        if a_done_rx.recv().is_ok() {
            std::thread::sleep(std::time::Duration::from_millis(80));
            seed(&pipeline, Level::Off).unwrap();
        }
        let _ = held.unlock();
        drop(held);
    });

    let mut called = Vec::new();
    let mut a_done_tx = Some(a_done_tx);
    let err = crate::landing::kick::run_all_with(&kick_cfg, |_, args| {
        let repo = args[2].to_string_lossy().into_owned();
        called.push(repo.clone());
        if repo == "sam/a" {
            if let Some(tx) = a_done_tx.take() {
                let _ = tx.send(());
            }
            return Err("sam/a failed".into());
        }
        Ok(())
    })
    .expect_err("prior repo error must not be dropped when pipeline drops during lock wait");
    releaser.join().unwrap();
    assert_eq!(err, "sam/a: sam/a failed");
    assert_eq!(called, vec!["sam/a"]);
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert_eq!(
        after.at, stale_at,
        "watch.at must not advance after a failed repo when pipeline drops during lock wait"
    );
}

#[test]
fn kick_run_retries_on_specific_lock_busy_and_handles_non_utf8_stderr() {
    let fx = Fixture::new(&["sam/app"], &["sam/app"]);
    let flow_configs = fx.dir.path().join("flow-configs");
    fs::create_dir_all(flow_configs.join("sam")).unwrap();
    fs::write(flow_configs.join("sam/app.json"), "{}").unwrap();
    let policy = fx.dir.path().join("policy.json");
    fs::write(&policy, "{}").unwrap();

    let count_file = fx.dir.path().join("count");
    let fake_cn = fx.dir.path().join("cn");
    burrow_test::executable(
        &fake_cn,
        format!(
            "#!/bin/sh\nn=0\n[ -f \"{c}\" ] && n=$(cat \"{c}\")\nn=$((n + 1))\necho \"$n\" > \"{c}\"\nif [ \"$n\" -eq 1 ]; then\n  printf '\\377\\376cn: lock acquisition failed because the operation would block\\n' >&2\n  exit 1\nfi\nexit 0\n",
            c = count_file.display()
        ),
    );

    let mut watch_cfg = fx.watch_cfg.clone();
    watch_cfg.flow_configs = Some(flow_configs);
    let kick_cfg = KickConfig {
        watch: watch_cfg,
        cn: fake_cn.clone(),
        events: fx.dir.path().join("missing-events.json"),
        policy,
        anchor_repo: None,
        pipeline: fx.settings.pipeline.clone(),
    };
    seed(&kick_cfg.pipeline, Level::Train).unwrap();

    assert_eq!(
        crate::landing::kick::run(&kick_cfg, "sam/app").unwrap(),
        Outcome::Kicked
    );
    assert_eq!(fs::read_to_string(&count_file).unwrap().trim(), "2");

    // Unrelated stderr containing "operation would block" must not trigger retries.
    let count_file2 = fx.dir.path().join("count2");
    burrow_test::executable(
        &fake_cn,
        format!(
            "#!/bin/sh\nn=0\n[ -f \"{c}\" ] && n=$(cat \"{c}\")\nn=$((n + 1))\necho \"$n\" > \"{c}\"\necho 'socket: operation would block' >&2\nexit 1\n",
            c = count_file2.display()
        ),
    );
    let err = crate::landing::kick::run(&kick_cfg, "sam/app")
        .expect_err("unrelated would-block stderr must fail immediately");
    assert!(err.contains("exited with 1"), "{err}");
    assert_eq!(fs::read_to_string(&count_file2).unwrap().trim(), "1");
}

/// A fake `cn` that exits 75 (GitHub couldn't be asked) for its first
/// `outage` calls and then succeeds, and exits 1 with its own error for any
/// call about `fail_for`.
fn fake_cn_github_outage(program: &Path, count: &Path, outage: u32, fail_for: Option<&str>) {
    let real_failure = fail_for.map_or(String::new(), |repo| {
        format!("case \"$*\" in *{repo}*) echo 'cn: boom' >&2; exit 1;; esac\n")
    });
    burrow_test::executable(
        program,
        format!(
            "#!/bin/sh\nn=0\n[ -f \"{c}\" ] && n=$(cat \"{c}\")\nn=$((n + 1))\necho \"$n\" > \"{c}\"\n{real_failure}if [ \"$n\" -le {outage} ]; then exit 75; fi\nexit 0\n",
            c = count.display()
        ),
    );
}

fn outage_retry(wait: Duration) -> crate::landing::kick::Retry {
    crate::landing::kick::Retry {
        lock_wait: Duration::from_secs(1),
        unavailable_wait: wait,
        unavailable_step: Duration::from_millis(1),
    }
}

#[test]
fn kick_asks_again_through_a_github_outage_and_kicks_when_it_clears() {
    let stale_at = 1.0;
    let (fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/app"], stale_at);
    let count = fx.dir.path().join("count");
    fake_cn_github_outage(&kick_cfg.cn, &count, 2, None);

    let outcome = crate::landing::kick::run_with_retry(
        &kick_cfg,
        "sam/app",
        outage_retry(Duration::from_secs(10)),
    )
    .expect("the outage clears inside the retry window");
    assert_eq!(outcome, Outcome::Kicked);
    assert_eq!(fs::read_to_string(&count).unwrap().trim(), "3");
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert!(after.at > stale_at, "a kick that landed refreshes watch.at");
}

#[test]
fn kick_fails_once_a_github_outage_outlasts_its_retry_window() {
    let stale_at = 1.0;
    let (fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/app"], stale_at);
    let count = fx.dir.path().join("count");
    fake_cn_github_outage(&kick_cfg.cn, &count, u32::MAX, None);

    let err = crate::landing::kick::run_with_retry(
        &kick_cfg,
        "sam/app",
        outage_retry(Duration::from_millis(5)),
    )
    .expect_err("an outage past the window fails the unit, so burrow-events books it again");
    assert!(err.contains("sam/app") && err.contains("75"), "{err}");
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert_eq!(
        after.at, stale_at,
        "a failed kick must not refresh watch.at"
    );
}

#[test]
fn kick_all_keeps_real_failures_and_outage_failures_both_visible() {
    let stale_at = 1.0;
    let (fx, kick_cfg) = kick_fixture_with_stale_watch(&["sam/app", "sam/lib"], stale_at);
    let count = fx.dir.path().join("count");
    fake_cn_github_outage(&kick_cfg.cn, &count, u32::MAX, Some("sam/lib"));

    let err =
        crate::landing::kick::run_all_with_retry(&kick_cfg, outage_retry(Duration::from_millis(5)))
            .expect_err("a pass with failing repos fails");
    assert!(err.contains("sam/app") && err.contains("sam/lib"), "{err}");
    let after: WatchFile =
        serde_json::from_slice(&fs::read(&kick_cfg.watch.watch).unwrap()).unwrap();
    assert_eq!(
        after.at, stale_at,
        "a failed pass must not refresh watch.at"
    );
}
