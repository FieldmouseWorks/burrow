//! What a capacity timeout says: the key and what it expects (learned or
//! unseen), the room, what the live leases hold unspent, the headroom, and
//! which leases hold it, by name where the caller may see them.

use super::super::Pool;
use super::super::daemon::{DaemonConfig, DaemonState, PeerCred, Request, Response};
use super::super::{Admit, current_creds};
use std::io;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const G: i128 = 1 << 30;

fn admit(room: &dyn Fn() -> Result<i128, String>, max_wait: Duration) -> Admit<'_> {
    Admit {
        room,
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 1,
        wait_elapsed: max_wait,
        max_wait,
    }
}

fn assert_says(msg: &str, parts: &[&str]) {
    assert!(
        msg.starts_with("timed out waiting for machine-wide evaluation memory capacity"),
        "{msg}"
    );
    for part in parts {
        assert!(msg.contains(part), "{part:?} missing from: {msg}");
    }
}

#[test]
fn a_timeout_says_the_key_room_unspent_headroom_and_holders() {
    let state = tempfile::tempdir().unwrap();
    let holder = Pool::in_dir(state.path().to_path_buf(), "repo:acme/holder:apart".into());
    let roomy = || Ok(64 * G);
    holder
        .try_acquire(&admit(&roomy, Duration::from_secs(5)))
        .unwrap()
        .expect("learning lease")
        .record_peak(6 * G);
    let _held = holder
        .try_acquire(&admit(&roomy, Duration::from_secs(5)))
        .unwrap()
        .expect("holder");

    // Learned: 6G, beside the holder's 6G unspent, in 10G of room.
    let warm = holder.with_key("repo:acme/warm:apart".into());
    warm.record_peak(6 * G);
    let tight = || Ok(10 * G);
    let err = warm
        .try_acquire(&admit(&tight, Duration::ZERO))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert_says(
        &err.to_string(),
        &[
            "repo:acme/warm:apart expects 6.0G (learned)",
            "room 10.0G",
            "6.0G unspent",
            "1 active lease",
            "repo:acme/holder:apart",
            "headroom 2.0G",
        ],
    );

    // Unseen, through the retry path: the reserve floor, said as such.
    let cold = holder.with_key("repo:acme/cold:apart".into());
    let err = cold
        .try_acquire_retry(&admit(&tight, Duration::ZERO))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert_says(
        &err.to_string(),
        &[
            "repo:acme/cold:apart expects 4.0G (unseen",
            "room 10.0G",
            "repo:acme/holder:apart",
        ],
    );

    // Unknown room is said as unknown, with why.
    let unknown = || Err("meminfo missing".to_owned());
    let err = warm
        .try_acquire(&admit(&unknown, Duration::ZERO))
        .unwrap_err();
    assert_says(&err.to_string(), &["room unknown (meminfo missing)"]);
}

#[test]
fn a_blocking_acquire_that_times_out_says_why_rather_than_only_that_it_did() {
    let state = tempfile::tempdir().unwrap();
    let holder = Pool::in_dir(state.path().to_path_buf(), "repo:acme/holder:apart".into());
    let roomy = || Ok(64 * G);
    let _held = holder
        .try_acquire(&admit(&roomy, Duration::from_secs(5)))
        .unwrap()
        .expect("holder");
    let waiter = holder.with_key("repo:acme/waiter:apart".into());
    let stop = AtomicBool::new(false);
    let err = waiter
        .acquire_blocking(|| Ok(7 * G), 2 * G, &stop, Duration::from_millis(300))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert_says(
        &err.to_string(),
        &[
            "repo:acme/waiter:apart expects 4.0G (unseen",
            "room 7.0G",
            "repo:acme/holder:apart",
        ],
    );
}

/// The coordinator names only the caller's own leases to a caller other
/// than root or its own user: another user's lease is that user's
/// business, as `/proc` with `hidepid` would have it.
#[test]
fn the_coordinator_names_only_the_callers_own_holders_to_other_users() {
    let tmp = tempfile::tempdir().unwrap();
    let mut daemon = DaemonState::open(
        tmp.path(),
        DaemonConfig {
            trust_client_room: true,
            ..DaemonConfig::default()
        },
    )
    .unwrap();
    let pid = std::process::id();
    let alice = PeerCred { pid, uid: 61_300 };
    let bob = PeerCred { pid, uid: 61_301 };
    let try_req = |key: &str, room: i128| Request::TryAcquire {
        key: key.to_owned(),
        headroom: 2 * G,
        busy_local: 0,
        side_cap: 1,
        wait_elapsed_ms: 0,
        max_wait_ms: 0,
        room: Some(room),
    };
    assert!(matches!(
        daemon.handle(alice, try_req("repo:acme/alice:apart", 64 * G)),
        Response::Acquired { .. }
    ));
    assert!(matches!(
        daemon.handle(bob, try_req("repo:acme/bob:apart", 64 * G)),
        Response::Acquired { .. }
    ));

    let said = |daemon: &mut DaemonState, peer: PeerCred| match daemon
        .handle(peer, try_req("repo:acme/late:apart", 9 * G))
    {
        Response::Error { kind, message } if kind == "timed_out" => message,
        other => panic!("expected timed_out, got {other:?}"),
    };
    let to_bob = said(&mut daemon, bob);
    assert_says(
        &to_bob,
        &["2 active leases", "repo:acme/bob:apart", "1 of other users"],
    );
    assert!(!to_bob.contains("repo:acme/alice:apart"), "{to_bob}");

    let own = PeerCred {
        pid,
        uid: current_creds().expect("own credentials").euid,
    };
    let to_own = said(&mut daemon, own);
    assert_says(&to_own, &["repo:acme/alice:apart", "repo:acme/bob:apart"]);
    assert!(!to_own.contains("of other users"), "{to_own}");
}
