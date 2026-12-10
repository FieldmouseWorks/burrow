//! A test's stand-in for the machine's coordinator: wherever a pool would
//! resolve to the machine's own reservations (its coordinator's socket, in
//! a shared context or out of one, or a private per-user directory), it
//! resolves to the stand-in directory instead, so no test reserves or
//! learns peaks on the machine it runs on.

use super::*;
use std::os::unix::net::UnixListener;

struct Machine {
    _tmp: tempfile::TempDir,
    /// The machine's coordinator socket, listening.
    socket: PathBuf,
    _listener: UnixListener,
    stand_in: PathBuf,
    private: PathBuf,
    state_dir: PathBuf,
    runner_temp: PathBuf,
}

fn machine() -> Machine {
    let tmp = tempfile::tempdir().unwrap();
    let run = tmp.path().join("run");
    fs::create_dir(&run).unwrap();
    burrow_test::permissions(&run, 0o755);
    let socket = run.join("reserve.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    Machine {
        socket,
        _listener: listener,
        stand_in: tmp.path().join("stand-in"),
        private: tmp.path().join("private"),
        state_dir: tmp.path().join("state-dir"),
        runner_temp: tmp.path().join("runner-temp"),
        _tmp: tmp,
    }
}

fn env<'a>(
    m: &'a Machine,
    heavy_slot: Option<&'a OsStr>,
    state_dir: bool,
    mock_mem: bool,
    stand_in: bool,
) -> ResolveEnv<'a> {
    ResolveEnv {
        heavy_slot,
        runner_env: None,
        eval_socket: None,
        eval_state_dir: state_dir.then_some(m.state_dir.as_os_str()),
        allow_test_mock: true,
        mock_mem,
        runner_temp: Some(m.runner_temp.as_os_str()),
        stand_in: stand_in.then_some(m.stand_in.as_path()),
    }
}

fn resolve(m: &Machine, creds: &ProcessCreds, env: &ResolveEnv<'_>) -> (String, bool) {
    let (backend, shared) = resolve_backend_with(
        &m.socket,
        Some(creds),
        env,
        std::slice::from_ref(&m.private),
    );
    let at = match backend {
        Backend::Dir(d) => format!("dir {}", d.display()),
        Backend::Socket(s) => format!("socket {}", s.display()),
        Backend::Memory(_) => "memory".to_owned(),
        Backend::Unavailable(why) => format!("unavailable {why}"),
    };
    (at, shared)
}

#[test]
fn a_stand_in_takes_the_machines_coordinator_place_in_and_out_of_a_heavy_slot() {
    let m = machine();
    let user = current_creds().unwrap();
    let stand_in = format!("dir {}", m.stand_in.display());
    let socket = format!("socket {}", m.socket.display());
    for slot in [None, Some(OsStr::new("1"))] {
        // Without one, a test reaches the machine's coordinator.
        assert_eq!(
            resolve(&m, &user, &env(&m, slot, false, false, false)),
            (socket.clone(), true),
            "{slot:?}"
        );
        // With one, it's shared only in a heavy slot, as a machine without
        // a coordinator would have it, though this one has a coordinator.
        assert_eq!(
            resolve(&m, &user, &env(&m, slot, false, false, true)),
            (stand_in.clone(), slot.is_some()),
            "{slot:?}"
        );
    }
    // Where the machine has no coordinator either, out of a slot: its
    // private directory, unshared, so a stand-in admits as CI's machine does.
    let gone = Machine {
        socket: m.socket.with_file_name("absent.sock"),
        ..machine()
    };
    assert_eq!(
        resolve(&gone, &user, &env(&gone, None, false, false, false)),
        (format!("dir {}", gone.private.display()), false)
    );
    // In a heavy slot, where an explicit state directory or mocked memory
    // never escape the coordinator, the stand-in is the coordinator.
    assert_eq!(
        resolve(
            &m,
            &user,
            &env(&m, Some(OsStr::new("all")), true, true, true)
        ),
        (stand_in.clone(), true)
    );
}

#[test]
fn what_a_test_sets_itself_still_wins_over_the_stand_in_outside_a_heavy_slot() {
    let m = machine();
    let user = current_creds().unwrap();
    assert_eq!(
        resolve(&m, &user, &env(&m, None, true, true, true)),
        (format!("dir {}", m.state_dir.display()), true)
    );
    assert_eq!(
        resolve(&m, &user, &env(&m, None, false, true, true)),
        (
            format!("dir {}", m.runner_temp.join("eval-state").display()),
            false
        )
    );
}

#[test]
fn a_dynamic_user_never_gets_a_stand_in() {
    let m = machine();
    let job = ProcessCreds {
        euid: 61_200,
        egid: 61_200,
        groups: vec![61_200],
    };
    assert_eq!(
        resolve(&m, &job, &env(&m, None, false, false, true)),
        (format!("socket {}", m.socket.display()), true)
    );
}

#[test]
fn only_a_debug_build_reads_a_stand_in_from_its_environment() {
    let set = Path::new("/set/by/the/test/process");
    let given = OsStr::new("/given/by/the/environment");
    // The process's own word holds in any build.
    assert_eq!(
        stand_in_dir(Some(set), Some(given), false),
        Some(set.into())
    );
    assert_eq!(stand_in_dir(Some(set), Some(given), true), Some(set.into()));
    // The environment's only where test mocks are allowed (debug builds).
    assert_eq!(stand_in_dir(None, Some(given), true), Some(given.into()));
    assert_eq!(stand_in_dir(None, Some(given), false), None);
    assert_eq!(stand_in_dir(None, Some(OsStr::new("")), true), None);
    assert_eq!(stand_in_dir(None, None, true), None);
}

#[test]
fn a_stand_in_machine_pool_reserves_and_learns_in_the_stand_in() {
    // The process's own, which outlives this test as the process's word
    // does: every machine pool this test binary makes from here on is in it.
    let at = stand_in_machine(burrow_test::eval_machine().to_path_buf());
    assert_eq!(at, burrow_test::eval_machine());
    // The first word holds for the process: a second leaves it be.
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(stand_in_machine(tmp.path().join("other")), at);
    let pool = super::super::Pool::machine_for_key("repo:acme/widget:apart".into());
    pool.record_peak(6 << 30);
    assert_eq!(pool.expected(), Some(6 << 30));
    let peaks = fs::read_to_string(at.join("peaks.json")).unwrap();
    assert!(peaks.contains("repo:acme/widget:apart"), "{peaks}");
}

/// burrow-test hands every program a test runs this process's stand-in
/// under its own name for the variable, kept equal to the one read here.
#[test]
fn the_test_fixtures_name_the_variable_a_debug_build_reads() {
    assert_eq!(burrow_test::EVAL_MACHINE_ENV, TEST_MACHINE_DIR_ENV);
    let given = burrow_test::command("true");
    let set = given
        .get_envs()
        .find(|(k, _)| *k == OsStr::new(TEST_MACHINE_DIR_ENV))
        .and_then(|(_, v)| v);
    assert_eq!(set, Some(burrow_test::eval_machine().as_os_str()));
}
