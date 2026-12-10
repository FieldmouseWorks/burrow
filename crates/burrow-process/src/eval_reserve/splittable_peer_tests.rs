//! A splittable batch beside other evaluations' leases on a shared pool:
//! admitted when it fits, refused at once when it can't, so `batch::bisect`
//! splits it rather than a run failing at max_wait; only a second
//! evaluation of a key still learning its first peak waits.

use super::tests::{G, admit, legacy_socket_backend, shared_backends};
use super::*;
use std::sync::Arc;
use std::time::Instant;

const HALF_HOUR: Duration = Duration::from_secs(30 * 60);

/// Learns `peak` for `pool`'s key with one lease of its own.
fn learn(pool: &Pool, peak: i128) {
    let roomy = || Ok(64 * G);
    let lease = pool
        .try_acquire(&admit(&roomy, Duration::from_secs(5)))
        .unwrap()
        .expect("a lease to learn on");
    lease.record_peak(peak);
}

#[test]
fn a_batch_beside_a_peer_is_admitted_when_it_fits_and_refused_at_once_when_it_cannot() {
    for (name, backend) in shared_backends("repo:holder:apart") {
        let holder_pool = backend.pool();
        let batch = holder_pool.with_key("repo:warm:batch-8".into());
        learn(holder_pool, 6 * G);
        learn(&batch, 6 * G);
        let roomy = || Ok(64 * G);
        let _holder = holder_pool
            .try_acquire(&admit(&roomy, Duration::from_secs(5)))
            .unwrap()
            .expect(name);

        // 10G - 6G held leaves 4G, under the batch's 6G: refused at once,
        // with the whole half hour of max_wait still to go.
        let tight = || Ok(10 * G);
        let started = Instant::now();
        match batch
            .try_acquire_splittable(&admit(&tight, HALF_HOUR), "batch eval")
            .unwrap()
        {
            SplittableAdmit::Refused(msg) => {
                assert!(msg.contains("batch eval"), "{name}: {msg}");
                assert!(msg.contains("under 6G reserve"), "{name}: {msg}");
            }
            other => panic!("{name}: expected Refused beside the peer, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(1), "{name}");

        // 20G - 6G held leaves 14G: room for the batch's 6G and 2G headroom.
        let fits = || Ok(20 * G);
        assert!(
            matches!(
                batch
                    .try_acquire_splittable(&admit(&fits, HALF_HOUR), "batch eval")
                    .unwrap(),
                SplittableAdmit::Acquired(_)
            ),
            "{name}: a batch that fits beside the peer is admitted"
        );
    }
}

#[test]
fn an_unseen_batch_waits_for_its_own_keys_first_run_and_is_refused_at_max_wait() {
    for (name, backend) in shared_backends("repo:cold:batch-8") {
        let cold = backend.pool();
        let roomy = || Ok(64 * G);
        let SplittableAdmit::Acquired(_first) = cold
            .try_acquire_splittable(&admit(&roomy, HALF_HOUR), "cold batch")
            .unwrap()
        else {
            panic!("{name}: the first run of an unseen key is admitted");
        };
        // A second run of the same unseen key waits for the first to learn
        // its peak, however much room there is...
        assert!(
            matches!(
                cold.try_acquire_splittable(&admit(&roomy, HALF_HOUR), "cold batch")
                    .unwrap(),
                SplittableAdmit::Wait
            ),
            "{name}"
        );
        // ...and at max_wait it is split rather than failing the run.
        match cold
            .try_acquire_splittable(&admit(&roomy, Duration::ZERO), "cold batch")
            .unwrap()
        {
            SplittableAdmit::Refused(msg) => {
                assert!(msg.contains("cold batch"), "{name}: {msg}");
                assert!(msg.contains("unseen"), "{name}: {msg}");
                assert!(msg.contains("repo:cold:batch-8"), "{name}: {msg}");
            }
            other => panic!("{name}: expected Refused at max_wait, got {other:?}"),
        }
        // Another unseen key isn't held up by it: it fits, so it runs.
        let other = cold.with_key("repo:cold:batch-4".into());
        assert!(
            matches!(
                other
                    .try_acquire_splittable(&admit(&roomy, HALF_HOUR), "cold batch")
                    .unwrap(),
                SplittableAdmit::Acquired(_)
            ),
            "{name}"
        );
    }
}

/// A coordinator older than `try_acquire_splittable` can't say whether a
/// peer holds the same unseen key, so an unseen batch beside any peer waits
/// as its `try_acquire` does and is split at max_wait; a learned one is
/// checked against the room the peers leave and refused at once.
#[test]
fn a_legacy_coordinator_refuses_a_learned_batch_beside_a_peer_and_splits_an_unseen_one_at_max_wait()
{
    let backend = legacy_socket_backend("repo:holder:apart", Arc::new(|_, _| {}));
    let holder_pool = backend.pool();
    let warm = holder_pool.with_key("repo:warm:batch-8".into());
    learn(&warm, 6 * G);
    let roomy = || Ok(64 * G);
    let _holder = holder_pool
        .try_acquire(&admit(&roomy, Duration::from_secs(5)))
        .unwrap()
        .expect("holder");

    // The holder's 4G leaves 4G of 8G: under the warm batch's 6G.
    let tight = || Ok(8 * G);
    let started = Instant::now();
    assert!(matches!(
        warm.try_acquire_splittable(&admit(&tight, HALF_HOUR), "warm batch")
            .unwrap(),
        SplittableAdmit::Refused(ref m) if m.contains("under 6G reserve")
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
    let fits = || Ok(20 * G);
    assert!(matches!(
        warm.try_acquire_splittable(&admit(&fits, HALF_HOUR), "warm batch")
            .unwrap(),
        SplittableAdmit::Acquired(_)
    ));

    let cold = holder_pool.with_key("repo:cold:batch-8".into());
    let short = || Ok(7 * G);
    assert!(matches!(
        cold.try_acquire_splittable(&admit(&short, HALF_HOUR), "cold batch")
            .unwrap(),
        SplittableAdmit::Wait
    ));
    assert!(matches!(
        cold.try_acquire_splittable(&admit(&short, Duration::ZERO), "cold batch")
            .unwrap(),
        SplittableAdmit::Refused(ref m) if m.contains("unseen")
    ));
}
