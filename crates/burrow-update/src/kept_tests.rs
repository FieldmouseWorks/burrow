//! Which kept bump a later pass may bring in, on a machine of stand-ins
//! (testing_tests.rs).

use std::fs;

use super::*;
use crate::testing::{Machine, lock, sha};

/// A bump on main (nixpkgs from a to b) in the clone: its commit, and
/// main's.
fn bumped(m: &Machine) -> (String, String) {
    m.commit("flake.lock", &lock(&[("nixpkgs", &sha('a'))]));
    m.work(&["push", "-q", "origin", "HEAD:main"]);
    let main = m.at_main();
    m.commit("flake.lock", &lock(&[("nixpkgs", &sha('b'))]));
    (m.head(), main)
}

#[test]
fn a_kept_bump_is_brought_in_on_a_main_that_moved_elsewhere() {
    let m = Machine::new();
    let (bump, main) = bumped(&m);
    keep(&m.cfg, &bump, &main, epoch()).unwrap();
    m.landed("README", "notes");
    let now = m.at_main();
    let kept = usable(&m.cfg, &now).expect("still its to bring in");
    assert_eq!(kept.commit, bump);
    assert!(bring(&m.cfg, &kept));
    assert!(
        fs::read_to_string(m.cfg.work.join("flake.lock"))
            .unwrap()
            .contains(&sha('b'))
    );
    assert!(m.cfg.work.join("README").exists(), "on the new main");
}

#[test]
fn a_kept_bump_goes_when_main_changes_the_lock_or_after_a_day() {
    let m = Machine::new();
    let (bump, main) = bumped(&m);

    // A day old.
    keep(&m.cfg, &bump, &main, epoch() - DAY - 1).unwrap();
    assert_eq!(usable(&m.cfg, &main), None);
    assert!(!m.cfg.state.join(FILE).exists(), "forgotten");

    // main's own lock moved since.
    keep(&m.cfg, &bump, &main, epoch()).unwrap();
    m.landed("flake.lock", &lock(&[("nixpkgs", &sha('c'))]));
    assert_eq!(usable(&m.cfg, &m.at_main()), None);
    assert!(!m.cfg.state.join(FILE).exists(), "forgotten");
}

#[test]
fn a_kept_bump_goes_when_main_changes_the_manifest() {
    let mut m = Machine::new();
    m.cfg.manifest = Some("claude-code.json".into());
    m.commit("claude-code.json", "{\"version\": \"1\"}");
    let (bump, main) = bumped(&m);
    keep(&m.cfg, &bump, &main, epoch()).unwrap();
    m.landed("claude-code.json", "{\"version\": \"2\"}");
    assert_eq!(usable(&m.cfg, &m.at_main()), None);
}

#[test]
fn a_kept_bump_it_cant_read_or_find_is_forgotten() {
    let m = Machine::new();
    let main = m.main();
    for text in [
        String::new(),
        "not a bump\n".into(),
        format!("{} {main} {}\n", sha('f'), epoch()),
        format!("{main} {main} {} more\n", epoch()),
    ] {
        fs::write(m.cfg.state.join(FILE), text).unwrap();
        assert_eq!(usable(&m.cfg, &main), None);
        assert!(!m.cfg.state.join(FILE).exists());
    }
}
