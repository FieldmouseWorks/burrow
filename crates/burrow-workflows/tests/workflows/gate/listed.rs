//! The checks a gate that passed evaluated, which it lists for its
//! attestation (`checks.json` in the runner's temp, #1691): their bare
//! names, sorted, built or skipped, and no output that isn't a check. A
//! leg lists its own share, none where its share has no check, and a gate
//! that didn't pass lists nothing.

use std::collections::BTreeSet;
use std::fs;

use super::{EVERY, Gate, Run};
use crate::harness::read;

/// What the gate listed, if it listed anything.
fn listed(g: &Gate) -> Option<Vec<String>> {
    let path = g.s.join("checks.json");
    path.exists()
        .then(|| serde_json::from_str(&read(&path)).unwrap())
}

#[test]
fn a_gate_that_passed_lists_the_checks_it_evaluated() {
    for whole in [false, true] {
        let g = Gate::new();
        let r = g.run(
            &g.flake(EVERY),
            Run {
                whole,
                skip: "vm",
                ..Run::default()
            },
        );
        assert_eq!(r.code, 0, "{}", r.out);
        assert_eq!(
            listed(&g),
            Some(vec!["a".to_owned(), "vm".to_owned()]),
            "whole: {whole}: {}",
            r.out
        );
    }
}

#[test]
fn a_gate_that_didnt_pass_lists_nothing() {
    let g = Gate::new();
    let r = g.run(
        &g.flake(EVERY),
        Run {
            skip: "vm",
            build_fail: "-a.drv",
            ..Run::default()
        },
    );
    assert_ne!(r.code, 0, "{}", r.out);
    assert_eq!(listed(&g), None, "{}", r.out);
}

/// Each leg lists its own share's checks: together every check, each once,
/// and a leg whose share has none lists none.
#[test]
fn each_leg_lists_its_own_checks() {
    let g = Gate::new();
    let d = g.flake(EVERY);
    const LEGS: usize = 6;
    let legs = LEGS.to_string();
    let (mut all, mut empty) = (Vec::new(), 0);
    for k in 1..=LEGS {
        let _ = fs::remove_file(g.s.join("checks.json"));
        let leg = k.to_string();
        let r = g.run(
            &d,
            Run {
                skip: "vm",
                legs: Some((&leg, &legs)),
                ..Run::default()
            },
        );
        assert_eq!(r.code, 0, "leg {k}: {}", r.out);
        let mine = listed(&g).unwrap_or_else(|| panic!("leg {k} listed nothing: {}", r.out));
        empty += usize::from(mine.is_empty());
        all.extend(mine);
    }
    let set: BTreeSet<_> = all.iter().cloned().collect();
    assert_eq!(all.len(), set.len(), "a check in two legs: {all:?}");
    assert_eq!(set, BTreeSet::from(["a".to_owned(), "vm".to_owned()]));
    assert!(empty >= LEGS - 2, "{empty} empty of {LEGS}");
}
