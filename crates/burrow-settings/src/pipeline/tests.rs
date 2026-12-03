use super::*;
use crate::Config;

fn config(dir: &Path) -> Config {
    Config {
        overlay: dir.join("overlay.json"),
        pipeline: dir.join("pipeline.json"),
        allowed: vec!["sam/box".into()],
        ..Default::default()
    }
}

fn say(cfg: &Config, words: &str) -> Result<String, String> {
    let args: Vec<String> = words.split_whitespace().map(String::from).collect();
    cfg.command(&args, "host")
}

#[test]
fn a_level_that_cannot_be_read_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pipeline.json");
    assert_eq!(read(&path), Reading::Missing);
    assert_eq!(level(&path), Level::Off);
    assert_eq!(level(Path::new("")), Level::Off, "no switch named");
    for bad in [
        "not json",
        r#"{"layer":"jobs"}"#,
        r#"{"layer":"all","updatedAt":1,"actor":"a","reason":"","drain":true}"#,
        r#"{"layer":"jobs","updatedAt":1,"actor":"a","reason":"","drain":true,"extra":1}"#,
    ] {
        std::fs::write(&path, bad).unwrap();
        assert!(matches!(read(&path), Reading::Unreadable(_)), "{bad}");
        assert_eq!(level(&path), Level::Off, "{bad}");
    }
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(read(&path), Reading::Unreadable(_)));
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, "x".repeat(LIMIT as usize + 1)).unwrap();
    assert!(matches!(read(&path), Reading::Unreadable(_)));
}

#[test]
fn the_levels_are_ordered_and_turn_on_the_layers_below() {
    assert!(Level::Off < Level::Train && Level::Train < Level::Proofs);
    assert!(Level::Proofs < Level::Review && Level::Review < Level::Jobs);
    assert_eq!(Level::Off.layers().count(), 0);
    assert_eq!(
        Level::Review.layers().collect::<Vec<_>>(),
        [Level::Train, Level::Proofs, Level::Review]
    );
    assert!(Level::Jobs.admits(Level::Train) && !Level::Train.admits(Level::Jobs));
}

#[test]
fn the_words_say_a_level_or_the_older_scoped_hold() {
    let set = |level, drain, reason: &str| {
        Some(Ask::Set {
            level,
            drain,
            reason: reason.into(),
        })
    };
    assert_eq!(ask(&["status"]), Some(Ask::Status));
    assert_eq!(ask(&["jobs"]), set(Level::Jobs, true, ""));
    assert_eq!(
        ask(&["off", "--why", "fixing", "the", "flow"]),
        set(Level::Off, true, "fixing the flow")
    );
    assert_eq!(ask(&["stop"]), set(Level::Off, true, ""));
    assert_eq!(ask(&["stop", "--now"]), set(Level::Off, false, ""));
    assert_eq!(ask(&["start"]), set(Level::Jobs, true, ""));
    assert_eq!(ask(&["start", "train"]), set(Level::Train, true, ""));
    for bad in [
        &["start", "off"][..],
        &["off", "--why"],
        &["status", "--why", "x"],
        &["everything"],
        &["1999999999"],
        &[],
    ] {
        assert_eq!(ask(bad), None, "{bad:?}");
    }
    let valid =
        |w: &str| crate::valid_command(&w.split_whitespace().map(String::from).collect::<Vec<_>>());
    assert!(valid("pipeline jobs") && valid("pipeline stop --now --why a b"));
    assert!(valid(&format!("pipeline {}", crate::now() + 60)));
    assert!(!valid("pipeline 1") && !valid("pipeline everything"));
}

#[test]
fn below_jobs_nothing_automated_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    assert!(!cfg.allows("sam/box").unwrap(), "never set is off");
    say(&cfg, "pipeline jobs --why turning on").unwrap();
    assert!(cfg.allows("sam/box").unwrap());
    assert!(
        !cfg.allows("sam/new").unwrap(),
        "the allow list still holds"
    );
    let state = match read(&cfg.pipeline) {
        Reading::Set(s) => s,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        (state.layer, state.actor.as_str(), state.reason.as_str()),
        (Level::Jobs, "host", "turning on")
    );
    for level in ["review", "proofs", "train", "off"] {
        say(&cfg, &format!("pipeline {level}")).unwrap();
        let d = cfg.decision("sam/box").unwrap();
        assert!(!d.allowed && d.retry_at.is_none(), "{level}");
        assert_eq!(d.level.name(), level);
        assert!(
            cfg.snapshot().unwrap().repo_allowed("sam/box"),
            "the repo's own setting is apart from the level"
        );
    }
    say(&cfg, &format!("pipeline {}", crate::now() + 600)).unwrap();
    assert!(
        cfg.decision("sam/box").unwrap().retry_at.is_none(),
        "a scoped hold books no retry while the level is off"
    );
    std::fs::write(&cfg.pipeline, "{").unwrap();
    assert!(!cfg.allows("sam/box").unwrap(), "unreadable is off");
    let log = std::fs::read_to_string(cfg.overlay.with_extension("log")).unwrap();
    assert!(log.contains(r#""pipeline":"off""#), "{log}");
}

#[test]
fn status_and_show_say_the_level() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    assert!(say(&cfg, "pipeline status").unwrap().contains("never set"));
    assert!(!cfg.pipeline.exists(), "status writes nothing");
    say(&cfg, "pipeline stop --now --why hands on").unwrap();
    let status = say(&cfg, "pipeline status").unwrap();
    assert!(status.starts_with("Pipeline: off since "), "{status}");
    assert!(status.contains("by host (hands on)"), "{status}");
    assert!(status.contains("train off, proofs off, review off, jobs off"));
    let said = say(&cfg, "pipeline start proofs").unwrap();
    assert!(said.contains("Layers on: train, proofs."), "{said}");
    assert!(cfg.show().unwrap().starts_with("Pipeline: proofs since "));
}

#[test]
fn a_retried_request_cannot_raise_over_a_newer_level() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let receipt = dir.path().join("issue-open-cycle");
    let jobs = ["pipeline".to_string(), "jobs".into()];
    cfg.request(&receipt, &jobs, "github").unwrap();
    assert_eq!(cfg.level(), Level::Jobs);
    assert!(
        !cfg.overlay.exists(),
        "receipt is committed atomically inside pipeline.json"
    );
    let Reading::Set(state) = read(&cfg.pipeline) else {
        panic!("expected pipeline state");
    };
    let key = crate::receipt_key(&receipt).unwrap();
    assert_eq!(
        state.receipt.as_ref().map(|r| r.key.as_str()),
        Some(key.as_str())
    );
    let archive: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(receipts_path(&cfg.pipeline)).unwrap()).unwrap();
    assert!(archive.contains_key(&key), "{archive:?}");
    say(&cfg, "pipeline off").unwrap();
    let Reading::Set(state) = read(&cfg.pipeline) else {
        panic!("expected pipeline state after host write");
    };
    assert!(state.receipt.is_none());
    cfg.request(&receipt, &jobs, "github").unwrap();
    assert_eq!(cfg.level(), Level::Off);
}

#[test]
fn door_receipts_keep_pipeline_small_and_never_evict_open_requests() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let oldest_receipt = dir.path().join("issue-0");
    cfg.request(
        &oldest_receipt,
        &["pipeline".into(), "jobs".into()],
        "github",
    )
    .unwrap();
    for i in 1..=200 {
        let receipt = dir.path().join(format!("issue-{i}"));
        let level_arg = if i % 2 == 0 { "off" } else { "train" };
        let args = ["pipeline".to_string(), level_arg.into()];
        cfg.request(&receipt, &args, "github").unwrap();
    }
    let Reading::Set(state) = read(&cfg.pipeline) else {
        panic!("expected pipeline state");
    };
    assert!(std::fs::metadata(&cfg.pipeline).unwrap().len() < 4 * 1024);
    let latest_receipt = dir.path().join("issue-200");
    let latest_key = crate::receipt_key(&latest_receipt).unwrap();
    assert_eq!(
        state.receipt.as_ref().map(|r| r.key.as_str()),
        Some(latest_key.as_str())
    );

    say(&cfg, "pipeline off").unwrap();
    cfg.request(
        &oldest_receipt,
        &["pipeline".into(), "jobs".into()],
        "github",
    )
    .unwrap();
    assert_eq!(cfg.level(), Level::Off);
    cfg.request(
        &latest_receipt,
        &["pipeline".into(), "off".into()],
        "github",
    )
    .unwrap();
    assert_eq!(cfg.level(), Level::Off);

    // An oversized single request must fail cleanly without corrupting pipeline.json.
    let oversized_why = "x".repeat(LIMIT as usize);
    let oversized_receipt = dir.path().join("issue-oversized");
    let oversized_args = [
        "pipeline".to_string(),
        "jobs".into(),
        "--why".into(),
        oversized_why,
    ];
    assert!(
        cfg.request(&oversized_receipt, &oversized_args, "github")
            .is_err()
    );
    assert!(matches!(read(&cfg.pipeline), Reading::Set(_)));
    assert_eq!(cfg.level(), Level::Off);
}

#[test]
fn crash_recovery_archives_or_preserves_unarchived_pipeline_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());

    // Crash recovery with an intact archive: pipeline.json holds an unarchived
    // receipt; host mutation archives it into pipeline.receipts.json first.
    let crash_receipt = dir.path().join("issue-crash-1");
    let crash_key = crate::receipt_key(&crash_receipt).unwrap();
    write(
        &cfg.pipeline,
        &State {
            layer: Level::Jobs,
            updated_at: 1,
            actor: "github:crash".into(),
            reason: String::new(),
            drain: true,
            receipt: Some(Receipt {
                key: crash_key.clone(),
                answer:
                    "The pipeline is jobs (it was off). Layers on: train, proofs, review, jobs."
                        .into(),
            }),
        },
    )
    .unwrap();
    say(&cfg, "pipeline off").unwrap();
    let archive: BTreeMap<String, String> =
        serde_json::from_slice(&std::fs::read(receipts_path(&cfg.pipeline)).unwrap()).unwrap();
    assert!(archive.contains_key(&crash_key), "{archive:?}");
    let Reading::Set(state) = read(&cfg.pipeline) else {
        panic!("expected pipeline state");
    };
    assert!(state.receipt.is_none());
    cfg.request(
        &crash_receipt,
        &["pipeline".into(), "jobs".into()],
        "github",
    )
    .unwrap();
    assert_eq!(cfg.level(), Level::Off);

    // Crash recovery when the archive is corrupt: door fails closed, host
    // stop still succeeds and preserves the unarchived receipt until repair.
    let crash_receipt_2 = dir.path().join("issue-crash-2");
    let crash_key_2 = crate::receipt_key(&crash_receipt_2).unwrap();
    write(
        &cfg.pipeline,
        &State {
            layer: Level::Jobs,
            updated_at: 2,
            actor: "github:crash2".into(),
            reason: String::new(),
            drain: true,
            receipt: Some(Receipt {
                key: crash_key_2.clone(),
                answer:
                    "The pipeline is jobs (it was off). Layers on: train, proofs, review, jobs."
                        .into(),
            }),
        },
    )
    .unwrap();
    std::fs::write(receipts_path(&cfg.pipeline), "{").unwrap();
    assert!(
        cfg.request(
            &crash_receipt_2,
            &["pipeline".into(), "jobs".into()],
            "github"
        )
        .is_err()
    );
    say(&cfg, "pipeline off").unwrap();
    assert_eq!(cfg.level(), Level::Off);
    let Reading::Set(state) = read(&cfg.pipeline) else {
        panic!("expected pipeline state");
    };
    assert_eq!(
        state.receipt.as_ref().map(|r| r.key.as_str()),
        Some(crash_key_2.as_str())
    );
    std::fs::remove_file(receipts_path(&cfg.pipeline)).unwrap();
    cfg.request(
        &crash_receipt_2,
        &["pipeline".into(), "jobs".into()],
        "github",
    )
    .unwrap();
    assert_eq!(cfg.level(), Level::Off);
}

#[test]
fn door_request_fails_closed_on_malformed_pipeline_while_host_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    std::fs::write(&cfg.pipeline, "{").unwrap();
    let receipt = dir.path().join("issue-open-cycle");
    let jobs = ["pipeline".to_string(), "jobs".into()];
    assert!(cfg.request(&receipt, &jobs, "github").is_err());
    say(&cfg, "pipeline off").unwrap();
    assert_eq!(cfg.level(), Level::Off);
}

#[test]
fn a_machine_with_no_switch_named_refuses_to_set_one() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        overlay: dir.path().join("overlay.json"),
        ..Default::default()
    };
    assert!(say(&cfg, "pipeline jobs").is_err());
    assert_eq!(cfg.level(), Level::Off);
}

#[test]
fn an_actor_runs_only_at_its_layer_and_above() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pipeline.json");
    assert!(admit(&path, Layer::Essential).is_ok(), "never set");
    let why = admit(&path, Layer::Train).unwrap_err();
    assert!(why.contains("at off, below the train layer"), "{why}");
    seed(&path, Level::Proofs).unwrap();
    assert!(admit(&path, Layer::Train).is_ok() && admit(&path, Layer::Proofs).is_ok());
    assert!(admit(&path, Layer::Review).is_err() && admit(&path, Layer::Jobs).is_err());
    std::fs::write(&path, "[]").unwrap();
    assert!(admit(&path, Layer::Train).is_err());
}

#[test]
fn follows_a_symlinked_state_dir_but_refuses_a_symlinked_switch_file() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let state = dir.path().join("state");
    std::os::unix::fs::symlink(&real, &state).unwrap();

    let path = state.join("pipeline.json");
    seed(&path, Level::Jobs).unwrap();
    assert_eq!(level(&path), Level::Jobs);

    let leaf = dir.path().join("leaf.json");
    std::os::unix::fs::symlink(real.join("pipeline.json"), &leaf).unwrap();
    assert!(matches!(read(&leaf), Reading::Unreadable(_)));
    assert_eq!(level(&leaf), Level::Off);
}
