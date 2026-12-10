use super::*;
use crate::roles::{Offer, Route, Tuning, best};
use serde_json::json;
use std::fs;

fn rig() -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        overlay: dir.path().join("overlay.json"),
        pipeline: dir.path().join("pipeline.json"),
        ..Default::default()
    };
    (dir, cfg)
}

fn run(cfg: &Config, line: &str) -> Result<String, String> {
    let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    cfg.command(&args, "test")
}

/// The line of `roles` for LABEL, split on its runs of spaces.
fn row(said: &str, label: &str) -> Vec<String> {
    said.lines()
        .find(|l| l.split("  ").next() == Some(label))
        .unwrap_or_else(|| panic!("no line for {label}:\n{said}"))
        .split("  ")
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Write the role settings' document by hand, as a broken edit would.
fn hand_edit(cfg: &Config, doc: serde_json::Value) {
    fs::write(cfg.roles_file(), serde_json::to_vec(&doc).unwrap()).unwrap();
}

#[test]
fn roles_lists_every_registered_role_on_the_defaults() {
    let (_d, cfg) = rig();
    let said = run(&cfg, "roles").unwrap();
    let lines: Vec<_> = said.lines().collect();
    assert!(lines[0].starts_with("ROLE"), "{said}");
    // Every registered role in its order, then `*`, and nothing else.
    let labels: Vec<_> = lines[1..]
        .iter()
        .map(|l| l.split("  ").next().unwrap())
        .collect();
    let mut want: Vec<_> = registry::REGISTRY.iter().map(|e| e.name).collect();
    want.push("*");
    assert_eq!(labels, want);
    assert_eq!(
        row(&said, "fix"),
        [
            "fix",
            "code",
            "claude",
            "engine's own",
            "engine's own",
            "route * (default), tuning * claude (default)"
        ]
    );
    assert_eq!(row(&said, "judge")[1], "judge");
    assert_eq!(row(&said, "*")[1], "every role");
    // It reads: nothing is written, and no setting is made.
    assert!(!cfg.roles_file().exists());
}

#[test]
fn roles_shows_each_value_and_the_key_it_came_from() {
    let (_d, cfg) = rig();
    for line in [
        "offer claude models small big",
        "role fix claude over 80 claude-api",
        "model fix claude small high",
        "role fix@Sam/Box claude-api",
        "role career-drift claude-api",
        "model *@sam/web claude big",
    ] {
        run(&cfg, line).unwrap();
    }
    let said = run(&cfg, "roles").unwrap();
    assert_eq!(
        row(&said, "fix"),
        [
            "fix",
            "code",
            "claude over 80 claude-api",
            "small",
            "high",
            "route fix (set), tuning fix claude (set)"
        ]
    );
    assert_eq!(
        row(&said, "fix@sam/box"),
        [
            "fix@sam/box",
            "code",
            "claude-api",
            "engine's own",
            "engine's own",
            "route fix@sam/box (set), tuning * claude-api (default)"
        ]
    );
    // A name no burrow code starts is listed, and called what it is.
    assert_eq!(
        row(&said, "career-drift")[1..3],
        ["unregistered", "claude-api"]
    );
    // A wildcard for one repo has its own line.
    assert_eq!(
        row(&said, "*@sam/web")[2..5],
        ["claude", "big", "engine's own"]
    );
    // What's shown is what a turn takes: the same resolver.
    let force = cfg.roles().unwrap();
    for e in registry::REGISTRY {
        for repo in [None, Some("sam/box"), Some("sam/web")] {
            let (_, route) = force.route_entry(e.name, repo).unwrap();
            assert_eq!(route, force.route(e.name, repo));
            for engine in route.engines() {
                assert_eq!(
                    force
                        .tuning_entry(e.name, repo, engine)
                        .map(|(_, t)| t.clone())
                        .unwrap_or_default(),
                    force.tuning(e.name, repo, engine)
                );
            }
        }
    }
}

#[test]
fn ranked_puts_the_closest_first_and_keeps_best_s_tie_break() {
    let entries = [
        ("*", 0),
        ("fix", 1),
        ("fix@sam/box", 2),
        ("*@sam/box", 3),
        ("judge", 4),
    ];
    let got: Vec<_> = ranked(entries.iter().map(|(k, v)| (*k, v)), "fix", Some("sam/box"))
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(got, ["fix@sam/box", "fix", "*@sam/box", "*"]);
    // Of keys equally close, the last given, as before.
    let tied = [("fix", 1), ("fix", 2)];
    let it = || tied.iter().map(|(k, v)| (*k, v));
    assert_eq!(best(it(), "fix", None), Some(&2));
    assert_eq!(
        crate::roles::best_entry(it(), "fix", None),
        Some(("fix", &2))
    );
}

#[test]
fn why_walks_one_resolution_step_by_step() {
    let (_d, cfg) = rig();
    let said = run(&cfg, "why fix").unwrap();
    assert!(
        said.contains(
            "1. registry: fix is registered: class code, surface job, admitted in proofs"
        ),
        "{said}"
    );
    assert!(
        said.contains("   * (default): claude  <- in force\n"),
        "{said}"
    );
    assert!(
        said.contains("no key names fix: it falls through to *"),
        "{said}"
    );
    assert!(
        said.contains("3. on claude:\n   * claude (default): model engine's own, effort engine's own  <- in force\n   offer: claude offers it\n"),
        "{said}"
    );

    run(&cfg, "offer claude models small").unwrap();
    run(&cfg, "role fix claude over 90 claude-api").unwrap();
    run(&cfg, "role fix@sam/box claude").unwrap();
    run(&cfg, "model fix claude small high").unwrap();
    let said = run(&cfg, "why fix SAM/Box").unwrap();
    assert!(said.starts_with("why fix in sam/box\n"), "{said}");
    // The keys that match, closest first; the closest is the one in force.
    let route = said
        .find("   fix@sam/box (set): claude  <- in force")
        .unwrap();
    let bare = said
        .find("   fix (set): claude over 90 claude-api\n")
        .unwrap();
    let any = said.find("   * (default): claude\n").unwrap();
    assert!(route < bare && bare < any, "{said}");
    assert!(!said.contains("falls through"), "{said}");
    assert!(
        said.contains("fix claude (set): model small, effort high  <- in force"),
        "{said}"
    );

    // Hops have steps of their own; which runs is the meters' at the start.
    let said = run(&cfg, "why fix").unwrap();
    assert!(
        said.contains("goes on along the route only when its meters say so"),
        "{said}"
    );
    assert!(
        said.contains("4. on claude-api:\n   * claude-api (default): model engine's own, effort engine's own  <- in force\n   offer: claude-api offers it\n"),
        "{said}"
    );

    // A name the registry doesn't know resolves as any does, and says so.
    let said = run(&cfg, "why career-drift").unwrap();
    assert!(
        said.contains("1. registry: career-drift is unregistered"),
        "{said}"
    );
    assert!(said.contains("falls through to *"), "{said}");

    for bad in [
        "why",
        "why fix@sam/box",
        "why fix sam",
        "why fix sam/box extra",
    ] {
        assert!(run(&cfg, bad).is_err(), "{bad}");
    }
}

#[test]
fn check_passes_the_defaults_with_a_fallthrough_notice() {
    let (_d, cfg) = rig();
    let said = run(&cfg, "check").unwrap();
    assert!(
        said.starts_with("notice: no key names advisory, backup"),
        "{said}"
    );
    assert!(said.ends_with("0 errors, 1 notice\n"), "{said}");
    for e in registry::REGISTRY {
        run(&cfg, &format!("role {} claude", e.name)).unwrap();
    }
    assert_eq!(run(&cfg, "check").unwrap(), "0 errors, 0 notices\n");
}

#[test]
fn check_notes_what_deserves_a_look_and_still_passes() {
    let (_d, cfg) = rig();
    for line in [
        "offer claude models small",
        "model triage claude small",
        "engines save cheap",
        "model triage claude unset",
        "role career-drift claude",
        "engines save ghosts",
        // In force: ghosts, with cheap's values the ones use back restores.
        "engines use cheap",
        "engines use ghosts",
        // Withdrawing the model leaves what names it unusable.
        "offer claude models",
        "role inbox@sam/box claude-api",
    ] {
        run(&cfg, line).unwrap();
    }
    let said = run(&cfg, "check").unwrap();
    assert!(
        said.contains("notice: role career-drift is unregistered"),
        "{said}"
    );
    assert!(
        said.contains("notice: role inbox is unregistered"),
        "{said}"
    );
    assert!(
        said.contains("notice: setup cheap can't be put in force now: model triage claude: claude doesn't offer that model"),
        "{said}"
    );
    assert!(
        said.contains(
            "notice: what engines use back would put in force can't be now: model triage claude"
        ),
        "{said}"
    );
    assert!(
        said.contains("notice: setup ghosts names role career-drift, unregistered"),
        "{said}"
    );
    assert!(said.contains("notice: no key names advisory"), "{said}");
    assert!(said.ends_with("0 errors, 6 notices\n"), "{said}");
}

#[test]
fn the_flakes_own_roles_are_known_listed_and_never_unregistered() {
    let (_d, mut cfg) = rig();
    cfg.host_roles = vec!["inbox".into(), "career-drift".into(), "fix".into()];
    for line in ["role career-drift claude", "role ghost claude"] {
        run(&cfg, line).unwrap();
    }
    let said = run(&cfg, "roles").unwrap();
    let labels: Vec<_> = said
        .lines()
        .skip(1)
        .map(|l| l.split("  ").next().unwrap())
        .collect();
    // The registry's, then the flake's own in name order, then any other
    // name a key gives, then `*`: each once.
    let mut want: Vec<_> = registry::REGISTRY.iter().map(|e| e.name).collect();
    want.extend(["career-drift", "inbox", "ghost", "*"]);
    assert_eq!(labels, want, "{said}");
    assert_eq!(row(&said, "career-drift")[1], "host");
    assert_eq!(row(&said, "inbox")[1], "host");
    assert_eq!(row(&said, "ghost")[1], "unregistered");
    assert_eq!(row(&said, "fix")[1], "code");

    let said = run(&cfg, "why inbox").unwrap();
    assert!(
        said.contains("1. registry: inbox is this machine's own: "),
        "{said}"
    );
    let said = run(&cfg, "check").unwrap();
    assert!(
        said.contains("notice: role ghost is unregistered"),
        "{said}"
    );
    assert!(!said.contains("career-drift is unregistered"), "{said}");
    assert!(!said.contains("inbox is unregistered"), "{said}");
    // A declared role whose route falls through is noted as a registered
    // one's is; one with its own key isn't.
    let fall = said
        .lines()
        .find(|l| l.starts_with("notice: no key names"))
        .unwrap();
    assert!(fall.contains("inbox"), "{fall}");
    assert!(!fall.contains("career-drift"), "{fall}");
}

#[test]
fn check_fails_on_what_would_stop_a_turn_and_says_every_one() {
    let (_d, cfg) = rig();
    hand_edit(
        &cfg,
        json!({
            "routing": {
                "roles": {"fix": {"engine": "gemini"}, "judge": {"engine": "claude"}},
                "models": {"triage claude": {"model": "huge", "effort": null}}
            }
        }),
    );
    // A turn can't read these, and neither can roles or why.
    assert!(cfg.role_view().is_err());
    assert!(run(&cfg, "roles").is_err());
    assert!(run(&cfg, "why judge").is_err());
    let err = run(&cfg, "check").unwrap_err();
    assert!(
        err.contains("error: role fix: unknown engine gemini"),
        "{err}"
    );
    assert!(
        err.contains("error: model triage claude: claude doesn't offer that model"),
        "{err}"
    );
    assert!(err.ends_with("2 errors, 0 notices"), "{err}");

    // Fixed, it passes: the errors were the keys, nothing else.
    hand_edit(
        &cfg,
        json!({"routing": {"roles": {"judge": {"engine": "claude"}}}}),
    );
    assert!(cfg.role_view().is_ok());
    assert!(run(&cfg, "check").is_ok());
}

#[test]
fn check_fails_when_a_turn_would_and_a_document_that_does_not_read_fails_it_too() {
    let (d, cfg) = rig();
    // A removed plugin's fallback to an engine not offered: no single key
    // is wrong, but nothing is in force.
    hand_edit(&cfg, json!({"removedFallbacks": {"gone": "nowhere"}}));
    assert!(cfg.role_view().is_err());
    let err = run(&cfg, "check").unwrap_err();
    assert!(
        err.contains("error: removed fallback gone -> nowhere"),
        "{err}"
    );
    fs::write(cfg.roles_file(), "not JSON").unwrap();
    assert!(run(&cfg, "check").is_err());

    // Old role files not moved in yet stop a turn: so they fail check.
    let legacy = d.path().join("old");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("roles"), "triage claude\n").unwrap();
    let cfg = Config {
        overlay: d.path().join("fresh/overlay.json"),
        legacy_roles: Some(legacy),
        ..Default::default()
    };
    assert!(cfg.role_view().is_err());
    let err = run(&cfg, "check").unwrap_err();
    assert!(
        err.contains("error: proj's old role settings aren't moved"),
        "{err}"
    );
}

#[test]
fn check_reports_every_invalid_removed_fallback_even_with_other_errors() {
    let (d, mut cfg) = rig();
    let legacy = d.path().join("old");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("roles"), "triage claude\n").unwrap();
    cfg.legacy_roles = Some(legacy);
    cfg.engines = vec!["claude".into(), "claude-api".into()];
    hand_edit(
        &cfg,
        json!({
            "routing": {
                "roles": {"fix": {"engine": "antigravity"}},
                "models": {"triage claude": {"model": "huge", "effort": null}}
            },
            "removedFallbacks": {
                "BadName": "claude",
                "gone-a": "antigravity",
                "gone-b": "nowhere"
            }
        }),
    );
    let err = run(&cfg, "check").unwrap_err();
    assert!(
        err.contains("error: proj's old role settings aren't moved"),
        "{err}"
    );
    assert!(
        err.contains("error: role fix: unknown engine antigravity"),
        "{err}"
    );
    assert!(
        err.contains("error: model triage claude: claude doesn't offer that model"),
        "{err}"
    );
    assert!(err.contains("error: unknown engine BadName"), "{err}");
    assert!(
        err.contains("error: removed fallback gone-a -> antigravity: unknown engine antigravity"),
        "{err}"
    );
    assert!(
        err.contains("error: removed fallback gone-b -> nowhere: unknown engine nowhere"),
        "{err}"
    );
    assert!(err.ends_with("6 errors, 0 notices"), "{err}");
}

#[test]
fn check_reports_multiple_removed_fallbacks_when_an_engine_is_removed_or_alone() {
    let (_d, mut cfg) = rig();
    cfg.engines = vec!["claude".into(), "claude-api".into(), "antigravity".into()];
    run(&cfg, "role fix antigravity").unwrap();
    let mut doc: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.roles_file()).unwrap()).unwrap();
    doc["removedFallbacks"] = json!({
        "gone-a": "antigravity",
        "gone-b": "nowhere"
    });
    hand_edit(&cfg, doc);
    cfg.engines = vec!["claude".into(), "claude-api".into()];

    let err = run(&cfg, "check").unwrap_err();
    assert!(
        err.contains("error: role fix: unknown engine antigravity"),
        "{err}"
    );
    assert!(
        err.contains("error: removed fallback gone-a -> antigravity: unknown engine antigravity"),
        "{err}"
    );
    assert!(
        err.contains("error: removed fallback gone-b -> nowhere: unknown engine nowhere"),
        "{err}"
    );
    assert!(err.ends_with("3 errors, 0 notices"), "{err}");

    hand_edit(
        &cfg,
        json!({
            "removedFallbacks": {
                "gone-a": "nowhere-a",
                "gone-b": "nowhere-b"
            }
        }),
    );
    let err = run(&cfg, "check").unwrap_err();
    assert!(
        err.contains("error: removed fallback gone-a -> nowhere-a: unknown engine nowhere-a"),
        "{err}"
    );
    assert!(
        err.contains("error: removed fallback gone-b -> nowhere-b: unknown engine nowhere-b"),
        "{err}"
    );
    assert!(err.contains("2 errors,"), "{err}");
}

#[test]
fn a_route_to_an_engine_not_offered_is_a_problem_for_each_role_it_reaches() {
    let force = InForce {
        roles: BTreeMap::from([(
            "*".to_owned(),
            Route {
                engine: "claude".into(),
                over: vec![crate::roles::Hop {
                    pct: 50.0,
                    engine: "elsewhere".into(),
                }],
            },
        )]),
        models: BTreeMap::from([(
            "* claude".to_owned(),
            Tuning {
                model: Some("small".into()),
                effort: None,
            },
        )]),
        offers: BTreeMap::from([("claude".to_owned(), Offer::default())]),
        plugin_models: BTreeMap::new(),
        removed_fallbacks: BTreeMap::new(),
    };
    assert_eq!(
        resolution_problems(&force, "fix"),
        [
            "tuning * claude: claude doesn't offer that model",
            "route * names elsewhere, which this machine doesn't offer",
        ]
    );
}

#[test]
fn no_issue_door_answers_with_these() {
    // They name model ids: the CLI's alone.
    for line in [
        "roles",
        "why fix",
        "why fix sam/box",
        "check",
        "engines delete cheap",
    ] {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        assert!(!crate::valid_command(&args), "{line}");
    }
}
