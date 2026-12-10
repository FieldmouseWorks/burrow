//! Where a pool finds the machine's reservations: the coordinator's socket
//! in a shared or dynamic-user context, refusing overrides and per-user
//! fallbacks there; outside one, what a caller or test sets, else the
//! socket or a private per-user directory.

use super::*;

#[test]
fn resolve_machine_backend_enforces_shared_socket_on_dynamic_and_shared_hosts() {
    use std::ffi::OsStr;
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let absent_socket = tmp.path().join("absent/reserve.sock");
    let fallback = tmp.path().join("fallback-user");
    let creds_dyn1 = ProcessCreds {
        euid: 61_200,
        egid: 61_200,
        groups: vec![61_200],
    };
    let creds_user = current_creds().unwrap();

    // Shared/dynamic identities must fail closed when coordinator socket is absent.
    for (creds, slot, runner) in [
        (&creds_dyn1, None, None),
        (&creds_user, Some(OsStr::new("1")), None),
        (&creds_user, None, Some(OsStr::new("self-hosted"))),
    ] {
        let (b, shared) = resolve_machine_backend(
            &absent_socket,
            creds,
            slot,
            runner,
            std::slice::from_ref(&fallback),
        );
        assert!(
            shared && matches!(b, Backend::Unavailable(_)),
            "expected shared Unavailable for euid={} slot={slot:?} runner={runner:?}, got {b:?}",
            creds.euid
        );
        assert!(!fallback.exists());
    }

    // Valid coordinator socket resolves to Backend::Socket across dynamic and host UIDs.
    let run_dir = tmp.path().join("run-ok");
    fs::create_dir(&run_dir).unwrap();
    burrow_test::permissions(&run_dir, 0o755);
    let sock = run_dir.join("reserve.sock");
    let _listener = UnixListener::bind(&sock).unwrap();
    for (creds, slot, runner) in [
        (&creds_dyn1, None, None),
        (&creds_user, Some(OsStr::new("1")), None),
        (&creds_user, None, Some(OsStr::new("self-hosted"))),
    ] {
        let (b, shared) =
            resolve_machine_backend(&sock, creds, slot, runner, std::slice::from_ref(&fallback));
        assert!(
            shared && matches!(b, Backend::Socket(ref p) if p == &sock),
            "{b:?}"
        );
    }

    // Regular non-socket file or world-writable socket parent fails closed without fallback.
    let fake_sock = tmp.path().join("regular-not-sock");
    fs::write(&fake_sock, b"not-a-socket").unwrap();
    let (b, shared) = resolve_machine_backend(
        &fake_sock,
        &creds_user,
        None,
        None,
        std::slice::from_ref(&fallback),
    );
    assert!(shared && matches!(b, Backend::Unavailable(_)), "{b:?}");
    assert!(!fallback.exists());

    // Dedicated single-user host (e.g. github-hosted) uses private fallback.
    let (dedicated, shared) = resolve_machine_backend(
        &absent_socket,
        &creds_user,
        None,
        Some(OsStr::new("github-hosted")),
        std::slice::from_ref(&fallback),
    );
    assert!(
        !shared && matches!(dedicated, Backend::Dir(ref p) if p == &fallback),
        "{dedicated:?}"
    );
}

#[test]
fn resolve_backend_ignores_state_overrides_in_shared_and_dynamic_contexts() {
    use std::ffi::OsStr;
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run-ok");
    fs::create_dir(&run_dir).unwrap();
    burrow_test::permissions(&run_dir, 0o755);
    let default_sock = run_dir.join("reserve.sock");
    let _default_listener = UnixListener::bind(&default_sock).unwrap();

    let override_sock = tmp.path().join("custom.sock");
    let override_dir = tmp.path().join("job-local-state");
    let runner_temp = tmp.path().join("runner-temp");
    let fallback = tmp.path().join("fallback");
    let creds_dyn = ProcessCreds {
        euid: 61_200,
        egid: 61_200,
        groups: vec![61_200],
    };
    let creds_user = current_creds().unwrap();

    let mk_env = |heavy_slot, runner_env, allow_test_mock, mock_mem| ResolveEnv {
        heavy_slot,
        runner_env,
        eval_socket: Some(override_sock.as_os_str()),
        eval_state_dir: Some(override_dir.as_os_str()),
        allow_test_mock,
        mock_mem,
        runner_temp: Some(runner_temp.as_os_str()),
        stand_in: None,
    };

    // 1. Valid default coordinator socket wins over overrides in shared & dynamic contexts.
    for (creds, slot, runner) in [
        (&creds_dyn, None, None),
        (&creds_user, Some(OsStr::new("1")), None),
        (&creds_user, None, Some(OsStr::new("self-hosted"))),
    ] {
        let (backend, shared) = resolve_backend_with(
            &default_sock,
            Some(creds),
            &mk_env(slot, runner, true, true),
            std::slice::from_ref(&fallback),
        );
        assert!(
            shared && matches!(backend, Backend::Socket(ref p) if p == &default_sock),
            "expected default coordinator socket, got {backend:?}"
        );
    }

    // 2. With default socket absent: fail closed despite state overrides or mock memory env in release mode.
    let absent_sock = tmp.path().join("absent/reserve.sock");
    let (backend, shared) = resolve_backend_with(
        &absent_sock,
        Some(&creds_dyn),
        &mk_env(None, None, true, true),
        std::slice::from_ref(&fallback),
    );
    assert!(
        shared && matches!(backend, Backend::Unavailable(_)),
        "{backend:?}"
    );

    for (creds, slot, runner) in [
        (&creds_dyn, None, None),
        (&creds_user, Some(OsStr::new("1")), None),
        (&creds_user, None, Some(OsStr::new("self-hosted"))),
    ] {
        let (backend, shared) = resolve_backend_with(
            &absent_sock,
            Some(creds),
            &mk_env(slot, runner, false, true),
            std::slice::from_ref(&fallback),
        );
        assert!(
            shared && matches!(backend, Backend::Unavailable(_)),
            "{backend:?}"
        );
    }

    let (backend, shared) = resolve_backend_with(
        &absent_sock,
        None,
        &mk_env(None, None, false, false),
        std::slice::from_ref(&fallback),
    );
    assert!(
        shared && matches!(backend, Backend::Unavailable(_)),
        "{backend:?}"
    );
}

#[test]
fn resolve_backend_honors_state_overrides_outside_shared_contexts() {
    let tmp = tempfile::tempdir().unwrap();
    let absent_sock = tmp.path().join("absent/reserve.sock");
    let override_sock = tmp.path().join("custom.sock");
    let override_dir = tmp.path().join("local-state");
    let fallback = tmp.path().join("fallback");
    let creds_user = current_creds().unwrap();

    let env_dir_only = ResolveEnv {
        heavy_slot: None,
        runner_env: None,
        eval_socket: None,
        eval_state_dir: Some(override_dir.as_os_str()),
        allow_test_mock: false,
        mock_mem: false,
        runner_temp: None,
        stand_in: None,
    };
    let (backend, shared) = resolve_backend_with(
        &absent_sock,
        Some(&creds_user),
        &env_dir_only,
        std::slice::from_ref(&fallback),
    );
    assert!(
        shared && matches!(backend, Backend::Dir(ref p) if p == &override_dir),
        "{backend:?}"
    );

    let env_sock_only = ResolveEnv {
        heavy_slot: None,
        runner_env: None,
        eval_socket: Some(override_sock.as_os_str()),
        eval_state_dir: None,
        allow_test_mock: false,
        mock_mem: false,
        runner_temp: None,
        stand_in: None,
    };
    let (backend, shared) = resolve_backend_with(
        &absent_sock,
        Some(&creds_user),
        &env_sock_only,
        std::slice::from_ref(&fallback),
    );
    assert!(
        shared && matches!(backend, Backend::Socket(ref p) if p == &override_sock),
        "{backend:?}"
    );
}
