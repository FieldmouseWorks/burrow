//! What the coordinator learns from a dynamic user (a job's sandbox): its
//! peak updates coalesce without ever stopping it learning, and the
//! distinct keys one user may add in a window are capped.

use super::super::peaks::{DYNAMIC_PEAK_COALESCE_MS, MAX_PEAK_KEYS_PER_DYNAMIC_UID, PEAK_WINDOW};
use super::tests::{G, acquire_ok};
use super::*;
use std::fs;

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
