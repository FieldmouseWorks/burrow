//! The VM tests take a heavy slot on a machine that has them, evaluate
//! their derivation in it, are built only when the memo has no result for
//! that, and say how the test went either way, with the stand-ins for
//! runuser, nix and heavy (testing_tests.rs).

use std::fs;

use super::*;
use crate::testing::{Machine, bin, sha};

/// A VM test as a run of its own would run it, with all its time left,
/// remembering as `force` has it.
fn tested(cfg: &Config, force: bool, name: &str, commit: &str, main: &str, log: &Path) -> Tested {
    let limit = crate::limit::Limit::begin(cfg).ok().unwrap();
    limit.keeping(|clock| {
        let _lane = clock.lane();
        super::run_check(cfg, clock, &Memo { cfg, force }, name, commit, main, log)
    })
}

fn run_check(cfg: &Config, name: &str, commit: &str, main: &str, log: &Path) -> Check {
    tested(cfg, false, name, commit, main, log).check
}

/// What nix was asked to build: the VM tests' derivations.
fn builds(m: &Machine) -> usize {
    m.kept("nix.log").matches(".drv^*").count()
}

#[test]
fn a_vm_test_waits_for_a_heavy_slot_where_the_machine_has_them() {
    let mut m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    m.cfg.heavy = Some(bin().join("heavy"));
    let t = tested(&m.cfg, false, "agents", &main, &main, &log);
    assert_eq!(t.check, Check::Pass);
    let drv = t.drv.expect("its derivation");
    assert!(drv.ends_with("-vm-test-run-agents.drv"), "{drv}");
    assert_eq!(
        m.kept("nix.log"),
        format!(
            "slot taken\neval --raw git+file://{}?rev={main}#checks.x86_64-linux.agents.drvPath\nbuild --no-link -L --max-jobs 1 {drv}^*\n",
            m.cfg.work.display()
        )
    );
    fs::write(m.home("check-fails"), "").unwrap();
    assert_eq!(run_check(&m.cfg, "agents", &main, &main, &log), Check::Fail);

    // Without slots it just runs, still bounded to --max-jobs 1.
    m.cfg.heavy = None;
    fs::write(m.home("nix.log"), "").unwrap();
    assert_eq!(run_check(&m.cfg, "agents", &main, &main, &log), Check::Fail);
    fs::remove_file(m.home("check-fails")).unwrap();
    assert_eq!(run_check(&m.cfg, "agents", &main, &main, &log), Check::Pass);
    assert!(!m.kept("nix.log").contains("slot taken"));
    assert_eq!(builds(&m), 2);
}

#[test]
fn a_vm_tests_log_is_all_it_said_and_only_this_runs() {
    let m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    fs::write(&log, "the run before\n").unwrap();
    assert_eq!(run_check(&m.cfg, "agents", &main, &main, &log), Check::Pass);
    let said = fs::read_to_string(&log).unwrap();
    assert!(!said.contains("the run before"), "{said}");
    assert!(
        said.contains("ran build --no-link -L --max-jobs 1"),
        "{said}"
    );
    assert!(said.contains("a VM test's log"), "{said}");
    // A log it can't write: no test run, and no pass.
    assert_eq!(
        run_check(&m.cfg, "agents", &main, &main, &m.path("none/check.log")),
        Check::Fail
    );
    assert_eq!(builds(&m), 1);
}

#[test]
fn a_derivation_the_memo_has_a_result_for_is_not_built() {
    let m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    let memo = Memo {
        cfg: &m.cfg,
        force: false,
    };
    let drv = tested(&m.cfg, false, "agents", &main, &main, &log)
        .drv
        .unwrap();
    assert_eq!(builds(&m), 1);

    // Another commit of the same derivation (main moved on with a README).
    m.landed("README", "notes");
    let now = m.at_main();
    memo.record_drv("agents", &drv, Verdict::Pass, &log)
        .unwrap();
    let t = tested(&m.cfg, false, "agents", &now, &now, &log);
    assert_eq!(
        t,
        Tested {
            check: Check::Remembered(Verdict::Pass),
            drv: Some(drv.clone())
        }
    );
    assert_eq!(builds(&m), 1, "not built again");
    let said = fs::read_to_string(&log).unwrap();
    assert!(
        said.contains(&format!(
            "agents: {drv} passed in the last day; not built again."
        )),
        "{said}"
    );

    // A failure is remembered as one, not tried again, and its log says
    // what failed then.
    let then_log = m.path("check-agents-then.log");
    fs::write(&then_log, "what failed then\n").unwrap();
    memo.record_drv("agents", &drv, Verdict::Fail, &then_log)
        .unwrap();
    assert_eq!(
        run_check(&m.cfg, "agents", &now, &now, &log),
        Check::Remembered(Verdict::Fail)
    );
    assert_eq!(builds(&m), 1);
    let said = fs::read_to_string(&log).unwrap();
    assert!(
        said.contains(&format!(
            "agents: {drv} failed its test in the last day; not built again. The log of that run ("
        )),
        "{said}"
    );
    assert!(said.ends_with("what failed then\n"), "{said}");
    // Its kept log gone, it says so.
    fs::remove_file(memo.drv_log(&drv)).unwrap();
    run_check(&m.cfg, "agents", &now, &now, &log);
    let said = fs::read_to_string(&log).unwrap();
    assert!(said.contains("and the log of that run is gone"), "{said}");

    // Forced, it remembers nothing.
    assert_eq!(
        tested(&m.cfg, true, "agents", &now, &now, &log).check,
        Check::Pass
    );
    assert_eq!(builds(&m), 2);

    // Another derivation (the lock moved): built.
    m.landed("flake.lock", "moved");
    let then = m.at_main();
    assert_eq!(run_check(&m.cfg, "agents", &then, &then, &log), Check::Pass);
    assert_eq!(builds(&m), 3);
}

#[test]
fn a_vm_test_distinguishes_nix_daemon_disconnect_from_failure() {
    let mut m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    // Both with and without heavy slots, a nix-daemon disconnect is DaemonLost.
    for heavy in [Some(bin().join("heavy")), None] {
        m.cfg.heavy = heavy;
        fs::write(m.home("check-disconnects"), "").unwrap();
        assert_eq!(
            run_check(&m.cfg, "agents", &main, &main, &log),
            Check::DaemonLost
        );
    }
}

#[test]
fn a_vm_test_heavy_stopped_at_its_ceiling_is_killed_not_failed() {
    // heavy stopped it at its slot's ceiling (124, burrow_heavy::TIMED_OUT):
    // nothing of the test, so no failure, no flaky test and no memo.
    let mut m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    m.cfg.heavy = Some(bin().join("heavy"));
    fs::write(m.home("heavy-times-out"), "").unwrap();
    let t = tested(&m.cfg, false, "agents", &main, &main, &log);
    assert_eq!(t.check, Check::Killed);
    assert_eq!(t.drv, None);
    assert_eq!(builds(&m), 0);
}

#[test]
fn a_vm_test_killed_is_no_failure() {
    let mut m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    for heavy in [Some(bin().join("heavy")), None] {
        m.cfg.heavy = heavy;
        // Its builder, killed as an out-of-memory kill has nix say it.
        fs::write(m.home("check-killed"), "").unwrap();
        assert_eq!(
            run_check(&m.cfg, "agents", &main, &main, &log),
            Check::Killed
        );
        // nix itself, killed.
        fs::write(m.home("check-dies"), "").unwrap();
        assert_eq!(
            run_check(&m.cfg, "agents", &main, &main, &log),
            Check::Killed
        );
        // nix killed, as runuser and heavy say it: 128 and the signal.
        fs::write(m.home("check-137"), "").unwrap();
        assert_eq!(
            run_check(&m.cfg, "agents", &main, &main, &log),
            Check::Killed
        );
        // Its evaluation, killed.
        fs::write(m.home("eval-dies"), "").unwrap();
        assert_eq!(
            run_check(&m.cfg, "agents", &main, &main, &log),
            Check::Killed
        );
    }
    // A test that ran and failed is still a failure, whatever its own
    // output says.
    fs::write(m.home("check-fails"), "").unwrap();
    fs::write(
        m.home("check-says"),
        "vm-test-run-agents> machine: Reason: builder failed due to signal 9 (Killed).\nvm-test-run-agents> error: builder for 'x' failed due to signal 9\n",
    )
    .unwrap();
    assert_eq!(run_check(&m.cfg, "agents", &main, &main, &log), Check::Fail);
}

#[test]
fn a_success_it_cant_account_for_is_no_pass() {
    // Its slot's word ends well without saying its derivation, so it never
    // heard an answer: nothing it knows of was built.
    let mut m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    for heavy in [Some(bin().join("heavy")), None] {
        m.cfg.heavy = heavy;
        fs::write(m.home("vm-test-silent"), "").unwrap();
        assert_eq!(
            tested(&m.cfg, false, "agents", &main, &main, &log),
            Tested {
                check: Check::Fail,
                drv: None
            }
        );
    }
    assert_eq!(builds(&m), 0);
}

#[test]
fn a_tree_that_doesnt_evaluate_fails_with_nothing_built() {
    let m = Machine::new();
    let main = m.main();
    let log = m.path("check-agents.log");
    let t = tested(&m.cfg, false, "agents", &sha('a'), &main, &log);
    assert_eq!(
        t,
        Tested {
            check: Check::Fail,
            drv: None
        }
    );
    assert_eq!(builds(&m), 0);
}

#[test]
fn a_slot_that_finds_main_moved_runs_no_vm_test() {
    let mut m = Machine::new();
    m.cfg.heavy = Some(bin().join("heavy"));
    let main = m.main();
    let log = m.path("check-agents.log");
    // main moves while it waits for its slot.
    fs::write(
        m.home("in-slot"),
        format!(
            "git -C {} push -q origin HEAD:main",
            m.path("other").display()
        ),
    )
    .unwrap();
    m.git(
        m.dir.path(),
        &[
            "clone",
            "-q",
            m.path("origin.git").to_str().unwrap(),
            "other",
        ],
    );
    m.git(
        &m.path("other"),
        &["commit", "-q", "--allow-empty", "-m", "landed"],
    );
    assert_eq!(run_check(&m.cfg, "agents", &main, &main, &log), Check::Fail);
    assert_eq!(
        m.kept("nix.log"),
        "slot taken\n",
        "nothing evaluated or built"
    );
    assert!(fs::read_to_string(&log).unwrap().contains("main moved to"));
    // Its look is what the run reads after: the clone knows main moved.
    assert_ne!(m.work(&["rev-parse", "refs/remotes/origin/main"]), main);
}

#[test]
fn vm_test_eval_leases_watches_and_fails_closed() {
    use burrow_process::eval_reserve::{Admit, FLOOR, Pool};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const G: i128 = 1 << 30;
    let key_a = vm_test_eval_key("git+file:///w?rev=aaa#checks.x86_64-linux.agents");
    let key_b = vm_test_eval_key("git+file:///w?rev=bbb#checks.x86_64-linux.agents");
    assert_eq!(key_a, "update-vm-test:checks.x86_64-linux.agents");
    assert_eq!(key_a, key_b);

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    let pool = Pool::in_dir(state.clone(), key_a);

    let ok_nix = dir.path().join("nix-ok");
    burrow_test::executable(&ok_nix, "#!/bin/sh\nprintf '/nix/store/fake-vm.drv'\n");
    let out = eval_derivation_in(
        &ok_nix,
        "git+file:///w?rev=aaa#checks.x86_64-linux.agents",
        &pool,
        || Ok(16 * G),
        FLOOR,
        Duration::from_secs(5),
    );
    assert_eq!(out, EvalOutcome::Drv("/nix/store/fake-vm.drv".to_owned()));
    assert!(pool.expected().is_some());

    let other = Pool::in_dir(state, "other:apart".into());
    let held = other
        .try_acquire(&Admit {
            room: &|| Ok(16 * G),
            headroom: FLOOR,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();
    let sentinel = dir.path().join("should-not-run");
    let sentinel_nix = dir.path().join("nix-sentinel");
    burrow_test::executable(
        &sentinel_nix,
        format!("#!/bin/sh\n: > '{}'\n", sentinel.display()),
    );
    let contended = eval_derivation_in(
        &sentinel_nix,
        "git+file:///w?rev=aaa#checks.x86_64-linux.agents",
        &pool,
        || Ok(6 * G),
        FLOOR,
        Duration::from_millis(150),
    );
    assert_eq!(contended, EvalOutcome::Failed);
    assert!(!sentinel.exists());
    drop(held);

    let sleep_nix = dir.path().join("nix-sleep");
    burrow_test::executable(&sleep_nix, "#!/bin/sh\nexec sleep 10\n");
    let reads = AtomicUsize::new(0);
    let started = Instant::now();
    let killed = eval_derivation_in(
        &sleep_nix,
        "git+file:///w?rev=aaa#checks.x86_64-linux.agents",
        &pool,
        || {
            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(16 * G)
            } else {
                Ok(FLOOR - G)
            }
        },
        FLOOR,
        Duration::from_secs(5),
    );
    assert_eq!(killed, EvalOutcome::Killed);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "elapsed: {:?}",
        started.elapsed()
    );
}
