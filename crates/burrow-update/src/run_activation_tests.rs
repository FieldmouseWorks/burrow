//! Activation failures: a tree whose switch failed activation and reverted
//! is remembered until main or an input it was built from changes, ending as
//! a verdict so HOST-update's unit does not fail and burrow-events does not
//! retry it.

use burrow_github::fake::ok;

use super::*;
use crate::testing::{listed, takes_labels};

#[test]
fn an_activation_that_fails_is_taken_back() {
    let m = machine();
    let (was, main) = (m.running(), m.main());
    m.upstream("nixpkgs", &sha('c'));
    fs::write(m.path("switch-rc"), "5").unwrap();
    assert_eq!(go(&m), VERDICT);
    assert_eq!(
        said(&m),
        ("failed".into(), "activation failed; reverted".into())
    );
    assert_eq!((m.running(), m.main()), (was, main));
    assert!(took_back(&m), "{}", m.did("calls"));
    assert!(
        fs::read_to_string(m.cfg.state.join("logs/switch.log"))
            .unwrap()
            .ends_with("a switch's own words\ntaken back\n")
    );
    assert!(jobs(&m).contains("failed during activation; reverted."));
}

#[test]
fn a_main_that_failed_activation_is_not_tried_again_until_main_moves() {
    let m = machine();
    let was = m.running();
    let bad = merged(&m);
    fs::write(m.path("switch-rc"), "5").unwrap();

    // First run tries the commit, reverts, records it, hands it to a job,
    // and ends with VERDICT so its unit does not fail.
    assert_eq!(go(&m), VERDICT);
    assert_eq!(
        said(&m),
        ("failed".into(), "activation failed; reverted".into())
    );
    assert_eq!(m.running(), was);
    assert!(took_back(&m), "{}", m.did("calls"));
    assert!(jobs(&m).contains("failed during activation; reverted."));
    let calls_after_first = m.did("calls");
    let toplevel_builds = |m: &Machine| {
        m.kept("nix.log")
            .lines()
            .filter(|l| l.contains("#nixosConfigurations."))
            .count()
    };
    let builds_after_first = toplevel_builds(&m);
    let vm_after_first = vm_tests(&m);
    let switch_log = fs::read_to_string(m.cfg.state.join("logs/switch.log")).unwrap();

    // A second start for the same main switches nothing, skips build and
    // VM tests, preserves the switch log, and ends with VERDICT.
    assert_eq!(go(&m), VERDICT);
    assert_eq!(
        said(&m),
        (
            "failed".into(),
            format!(
                "main {} already failed activation; waiting for main or an input to change",
                &bad[..7]
            )
        )
    );
    assert_eq!(m.did("calls"), calls_after_first, "nothing switched");
    assert_eq!(toplevel_builds(&m), builds_after_first);
    assert_eq!(vm_tests(&m), vm_after_first);
    assert_eq!(
        fs::read_to_string(m.cfg.state.join("logs/switch.log")).unwrap(),
        switch_log
    );
    assert_eq!(m.running(), was);

    // Forced (`--force`) ignores what failed before and tries again.
    assert_eq!(once(&m.cfg, &mut Fake::default(), true), VERDICT);
    assert!(
        m.did("calls").len() > calls_after_first.len(),
        "forced run switched again"
    );

    // A new main commit is tried again and goes live once activation works.
    fs::remove_file(m.path("switch-rc")).unwrap();
    m.landed("system.nix", "{ fix = true; }\n");
    let fixed = m.main();
    assert_ne!(fixed, bad);
    assert_eq!(go(&m), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &fixed[..7])
        )
    );
    assert_ne!(m.running(), was);
}

#[test]
fn a_bump_that_failed_activation_waits_until_an_input_changes() {
    let m = machine();
    let was = m.running();
    m.upstream("nixpkgs", &sha('c'));
    fs::write(m.path("switch-rc"), "5").unwrap();

    assert_eq!(go(&m), VERDICT);
    assert_eq!(
        said(&m),
        ("failed".into(), "activation failed; reverted".into())
    );
    let calls_after_first = m.did("calls");
    let built_after_first = m.kept("built").lines().count();
    let vm_after_first = vm_tests(&m);

    // Same main and same upstream input: skipped without building or switching.
    assert_eq!(go(&m), VERDICT);
    assert_eq!(
        said(&m),
        (
            "failed".into(),
            "nixpkgs aaaaaaa -> ccccccc already failed activation; waiting for main or an input to change".into()
        )
    );
    assert_eq!(m.did("calls"), calls_after_first);
    assert_eq!(m.kept("built").lines().count(), built_after_first);
    assert_eq!(vm_tests(&m), vm_after_first);

    // Once the input moves, the new tree is tried again.
    fs::remove_file(m.path("switch-rc")).unwrap();
    m.upstream("nixpkgs", &sha('d'));
    assert_eq!(go(&m), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            "live and confirmed: nixpkgs aaaaaaa -> ddddddd".into()
        )
    );
    assert_ne!(m.running(), was);
}

#[test]
fn a_partial_bump_that_failed_activation_is_not_retried_after_input_isolation() {
    let m = machine();
    // burrow fails to build and is held back; nixpkgs builds, then fails activation.
    m.upstream("burrow", &sha('e'));
    m.upstream("nixpkgs", &sha('c'));
    fs::write(m.home("build-breaks"), sha('e')).unwrap();
    fs::write(m.path("switch-rc"), "5").unwrap();

    assert_eq!(go(&m), VERDICT);
    assert_eq!(
        said(&m),
        ("failed".into(), "activation failed; reverted".into())
    );
    let calls_after_first = m.did("calls");
    let vm_after_first = vm_tests(&m);

    // Second run still isolates out burrow in build(), then catches the
    // remembered activation failure before VM tests and switch.
    assert_eq!(go(&m), VERDICT);
    assert_eq!(m.did("calls"), calls_after_first);
    assert_eq!(vm_tests(&m), vm_after_first);
}

#[test]
fn in_a_train_a_main_that_failed_activation_is_not_retried_until_main_moves() {
    let mut m = machine();
    m.cfg.train = Some(train());
    let was = m.running();
    let bad = merged(&m);
    fs::write(m.path("switch-rc"), "5").unwrap();
    let none = || {
        let mut gh = Fake::default();
        takes_labels(&mut gh);
        gh.on(
            "GET",
            "repos/sam/homelab/pulls?",
            vec![ok(200, json!([]), &[])],
        );
        gh
    };

    assert_eq!(once(&m.cfg, &mut none(), false), VERDICT);
    assert_eq!(
        said(&m),
        ("failed".into(), "activation failed; reverted".into())
    );
    let calls_after_first = m.did("calls");
    let toplevel_builds = |m: &Machine| {
        m.kept("nix.log")
            .lines()
            .filter(|l| l.contains("#nixosConfigurations."))
            .count()
    };
    let builds_after_first = toplevel_builds(&m);

    // Even when an upstream input moves or an open PR exists, main is still
    // bad and is not switched again (nor marked as `behind` a PR).
    m.upstream("nixpkgs", &sha('d'));
    let mut with_pr = Fake::default();
    takes_labels(&mut with_pr);
    with_pr.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(200, listed(&[(8, sha('9'), json!("sam/homelab"))]), &[])],
    );
    with_pr.on(
        "POST",
        "graphql",
        vec![ok(200, crate::testing::checked(&sha('9'), &[], false), &[])],
    );
    assert_eq!(once(&m.cfg, &mut with_pr, false), VERDICT);
    assert_eq!(
        said(&m),
        (
            "failed".into(),
            format!(
                "main {} already failed activation; waiting for main or an input to change",
                &bad[..7]
            )
        )
    );
    assert_eq!(m.did("calls"), calls_after_first);
    assert_eq!(toplevel_builds(&m), builds_after_first);
    assert_eq!(m.status().get("behind"), None);

    // A new main commit is tried again and goes live.
    fs::remove_file(m.path("switch-rc")).unwrap();
    m.landed("system.nix", "{ fix = true; }\n");
    let fixed = m.main();
    assert_ne!(fixed, bad);
    assert_eq!(once(&m.cfg, &mut none(), false), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &fixed[..7])
        )
    );
    assert_ne!(m.running(), was);
}

#[test]
fn main_moving_before_activation_failed_verdict_restarts_on_new_main() {
    let m = machine();
    let was = m.running();
    let bad = merged(&m);
    fs::write(m.path("switch-rc"), "5").unwrap();
    assert_eq!(go(&m), VERDICT);

    // Prepare a fixed commit in a separate clone, not yet pushed to origin.
    let other = m.path("next");
    m.git(
        m.dir.path(),
        &[
            "clone",
            "-q",
            m.path("origin.git").to_str().unwrap(),
            "next",
        ],
    );
    fs::write(other.join("system.nix"), "{ fix = true; }\n").unwrap();
    m.git(&other, &["add", "system.nix"]);
    m.git(&other, &["commit", "-q", "-m", "fix activation"]);
    let fixed = m.git(&other, &["rev-parse", "HEAD"]);
    assert_ne!(fixed, bad);

    // Push the fix to origin after begin() checks out `bad` so origin/main
    // moves while this run still holds `self.main == bad`.
    fs::remove_file(m.path("switch-rc")).unwrap();
    let hook = m.cfg.work.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    burrow_test::executable(
        &hook,
        format!(
            "#!/bin/sh\nrm -f \"$0\"\ngit -C '{}' push -q origin HEAD:main\n",
            other.display()
        ),
    );

    assert_eq!(go(&m), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &fixed[..7])
        )
    );
    assert_ne!(m.running(), was);
}

#[test]
fn a_pre_activation_switch_error_is_not_memoized_and_retries() {
    let m = machine();
    let was = m.running();
    let target = merged(&m);
    // Exit 1 means the switch failed before activating (for example, the
    // revert couldn't arm and nothing went live), even though --abort exits 0.
    fs::write(m.path("switch-rc"), "1").unwrap();

    assert_eq!(go(&m), 1);
    assert_eq!(
        said(&m),
        ("failed".into(), "switch failed; reverted".into())
    );
    assert_eq!(m.running(), was);
    assert!(!m.cfg.state.join("activation-failed").exists());

    // Once the switch recovers, the same commit is tried again and goes live.
    fs::remove_file(m.path("switch-rc")).unwrap();
    assert_eq!(go(&m), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &target[..7])
        )
    );
    assert_ne!(m.running(), was);
}

#[test]
fn an_activation_failure_whose_abort_fails_is_not_memoized() {
    let m = machine();
    merged(&m);
    fs::write(m.path("switch-rc"), "5").unwrap();
    fs::write(m.path("abort-fails"), "").unwrap();

    assert_eq!(go(&m), 1);
    assert_eq!(
        said(&m),
        (
            "failed".into(),
            "activation failed; abort failed; it reverts by itself".into()
        )
    );
    assert!(!m.cfg.state.join("activation-failed").exists());
}
