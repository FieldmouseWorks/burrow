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
            Class::Sort | Class::Upkeep | Class::Code => Surface::Job,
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
}
