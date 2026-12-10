use super::*;
use crate::roles::{Key, RETIRED_ENGINES, default_offers};
use std::collections::BTreeSet;

#[test]
fn every_name_is_registered_once_and_is_a_role_name() {
    let mut seen = BTreeSet::new();
    for e in REGISTRY {
        assert!(seen.insert(e.name), "{} is registered twice", e.name);
        // What proj run --role and the modules' role options take, and a
        // bare role key: never `*`, never a repo.
        assert!(
            !e.name.is_empty()
                && e.name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "{}",
            e.name
        );
        let key = Key::parse(e.name).unwrap();
        assert_eq!(key.canonical(), e.name);
        assert_eq!(key.specificity(e.name, None), Some(2), "{}", e.name);
        assert_eq!(find(e.name), Some(e));
    }
    let names: Vec<_> = REGISTRY.iter().map(|e| e.name).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "kept in name order");
}

#[test]
fn no_role_is_named_for_an_engine_or_an_effort() {
    let offers = default_offers();
    let efforts: BTreeSet<_> = offers.values().flat_map(|o| &o.efforts).collect();
    for e in REGISTRY {
        assert!(!offers.contains_key(e.name), "{} is an engine", e.name);
        assert!(
            !RETIRED_ENGINES.contains(&e.name),
            "{} is an engine",
            e.name
        );
        assert!(
            !efforts.contains(&e.name.to_owned()),
            "{} is an effort",
            e.name
        );
    }
}

#[test]
fn a_parent_is_registered_alike_and_never_a_loop() {
    for e in REGISTRY {
        let mut at = *e;
        let mut steps = 0;
        while let Some(parent) = at.parent {
            let up = find(parent)
                .unwrap_or_else(|| panic!("{}'s parent {parent} isn't registered", at.name));
            assert_ne!(up.name, at.name, "{} is its own parent", at.name);
            assert_eq!(
                (up.class, up.surface),
                (at.class, at.surface),
                "{} stands in for {parent}, so it's the same kind of turn",
                at.name
            );
            at = *up;
            steps += 1;
            assert!(steps <= REGISTRY.len(), "{}'s parents loop", e.name);
        }
    }
}

#[test]
fn a_class_runs_on_its_own_surface() {
    for e in REGISTRY {
        let want = match e.class {
            Class::Judge => Surface::JudgeLook,
            Class::Review => Surface::ReviewLook,
            Class::Sort | Class::Upkeep | Class::Code | Class::Manual => Surface::Job,
        };
        assert_eq!(e.surface, want, "{}", e.name);
    }
}

#[test]
fn each_flow_kind_is_answered_by_its_modules_default_role() {
    // What the flow manifest's roles default to (modules/autoland/fix.nix,
    // judge.nix): the fix plugin's, the job plugin's, the judge's.
    for (flow, name) in [
        (Flow::Fix, "fix"),
        (Flow::Job, "stuck"),
        (Flow::Judge, "judge"),
    ] {
        let answering: Vec<_> = REGISTRY
            .iter()
            .filter(|e| e.flow == Some(flow))
            .map(|e| e.name)
            .collect();
        assert_eq!(answering, [name], "{}", flow.name());
    }
    assert_eq!(find("judge").unwrap().class, Class::Judge);
}

#[test]
fn admission_is_the_layer_its_starters_give() {
    use crate::pipeline::Layer;
    let layer = |name: &str| find(name).unwrap().admission;
    // The fix broker's jobs are `proofs`; the judge's and reviewer's
    // `review`; what proj starts with no --layer, `jobs`.
    assert_eq!(layer("fix"), Some(Layer::Proofs));
    assert_eq!(layer("judge"), Some(Layer::Review));
    assert_eq!(layer("review"), Some(Layer::Review));
    assert_eq!(layer("triage"), Some(Layer::Jobs));
    assert_eq!(layer("update"), Some(Layer::Jobs));
    // Started from two layers, so neither is its own.
    assert_eq!(layer("stuck"), None);
    // Started by hand, or from inside a job: its starter's to say.
    assert_eq!(layer(MANUAL), None);
    assert!(
        REGISTRY
            .iter()
            .all(|e| e.admission != Some(Layer::Essential)),
        "no model session is essential"
    );
}

#[test]
fn describe_says_what_the_registry_knows() {
    let fix = describe("fix");
    assert_eq!(
        fix,
        "fix is registered: class code, surface job, admitted in proofs, answers the flow's fix"
    );
    assert!(
        describe("planner").contains("in triage's place"),
        "{}",
        describe("planner")
    );
    assert!(describe("stuck").contains("its starter's layer"));
    assert_eq!(describe("*"), "* is every role, not one");
    let ghost = describe("career-drift");
    assert!(
        ghost.starts_with("career-drift is unregistered: "),
        "{ghost}"
    );
    assert!(find("career-drift").is_none());
    assert_eq!(
        describe("manual"),
        "manual is registered: class manual, surface job, held by no pipeline level when started by hand"
    );
}

#[test]
fn one_role_is_manual_and_it_is_what_a_bare_run_starts_as() {
    let manuals: Vec<_> = REGISTRY
        .iter()
        .filter(|e| e.class == Class::Manual)
        .map(|e| e.name)
        .collect();
    assert_eq!(manuals, [MANUAL]);
    assert!(manual(MANUAL));
    for e in REGISTRY.iter().filter(|e| e.name != MANUAL) {
        assert!(!manual(e.name), "{}", e.name);
    }
    assert!(!manual("career-drift"));
}

#[test]
fn the_modules_list_of_names_is_the_registry() {
    #[derive(serde::Deserialize)]
    struct Listed {
        registered: Vec<String>,
        manual: Vec<String>,
    }
    // modules/settings.nix asserts each module's role option against this
    // file: it lists the registry's names and Class::Manual names, in order.
    let path = burrow_test::manifest_dir!().join("src/registry/names.json");
    let text = std::fs::read_to_string(&path).unwrap();
    let listed: Listed = serde_json::from_str(&text).unwrap();
    let names: Vec<_> = REGISTRY.iter().map(|e| e.name).collect();
    let manual_names: Vec<_> = REGISTRY
        .iter()
        .filter(|e| e.class == Class::Manual)
        .map(|e| e.name)
        .collect();
    assert_eq!(
        listed.registered,
        names,
        "{} is the registry's names",
        path.display()
    );
    assert_eq!(
        listed.manual,
        manual_names,
        "{} is the registry's manual-class names",
        path.display()
    );
}

fn host(names: &[&str]) -> Config {
    Config {
        host_roles: names.iter().map(|&n| n.to_owned()).collect(),
        ..Default::default()
    }
}

#[test]
fn a_known_role_is_registered_or_declared_by_the_flake() {
    let cfg = host(&["career-drift", "inbox", "fix"]);
    for e in REGISTRY {
        assert!(cfg.known_role(e.name), "{}", e.name);
        assert!(!cfg.host_role(e.name), "{}", e.name);
        cfg.check_role(e.name).unwrap();
    }
    for name in ["career-drift", "inbox"] {
        assert!(cfg.known_role(name) && cfg.host_role(name), "{name}");
        cfg.check_role(name).unwrap();
        assert!(
            cfg.describe_role(name)
                .starts_with(&format!("{name} is this machine's own: "))
        );
    }
    // A registered name the flake names too is the registry's.
    assert_eq!(cfg.host_role_names(), ["career-drift", "inbox"]);
    assert_eq!(cfg.describe_role("fix"), describe("fix"));
    // Neither: refused, naming every known role.
    for bad in ["reveiw", "*", "", "fix@sam/box", "Career-drift"] {
        assert!(!cfg.known_role(bad), "{bad}");
        let said = cfg.check_role(bad).unwrap_err();
        assert!(
            said.starts_with(&format!("unknown role {bad:?}: ")),
            "{said}"
        );
        for e in REGISTRY {
            assert!(said.contains(e.name), "{said} names {}", e.name);
        }
        assert!(said.contains("(career-drift, inbox; "), "{said}");
        assert!(said.contains("burrow.settings.extraRoles"), "{said}");
    }
    assert!(
        cfg.describe_role("reveiw")
            .starts_with("reveiw is unregistered: ")
    );
    // A machine that declares none still knows the registry's alone.
    let bare = Config::default();
    assert!(bare.known_role("fix") && bare.known_role(MANUAL));
    let said = bare.check_role("career-drift").unwrap_err();
    assert!(
        said.contains("declared by this machine's flake (none; "),
        "{said}"
    );
}

#[test]
fn the_settings_carry_the_flakes_roles() {
    let cfg: Config = serde_json::from_value(serde_json::json!({
        "overlay": "/x/overlay.json",
        "hostRoles": ["career-drift", "inbox"],
    }))
    .unwrap();
    assert_eq!(cfg.host_roles, ["career-drift", "inbox"]);
    let cfg: Config =
        serde_json::from_value(serde_json::json!({"overlay": "/x/overlay.json"})).unwrap();
    assert!(cfg.host_roles.is_empty());
}
