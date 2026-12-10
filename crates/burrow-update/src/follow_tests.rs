//! What a run's look at main finds, on a machine of stand-ins (testing_tests.rs).

use std::fs;

use burrow_github::fake::Fake;

use super::*;
use crate::testing::{Machine, bin, lock, sha};

#[test]
fn main_moved_is_where_origin_has_it_now() {
    let m = Machine::new();
    let main = m.main();
    assert_eq!(moved(&m.cfg.work, &main), None);
    m.landed("README", "notes");
    assert_eq!(moved(&m.cfg.work, &main), Some(m.main()));
    // The clone heard it too, for the run to read after.
    assert_eq!(m.work(&["rev-parse", "refs/remotes/origin/main"]), m.main());
}

#[test]
fn an_origin_it_cant_reach_is_no_sign_main_moved() {
    let m = Machine::new();
    let main = m.main();
    m.landed("README", "notes");
    fs::rename(m.path("origin.git"), m.path("gone.git")).unwrap();
    assert_eq!(moved(&m.cfg.work, &main), None);
}

#[test]
fn a_look_that_cant_fetch_still_reads_where_the_clone_has_main() {
    // Another look (a lane's, or vm-test's) fetched the move into the
    // clone; this one's own fetch fails: main still moved.
    let m = Machine::new();
    let main = m.main();
    m.landed("README", "notes");
    let now = m.main();
    m.work(&["fetch", "-q", "origin", "main"]);
    fs::rename(m.path("origin.git"), m.path("gone.git")).unwrap();
    assert_eq!(moved(&m.cfg.work, &main), Some(now.clone()));
    assert!(
        matches!(still_main(&m.cfg, &main), Err(End::Moved(to)) if to == now),
        "the run's own look"
    );
    assert!(still_main(&m.cfg, &now).is_ok());
}

#[test]
fn a_look_waits_for_one_fetching_into_the_same_clone() {
    use std::sync::mpsc;
    use std::time::Duration;
    let m = Machine::new();
    let main = m.main();
    m.landed("README", "notes");
    let now = m.main();
    // What a look holds while it fetches: the lanes' looks and vm-test's
    // (as the user, in a process of its own) take it on the clone itself.
    let held = fs::File::open(&m.cfg.work).unwrap();
    type Look = Box<dyn Fn(&Machine, &str) -> Option<String> + Send + Sync>;
    let looks: [Look; 2] = [
        Box::new(|m, main| moved(&m.cfg.work, main)),
        Box::new(|m, main| match still_main(&m.cfg, main) {
            Err(End::Moved(to)) => Some(to),
            _ => None,
        }),
    ];
    for look in looks {
        burrow_process::lock::lock_exclusive(&held, Duration::from_secs(1)).unwrap();
        let (done, came) = mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(|| done.send(look(&m, &main)).unwrap());
            assert!(
                came.recv_timeout(Duration::from_millis(500)).is_err(),
                "it fetched while another was fetching"
            );
            rustix::fs::flock(&held, rustix::fs::FlockOperation::Unlock).unwrap();
            assert_eq!(
                came.recv_timeout(Duration::from_secs(30)).unwrap(),
                Some(now.clone())
            );
        });
    }
}

/// main's next landing, ready in a clone of its own but not pushed: the
/// commit, and what pushes it (for a stand-in's hook).
fn next_landing(m: &Machine, nixpkgs: char) -> (String, String) {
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
    fs::write(
        other.join("flake.lock"),
        lock(&[("nixpkgs", &sha(nixpkgs)), ("burrow", &sha('b'))]) + "\n",
    )
    .unwrap();
    m.git(&other, &["commit", "-qam", "landed"]);
    let commit = m.git(&other, &["rev-parse", "HEAD"]);
    (
        commit,
        format!("git -C {} push -q origin HEAD:main\n", other.display()),
    )
}

/// The machine running main, with heavy slots, and main moved past it by
/// a landing (nixpkgs at c): a run's to put live.
fn landed() -> (Machine, String) {
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a')), ("burrow", &sha('b'))]);
    m.cfg.heavy = Some(bin().join("heavy"));
    m.landed(
        "flake.lock",
        &lock(&[("nixpkgs", &sha('c')), ("burrow", &sha('b'))]),
    );
    let main = m.main();
    (m, main)
}

/// The commits it ran a VM test on, in order.
fn tested(m: &Machine) -> Vec<String> {
    m.kept("nix.log")
        .lines()
        .filter(|l| l.contains("#checks."))
        .filter_map(|l| Some(l.split("?rev=").nth(1)?.split('#').next()?.to_string()))
        .collect()
}

fn go(m: &Machine) -> u8 {
    crate::run::once(&m.cfg, &mut Fake::default(), false)
}

fn said(m: &Machine) -> String {
    m.status()["message"].as_str().unwrap().into()
}

fn locked(m: &Machine) -> String {
    fs::read_to_string(m.running() + "/flake.lock").unwrap()
}

#[test]
fn main_moving_while_it_waits_for_a_slot_is_tested_and_put_live_instead() {
    let (m, first) = landed();
    let (head, push) = next_landing(&m, 'd');
    // The landing after it comes while the run waits for its first slot.
    fs::write(m.home("in-slot"), push).unwrap();
    assert_eq!(go(&m), 0);
    assert_ne!(head, first);
    assert_eq!(tested(&m), [head.as_str()], "never a VM test of {first}");
    assert_eq!(said(&m), format!("live and confirmed: main {}", &head[..7]));
    assert!(locked(&m).contains(&sha('d')));
    assert_eq!(m.did("calls").matches("switch --toplevel").count(), 1);
}

#[test]
fn main_moving_after_its_vm_tests_is_never_switched_to() {
    let (m, first) = landed();
    let (head, push) = next_landing(&m, 'd');
    // It lands as the run's VM test of the first ends, which passes.
    fs::write(m.home("after-check"), push).unwrap();
    assert_eq!(go(&m), 0);
    assert_eq!(tested(&m), [first, head.clone()]);
    assert_eq!(said(&m), format!("live and confirmed: main {}", &head[..7]));
    assert!(locked(&m).contains(&sha('d')));
    assert_eq!(m.did("calls").matches("switch --toplevel").count(), 1);
}

#[test]
fn a_vm_test_main_moved_under_counts_for_nothing() {
    let (m, first) = landed();
    let (head, push) = next_landing(&m, 'd');
    // The first tree fails its test, but main moved while it ran.
    fs::write(m.home("after-check"), push).unwrap();
    fs::write(
        m.home("check-breaks"),
        format!(
            "\"nixpkgs\": {{\"locked\": {{\"rev\": \"{}\"}}}}\n",
            sha('c')
        ),
    )
    .unwrap();
    assert_eq!(go(&m), 0);
    // Not run again as flaky, nor on main as the updates' fault: no job.
    assert_eq!(tested(&m), [first.clone(), head.clone()]);
    assert_eq!(m.kept("proj.log"), "");
    assert_eq!(said(&m), format!("live and confirmed: main {}", &head[..7]));
    assert_eq!(
        crate::memo::Memo {
            cfg: &m.cfg,
            force: false
        }
        .result_of("vm", &first),
        None,
        "no result kept for a tree it left"
    );
}

/// `push` run as the `n`th VM test from now ends (1 is the next): each
/// one's HOME/after-check leaves the next one's.
fn as_test_ends(m: &Machine, n: usize, push: &str) {
    let mut then = push.to_string();
    for i in (1..n).rev() {
        let next = m.home(&format!("after-check-{i}"));
        fs::write(&next, then).unwrap();
        then = format!(
            "cp {} {}\n",
            next.display(),
            m.home("after-check").display()
        );
    }
    fs::write(m.home("after-check"), then).unwrap();
}

/// A VM test that breaks on the first main's tree (nixpkgs at c).
fn breaks_on_first(m: &Machine) {
    fs::write(
        m.home("check-breaks"),
        format!(
            "\"nixpkgs\": {{\"locked\": {{\"rev\": \"{}\"}}}}\n",
            sha('c')
        ),
    )
    .unwrap();
}

#[test]
fn main_moving_under_a_vm_tests_second_try_counts_for_nothing() {
    let (m, first) = landed();
    let (head, push) = next_landing(&m, 'd');
    breaks_on_first(&m);
    // The first try fails with main where it was; main moves as the second
    // one runs, after the slot's own look.
    as_test_ends(&m, 2, &push);
    assert_eq!(go(&m), 0);
    assert_eq!(tested(&m), [first.clone(), first.clone(), head.clone()]);
    assert_eq!(m.kept("proj.log"), "", "no job for a main it left");
    assert_eq!(said(&m), format!("live and confirmed: main {}", &head[..7]));
    assert_eq!(
        crate::memo::Memo {
            cfg: &m.cfg,
            force: false
        }
        .result_of("vm", &first),
        None,
        "no result kept for a tree it left"
    );
}

#[test]
fn main_moving_under_the_vm_test_on_main_counts_for_nothing() {
    let (m, first) = landed();
    let (head, push) = next_landing(&m, 'd');
    // Updates on top of main: burrow at e.
    m.upstream("burrow", &sha('e'));
    breaks_on_first(&m);
    // The updates fail twice, then main moves as the test on main runs.
    as_test_ends(&m, 3, &push);
    assert_eq!(go(&m), 0);
    let t = tested(&m);
    assert_eq!(t.len(), 4, "{t:?}");
    assert_eq!(t[2], first, "the test on main");
    assert_eq!(
        m.work(&["rev-parse", &format!("{}^", t[3])]),
        head,
        "then the updates on top of the new main"
    );
    assert_eq!(m.kept("proj.log"), "", "no job for a main it left");
    assert!(said(&m).starts_with("live and confirmed"), "{}", said(&m));
    assert!(locked(&m).contains(&sha('d')) && locked(&m).contains(&sha('e')));
    assert_eq!(
        crate::memo::Memo {
            cfg: &m.cfg,
            force: false
        }
        .result_of("vm", &first),
        None,
        "no result kept for main it left"
    );
}

/// The machine running main (nixpkgs a, burrow b), with heavy slots, burrow
/// at e upstream (a bump's), and main's next landing ready: `file` holding
/// `text`, which lands as the bump's VM test ends, when burrow upstream
/// moves on to f.
fn bump_with_landing(file: &str, text: &str) -> (Machine, String) {
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a')), ("burrow", &sha('b'))]);
    m.cfg.heavy = Some(bin().join("heavy"));
    m.upstream("burrow", &sha('e'));
    let next = m.path("next");
    m.git(
        m.dir.path(),
        &[
            "clone",
            "-q",
            m.path("origin.git").to_str().unwrap(),
            "next",
        ],
    );
    let at = next.join(file);
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    fs::write(&at, format!("{text}\n")).unwrap();
    m.git(&next, &["add", file]);
    m.git(&next, &["commit", "-qm", "landed"]);
    let head = m.git(&next, &["rev-parse", "HEAD"]);
    fs::write(
        m.home("after-check"),
        format!(
            "git -C {} push -q origin HEAD:main\nprintf {} >{}\n",
            next.display(),
            sha('f'),
            m.home("upstream-burrow").display()
        ),
    )
    .unwrap();
    (m, head)
}

/// The VM tests nix built, as NAME COMMIT.
fn built(m: &Machine) -> Vec<String> {
    m.kept("vm-tests").lines().map(String::from).collect()
}

#[test]
fn a_bump_main_moved_under_keeps_its_pins_and_its_passes() {
    let (m, head) = bump_with_landing("README", "notes");
    assert_eq!(go(&m), 0);
    // The bump it was testing, on the new main: burrow at e, not f.
    assert!(
        said(&m).starts_with("live and confirmed: burrow"),
        "{}",
        said(&m)
    );
    assert!(locked(&m).contains(&sha('e')) && !locked(&m).contains(&sha('f')));
    assert_eq!(m.work(&["rev-parse", "HEAD^"]), head, "on the new main");
    // Its test's derivation is the same: it passed, and isn't built again.
    assert_eq!(built(&m).len(), 1, "{:?}", built(&m));
    assert_eq!(tested(&m).len(), 2, "evaluated on both trees");
    assert!(
        !m.cfg.state.join("kept-bump").exists(),
        "done with once live"
    );
}

#[test]
fn a_test_main_moved_changes_is_built_again_with_the_same_pins() {
    let (m, _) = bump_with_landing("checks/vm.nix", "a test of its own");
    assert_eq!(go(&m), 0);
    assert!(locked(&m).contains(&sha('e')) && !locked(&m).contains(&sha('f')));
    let b = built(&m);
    assert_eq!(b.len(), 2, "{b:?}");
    assert_ne!(b[0], b[1]);
}

#[test]
fn a_derivation_that_failed_its_test_isnt_tried_again_blindly() {
    let m = Machine::running_main(&[("nixpkgs", &sha('a')), ("burrow", &sha('b'))]);
    m.upstream("burrow", &sha('e'));
    fs::write(
        m.home("check-breaks"),
        format!(
            "\"burrow\": {{\"locked\": {{\"rev\": \"{}\"}}}}\n",
            sha('e')
        ),
    )
    .unwrap();
    assert_eq!(go(&m), crate::VERDICT);
    // Twice with the updates, once on main.
    assert_eq!(built(&m).len(), 3, "{:?}", built(&m));

    // main moves on with what the test doesn't read, and the test would
    // pass now: its derivation's failure stands, for its day, and nothing
    // is built, on the updates or on main.
    fs::remove_file(m.home("check-breaks")).unwrap();
    m.landed("README", "notes");
    assert_eq!(go(&m), crate::VERDICT);
    assert_eq!(built(&m).len(), 3, "{:?}", built(&m));
    assert!(said(&m).contains("fails with burrow"), "{}", said(&m));
    // The log its fix job is pointed at says what failed, from the run that
    // built it.
    let log = fs::read_to_string(m.cfg.state.join("logs/check-vm.log")).unwrap();
    assert!(
        log.contains("failed its test in the last day; not built again"),
        "{log}"
    );
    assert!(log.contains("ran build --no-link"), "{log}");
}

#[test]
fn a_vm_test_killed_keeps_nothing_and_runs_again() {
    for kill in ["check-killed", "check-dies", "eval-dies"] {
        let m = Machine::running_main(&[("nixpkgs", &sha('a')), ("burrow", &sha('b'))]);
        m.upstream("burrow", &sha('e'));
        fs::write(m.cfg.state.join("clean-vm"), "2\n").unwrap();
        fs::write(m.home(kill), "").unwrap();
        assert_eq!(go(&m), 1, "{kill}");
        assert_eq!(
            said(&m),
            "the VM test vm was killed; nothing is kept of it, and the next run tests it again"
        );
        // No result by tree or derivation, no flaky test or job; the bump
        // is kept for the next run.
        assert!(!m.cfg.state.join("check-results").exists(), "{kill}");
        assert!(!m.cfg.state.join("drv-results").exists(), "{kill}");
        assert_eq!(m.recorded("clean-vm").as_deref(), Some("2"));
        assert_eq!(m.kept("proj.log"), "");
        assert!(m.cfg.state.join("kept-bump").exists());

        // The next run, with burrow moved on upstream, tests the same bump
        // again, and it passes.
        m.upstream("burrow", &sha('f'));
        assert_eq!(go(&m), 0, "{kill}");
        assert!(locked(&m).contains(&sha('e')), "{kill}");
        assert_eq!(m.recorded("clean-vm").as_deref(), Some("3"));
    }
}

#[test]
fn a_bump_short_of_an_input_isnt_kept() {
    // burrow won't fetch, so the bump is nixpkgs alone; its test is killed.
    let m = Machine::running_main(&[("nixpkgs", &sha('a')), ("burrow", &sha('b'))]);
    m.upstream("nixpkgs", &sha('c'));
    fs::write(m.home("unfetchable-burrow"), "").unwrap();
    fs::write(m.home("check-killed"), "").unwrap();
    assert_eq!(go(&m), 1);
    assert!(
        !m.cfg.state.join("kept-bump").exists(),
        "brought in again, it would say nothing of burrow"
    );
}
