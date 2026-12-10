use super::super::peaks::{DYNAMIC_PEAK_COALESCE_MS, MAX_PEAK_KEYS_PER_DYNAMIC_UID, PEAK_WINDOW};
use super::super::server::{
    EvalCommitments, serve_with_stop, socket_commitments, validate_socket_path,
};
use super::*;
use crate::eval_reserve::{Admit, Pool};
use std::fs;
use std::sync::{Arc, atomic::AtomicBool};
use std::thread;

const G: i128 = 1 << 30;

struct RunningDaemon {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn start_daemon(socket: PathBuf, state_dir: PathBuf, config: DaemonConfig) -> RunningDaemon {
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let ready_bg = ready.clone();
    let sock_bg = socket.clone();
    let handle = thread::spawn(move || {
        serve_with_stop(
            &sock_bg,
            &state_dir,
            config,
            Some(&stop_bg),
            Some(&ready_bg),
        )
        .unwrap();
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if ready.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.load(Ordering::Acquire), "daemon socket ready");
    assert!(validate_socket_path(&socket).is_ok(), "daemon socket valid");
    RunningDaemon {
        stop,
        handle: Some(handle),
    }
}

fn try_req(key: &str, headroom: i128, room: Option<i128>) -> Request {
    Request::TryAcquire {
        key: key.to_owned(),
        headroom,
        busy_local: 0,
        side_cap: 1,
        wait_elapsed_ms: 0,
        max_wait_ms: 5000,
        room,
    }
}

fn acquire_ok(daemon: &mut DaemonState, peer: PeerCred, key: &str) -> String {
    match daemon.handle(peer, try_req(key, 2 * G, Some(64 * G))) {
        Response::Acquired { id } => id,
        other => panic!("expected Acquired for {key}, got {other:?}"),
    }
}

#[test]
fn socket_daemon_coordinates_multiple_pools_and_persists_peaks_across_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("run/reserve.sock");
    let state = tmp.path().join("state");
    let cfg = DaemonConfig {
        trust_client_room: true,
        ..DaemonConfig::default()
    };
    let daemon = start_daemon(sock.clone(), state.clone(), cfg.clone());

    let pool_a = Pool::at_socket(sock.clone(), "repo:a:apart".into());
    let pool_b = Pool::at_socket(sock.clone(), "repo:b:apart".into());

    // Learn 6G peak via active lease on pool_b.
    let room = || Ok(10 * G);
    let req = Admit {
        room: &room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 2,
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_secs(5),
    };
    let lb = pool_b.try_acquire(&req).unwrap().unwrap();
    lb.record_peak(6 * G);
    drop(lb);
    assert_eq!(pool_b.expected(), Some(6 * G));

    // Restart daemon and verify peaks survived in 0700 state dir.
    drop(daemon);
    let _daemon2 = start_daemon(sock.clone(), state.clone(), cfg);
    assert_eq!(pool_b.expected(), Some(6 * G));

    let holder_b = pool_b.try_acquire(&req).unwrap().unwrap();
    assert!(!holder_b.has_other_active_leases());
    assert!(pool_a.try_acquire(&req).unwrap().is_none());

    let guard_err = pool_a
        .try_acquire_guarded(|| Ok(10 * G), 2 * G, "bulk eval")
        .unwrap_err();
    assert!(guard_err.contains("under 4G reserve"), "{guard_err}");

    drop(holder_b);
    let holder_a = pool_a.try_acquire_retry(&req).unwrap().unwrap();
    assert!(!holder_a.has_other_active_leases());
    drop(holder_a);
}

#[test]
fn socket_daemon_enforces_owner_isolation_rss_clamp_and_spoof_rejection() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 16777216 kB\nMemAvailable: 10485760 kB\n",
    )
    .unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo.clone()),
            proc_root: None,
        },
    )
    .unwrap();

    let alice = PeerCred {
        pid: std::process::id(),
        uid: 61_200,
    };
    let host = PeerCred {
        pid: std::process::id(),
        uid: 1000,
    };
    let host_lease = acquire_ok(&mut daemon, host, "bob:apart");

    fs::write(
        &meminfo,
        "MemTotal: 16777216 kB\nMemAvailable: 7340032 kB\n",
    )
    .unwrap();
    assert!(matches!(
        daemon.handle(alice, try_req("alice:apart", 0, Some(128 * G))),
        Response::Wait
    ));
    for req in [
        Request::Release {
            id: host_lease.clone(),
        },
        Request::UpdateActual {
            id: host_lease.clone(),
            held: 10 * G,
        },
    ] {
        assert!(matches!(
            daemon.handle(alice, req),
            Response::Error { ref kind, .. } if kind == "permission_denied"
        ));
    }
    assert!(matches!(
        daemon.handle(host, Request::Release { id: host_lease }),
        Response::Ok
    ));

    fs::write(
        &meminfo,
        "MemTotal: 16777216 kB\nMemAvailable: 16777216 kB\n",
    )
    .unwrap();
    let alice_lease = acquire_ok(&mut daemon, alice, "alice:apart");
    assert!(matches!(
        daemon.handle(
            alice,
            Request::UpdateActual {
                id: alice_lease.clone(),
                held: 100 * G
            }
        ),
        Response::Ok
    ));
    let actual = daemon.leases.leases[0].actual;
    assert!(
        actual > 0 && actual < G,
        "expected clamped RSS, got {actual}"
    );
    assert!(matches!(
        daemon.handle(alice, Request::Release { id: alice_lease }),
        Response::Ok
    ));
}

#[test]
fn socket_daemon_enforces_record_peak_validation_and_caps() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 2147483648 kB\nMemAvailable: 2147483648 kB\n",
    )
    .unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo.clone()),
            proc_root: None,
        },
    )
    .unwrap();

    let alice = PeerCred {
        pid: std::process::id(),
        uid: 61_200,
    };
    let host = PeerCred {
        pid: std::process::id(),
        uid: 1000,
    };
    let alice_lease = acquire_ok(&mut daemon, alice, "alice:apart");
    assert!(matches!(
        daemon.handle(alice, Request::RecordPeak { key: "poison:apart".into(), lease_id: None, peak: 64 * G }),
        Response::Error { ref kind, .. } if kind == "permission_denied"
    ));
    fs::write(
        &meminfo,
        "MemTotal: 16777216 kB\nMemAvailable: 16777216 kB\n",
    )
    .unwrap();
    assert!(matches!(
        daemon.handle(
            alice,
            Request::RecordPeak {
                key: "alice:apart".into(),
                lease_id: Some(alice_lease.clone()),
                peak: 900 * G
            }
        ),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.expected("alice:apart", RESERVE), Some(RESERVE));
    assert!(matches!(
        daemon.handle(
            host,
            Request::RecordPeak {
                key: "host:apart".into(),
                lease_id: None,
                peak: 900 * G
            }
        ),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.expected("host:apart", RESERVE), Some(16 * G));
    assert!(matches!(
        daemon.handle(alice, Request::RecordPeak { key: "alice:apart".into(), lease_id: Some(alice_lease.clone()), peak: 8 * G }),
        Response::Error { ref kind, .. } if kind == "permission_denied"
    ));
    assert!(matches!(
        daemon.handle(alice, Request::Expected { key: "bad key\nwith space".into() }),
        Response::Error { ref kind, .. } if kind == "invalid_input"
    ));
    assert!(matches!(
        daemon.handle(alice, Request::Release { id: alice_lease }),
        Response::Ok
    ));

    let uid_capped = PeerCred {
        pid: std::process::id(),
        uid: 2000,
    };
    fs::write(
        &meminfo,
        "MemTotal: 2147483648 kB\nMemAvailable: 2147483648 kB\n",
    )
    .unwrap();
    for i in 0..MAX_LEASES_PER_UID {
        assert!(matches!(
            daemon.handle(
                uid_capped,
                try_req(&format!("cap:{i}"), 2 * G, Some(2048 * G))
            ),
            Response::Acquired { .. }
        ));
    }
    assert!(matches!(
        daemon.handle(uid_capped, try_req("cap:overflow", 2 * G, Some(2048 * G))),
        Response::Error { ref kind, .. } if kind == "permission_denied"
    ));
}

#[test]
fn socket_daemon_enforces_headroom_for_first_lease_on_shared_host() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 16777216 kB\nMemAvailable: 5242880 kB\n",
    )
    .unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo.clone()),
            proc_root: None,
        },
    )
    .unwrap();
    let host = PeerCred {
        pid: std::process::id(),
        uid: 1000,
    };
    assert!(matches!(
        daemon.handle(
            host,
            Request::RecordPeak {
                key: "warm:apart".into(),
                lease_id: None,
                peak: 4 * G
            }
        ),
        Response::Ok
    ));
    let retry_req = |key: &str, elapsed| Request::TryAcquireRetry {
        key: key.to_owned(),
        headroom: 2 * G,
        wait_elapsed_ms: elapsed,
        max_wait_ms: 5000,
        room: Some(16 * G),
    };
    let acq_req = |key: &str, elapsed| {
        let mut r = try_req(key, 2 * G, Some(16 * G));
        if let Request::TryAcquire {
            ref mut wait_elapsed_ms,
            ..
        } = r
        {
            *wait_elapsed_ms = elapsed;
        }
        r
    };
    for check in [0u8, 1] {
        if check == 1 {
            fs::remove_file(&meminfo).unwrap();
        }
        for key in ["cold:apart", "warm:apart"] {
            assert!(matches!(
                daemon.handle(host, acq_req(key, 0)),
                Response::Wait
            ));
            assert!(matches!(
                daemon.handle(host, acq_req(key, 5000)),
                Response::Error { ref kind, .. } if kind == "timed_out"
            ));
        }
        assert!(matches!(
            daemon.handle(host, retry_req("warm:apart", 0)),
            Response::Wait
        ));
        assert!(matches!(
            daemon.handle(host, retry_req("warm:apart", 5000)),
            Response::Error { ref kind, .. } if kind == "timed_out"
        ));
        assert!(matches!(
            daemon.handle(
                host,
                Request::TryAcquireGuarded {
                    key: "whole:whole".into(),
                    headroom: 2 * G,
                    what: "bulk".into(),
                    room: Some(16 * G)
                }
            ),
            Response::Refused { .. }
        ));
    }
    fs::write(
        &meminfo,
        "MemTotal: 16777216 kB\nMemAvailable: 7340032 kB\n",
    )
    .unwrap();
    assert!(matches!(
        daemon.handle(host, acq_req("cold:apart", 0)),
        Response::Acquired { .. }
    ));
}

#[test]
fn socket_daemon_serializes_cold_key_probes_across_clients() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n",
    )
    .unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo),
            proc_root: None,
        },
    )
    .unwrap();
    let alice = PeerCred {
        pid: std::process::id(),
        uid: 61_200,
    };
    let bob = PeerCred {
        pid: std::process::id(),
        uid: 61_201,
    };
    let lease_a = acquire_ok(&mut daemon, alice, "repo:cold:apart");

    assert!(matches!(
        daemon.handle(bob, try_req("repo:cold:apart", 2 * G, Some(32 * G))),
        Response::Wait
    ));
    assert!(matches!(
        daemon.handle(bob, Request::TryAcquire {
            key: "repo:cold:apart".into(), headroom: 2 * G, busy_local: 0, side_cap: 1,
            wait_elapsed_ms: 5000, max_wait_ms: 5000, room: Some(32 * G),
        }),
        Response::Error { ref kind, .. } if kind == "timed_out"
    ));
    assert!(matches!(
        daemon.handle(
            bob,
            Request::TryAcquireRetry {
                key: "repo:cold:apart".into(),
                headroom: 2 * G,
                wait_elapsed_ms: 0,
                max_wait_ms: 5000,
                room: Some(32 * G),
            }
        ),
        Response::Wait
    ));
    assert!(matches!(
        daemon.handle(bob, Request::TryAcquireRetry {
            key: "repo:cold:apart".into(), headroom: 2 * G,
            wait_elapsed_ms: 5000, max_wait_ms: 5000, room: Some(32 * G),
        }),
        Response::Error { ref kind, .. } if kind == "timed_out"
    ));

    assert!(matches!(
        daemon.handle(
            alice,
            Request::RecordPeak {
                key: "repo:cold:apart".into(),
                lease_id: Some(lease_a),
                peak: 4 * G,
            }
        ),
        Response::Ok
    ));
    assert!(matches!(
        daemon.handle(bob, try_req("repo:cold:apart", 2 * G, Some(32 * G))),
        Response::Acquired { .. }
    ));
}

#[test]
fn update_actual_refreshes_lease_age_after_heartbeat_interval() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n",
    )
    .unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo),
            proc_root: None,
        },
    )
    .unwrap();
    let peer = PeerCred {
        pid: std::process::id(),
        uid: 61_205,
    };
    let lease_id = acquire_ok(&mut daemon, peer, "repo:long:apart");
    let backdated = daemon.leases.leases[0]
        .created_ms
        .saturating_sub(HEARTBEAT_INTERVAL_MS + 1000);
    daemon.leases.leases[0].created_ms = backdated;

    assert!(matches!(
        daemon.handle(
            peer,
            Request::UpdateActual {
                id: lease_id,
                held: 0,
            }
        ),
        Response::Ok
    ));
    let refreshed = daemon.leases.leases[0].created_ms;
    assert!(refreshed > backdated);
    let disk: LeaseFile = read_json_file(&state.join("leases.json")).unwrap();
    assert_eq!(disk.leases[0].created_ms, refreshed);
}

#[test]
fn socket_daemon_enforces_caller_cgroup_limit_and_unknown_room_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 67108864 kB\nMemAvailable: 52428800 kB\n",
    )
    .unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo.clone()),
            proc_root: None,
        },
    )
    .unwrap();
    let host = PeerCred {
        pid: std::process::id(),
        uid: 1000,
    };
    assert!(matches!(
        daemon.handle(
            host,
            Request::RecordPeak {
                key: "cg:warm".into(),
                lease_id: None,
                peak: 4 * G,
            }
        ),
        Response::Ok
    ));

    for room in [Some(5 * G), None] {
        assert!(matches!(
            daemon.handle(host, try_req("cg:warm", 2 * G, room)),
            Response::Wait
        ));
        let mut timed = try_req("cg:warm", 2 * G, room);
        if let Request::TryAcquire {
            ref mut wait_elapsed_ms,
            ..
        } = timed
        {
            *wait_elapsed_ms = 5000;
        }
        assert!(matches!(
            daemon.handle(host, timed),
            Response::Error { ref kind, .. } if kind == "timed_out"
        ));
        assert!(matches!(
            daemon.handle(
                host,
                Request::TryAcquireRetry {
                    key: "cg:warm".into(),
                    headroom: 2 * G,
                    wait_elapsed_ms: 0,
                    max_wait_ms: 5000,
                    room,
                }
            ),
            Response::Wait
        ));
        assert!(matches!(
            daemon.handle(
                host,
                Request::TryAcquireGuarded {
                    key: "cg:warm".into(),
                    headroom: 2 * G,
                    what: "bulk".into(),
                    room,
                }
            ),
            Response::Refused { .. }
        ));
    }

    assert!(matches!(
        daemon.handle(host, try_req("cg:warm", 2 * G, Some(9 * G))),
        Response::Acquired { .. }
    ));
    assert!(matches!(
        daemon.handle(host, try_req("cg:warm", 2 * G, Some(9 * G))),
        Response::Wait
    ));

    fs::write(
        &meminfo,
        "MemTotal: 67108864 kB\nMemAvailable: 5242880 kB\n",
    )
    .unwrap();
    assert!(matches!(
        daemon.handle(host, try_req("cg:warm", 2 * G, Some(500 * G))),
        Response::Wait
    ));
}

#[test]
fn socket_commitments_reports_live_unspent_and_fails_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("run/reserve.sock");
    let state = tmp.path().join("state");
    let _daemon = start_daemon(
        sock.clone(),
        state,
        DaemonConfig {
            trust_client_room: true,
            ..DaemonConfig::default()
        },
    );
    assert_eq!(
        socket_commitments(&sock).unwrap(),
        EvalCommitments {
            unspent_bytes: 0,
            active_leases: 0,
        }
    );

    let pool = Pool::at_socket(sock.clone(), "repo:commitments:apart".into());
    let room = || Ok(16 * G);
    let req = Admit {
        room: &room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 1,
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_secs(5),
    };
    let lease = pool.try_acquire(&req).unwrap().unwrap();
    assert_eq!(
        socket_commitments(&sock).unwrap(),
        EvalCommitments {
            unspent_bytes: 4 * G,
            active_leases: 1,
        }
    );

    drop(lease);
    assert_eq!(
        socket_commitments(&sock).unwrap(),
        EvalCommitments {
            unspent_bytes: 0,
            active_leases: 0,
        }
    );

    let missing = tmp.path().join("run/missing.sock");
    assert!(socket_commitments(&missing).is_err());
}

#[test]
fn socket_daemon_scales_reserve_and_floor_on_small_hosts() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    let cap: i128 = 1_000_000 * 1024;
    fs::write(&meminfo, "MemTotal: 1000000 kB\nMemAvailable: 700000 kB\n").unwrap();
    let mut daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo.clone()),
            proc_root: None,
        },
    )
    .unwrap();
    let host = PeerCred {
        pid: std::process::id(),
        uid: 1000,
    };
    let floor = watch_floor(Some(cap), true);
    let id = match daemon.handle(host, try_req("small:one", floor, Some(700_000 * 1024))) {
        Response::Acquired { id } => id,
        other => panic!("expected 1 GiB host admission, got {other:?}"),
    };
    assert!(matches!(
        daemon.handle(host, try_req("small:two", floor, Some(700_000 * 1024))),
        Response::Wait
    ));
    assert!(matches!(
        daemon.handle(
            host,
            Request::RecordPeak {
                key: "small:one".into(),
                lease_id: Some(id.clone()),
                peak: 32 << 20,
            }
        ),
        Response::Ok
    ));
    assert!(matches!(
        daemon.handle(host, Request::Release { id }),
        Response::Ok
    ));
    match daemon.handle(
        host,
        Request::Expected {
            key: "small:one".into(),
        },
    ) {
        Response::Expected { expected: Some(e) } => {
            assert!(e > 0 && e < 300 << 20, "unexpected scaled reserve: {e}");
        }
        other => panic!("expected scaled peak, got {other:?}"),
    }
    let id2 = match daemon.handle(host, try_req("small:one", floor, Some(700_000 * 1024))) {
        Response::Acquired { id } => id,
        other => panic!("expected warm small-host admission, got {other:?}"),
    };
    assert!(matches!(
        daemon.handle(host, Request::Release { id: id2 }),
        Response::Ok
    ));

    fs::write(&meminfo, "MemTotal: 1000000 kB\nMemAvailable: 450000 kB\n").unwrap();
    assert!(matches!(
        daemon.handle(host, try_req("small:one", floor, Some(450_000 * 1024))),
        Response::Wait
    ));
    fs::write(&meminfo, "MemTotal: 1000000 kB\nMemAvailable: 700000 kB\n").unwrap();
    let mut none_timed = try_req("small:one", floor, None);
    if let Request::TryAcquire {
        ref mut wait_elapsed_ms,
        ..
    } = none_timed
    {
        *wait_elapsed_ms = 5000;
    }
    assert!(matches!(
        daemon.handle(host, none_timed),
        Response::Error { ref kind, .. } if kind == "timed_out"
    ));
}

fn open_32g_daemon() -> (tempfile::TempDir, PathBuf, DaemonState) {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    fs::write(
        &meminfo,
        "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n",
    )
    .unwrap();
    let daemon = DaemonState::open(
        &state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo),
            proc_root: None,
        },
    )
    .unwrap();
    (tmp, state, daemon)
}

fn record_dynamic_peak(
    daemon: &mut DaemonState,
    peer: PeerCred,
    key: &str,
    observed: i128,
    req_peak: i128,
) -> Response {
    let lease_id = acquire_ok(daemon, peer, key);
    if observed > 0 {
        daemon
            .leases
            .leases
            .iter_mut()
            .find(|l| l.id == lease_id)
            .unwrap()
            .observed_peak = observed;
    }
    let resp = daemon.handle(
        peer,
        Request::RecordPeak {
            key: key.into(),
            lease_id: Some(lease_id.clone()),
            peak: req_peak,
        },
    );
    assert!(matches!(
        daemon.handle(peer, Request::Release { id: lease_id }),
        Response::Ok
    ));
    resp
}

#[test]
fn socket_daemon_coalesces_dynamic_peak_updates_without_stopping_learning() {
    let (_tmp, state, mut daemon) = open_32g_daemon();
    let alice = PeerCred {
        pid: std::process::id(),
        uid: 61_200,
    };
    let host = PeerCred {
        pid: std::process::id(),
        uid: 1000,
    };

    for _ in 0..15 {
        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "gate:apart", 0, G),
            Response::Ok
        ));
    }
    assert!(matches!(
        record_dynamic_peak(&mut daemon, alice, "gate:apart", 7 * G, 7 * G),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.expected("gate:apart", RESERVE), Some(7 * G));
    assert_eq!(daemon.peaks.peaks["gate:apart"].recent.len(), 1);

    for _ in 0..20 {
        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "gate:apart", 0, G),
            Response::Ok
        ));
    }
    assert_eq!(daemon.peaks.expected("gate:apart", RESERVE), Some(7 * G));
    assert_eq!(daemon.peaks.peaks["gate:apart"].recent.len(), 1);

    assert!(matches!(
        record_dynamic_peak(&mut daemon, alice, "gate:apart", 9 * G, 9 * G),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.expected("gate:apart", RESERVE), Some(9 * G));
    assert_eq!(daemon.peaks.peaks["gate:apart"].recent.len(), 1);
    let disk: PeakFile = read_json_file(&state.join("peaks.json")).unwrap();
    assert_eq!(disk.expected("gate:apart", RESERVE), Some(9 * G));

    let host_peak = Request::RecordPeak {
        key: "shared:apart".into(),
        lease_id: None,
        peak: 10 * G,
    };
    assert!(matches!(daemon.handle(host, host_peak), Response::Ok));
    for _ in 0..(PEAK_WINDOW + 4) {
        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "shared:apart", 0, G),
            Response::Ok
        ));
    }
    assert_eq!(daemon.peaks.expected("shared:apart", RESERVE), Some(10 * G));
    assert_eq!(daemon.peaks.peaks["shared:apart"].recent.len(), 2);

    let expired_step = DYNAMIC_PEAK_COALESCE_MS + 1000;
    daemon
        .dynamic_peaks
        .backdate_window(alice.uid, "shared:apart", expired_step);
    assert!(matches!(
        record_dynamic_peak(&mut daemon, alice, "shared:apart", 0, G),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.peaks["shared:apart"].recent.len(), 3);
    assert_eq!(daemon.peaks.expected("shared:apart", RESERVE), Some(10 * G));

    for _ in 0..PEAK_WINDOW {
        daemon
            .dynamic_peaks
            .backdate_window(alice.uid, "shared:apart", expired_step);
        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "shared:apart", 0, G),
            Response::Ok
        ));
    }
    assert_eq!(daemon.peaks.peaks["shared:apart"].recent.len(), PEAK_WINDOW);
    assert_eq!(
        daemon.peaks.expected("shared:apart", RESERVE),
        Some(RESERVE)
    );
}

#[test]
fn socket_daemon_caps_distinct_dynamic_keys_per_window() {
    let (_tmp, _state, mut daemon) = open_32g_daemon();
    let bob = PeerCred {
        pid: std::process::id(),
        uid: 61_201,
    };
    for i in 0..MAX_PEAK_KEYS_PER_DYNAMIC_UID {
        assert!(matches!(
            record_dynamic_peak(&mut daemon, bob, &format!("dyn:{i}:apart"), 0, G),
            Response::Ok
        ));
    }
    assert!(matches!(
        record_dynamic_peak(&mut daemon, bob, "dyn:overflow:apart", 0, G),
        Response::Error { ref kind, .. } if kind == "permission_denied"
    ));
    assert!(matches!(
        record_dynamic_peak(&mut daemon, bob, "dyn:0:apart", 6 * G, 6 * G),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.expected("dyn:0:apart", RESERVE), Some(6 * G));
}

#[test]
fn socket_daemon_resamples_peer_cgroup_room_during_serialized_admission() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("run/reserve.sock");
    let state = tmp.path().join("state");
    let meminfo = tmp.path().join("meminfo");
    // Plenty of host RAM (64 GiB total, 50 GiB available) so the caller's
    // tighter 12 GiB cgroup is the binding constraint.
    fs::write(
        &meminfo,
        "MemTotal: 67108864 kB\nMemAvailable: 52428800 kB\n",
    )
    .unwrap();

    let cgroup_root = tmp.path().join("sys-cgroup");
    let job_cg = cgroup_root.join("job");
    fs::create_dir_all(&job_cg).unwrap();
    fs::write(job_cg.join("memory.max"), format!("{}\n", 12 * G)).unwrap();
    fs::write(job_cg.join("memory.current"), format!("{}\n", 3 * G)).unwrap();
    fs::write(job_cg.join("memory.stat"), "inactive_file 0\n").unwrap();

    let proc_root = tmp.path().join("proc");
    let self_proc = proc_root.join("self");
    let peer_proc = proc_root.join(std::process::id().to_string());
    fs::create_dir_all(&self_proc).unwrap();
    fs::create_dir_all(&peer_proc).unwrap();
    fs::write(self_proc.join("cgroup"), "0::/\n").unwrap();
    fs::write(
        self_proc.join("mountinfo"),
        format!(
            "28 1 0:25 / {} rw,nosuid,nodev,noexec - cgroup2 cgroup2 rw\n",
            cgroup_root.display()
        ),
    )
    .unwrap();
    fs::write(peer_proc.join("cgroup"), "0::/job\n").unwrap();

    let _daemon = start_daemon(
        sock.clone(),
        state,
        DaemonConfig {
            trust_client_room: false,
            meminfo_path: Some(meminfo),
            proc_root: Some(proc_root),
        },
    );

    let pool = Pool::at_socket(sock, "cg:socket:apart".into());
    let stale_room = || Ok(9 * G);
    let req = Admit {
        room: &stale_room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 4,
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_secs(5),
    };

    // Initially 9 GiB is free in the 12 GiB cgroup: admission succeeds.
    let initial = pool.try_acquire(&req).unwrap().unwrap();
    initial.record_peak(4 * G);
    drop(initial);

    // Now cgroup memory usage grows to 7 GiB (leaving only 5 GiB free, so
    // 5G - 4G = 1G < 2G headroom), while the client still passes its stale
    // pre-queue 9 GiB reading across initial, retry, and guarded socket paths.
    fs::write(job_cg.join("memory.current"), format!("{}\n", 7 * G)).unwrap();

    assert!(
        pool.try_acquire(&req).unwrap().is_none(),
        "socket try_acquire over-admitted on stale pre-queue cgroup room"
    );
    assert!(
        pool.try_acquire_retry(&req).unwrap().is_none(),
        "socket try_acquire_retry over-admitted on stale pre-queue cgroup room"
    );
    assert!(
        pool.try_acquire_guarded(stale_room, 2 * G, "bulk eval")
            .is_err(),
        "socket try_acquire_guarded over-admitted on stale pre-queue cgroup room"
    );

    // Once usage drops back to 3 GiB (9 GiB free), all three paths admit.
    fs::write(job_cg.join("memory.current"), format!("{}\n", 3 * G)).unwrap();
    drop(pool.try_acquire(&req).unwrap().expect("initial fits"));
    drop(pool.try_acquire_retry(&req).unwrap().expect("retry fits"));
    drop(
        pool.try_acquire_guarded(stale_room, 2 * G, "bulk eval")
            .expect("guarded fits"),
    );

    // Missing or unreadable peer cgroup while cgroups exist must fail closed.
    fs::remove_file(peer_proc.join("cgroup")).unwrap();
    let timed_req = Admit {
        room: &stale_room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 4,
        wait_elapsed: Duration::from_secs(5),
        max_wait: Duration::from_secs(5),
    };
    assert_eq!(
        pool.try_acquire(&timed_req).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
    assert_eq!(
        pool.try_acquire_retry(&timed_req).unwrap_err().kind(),
        ErrorKind::TimedOut
    );
    assert!(
        pool.try_acquire_guarded(stale_room, 2 * G, "bulk eval")
            .is_err()
    );
}
