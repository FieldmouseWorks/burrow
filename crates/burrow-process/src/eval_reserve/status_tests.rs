use super::super::daemon::DaemonConfig;
use super::super::peaks::{PeakEntry, PeakFile};
use super::super::server::serve_with_stop;
use super::super::{Admit, Pool, current_creds, durable_write};
use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const G: i128 = 1 << 30;

fn meminfo(dir: &Path) -> PathBuf {
    let path = dir.join("meminfo");
    // 64G of memory, 40G of it available.
    fs::write(&path, "MemTotal: 67108864 kB\nMemAvailable: 41943040 kB\n").unwrap();
    path
}

fn coordinator(dir: &Path) -> DaemonState {
    DaemonState::open(
        &dir.join("state"),
        DaemonConfig {
            trust_client_room: true,
            meminfo_path: Some(meminfo(dir)),
            proc_root: None,
        },
    )
    .unwrap()
}

fn status_of(daemon: &mut DaemonState, peer: PeerCred) -> EvalStatus {
    match daemon.handle(peer, Request::Status) {
        Response::Status(status) => *status,
        other => panic!("expected Status, got {other:?}"),
    }
}

fn acquire(daemon: &mut DaemonState, peer: PeerCred, key: &str) -> String {
    match daemon.handle(
        peer,
        Request::TryAcquire {
            key: key.to_owned(),
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed_ms: 0,
            max_wait_ms: 5000,
            room: Some(64 * G),
        },
    ) {
        Response::Acquired { id } => id,
        other => panic!("expected Acquired for {key}, got {other:?}"),
    }
}

#[test]
fn status_shows_root_and_its_own_user_every_lease_memory_and_learned_peak() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = coordinator(tmp.path());
    let pid = std::process::id();
    let alice = PeerCred { pid, uid: 61_300 };
    let own = PeerCred {
        pid,
        uid: current_creds().unwrap().euid,
    };
    let id = acquire(&mut daemon, alice, "repo:acme/widget:apart");
    assert!(matches!(
        daemon.handle(
            own,
            Request::RecordPeak {
                key: "repo:acme/widget:whole".into(),
                lease_id: None,
                peak: 6 * G,
            },
        ),
        Response::Ok
    ));
    assert!(matches!(
        daemon.handle(
            own,
            Request::RecordPeak {
                key: "tree:0123456789abcdef:apart".into(),
                lease_id: None,
                peak: 5 * G,
            },
        ),
        Response::Ok
    ));

    for peer in [own, PeerCred { pid, uid: 0 }] {
        let status = status_of(&mut daemon, peer);
        assert_eq!(status.leases.len(), 1);
        let lease = &status.leases[0];
        assert_eq!(lease.id.as_deref(), Some(id.as_str()));
        assert_eq!(lease.key.as_deref(), Some("repo:acme/widget:apart"));
        assert_eq!(lease.owner_pid, Some(pid));
        assert_eq!(lease.owner_uid, Some(61_300));
        assert_eq!(lease.expected, 4 * G);
        assert_eq!(status.unspent_bytes, 4 * G);
        assert_eq!(status.room_bytes, Some(40 * G));
        assert_eq!(status.capacity_bytes, Some(64 * G));
        assert_eq!(status.headroom_bytes, Some(8 * G));
        assert_eq!(status.memory_error, None);
        assert_eq!(status.peaks.total, 2);
        assert_eq!(status.peaks.tree, 1);
        let entries = status.peaks.entries.expect("every learned key");
        assert!(
            entries
                .iter()
                .any(|e| e.key == "repo:acme/widget:whole" && e.max == 6 * G && e.samples == 1)
        );
    }
}

#[test]
fn status_names_only_the_callers_own_leases_to_any_other_user_and_no_peak_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = coordinator(tmp.path());
    let pid = std::process::id();
    let alice = PeerCred { pid, uid: 61_300 };
    let bob = PeerCred { pid, uid: 61_301 };
    acquire(&mut daemon, alice, "repo:acme/alice:apart");
    let bobs = acquire(&mut daemon, bob, "repo:acme/bob:apart");

    let status = status_of(&mut daemon, bob);
    assert_eq!(status.leases.len(), 2);
    let (mine, theirs): (Vec<_>, Vec<_>) = status
        .leases
        .iter()
        .partition(|l| l.owner_uid == Some(61_301));
    assert_eq!(mine[0].id.as_deref(), Some(bobs.as_str()));
    assert_eq!(mine[0].key.as_deref(), Some("repo:acme/bob:apart"));
    assert_eq!(theirs[0].id, None);
    assert_eq!(theirs[0].key, None);
    assert_eq!(theirs[0].owner_pid, None);
    assert_eq!(theirs[0].owner_uid, Some(61_300));
    assert_eq!(theirs[0].expected, 4 * G);
    assert_eq!(status.unspent_bytes, 8 * G);
    assert_eq!(status.peaks.entries, None);
    let shown = render_status(&status, 0);
    assert!(!shown.contains("repo:acme/alice:apart"), "{shown}");
    assert!(
        shown.contains("another user's lease (uid 61300)"),
        "{shown}"
    );
}

#[test]
fn status_says_why_it_cant_read_the_machines_memory() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = DaemonState::open(
        &tmp.path().join("state"),
        DaemonConfig {
            trust_client_room: true,
            meminfo_path: Some(tmp.path().join("absent-meminfo")),
            proc_root: None,
        },
    )
    .unwrap();
    let pid = std::process::id();
    let status = status_of(&mut daemon, PeerCred { pid, uid: 0 });
    assert_eq!(status.room_bytes, None);
    assert!(
        status
            .memory_error
            .as_deref()
            .is_some_and(|e| e.contains("absent-meminfo")),
        "{status:?}"
    );
    assert!(render_status(&status, 0).contains("memory: unreadable ("));
}

struct Running {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_at(dir: &Path) -> (PathBuf, Running) {
    let sock = dir.join("run/reserve.sock");
    let state = dir.join("state");
    let config = DaemonConfig {
        trust_client_room: true,
        meminfo_path: Some(meminfo(dir)),
        proc_root: None,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let (stop_bg, ready_bg, sock_bg) = (stop.clone(), ready.clone(), sock.clone());
    let handle = thread::spawn(move || {
        serve_with_stop(&sock_bg, &state, config, Some(&stop_bg), Some(&ready_bg)).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(ready.load(Ordering::Acquire), "coordinator ready");
    (
        sock,
        Running {
            stop,
            handle: Some(handle),
        },
    )
}

/// A full table of learned peaks and a lease, over the socket: a reply far
/// past a request's 4096-byte bound still arrives whole.
#[test]
fn status_over_the_socket_carries_a_full_peak_table() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let mut table = PeakFile::default();
    for i in 0..super::super::peaks::MAX_PEAK_KEYS {
        table.peaks.insert(
            format!("repo:FieldmouseWorks/repository-number-{i:03}:apart"),
            PeakEntry {
                recent: vec![6 * G; 16],
                max: 6 * G,
                updated_ms: 1,
            },
        );
    }
    durable_write(
        &state.join("peaks.json"),
        &serde_json::to_vec(&table).unwrap(),
    )
    .unwrap();
    let (sock, _running) = serve_at(tmp.path());
    let pool = Pool::at_socket(sock.clone(), "repo:acme/widget:apart".into());
    let roomy = || Ok(64 * G);
    let _lease = pool
        .try_acquire(&Admit {
            room: &roomy,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .expect("a lease");

    let status = socket_status(&sock).unwrap();
    assert!(serde_json::to_vec(&status).unwrap().len() > 4096);
    assert_eq!(status.leases.len(), 1);
    assert_eq!(
        status.leases[0].key.as_deref(),
        Some("repo:acme/widget:apart")
    );
    assert_eq!(status.peaks.total, super::super::peaks::MAX_PEAK_KEYS);
    assert_eq!(
        status.peaks.entries.as_ref().map(Vec::len),
        Some(super::super::peaks::MAX_PEAK_KEYS)
    );
    let shown = render_status(&status, 0);
    assert!(
        shown.starts_with("1 active lease, 4.0G reserved and not yet used\n"),
        "{shown}"
    );
    assert!(
        shown.contains("memory: 40.0G available of 64.0G, 36.0G after reservations, headroom 8.0G"),
        "{shown}"
    );
    assert!(shown.contains("  repo:acme/widget:apart (pid "), "{shown}");
    assert!(
        shown.contains("peaks: 256 learned (256 persistent, 0 tree:)"),
        "{shown}"
    );
    assert!(
        shown.contains("  repo:FieldmouseWorks/repository-number-000:apart: 6.0G (16 samples, "),
        "{shown}"
    );
}

#[test]
fn status_from_a_coordinator_that_isnt_there_says_where_it_looked() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("run")).unwrap();
    let err = socket_status(&tmp.path().join("run/reserve.sock")).unwrap_err();
    assert!(err.contains("run/reserve.sock"), "{err}");
}

use std::os::unix::fs::PermissionsExt;
