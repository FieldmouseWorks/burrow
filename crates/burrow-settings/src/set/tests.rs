use super::*;
use crate::pipeline::{self, Level};
use std::fs;

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// A machine whose flake allows sam/code and the pipeline's own sam/lead,
/// and lets conaryd be given sam/box, with the pipeline at `jobs`.
fn machine(dir: &Path) -> Config {
    let cfg = Config {
        overlay: dir.join("settings/overlay.json"),
        pipeline: dir.join("pipeline.json"),
        allowed: vec!["sam/code".into(), "sam/lead".into()],
        pipeline_repos: vec!["sam/lead".into()],
        conaryd: vec!["sam/box".into()],
        ..Default::default()
    };
    pipeline::seed(&cfg.pipeline, Level::Jobs).unwrap();
    cfg
}

/// `settings show`'s line for NAME.
fn shown(cfg: &Config, name: &str) -> String {
    let text = cfg.show().unwrap();
    text.lines()
        .find(|l| l.starts_with(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no line for {name} in:\n{text}"))
        .to_owned()
}

fn log(cfg: &Config) -> String {
    fs::read_to_string(cfg.overlay.with_extension("log")).unwrap_or_default()
}

#[test]
fn a_live_option_round_trips_through_set_show_and_unset() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = machine(dir.path());
    assert!(cfg.allows("sam/code").unwrap());
    assert!(
        shown(&cfg, REPOS).ends_with("(default; no change logged)"),
        "{}",
        shown(&cfg, REPOS)
    );

    // Split into words as the issue door splits a line: the value is
    // joined again, and its repo keyed lowercase.
    let said = cfg
        .command(
            &words(r#"set settings.repositoryOverrides {"Sam/Code": false} --why the CI is red"#),
            "sam",
        )
        .unwrap();
    assert!(
        said.starts_with(
            r#"settings.repositoryOverrides is {"sam/code":false}, from the overlay (it was {})."#
        ),
        "{said}"
    );
    assert!(said.contains(schema::Lasts::Changed.says()), "{said}");
    assert!(
        !cfg.allows("sam/code").unwrap(),
        "the overlay's pause is in force"
    );
    let line = shown(&cfg, REPOS);
    assert!(
        line.contains(r#"{"sam/code":false}  (overlay; last: "#),
        "{line}"
    );
    assert!(
        line.ends_with(
            r#" by sam: set settings.repositoryOverrides {"Sam/Code": false} --why the CI is red)"#
        ),
        "{line}"
    );
    // The log names the option, its value and the reason apart.
    let entry: Value = serde_json::from_str(log(&cfg).lines().last().unwrap()).unwrap();
    assert_eq!(entry["actor"], "sam");
    assert_eq!(entry["option"], REPOS);
    assert_eq!(entry["value"], json!({"Sam/Code": false}));
    assert_eq!(entry["why"], "the CI is red");

    let said = cfg
        .command(
            &words("unset settings.repositoryOverrides --why green again"),
            "kim",
        )
        .unwrap();
    assert!(
        said.starts_with(
            r#"settings.repositoryOverrides is its default, {} (it was {"sam/code":false})."#
        ),
        "{said}"
    );
    assert!(
        cfg.allows("sam/code").unwrap(),
        "the flake's allow list again"
    );
    let line = shown(&cfg, REPOS);
    assert!(line.contains("{}  (default; last: "), "{line}");
    assert!(
        line.ends_with(" by kim: unset settings.repositoryOverrides --why green again)"),
        "{line}"
    );

    // A scoped hold, until its time: only the pipeline's repos move.
    let until = now() + 600;
    let said = cfg
        .command(
            &words(&format!(
                "set settings.pipelineUntil {until} --why a quiet hour"
            )),
            "sam",
        )
        .unwrap();
    assert!(said.contains(schema::Lasts::TimePasses.says()), "{said}");
    assert!(!cfg.allows("sam/code").unwrap());
    assert!(cfg.allows("sam/lead").unwrap());
    assert!(shown(&cfg, UNTIL).contains(&format!("{until}  (overlay; last: ")));
    cfg.command(&words("set settings.pipelineUntil null --why done"), "sam")
        .unwrap();
    assert!(cfg.allows("sam/code").unwrap());
    assert!(shown(&cfg, UNTIL).contains("null  (default; last: "));

    // A repo given to conaryd, as `landing` gives it.
    cfg.command(
        &words(r#"set settings.landing {"sam/box": "conaryd"} --why the flow takes it"#),
        "sam",
    )
    .unwrap();
    assert_eq!(
        cfg.landing_owners().unwrap(),
        BTreeMap::from([("sam/box".to_owned(), landing::Owner::Conaryd)])
    );
    assert!(shown(&cfg, LANDING).contains(r#"{"sam/box":"conaryd"}  (overlay; last: "#));
}

#[test]
fn a_bad_value_is_refused_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = machine(dir.path());
    cfg.command(&words("pause sam/web"), "sam").unwrap();
    let kept = fs::read(&cfg.overlay).unwrap();
    let logged = log(&cfg);
    for (line, why) in [
        // Not the option's kind.
        (
            r#"set settings.repositoryOverrides {"sam/code": "no"} --why x"#,
            r#"settings.repositoryOverrides: sam/code: "no" is not true or false"#,
        ),
        (
            "set settings.pipelineUntil -5 --why x",
            "settings.pipelineUntil: -5 is not a whole number from 0",
        ),
        (
            r#"set settings.landing {"sam/box": "steward"} --why x"#,
            r#"settings.landing: sam/box: "steward" is not one of conaryd"#,
        ),
        // Not JSON, or not a repo, or one repo twice.
        (
            "set settings.repositoryOverrides sam/code --why x",
            "settings.repositoryOverrides: sam/code is not a JSON value",
        ),
        (
            r#"set settings.repositoryOverrides {"code": true} --why x"#,
            "settings.repositoryOverrides: code is not OWNER/REPO",
        ),
        (
            r#"set settings.repositoryOverrides {"sam/code": true, "Sam/Code": false} --why x"#,
            "settings.repositoryOverrides: sam/code is given twice, differently",
        ),
        (
            "set settings.pipelineUntil 18446744073709551615 --why x",
            "settings.pipelineUntil: 18446744073709551615 is past any Unix timestamp",
        ),
        // No reason, or no option of that name.
        ("set settings.pipelineUntil null", "usage: "),
        ("unset settings.pipelineUntil --why", "usage: "),
        (
            "set settings.nope 1 --why x",
            "settings.nope: not an option the settings schema declares",
        ),
        // Refused by the machine or the overlay rather than the kind.
        (
            "set settings.pipelineUntil 1 --why x",
            "pipeline deadline must be in the future",
        ),
        (
            r#"set settings.landing {"sam/web": "conaryd"} --why x"#,
            "conaryd has no flow configuration for sam/web",
        ),
    ] {
        let err = cfg.command(&words(line), "sam").unwrap_err();
        assert!(err.starts_with(why), "{line}: {err}");
        assert_eq!(fs::read(&cfg.overlay).unwrap(), kept, "{line}");
        assert_eq!(log(&cfg), logged, "{line}");
    }
    // A repo given to conaryd isn't taken back by leaving it out, nor by
    // unset: the steward it would go back to is gone.
    cfg.command(&words("landing sam/box conaryd"), "sam")
        .unwrap();
    let kept = fs::read(&cfg.overlay).unwrap();
    for line in [
        "set settings.landing {} --why x",
        "unset settings.landing --why x",
    ] {
        let err = cfg.command(&words(line), "sam").unwrap_err();
        assert!(err.starts_with("sam/box can't be handed back"), "{err}");
        assert_eq!(fs::read(&cfg.overlay).unwrap(), kept, "{line}");
    }
}

#[test]
fn an_option_that_isnt_live_is_refused_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = machine(dir.path());
    let mut refused = 0;
    for s in SETTINGS {
        let Write::Refused(reason) = s.write else {
            continue;
        };
        refused += 1;
        let value = s.default_value().unwrap_or(Value::Null);
        for line in [
            format!("set {} {value} --why x", s.name),
            format!("unset {} --why x", s.name),
        ] {
            let args = words(&line);
            let verb = &args[0];
            let want = format!("{} isn't changed by {verb}: {reason}", s.name);
            assert_eq!(crate::refused(&args).as_deref(), Some(want.as_str()));
            assert!(!crate::valid_command(&args), "{line}");
            assert_eq!(cfg.command(&args, "sam").unwrap_err(), want);
        }
    }
    assert!(!cfg.overlay.exists() && log(&cfg).is_empty());
    // A flake option, and live ones kept outside the overlay, each with
    // its own reason.
    let reason = |name: &str| match schema::find(name).unwrap().write {
        Write::Refused(reason) => reason,
        Write::Overlay(_) => panic!("{name} is written"),
    };
    assert_eq!(reason("autoland.rounds"), schema::NIX);
    assert!(reason("proj.roles").contains("settings role ROLE ENGINE"));
    assert!(reason("proj.usageHolds").contains("proj usage hold"));
    assert!(refused > SETTINGS.len() / 2);
}

#[test]
fn show_names_each_values_layer_and_its_last_logged_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = machine(dir.path());
    // The flake's values: one it sets, one at the schema's default.
    let line = shown(&cfg, "settings.allowed");
    assert!(
        line.ends_with(r#"["sam/code","sam/lead"]  (flake; deploy to change)"#),
        "{line}"
    );
    cfg.conaryd.clear();
    let line = shown(&cfg, "landing.conaryd");
    assert!(line.ends_with("[]  (default; deploy to change)"), "{line}");
    cfg.conaryd = vec!["sam/box".into()];

    // An older verb is logged under the option it changes.
    cfg.command(&words("pause sam/web"), "sam").unwrap();
    let line = shown(&cfg, REPOS);
    assert!(
        line.contains(r#"{"sam/web":false}  (overlay; last: "#)
            && line.ends_with(" by sam: pause sam/web)"),
        "{line}"
    );
    cfg.command(&words("landing sam/box conaryd"), "kim")
        .unwrap();
    assert!(shown(&cfg, LANDING).ends_with(" by kim: landing sam/box conaryd)"));
    assert!(shown(&cfg, UNTIL).ends_with("(default; no change logged)"));
    let until = now() + 60;
    cfg.command(&words(&format!("pipeline {until}")), "sam")
        .unwrap();
    assert!(shown(&cfg, UNTIL).ends_with(&format!(" by sam: pipeline {until})")));

    // The latest change wins; another document's change (the pipeline's
    // level), a line a crash tore, and a refusal name none.
    cfg.command(
        &words("set settings.repositoryOverrides {} --why all back"),
        "kim",
    )
    .unwrap();
    cfg.command(&words("pipeline train --why calm"), "sam")
        .unwrap();
    let _ = cfg.command(&words("set settings.repositoryOverrides 1 --why no"), "sam");
    let mut torn = fs::OpenOptions::new()
        .append(true)
        .open(cfg.overlay.with_extension("log"))
        .unwrap();
    std::io::Write::write_all(&mut torn, br#"{"at": 1, "actor": "x", "change": ["pause""#).unwrap();
    let line = shown(&cfg, REPOS);
    assert!(
        line.contains("{}  (default; last: ")
            && line.ends_with(" by kim: set settings.repositoryOverrides {} --why all back)"),
        "{line}"
    );
    // The summary before the options is what it was.
    assert!(cfg.show().unwrap().starts_with(&cfg.show_for(&[]).unwrap()));
}

/// A repo given to conaryd stays given after a deploy takes it off the
/// repos conaryd may have: neither `set` nor `unset` drops it, and the
/// door refuses before it asks. Kept as it is, other repos may join it.
#[test]
fn a_repo_given_to_conaryd_stays_given_once_conaryd_may_not_have_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = machine(dir.path());
    cfg.conaryd = vec!["sam/box".into(), "sam/game".into()];
    cfg.command(&words("landing sam/box conaryd"), "sam")
        .unwrap();
    // The next deploy lists sam/game alone.
    cfg.conaryd = vec!["sam/game".into()];
    let kept = fs::read(&cfg.overlay).unwrap();
    let receipt = dir.path().join("receipt");
    for line in [
        "set settings.landing {} --why x",
        r#"set settings.landing {"sam/game": "conaryd"} --why x"#,
        "unset settings.landing --why x",
    ] {
        let args = words(line);
        let refused = kept_by_conaryd("sam/box");
        assert_eq!(cfg.command(&args, "sam").unwrap_err(), refused, "{line}");
        assert_eq!(cfg.set_refusal(&receipt, &args).unwrap(), Some(refused));
        assert_eq!(fs::read(&cfg.overlay).unwrap(), kept, "{line}");
    }
    cfg.command(
        &words(r#"set settings.landing {"sam/box": "conaryd", "sam/game": "conaryd"} --why x"#),
        "sam",
    )
    .unwrap();
    cfg.command(&words("pause sam/box"), "sam").unwrap();
    assert_eq!(
        cfg.landing_set().unwrap().into_keys().collect::<Vec<_>>(),
        ["sam/box", "sam/game"]
    );
    // Nor does `put` itself hand a repo to the steward, new or given.
    for (repo, owner) in [
        ("sam/box", landing::Owner::Steward),
        ("sam/game", landing::Owner::Steward),
    ] {
        let mut state = cfg.read().unwrap();
        let mut given = state.landing.clone();
        given.insert(repo.into(), owner);
        let err = cfg.put(&mut state, Put::Landing(given)).unwrap_err();
        assert_eq!(err, kept_by_conaryd(repo));
    }
    let mut state = cfg.read().unwrap();
    let mut given = state.landing.clone();
    given.insert("sam/new".into(), landing::Owner::Steward);
    let err = cfg.put(&mut state, Put::Landing(given)).unwrap_err();
    assert_eq!(err, kept_by_conaryd("sam/new"));
}

/// A repo `set` newly pauses loses its handoffs, as `pause` takes them;
/// one it leaves paused keeps them, unless `pause` asks again.
#[test]
fn a_pause_by_set_revokes_its_repos_handoffs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = machine(dir.path());
    let handed = |pr: u64| crate::Handed {
        pr,
        head: "d".repeat(40),
        at: 1,
        actor: "old".into(),
    };
    let state = Overlay {
        repos: BTreeMap::from([("sam/web".to_owned(), false)]),
        handoffs: BTreeMap::from([
            ("sam/web#1".to_owned(), handed(1)),
            ("sam/code#2".to_owned(), handed(2)),
        ]),
        ..Default::default()
    };
    fs::create_dir_all(cfg.overlay.parent().unwrap()).unwrap();
    fs::write(&cfg.overlay, serde_json::to_vec(&state).unwrap()).unwrap();
    let held = || cfg.handoffs().unwrap().into_keys().collect::<Vec<_>>();
    cfg.command(
        &words(r#"set settings.repositoryOverrides {"sam/web": false, "sam/code": false} --why x"#),
        "sam",
    )
    .unwrap();
    assert_eq!(held(), ["sam/web#1"]);
    cfg.command(&words("pause sam/web"), "sam").unwrap();
    assert!(held().is_empty());
}

#[test]
fn show_says_so_when_the_log_cant_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = machine(dir.path());
    cfg.command(&words("pause sam/web"), "sam").unwrap();
    let log = cfg.overlay.with_extension("log");
    fs::remove_file(&log).unwrap();
    fs::create_dir(&log).unwrap();
    let line = shown(&cfg, REPOS);
    assert!(line.contains("(overlay; change log unreadable: "), "{line}");
}

#[test]
fn each_option_the_overlay_keeps_has_its_field() {
    let overlay: Vec<_> = SETTINGS
        .iter()
        .filter(|s| matches!(s.write, Write::Overlay(_)))
        .map(|s| s.name)
        .collect();
    assert_eq!(overlay, [REPOS, UNTIL, LANDING]);
    for name in overlay {
        let default = schema::find(name).unwrap().default_value().unwrap();
        let put = Put::parse(name, &default).unwrap();
        let mut state = Overlay::default();
        Config::default().put(&mut state, put).unwrap();
        assert_eq!(held(&state, name), None, "{name}: its default is no value");
        assert_eq!(
            logged_option(&words(&format!("unset {name} --why x"))),
            Some(name)
        );
    }
}
