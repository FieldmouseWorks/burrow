use super::*;

/// A sweep's config, every setting set.
fn config() -> Value {
    serde_json::json!({
        "name": "renovate-sweep", "state": "/s/renovate-sweep", "projects": "/p", "owner": "Sam",
        "owners": ["Sam"], "settled": "review-settled", "steward": "/s/autoland/repos.json",
        "landing": "/s/landing/owners.json", "flow": "/s/flow-configs", "pipeline": "/s/settings/pipeline.json",
        "settings": "/s/burrow-settings.json",
        "app": {"name": "workers", "bot": "sam-workers"}, "renovate": "sam-renovate[bot]", "renovateRun": 7200,
        "lockWait": {"eventGap": 20, "pass": 3600, "asks": 3, "standing": 21600, "releases": 3, "releaseGap": 600},
        "held": ["hold", "needs-owner"],
        "tools": {"gh": "/b/gh", "git": "/b/git", "proj": "/b/proj", "notify": "/b/notify"},
    })
}

#[test]
fn its_config_is_every_setting_and_only_those() {
    let config = config();
    let cfg: Config = serde_json::from_value(config.clone()).unwrap();
    assert_eq!(cfg.app.unwrap().bot, "sam-workers");
    assert_eq!(cfg.owners, ["Sam"]);
    assert_eq!(cfg.renovate.as_deref(), Some("sam-renovate[bot]"));
    assert_eq!(cfg.renovate_run, 7200);
    assert_eq!(
        cfg.landing.as_deref(),
        Some(Path::new("/s/landing/owners.json"))
    );
    assert_eq!(cfg.flow.as_deref(), Some(Path::new("/s/flow-configs")));
    assert_eq!(cfg.settings, Path::new("/s/burrow-settings.json"));
    // Omitting settings or setting it to null fails deserialization (no silent fallback).
    let mut no_settings = config.clone();
    no_settings.as_object_mut().unwrap().remove("settings");
    assert!(serde_json::from_value::<Config>(no_settings).is_err());
    let mut null_settings = config.clone();
    null_settings["settings"] = Value::Null;
    assert!(serde_json::from_value::<Config>(null_settings).is_err());
    let mut user = config.clone();
    user["app"] = Value::Null;
    user["steward"] = Value::Null;
    user["landing"] = Value::Null;
    user["flow"] = Value::Null;
    user["renovate"] = Value::Null;
    let cfg: Config = serde_json::from_value(user).unwrap();
    assert!(
        cfg.app.is_none()
            && cfg.steward.is_none()
            && cfg.landing.is_none()
            && cfg.flow.is_none()
            && cfg.renovate.is_none()
    );
    let mut more = config.clone();
    more["stray"] = 1.into();
    assert!(serde_json::from_value::<Config>(more).is_err());
    let mut less = config.clone();
    less["tools"].as_object_mut().unwrap().remove("notify");
    assert!(serde_json::from_value::<Config>(less).is_err());
    // The lock-file wait is the sweep's own (lock_wait.rs): a config that
    // still names a program for it is one from before.
    let mut before = config.clone();
    before["tools"]["lockWait"] = "/b/lock-wait".into();
    assert!(serde_json::from_value::<Config>(before).is_err());
    let conary = conary_github::flow::RenovateLockWait::default();
    assert_eq!(
        cfg.lock_wait,
        LockWait {
            event_gap: conary.event_gap,
            pass: conary.pass,
            asks: conary.asks,
            standing: conary.standing,
            releases: conary.releases,
            release_gap: conary.release_gap,
        }
    );
    // Omitting lockWait or any of its fields fails deserialization (no silent fallback).
    let mut no_lock_wait = config.clone();
    no_lock_wait.as_object_mut().unwrap().remove("lockWait");
    assert!(serde_json::from_value::<Config>(no_lock_wait).is_err());
    for field in [
        "eventGap",
        "pass",
        "asks",
        "standing",
        "releases",
        "releaseGap",
    ] {
        let mut missing = config.clone();
        missing["lockWait"].as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<Config>(missing).is_err(),
            "missing lockWait.{field} unexpectedly deserialized"
        );
    }
    let mut custom = config;
    custom["lockWait"] = serde_json::json!({
        "eventGap": 15,
        "pass": 1800,
        "asks": 2,
        "standing": 10800,
        "releases": 4,
        "releaseGap": 300,
    });
    let cfg: Config = serde_json::from_value(custom.clone()).unwrap();
    assert_eq!(
        cfg.lock_wait,
        LockWait {
            event_gap: 15,
            pass: 1800,
            asks: 2,
            standing: 10800,
            releases: 4,
            release_gap: 300,
        }
    );
    let mut bad_lock_wait = custom;
    bad_lock_wait["lockWait"]["extra"] = 1.into();
    assert!(serde_json::from_value::<Config>(bad_lock_wait).is_err());
}

#[test]
fn projects_are_as_a_shell_globs_them_the_hidden_ones_last() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["b", "a", ".github", ".a", "B"] {
        fs::create_dir(dir.path().join(name)).unwrap();
    }
    fs::write(dir.path().join("file"), "").unwrap();
    std::os::unix::fs::symlink(dir.path().join("a"), dir.path().join("c")).unwrap();
    assert_eq!(projects(dir.path()), ["B", "a", "b", "c", ".a", ".github"]);
    assert!(projects(&dir.path().join("none")).is_empty());
}

#[test]
fn a_request_taken_back_is_its_head_tries_and_when() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sam_r-1.released");
    assert_eq!(taken_back(&path), (String::new(), 0, 0));
    fs::write(&path, "abc 2 1000\n").unwrap();
    assert_eq!(taken_back(&path), ("abc".into(), 2, 1000));
    assert_eq!(
        with_suffix(&dir.path().join("k"), ".released"),
        dir.path().join("k.released")
    );
}

/// PR `n` handed over on `branch` for `want` (its head and the rest), its
/// key's files under `dir`.
fn handed(dir: &Path, n: u32, branch: &str, want: &str) -> Handed {
    Handed {
        line: format!("- #{n} \"Update foo{n} to v2\" (branch {branch}): its CI fails\n"),
        major: None,
        key: dir.join(format!("sam_r-{n}")),
        want: want.into(),
    }
}

/// The key `handed` is kept under, handed over by `cfg` in project `r`.
fn kept(cfg: &Config, handed: Vec<Handed>) -> String {
    let info = steward::Repo::default();
    let start = |h: &[Handed]| cfg.start("r", "sam/r", &info, h);
    job::keep("renovate-sweep", "sam/r", handed, start)
        .unwrap_or_else(|_| panic!("a start"))
        .handover
}

#[test]
fn a_handovers_key_is_one_proj_takes_made_from_all_it_hands_and_how() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let cfg: Config = serde_json::from_value(config()).unwrap();
    let both = || {
        vec![
            handed(d, 1, "renovate/a", "a"),
            handed(d, 2, "renovate/b", "b"),
        ]
    };
    let k = kept(&cfg, both());
    assert!(k.starts_with("renovate-sweep/sam/r/"), "{k}");
    assert!(burrow_process::job_key::valid(&k), "{k}");
    // The same handover, in whatever order, is the same job.
    assert_eq!(k, kept(&cfg, both()));
    assert_eq!(k, kept(&cfg, both().into_iter().rev().collect()));
    // Any other is another: a PR more or less, another head, another PR.
    for other in [
        vec![handed(d, 1, "renovate/a", "a")],
        vec![
            handed(d, 1, "renovate/a", "a"),
            handed(d, 2, "renovate/b", "c"),
        ],
        vec![
            handed(d, 1, "renovate/a", "a"),
            handed(d, 3, "renovate/b", "b"),
        ],
    ] {
        assert_ne!(k, kept(&cfg, other));
    }
    // So is one started otherwise: as no App.
    let mut user = config();
    user["app"] = Value::Null;
    let user: Config = serde_json::from_value(user).unwrap();
    assert_ne!(k, kept(&user, both()));
    assert_eq!(
        job::path(Path::new("/s/sam_r-1")),
        Path::new("/s/sam_r-1.job")
    );
}

// A PR whose branch is renamed on the same head is handed over otherwise:
// its job is told the branch it pushes to, so it's another key, never
// joined to the job told the branch as it was.
#[test]
fn a_branch_renamed_on_the_same_head_is_another_handover() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let cfg: Config = serde_json::from_value(config()).unwrap();
    let was = kept(&cfg, vec![handed(d, 1, "renovate/foo1-2.x", "abc")]);
    assert_eq!(
        was,
        kept(&cfg, vec![handed(d, 1, "renovate/foo1-2.x", "abc")])
    );
    let renamed = kept(&cfg, vec![handed(d, 1, "renovate/foo1", "abc")]);
    assert_ne!(was, renamed);
}

#[test]
fn a_repos_own_setting_is_read_afresh_and_one_unread_is_a_stop() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let landing = d.join("landing.json");
    let settings = burrow_settings::Config {
        overlay: d.join("overlay.json"),
        pipeline: d.join("pipeline.json"),
        allowed: vec!["sam/r".into()],
        landing_record: Some(landing.clone()),
        ..Default::default()
    };
    let path = d.join("settings.json");
    fs::write(&path, serde_json::to_string(&settings).unwrap()).unwrap();
    let mut given = config();
    given["settings"] = serde_json::json!(path);
    let cfg: Config = serde_json::from_value(given).unwrap();
    let allowed = |repo: &str| cfg.allowed(repo).map_err(|Broke(why)| why);
    // The allow list, whatever the level: the pass has checked that.
    assert_eq!(allowed("Sam/R"), Ok(true));
    assert_eq!(allowed("sam/q"), Ok(false), "unlisted is paused");
    settings
        .command(&["pause".into(), "sam/r".into()], "test")
        .unwrap();
    assert_eq!(allowed("sam/r"), Ok(false));
    settings
        .command(&["allow".into(), "sam/r".into()], "test")
        .unwrap();
    assert_eq!(allowed("sam/r"), Ok(true));
    // A landing record that can't be read is no allow either.
    fs::write(&landing, "{").unwrap();
    let why = allowed("sam/r").unwrap_err();
    assert!(
        why.starts_with("sam/r: settings: ") && why.contains("landing.json"),
        "{why}"
    );
    fs::remove_file(&landing).unwrap();
    fs::create_dir(&landing).unwrap();
    assert!(allowed("sam/r").is_err());
    fs::remove_dir(&landing).unwrap();
    assert_eq!(allowed("sam/r"), Ok(true));
    // Settings that can't be read, or whose overlay can't, are no allow.
    fs::write(&settings.overlay, "{").unwrap();
    let why = allowed("sam/r").unwrap_err();
    assert!(why.starts_with("sam/r: settings: "), "{why}");
    fs::remove_file(&settings.overlay).unwrap();
    fs::create_dir(&settings.overlay).unwrap();
    assert!(allowed("sam/r").is_err());
    fs::remove_dir(&settings.overlay).unwrap();
    fs::write(&path, "{").unwrap();
    let why = allowed("sam/r").unwrap_err();
    assert!(why.contains("settings.json"), "{why}");
    fs::remove_file(&path).unwrap();
    assert!(allowed("sam/r").is_err());
    fs::create_dir(&path).unwrap();
    assert!(allowed("sam/r").is_err());
}
