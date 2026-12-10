use super::super::Pool;
use super::super::daemon::{DaemonConfig, DaemonState, PeerCred, Request, Response};
use super::*;
use std::fs;
use std::path::Path;

const G: i128 = 1 << 30;

/// A coordinator trusting its callers' room, as the socket tests run it.
fn coordinator(state: &Path) -> DaemonState {
    DaemonState::open(
        state,
        DaemonConfig {
            trust_client_room: true,
            ..DaemonConfig::default()
        },
    )
    .unwrap()
}

/// The machine's owner: not a dynamic user, so it may record without a lease.
fn host() -> PeerCred {
    PeerCred {
        pid: std::process::id(),
        uid: 1000,
    }
}

fn record(daemon: &mut DaemonState, peer: PeerCred, key: &str) -> Response {
    daemon.handle(
        peer,
        Request::RecordPeak {
            key: key.to_owned(),
            lease_id: None,
            peak: 6 * G,
        },
    )
}

fn tree_count(peaks: &PeakFile) -> usize {
    peaks.peaks.keys().filter(|k| is_tree_key(k)).count()
}

/// The keys `peaks.json` on the machine had lost (#1847 follow-up): a
/// repo's, a proof's and a VM test's, each learned once and then left
/// alone while local runs in work trees and temporary repos kept learning
/// `tree:` keys of their own.
const PERSISTENT: [&str; 4] = [
    "proof:acme/widget:agents",
    "repo:FieldmouseWorks/remi:apart",
    "repo:FieldmouseWorks/remi:whole",
    "update-vm-test:checks.x86_64-linux.agents",
];

#[test]
fn tree_keys_never_evict_a_repos_proofs_or_vm_tests_learned_peak() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = coordinator(tmp.path());
    for key in PERSISTENT {
        assert!(matches!(record(&mut daemon, host(), key), Response::Ok));
    }
    for i in 0..(MAX_PEAK_KEYS + 44) {
        let key = format!("tree:{i:016x}:batch-8");
        assert!(matches!(record(&mut daemon, host(), &key), Response::Ok));
    }
    for key in PERSISTENT {
        assert_eq!(
            daemon.peaks.expected(key, RESERVE_FLOOR),
            Some(6 * G),
            "{key} was evicted by tree: keys"
        );
    }
    assert_eq!(tree_count(&daemon.peaks), MAX_TREE_PEAK_KEYS);
    // The newest tree: keys are the ones kept.
    let newest = format!("tree:{:016x}:batch-8", MAX_PEAK_KEYS + 43);
    assert!(daemon.peaks.peaks.contains_key(&newest));
    assert!(
        !daemon
            .peaks
            .peaks
            .contains_key("tree:0000000000000000:batch-8")
    );

    // What it keeps is what it wrote: a restart reads the same keys back.
    drop(daemon);
    let reopened = coordinator(tmp.path());
    for key in PERSISTENT {
        assert!(reopened.peaks.peaks.contains_key(key), "{key}");
    }
    assert_eq!(tree_count(&reopened.peaks), MAX_TREE_PEAK_KEYS);
}

#[test]
fn a_persistent_key_displaces_a_tree_key_before_another_persistent_one() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = coordinator(tmp.path());
    // The oldest key is persistent, then tree: keys, then more persistent
    // keys until the table is full.
    assert!(matches!(
        record(&mut daemon, host(), "repo:oldest:apart"),
        Response::Ok
    ));
    for i in 0..8 {
        let key = format!("tree:{i:016x}:apart");
        assert!(matches!(record(&mut daemon, host(), &key), Response::Ok));
    }
    let mut i = 0;
    while daemon.peaks.peaks.len() < MAX_PEAK_KEYS {
        let key = format!("repo:r{i}:apart");
        assert!(matches!(record(&mut daemon, host(), &key), Response::Ok));
        i += 1;
    }
    assert!(matches!(
        record(&mut daemon, host(), "repo:newest:apart"),
        Response::Ok
    ));
    assert_eq!(daemon.peaks.peaks.len(), MAX_PEAK_KEYS);
    assert!(daemon.peaks.peaks.contains_key("repo:newest:apart"));
    assert!(
        daemon.peaks.peaks.contains_key("repo:oldest:apart"),
        "a tree: key goes before the oldest persistent one"
    );
    assert_eq!(tree_count(&daemon.peaks), 7);
}

#[test]
fn persistent_keys_alone_over_the_cap_evict_the_oldest_persistent_and_refuse_tree_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = coordinator(tmp.path());
    for i in 0..MAX_PEAK_KEYS {
        let key = format!("repo:r{i:03}:apart");
        assert!(matches!(record(&mut daemon, host(), &key), Response::Ok));
    }
    // A tree: key never displaces one of them: it isn't learned.
    let refused = record(&mut daemon, host(), "tree:00000000000000aa:apart");
    assert!(
        matches!(&refused, Response::Error { kind, message }
            if kind == "permission_denied" && message.contains("tree:")),
        "{refused:?}"
    );
    assert!(
        !daemon
            .peaks
            .peaks
            .contains_key("tree:00000000000000aa:apart")
    );
    assert_eq!(daemon.peaks.peaks.len(), MAX_PEAK_KEYS);
    let on_disk: PeakFile =
        serde_json::from_slice(&fs::read(tmp.path().join("peaks.json")).unwrap()).unwrap();
    assert_eq!(on_disk.peaks.len(), MAX_PEAK_KEYS);
    assert_eq!(tree_count(&on_disk), 0);

    // Another persistent key still gets learned, in the oldest one's place.
    let oldest = daemon
        .peaks
        .peaks
        .iter()
        .min_by_key(|(_, e)| e.updated_ms)
        .map(|(k, _)| k.clone())
        .unwrap();
    assert!(matches!(
        record(&mut daemon, host(), "repo:newer:apart"),
        Response::Ok
    ));
    assert!(daemon.peaks.peaks.contains_key("repo:newer:apart"));
    assert!(!daemon.peaks.peaks.contains_key(&oldest));
    assert_eq!(daemon.peaks.peaks.len(), MAX_PEAK_KEYS);
}

#[test]
fn a_dynamic_user_never_evicts_a_key_even_a_tree_key() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = coordinator(tmp.path());
    for i in 0..MAX_TREE_PEAK_KEYS {
        let key = format!("tree:{i:016x}:apart");
        assert!(matches!(record(&mut daemon, host(), &key), Response::Ok));
    }
    let job = PeerCred {
        pid: std::process::id(),
        uid: 61_234,
    };
    let Response::Acquired { id } = daemon.handle(
        job,
        Request::TryAcquire {
            key: "tree:00000000000000ff:apart".into(),
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed_ms: 0,
            max_wait_ms: 5000,
            room: Some(64 * G),
        },
    ) else {
        panic!("the job's lease");
    };
    let refused = daemon.handle(
        job,
        Request::RecordPeak {
            key: "tree:00000000000000ff:apart".into(),
            lease_id: Some(id),
            peak: 6 * G,
        },
    );
    assert!(
        matches!(&refused, Response::Error { kind, .. } if kind == "permission_denied"),
        "{refused:?}"
    );
    assert_eq!(tree_count(&daemon.peaks), MAX_TREE_PEAK_KEYS);
    assert!(
        daemon
            .peaks
            .peaks
            .contains_key("tree:0000000000000000:apart")
    );
}

/// A reservation directory of its own (`BURROW_EVAL_STATE_DIR`) keeps the
/// same table as the coordinator: bounded, and tree: keys under their cap.
#[test]
fn a_state_directory_bounds_tree_keys_and_keeps_persistent_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Pool::in_dir(
        tmp.path().to_path_buf(),
        "repo:FieldmouseWorks/remi:apart".into(),
    );
    repo.record_peak(6 * G);
    for i in 0..(MAX_TREE_PEAK_KEYS + 20) {
        repo.with_key(format!("tree:{i:016x}:apart"))
            .record_peak(6 * G);
    }
    let on_disk: PeakFile =
        serde_json::from_slice(&fs::read(tmp.path().join("peaks.json")).unwrap()).unwrap();
    assert!(
        on_disk
            .peaks
            .contains_key("repo:FieldmouseWorks/remi:apart")
    );
    assert_eq!(tree_count(&on_disk), MAX_TREE_PEAK_KEYS);
    assert_eq!(repo.expected(), Some(6 * G));
}

#[test]
fn eval_key_tree_keys_are_classified_and_bounded_by_is_tree_key() {
    use super::super::eval_key_from;

    let tmp = tempfile::tempdir().unwrap();
    let repo_key = eval_key_from("apart", None, Some("acme/widget"), Some(tmp.path()));
    let explicit_key = eval_key_from(
        "apart",
        Some("custom-key"),
        Some("acme/widget"),
        Some(tmp.path()),
    );
    assert!(!is_tree_key(&repo_key), "{repo_key}");
    assert!(!is_tree_key(&explicit_key), "{explicit_key}");

    let mut table = PeakFile::default();
    table
        .learn(&repo_key, 6 * G, RESERVE_FLOOR, 1, true)
        .unwrap();
    table
        .learn(&explicit_key, 7 * G, RESERVE_FLOOR, 2, true)
        .unwrap();

    for i in 0..(MAX_TREE_PEAK_KEYS + 10) {
        let worktree = tmp.path().join(format!("wt-{i}"));
        fs::create_dir(&worktree).unwrap();
        let tree_key = eval_key_from("apart", None, None, Some(&worktree));
        assert!(is_tree_key(&tree_key), "{tree_key}");
        table
            .learn(&tree_key, 6 * G, RESERVE_FLOOR, (i + 10) as u64, true)
            .unwrap();
    }

    assert!(table.peaks.contains_key(&repo_key));
    assert!(table.peaks.contains_key(&explicit_key));
    assert_eq!(tree_count(&table), MAX_TREE_PEAK_KEYS);
}

/// The floor the tests read learned peaks against.
const RESERVE_FLOOR: i128 = super::super::RESERVE;
