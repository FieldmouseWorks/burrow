use super::peaks::PEAK_WINDOW;
use super::*;
use dir::{
    ProcessCreds, ResolveEnv, check_dir_policy, parse_proc_status_creds, resolve_backend_with,
    resolve_machine_backend,
};
use std::fs::OpenOptions;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

const G: i128 = 1 << 30;
const M: i128 = 1 << 20;

#[test]
fn durable_write_replaces_atomically_and_leaves_no_staging() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("peaks.json");
    durable_write(&target, b"first").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"first");
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o600
    );
    durable_write(&target, b"second").unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"second");
    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["peaks.json"]);

    let shared_dir = dir.path().join("shared");
    fs::create_dir(&shared_dir).unwrap();
    burrow_test::permissions(&shared_dir, 0o770);
    let shared_target = shared_dir.join("leases.json");
    durable_write(&shared_target, b"{}").unwrap();
    assert_eq!(
        fs::metadata(&shared_target).unwrap().permissions().mode() & 0o777,
        0o660
    );
}

#[test]
fn dead_pid_leases_are_pruned_on_next_read() {
    let dir = tempfile::tempdir().unwrap();
    let leases_path = dir.path().join("leases.json");
    let stale = LeaseFile {
        leases: vec![LeaseRecord {
            id: "dead-1".into(),
            owner_pid: u32::MAX / 2,
            owner_start: 12345,
            owner_uid: current_creds().map(|c| c.euid),
            key: "k".into(),
            expected: 8 * G,
            actual: 0,
            created_ms: now_ms(),
            observed_peak: 0,
            peak_recorded: false,
        }],
    };
    durable_write(&leases_path, &serde_json::to_vec(&stale).unwrap()).unwrap();
    let pool = Pool::in_dir(dir.path().to_path_buf(), "k".into());
    pool.record_peak(6 * G);
    let g = pool
        .try_acquire(&Admit {
            room: &|| Ok(10 * G),
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 4,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(60),
        })
        .unwrap();
    assert!(g.is_some());
    drop(g);
    let after: LeaseFile = read_json_file(&leases_path).unwrap();
    assert!(after.leases.is_empty(), "{after:?}");
}

#[test]
fn dir_policy_accepts_controlled_owners_and_rejects_untrusted_or_world_writable() {
    let status = "\
Name:\tburrow-flake-check
Uid:\t1000\t1000\t1000\t1000
Gid:\t100\t100\t100\t100
Groups:\t100 997 998
";
    let creds = parse_proc_status_creds(status).unwrap();
    assert_eq!(
        creds,
        ProcessCreds {
            euid: 1000,
            egid: 100,
            groups: vec![100, 997, 998],
        }
    );
    assert_eq!(
        check_dir_policy(1000, 100, 0o700, true, &creds).unwrap(),
        dir::DirInfo {
            gid: 100,
            group_shared: false,
        }
    );
    assert_eq!(
        check_dir_policy(0, 997, 0o2770, true, &creds).unwrap(),
        dir::DirInfo {
            gid: 997,
            group_shared: true,
        }
    );
    for (owner, gid, mode, is_dir) in [
        (0, 999, 0o2770, true),
        (2000, 100, 0o770, true),
        (1000, 100, 0o777, true),
        (0, 997, 0o1777, true),
        (1000, 100, 0o700, false),
    ] {
        let err = check_dir_policy(owner, gid, mode, is_dir, &creds).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::PermissionDenied,
            "owner={owner} gid={gid} mode={mode:#o} is_dir={is_dir}"
        );
    }
}

#[test]
fn refuses_world_writable_and_symlink_state_dirs() {
    let root = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);
    let room = || Ok(16 * G);
    let req = Admit {
        room: &room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 2,
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_millis(80),
    };

    let fresh = root.path().join("fresh/state");
    let fresh_pool = Pool::in_dir(fresh.clone(), "k".into());
    let guard = fresh_pool.try_acquire(&req).unwrap().unwrap();
    assert_eq!(fs::symlink_metadata(&fresh).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::symlink_metadata(fresh.join(".lock")).unwrap().mode() & 0o777,
        0o600
    );
    drop(guard);

    for mode in [0o777, 0o1777] {
        let bad = root.path().join(format!("bad-{mode:o}"));
        fs::create_dir(&bad).unwrap();
        burrow_test::permissions(&bad, mode);
        let pool = Pool::in_dir(bad, "k".into());
        assert_eq!(
            pool.try_acquire(&req).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            pool.acquire_blocking(|| Ok(16 * G), 2 * G, &stop, Duration::from_millis(80))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let guarded_err = pool
            .try_acquire_guarded(|| Ok(16 * G), 2 * G, "bulk eval")
            .unwrap_err();
        assert!(
            guarded_err.contains("reserve") && guarded_err.contains("unavailable"),
            "{guarded_err}"
        );
    }

    let target = root.path().join("real");
    fs::create_dir(&target).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let sym_pool = Pool::in_dir(link, "k".into());
    assert_eq!(
        sym_pool.try_acquire(&req).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        sym_pool
            .acquire_blocking(|| Ok(16 * G), 2 * G, &stop, Duration::from_millis(80))
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(
        sym_pool
            .try_acquire_guarded(|| Ok(16 * G), 2 * G, "bulk eval")
            .is_err()
    );
}

#[test]
fn lock_timeout_and_write_failure_fail_closed_across_pools() {
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join(".lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    burrow_test::permissions(&lock_path, 0o600);
    lock.try_lock().unwrap();

    let p1 = Pool::in_dir(dir.path().to_path_buf(), "k1".into());
    let p2 = Pool::in_dir(dir.path().to_path_buf(), "k2".into());
    let stop = AtomicBool::new(false);
    let room = || Ok(16 * G);
    let req = Admit {
        room: &room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 2,
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_millis(80),
    };
    for pool in [&p1, &p2] {
        assert_eq!(
            pool.try_acquire(&req).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            pool.acquire_blocking(|| Ok(16 * G), 2 * G, &stop, Duration::from_millis(80))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let msg = pool
            .try_acquire_guarded(|| Ok(16 * G), 2 * G, "bulk eval")
            .unwrap_err();
        assert!(
            msg.contains("timed out") || msg.contains("unavailable"),
            "{msg}"
        );
    }
    drop(lock);

    let broken = tempfile::tempdir().unwrap();
    fs::create_dir_all(broken.path().join("leases.json/nested")).unwrap();
    let broken_pool = Pool::in_dir(broken.path().to_path_buf(), "k".into());
    assert!(broken_pool.try_acquire(&req).is_err());
    assert!(
        broken_pool
            .acquire_blocking(|| Ok(16 * G), 2 * G, &stop, Duration::from_millis(80))
            .is_err()
    );
    assert!(
        broken_pool
            .try_acquire_guarded(|| Ok(16 * G), 2 * G, "bulk eval")
            .is_err()
    );
}

#[test]
fn update_actual_skips_small_positive_and_negative_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let leases_path = dir.path().join("leases.json");
    let pool = Pool::in_dir(dir.path().to_path_buf(), "k".into());
    let guard = pool
        .try_acquire(&Admit {
            room: &|| Ok(16 * G),
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();

    // Small increase (+10 MiB) stays under ACTUAL_UPDATE_STEP: no rewrite.
    guard.update_actual(10 * M);
    let after_small_inc: LeaseFile = read_json_file(&leases_path).unwrap();
    assert_eq!(after_small_inc.leases[0].actual, 0);

    // Increase >= ACTUAL_UPDATE_STEP (+64 MiB) persists to leases.json.
    guard.update_actual(64 * M);
    let after_step: LeaseFile = read_json_file(&leases_path).unwrap();
    assert_eq!(after_step.leases[0].actual, 64 * M);

    // Small decrease (-10 MiB to 54 MiB) also skips rewrite.
    guard.update_actual(54 * M);
    let after_small_dec: LeaseFile = read_json_file(&leases_path).unwrap();
    assert_eq!(after_small_dec.leases[0].actual, 64 * M);

    drop(guard);
}

#[test]
fn try_acquire_retry_waits_for_other_pool_capacity_and_fails_closed_on_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let pool_a = Pool::in_dir(dir.path().to_path_buf(), "gate-a:apart".into());
    let pool_b = Pool::in_dir(dir.path().to_path_buf(), "gate-b:apart".into());
    pool_b.record_peak(6 * G);

    let room = || Ok(10 * G);
    let holder_b = pool_b
        .try_acquire(&Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();

    // With 6G reserved by Pool B on a 10G host and 2G headroom, a 4G retry
    // from Pool A does not fit (10 - 6 - 4 = 0 < 2): waits instead of
    // starting blind, and fails closed at max_wait.
    assert!(
        pool_a
            .try_acquire_retry(&Admit {
                room: &room,
                headroom: 2 * G,
                busy_local: 0,
                side_cap: 1,
                wait_elapsed: Duration::ZERO,
                max_wait: Duration::from_secs(5),
            })
            .unwrap()
            .is_none()
    );
    let err = pool_a
        .try_acquire_retry(&Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::from_secs(5),
            max_wait: Duration::from_secs(5),
        })
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);

    // Once Pool B releases its lease, the retry acquires capacity cleanly.
    drop(holder_b);
    let admitted = pool_a
        .try_acquire_retry(&Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap();
    assert!(admitted.is_some());
}

#[test]
fn watch_floor_scales_above_oomd_threshold_on_large_hosts() {
    assert_eq!(watch_floor(None, false), 2 * G);
    assert_eq!(watch_floor(Some(16 * G), false), 2 * G);
    assert_eq!(watch_floor(Some(30 * G), false), 3 * G);
    assert_eq!(watch_floor(Some(62 * G), false), 6 * G);
    let shared_62 = watch_floor(Some(62 * G), true);
    assert!((6 * G..=8 * G).contains(&shared_62), "{shared_62}");
}

#[test]
fn stat_parser_handles_spaces_in_comm_and_rejects_zombies() {
    let alive = "1234 (nix (eval) 1) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 20";
    assert_eq!(parse_stat_start_ticks(alive), Some(987_654));
    let zombie = "1234 (nix eval) Z 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 20";
    assert_eq!(parse_stat_start_ticks(zombie), None);
}

#[test]
fn peaks_learn_recent_max_with_reserve_floor_and_window() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(dir.path().to_path_buf(), "repo:test:apart".into());
    assert_eq!(pool.expected(), None);
    pool.record_peak(2 * G);
    assert_eq!(pool.expected(), Some(RESERVE));
    pool.record_peak(7 * G);
    assert_eq!(pool.expected(), Some(7 * G));
    for _ in 0..PEAK_WINDOW {
        pool.record_peak(5 * G);
    }
    assert_eq!(pool.expected(), Some(5 * G));
}

#[test]
fn read_tree_rss_includes_self_and_children() {
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 2; true"])
        .spawn()
        .unwrap();
    let sh_pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut children = Vec::new();
    while Instant::now() < deadline {
        children.clear();
        push_task_children(sh_pid, &HashSet::new(), &mut children, 16);
        if !children.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !children.is_empty(),
        "expected forked sleep child under {sh_pid}"
    );
    let self_only = read_rss_bytes(sh_pid);
    let tree = read_tree_rss_bytes(sh_pid);
    let _ = child.kill();
    let _ = child.wait();
    assert!(self_only > 0, "self_only={self_only}");
    assert!(tree > self_only, "tree={tree} self_only={self_only}");
}

#[test]
fn try_acquire_fails_closed_at_max_wait_for_warmed_and_unseen_keys() {
    let dir = tempfile::tempdir().unwrap();
    let pool_warmed = Pool::in_dir(dir.path().to_path_buf(), "warmed:apart".into());
    let pool_unseen = Pool::in_dir(dir.path().to_path_buf(), "unseen:apart".into());
    let blocker = Pool::in_dir(dir.path().to_path_buf(), "blocker:apart".into());
    pool_warmed.record_peak(4 * G);
    blocker.record_peak(6 * G);

    let room = || Ok(10 * G);
    let _held = blocker
        .try_acquire(&Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();

    let unknown = || Err("unknown".to_owned());
    for pool in [&pool_warmed, &pool_unseen] {
        for r in [
            &room as &dyn Fn() -> Result<i128, String>,
            &unknown as &dyn Fn() -> Result<i128, String>,
        ] {
            assert!(
                pool.try_acquire(&Admit {
                    room: r,
                    headroom: 2 * G,
                    busy_local: 0,
                    side_cap: 2,
                    wait_elapsed: Duration::ZERO,
                    max_wait: Duration::from_secs(5),
                })
                .unwrap()
                .is_none()
            );
            let err = pool
                .try_acquire(&Admit {
                    room: r,
                    headroom: 2 * G,
                    busy_local: 0,
                    side_cap: 2,
                    wait_elapsed: Duration::from_secs(5),
                    max_wait: Duration::from_secs(5),
                })
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        }
    }
}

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

#[test]
fn shared_pool_enforces_headroom_on_first_lease_while_dedicated_pool_allows_solo() {
    let dir = tempfile::tempdir().unwrap();
    let warm = Pool::in_dir(dir.path().to_path_buf(), "warm:apart".into());
    let unseen = Pool::in_dir(dir.path().to_path_buf(), "unseen:apart".into());
    warm.record_peak(4 * G);

    fn admit(room: &dyn Fn() -> Result<i128, String>, elapsed: Duration) -> Admit<'_> {
        Admit {
            room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: elapsed,
            max_wait: Duration::from_secs(5),
        }
    }
    let short = || Ok(5 * G);
    let unknown = || Err("unknown".to_owned());
    assert!(
        warm.try_acquire_guarded(|| Ok(5 * G), 2 * G, "bulk eval")
            .is_err()
    );
    for r in [
        &short as &dyn Fn() -> Result<i128, String>,
        &unknown as &dyn Fn() -> Result<i128, String>,
    ] {
        for pool in [&warm, &unseen] {
            assert!(
                pool.try_acquire(&admit(r, Duration::ZERO))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                pool.try_acquire(&admit(r, Duration::from_secs(5)))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
        }
        assert!(
            warm.try_acquire_retry(&admit(r, Duration::ZERO))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            warm.try_acquire_retry(&admit(r, Duration::from_secs(5)))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }

    let dedicated = Pool::ephemeral("solo:apart".into());
    let tight = || Ok(3 * G);
    for r in [
        &tight as &dyn Fn() -> Result<i128, String>,
        &unknown as &dyn Fn() -> Result<i128, String>,
    ] {
        assert!(
            dedicated
                .try_acquire(&admit(r, Duration::ZERO))
                .unwrap()
                .is_some()
        );
        assert!(
            dedicated
                .try_acquire_retry(&admit(r, Duration::ZERO))
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn cold_key_probes_serialize_across_independent_pools_until_peak_learned() {
    fn req(room: &dyn Fn() -> Result<i128, String>, elapsed: Duration) -> Admit<'_> {
        Admit {
            room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: elapsed,
            max_wait: Duration::from_secs(5),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let gate1 = Pool::in_dir(dir.path().to_path_buf(), "repo:cold:apart".into());
    let gate2 = Pool::in_dir(dir.path().to_path_buf(), "repo:cold:apart".into());
    let other = Pool::in_dir(dir.path().to_path_buf(), "repo:other:apart".into());

    let roomy = || Ok(32 * G);
    let lease1 = gate1
        .try_acquire(&req(&roomy, Duration::ZERO))
        .unwrap()
        .unwrap();
    assert!(
        gate2
            .try_acquire(&req(&roomy, Duration::ZERO))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        gate2
            .try_acquire(&req(&roomy, Duration::from_secs(5)))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    assert!(
        gate2
            .try_acquire_retry(&req(&roomy, Duration::ZERO))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        gate2
            .try_acquire_retry(&req(&roomy, Duration::from_secs(5)))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    drop(
        other
            .try_acquire(&req(&roomy, Duration::ZERO))
            .unwrap()
            .unwrap(),
    );

    lease1.record_peak(6 * G);
    let tight = || Ok(10 * G);
    assert!(
        gate2
            .try_acquire(&req(&tight, Duration::ZERO))
            .unwrap()
            .is_none()
    );
    assert!(
        gate2
            .try_acquire(&req(&roomy, Duration::ZERO))
            .unwrap()
            .is_some()
    );
}

#[test]
fn live_owner_lease_survives_past_max_age_while_legacy_and_hidepid_age_out() {
    let pid = std::process::id();
    let start = process_start_ticks(pid).unwrap();
    let my_uid = current_creds().map(|c| c.euid);
    let now = now_ms();
    let expired = now.saturating_sub(MAX_LEASE_AGE_MS + 60_000);
    let rec = |owner_pid, owner_start, owner_uid, created_ms| LeaseRecord {
        id: "l1".into(),
        owner_pid,
        owner_start,
        owner_uid,
        key: "k".into(),
        expected: 6 * G,
        actual: 0,
        created_ms,
        observed_peak: 0,
        peak_recorded: false,
    };

    let live_old = rec(pid, start, my_uid, expired);
    assert!(lease_alive(&live_old, my_uid, false, now));
    assert!(lease_alive(&live_old, my_uid, true, now));
    assert!(!lease_alive(
        &rec(pid, start.wrapping_add(1), my_uid, now),
        my_uid,
        false,
        now
    ));

    assert!(lease_alive(&rec(pid, 0, my_uid, now), my_uid, false, now));
    assert!(!lease_alive(
        &rec(pid, 0, my_uid, expired),
        my_uid,
        false,
        now
    ));

    let other_uid = my_uid.map(|u| u.saturating_add(1));
    assert!(lease_alive(
        &rec(u32::MAX / 2, 123, other_uid, now),
        my_uid,
        true,
        now
    ));
    assert!(!lease_alive(
        &rec(u32::MAX / 2, 123, other_uid, expired),
        my_uid,
        true,
        now
    ));

    let dir = tempfile::tempdir().unwrap();
    let leases_path = dir.path().join("leases.json");
    durable_write(
        &leases_path,
        &serde_json::to_vec(&LeaseFile {
            leases: vec![live_old],
        })
        .unwrap(),
    )
    .unwrap();
    let p2 = Pool::in_dir(dir.path().to_path_buf(), "other".into());
    assert!(
        p2.try_acquire(&Admit {
            room: &|| Ok(10 * G),
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(60),
        })
        .unwrap()
        .is_none()
    );
    let kept: LeaseFile = read_json_file(&leases_path).unwrap();
    assert_eq!(kept.leases.len(), 1);
}

#[test]
fn worktree_and_main_checkout_share_repo_common_root() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let repo_sub = repo.join("crates/sub");
    let repo_git = repo.join(".git");
    let wt = dir.path().join("wt");
    let wt_sub = wt.join("crates/sub");
    let wt_gitdir = repo_git.join("worktrees/wt");
    let wt_rel = dir.path().join("wt_rel");
    let wt_rel_gitdir = repo_git.join("worktrees/wt_rel");
    let other = dir.path().join("other");

    fs::create_dir_all(&repo_sub).unwrap();
    fs::create_dir_all(&wt_gitdir).unwrap();
    fs::create_dir_all(&wt_sub).unwrap();
    fs::create_dir_all(&wt_rel_gitdir).unwrap();
    fs::create_dir_all(&wt_rel).unwrap();
    fs::create_dir_all(other.join(".git")).unwrap();

    fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", wt_gitdir.display()),
    )
    .unwrap();
    fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    fs::write(
        wt_rel.join(".git"),
        "gitdir: ../repo/.git/worktrees/wt_rel\n",
    )
    .unwrap();
    fs::write(wt_rel_gitdir.join("commondir"), "../..\n").unwrap();

    let expected = repo_git.canonicalize().unwrap();
    assert_eq!(repo_common_root(&repo).unwrap(), expected);
    assert_eq!(repo_common_root(&repo_sub).unwrap(), expected);
    assert_eq!(repo_common_root(&wt).unwrap(), expected);
    assert_eq!(repo_common_root(&wt_sub).unwrap(), expected);
    assert_eq!(repo_common_root(&wt_rel).unwrap(), expected);
    assert_ne!(repo_common_root(&other).unwrap(), expected);
}

#[test]
fn try_acquire_variants_sample_room_after_acquiring_reservation_lock() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(dir.path().to_path_buf(), "toctou:apart".into());
    pool.record_peak(6 * G);
    let mut active = Vec::new();
    for busy in 0..4 {
        active.push(
            pool.try_acquire(&Admit {
                room: &|| Ok(30 * G),
                headroom: 3 * G,
                busy_local: busy,
                side_cap: 8,
                wait_elapsed: Duration::ZERO,
                max_wait: Duration::from_secs(5),
            })
            .unwrap()
            .unwrap(),
        );
    }

    let lock_path = dir.path().join(".lock");
    let leases_path = dir.path().join("leases.json");
    let run_case = |mode: &'static str| {
        // Reset all leases to actual = 0 before holding the lock.
        let mut leases: LeaseFile = read_json_file(&leases_path).unwrap();
        for l in &mut leases.leases {
            l.actual = 0;
        }
        durable_write(&leases_path, &serde_json::to_vec(&leases).unwrap()).unwrap();

        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock.try_lock().unwrap();

        let room = Arc::new(Mutex::new(30 * G));
        let sampled_before_unlock = Arc::new(AtomicBool::new(false));
        let room_r = room.clone();
        let sampled_r = sampled_before_unlock.clone();
        let pool_w = pool.clone();

        let handle = std::thread::spawn(move || {
            let read_room = || {
                sampled_r.store(true, Ordering::SeqCst);
                Ok(*room_r.lock().unwrap())
            };
            match mode {
                "try_acquire" => pool_w
                    .try_acquire(&Admit {
                        room: &read_room,
                        headroom: 3 * G,
                        busy_local: 0,
                        side_cap: 8,
                        wait_elapsed: Duration::ZERO,
                        max_wait: Duration::from_secs(5),
                    })
                    .unwrap()
                    .is_some(),
                "try_acquire_retry" => pool_w
                    .try_acquire_retry(&Admit {
                        room: &read_room,
                        headroom: 3 * G,
                        busy_local: 0,
                        side_cap: 8,
                        wait_elapsed: Duration::ZERO,
                        max_wait: Duration::from_secs(5),
                    })
                    .unwrap()
                    .is_some(),
                "try_acquire_guarded" => {
                    pool_w.try_acquire_guarded(read_room, 3 * G, "bulk").is_ok()
                }
                _ => unreachable!(),
            }
        });

        std::thread::sleep(Duration::from_millis(60));
        assert!(
            !sampled_before_unlock.load(Ordering::SeqCst),
            "{mode} sampled room before acquiring the reservation lock"
        );

        for l in &mut leases.leases {
            l.actual = 6 * G;
        }
        durable_write(&leases_path, &serde_json::to_vec(&leases).unwrap()).unwrap();
        *room.lock().unwrap() = 6 * G;
        drop(lock);

        assert!(
            !handle.join().unwrap(),
            "{mode} over-admitted a 5th 6G lease using stale pre-lock room"
        );
    };

    for mode in ["try_acquire", "try_acquire_retry", "try_acquire_guarded"] {
        run_case(mode);
    }
    drop(active);
}
