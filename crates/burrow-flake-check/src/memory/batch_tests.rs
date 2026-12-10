//! Batches (`parallel_batches`), their learned peaks per size, and what a
//! stop leaves side by side.
use super::batches::{batch_pools, within_batches_with_pools};
use super::guarded::guarded_within_pool;
use super::tests::G;
use super::watch::{Running, Watch};
use super::*;
use crate::reserve::{FLOOR, Pool};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[test]
fn guarded_with_distinct_batch_keys_isolates_learned_peaks() {
    let state = tempfile::tempdir().unwrap();
    let pool_16 = Pool::in_dir(state.path().to_path_buf(), "repo:whole-16".into());
    let pool_8 = Pool::in_dir(state.path().to_path_buf(), "repo:whole-8".into());
    pool_16.record_peak(12 * G);

    // 10G free is below whole-16's 12G learned peak, so whole-16 refuses
    // admission, while whole-8 has its own key (4G default reserve) and runs.
    let gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| 5 * G),
        floor: FLOOR,
    };
    let err = guarded_within_pool(&gauge, &pool_16, cmd("true", &[]), "batch 16").unwrap_err();
    assert!(err.to_string().contains("reserve"), "{err}");

    let ok =
        guarded_within_pool(&gauge, &pool_8, cmd("sh", &["-c", "echo ok"]), "batch 8").unwrap();
    assert_eq!(ok.stdout, b"ok\n");
    assert_eq!(pool_8.expected(), Some(5 * G));
    assert_eq!(pool_16.expected(), Some(12 * G));
}

#[test]
fn guarded_records_peak_when_stopped_below_floor() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(state.path().to_path_buf(), "repo:whole-16".into());
    let calls = AtomicUsize::new(0);
    let gauge = Gauge {
        room: Box::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(14 * G)
            } else {
                Ok(FLOOR - G / 2)
            }
        }),
        held: Box::new(|_| 11 * G),
        floor: FLOOR,
    };
    let err = guarded_within_pool(&gauge, &pool, cmd("sleep", &["10"]), "batch 16").unwrap_err();
    assert!(err.to_string().contains("ran short of memory"), "{err}");
    assert_eq!(pool.expected(), Some(11 * G));
}

#[test]
fn parallel_batches_stops_lone_multi_item_batch_below_floor_on_unshared_host_without_retrying() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let pool = Pool::ephemeral("unshared:batch-4".into());
    let calls = AtomicUsize::new(0);
    let gauge = Gauge {
        room: Box::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(14 * G)
            } else {
                Ok(FLOOR - G / 2)
            }
        }),
        held: Box::new(|_| 5 * G),
        floor: FLOOR,
    };
    let runs = AtomicUsize::new(0);
    let res = within_batches_with_pools(
        &gauge,
        &[pool],
        &[0..4; 1],
        &Side::new(1),
        Duration::from_secs(5),
        |_range, slot| {
            runs.fetch_add(1, Ordering::SeqCst);
            slot.output(cmd("sleep", &["10"]), "batch 0..4")
        },
    )
    .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    let err = res[0].as_ref().unwrap_err();
    assert!(err.to_string().contains("ran short of memory"), "{err}");
}

#[test]
fn parallel_batches_returns_stopped_concurrent_multi_item_batch_without_retrying() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let pool_a = Pool::ephemeral("unshared:batch-4".into());
    let pool_b = Pool::ephemeral("unshared:batch-4".into());
    let pressure = Arc::new(AtomicBool::new(false));
    let pressure_r = pressure.clone();
    let gauge = Gauge {
        room: Box::new(move || {
            if pressure_r.load(Ordering::SeqCst) {
                Ok(FLOOR - G / 2)
            } else {
                Ok(14 * G)
            }
        }),
        held: Box::new(|_| 5 * G),
        floor: FLOOR,
    };
    let runs = AtomicUsize::new(0);
    let res = within_batches_with_pools(
        &gauge,
        &[pool_a, pool_b],
        &[0..4, 4..8],
        &Side::new(2),
        Duration::from_secs(5),
        |range, slot| {
            if runs.fetch_add(1, Ordering::SeqCst) == 1 {
                pressure.store(true, Ordering::SeqCst);
            }
            let out = slot.output(
                cmd("sh", &["-c", "sleep 0.6; echo ok"]),
                &format!("{range:?}"),
            )?;
            pressure.store(false, Ordering::SeqCst);
            Result::Ok(out)
        },
    )
    .unwrap();
    assert_eq!(
        runs.load(Ordering::SeqCst),
        2,
        "must not retry stopped batch whole"
    );
    assert!(
        res.iter().any(|r| r.is_err()),
        "one batch must report stop to bisect"
    );
}

#[test]
fn parallel_batches_isolates_multi_item_peaks_from_apart_and_smaller_halves() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = tempfile::tempdir().unwrap();
    let batch4 = Pool::in_dir(state.path().to_path_buf(), "repo:batch-4".into());
    let batch2 = Pool::in_dir(state.path().to_path_buf(), "repo:batch-2".into());
    let apart = Pool::in_dir(state.path().to_path_buf(), "repo:apart".into());
    let calls = AtomicUsize::new(0);
    let stop_gauge = Gauge {
        room: Box::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(14 * G)
            } else {
                Ok(FLOOR - G / 2)
            }
        }),
        held: Box::new(|_| 11 * G),
        floor: FLOOR,
    };
    let res = within_batches_with_pools(
        &stop_gauge,
        std::slice::from_ref(&batch4),
        &[0..4; 1],
        &Side::new(1),
        Duration::from_secs(5),
        |_range, slot| slot.output(cmd("sleep", &["10"]), "batch 0..4"),
    )
    .unwrap();
    assert!(res[0].is_err());
    assert_eq!(batch4.expected(), Some(11 * G));
    assert_eq!(batch2.expected(), None);
    assert_eq!(apart.expected(), None);

    // At 10G free, batch-4 (11G expected) would block/timeout, while batch-2
    // and apart (default 4G reserve) admit immediately.
    let ok_gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| 3 * G),
        floor: FLOOR,
    };
    let split_res = within_batches_with_pools(
        &ok_gauge,
        &[batch2.clone(), apart.clone()],
        &[0..2, 2..3],
        &Side::new(2),
        Duration::from_millis(200),
        |_range, slot| slot.output(cmd("sh", &["-c", "echo ok"]), "split"),
    )
    .unwrap();
    assert!(split_res.iter().all(|r| r.is_ok()), "{split_res:?}");
}

/// A `sleep` the watch can stop, run as task `task`.
fn sleeping(task: usize, splittable: bool) -> Running {
    let child = cmd("sleep", &["30"]).spawn().unwrap();
    Running {
        task,
        pid: child.id(),
        child: Arc::new(Mutex::new(child)),
        what: format!("task {task}"),
        stopped: false,
        splittable,
        peak: 0,
        lease: None,
    }
}
fn reap(watch: &Watch) {
    for r in watch.running.lock().unwrap().iter() {
        let mut c = r.child.lock().unwrap();
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Two side by side and the room run out: the watch stops the younger
/// and runs one fewer side by side from then on, whether it stopped a
/// batch (back to `bisect` to split, not queued to run again whole) or
/// one alone (queued to run again alone). The batch held no more than
/// [`RESERVE`], so no learned peak stands in for the step down.
#[test]
fn a_stop_beside_another_leaves_one_fewer_side_by_side_whatever_it_stopped() {
    for splittable in [true, false] {
        let watch = Watch::default();
        let (eldest, younger) = (sleeping(0, splittable), sleeping(1, splittable));
        let eldest_pid = eldest.pid;
        watch.running.lock().unwrap().extend([eldest, younger]);
        let gauge = Gauge {
            room: Box::new(|| Ok(FLOOR - G / 2)),
            held: Box::new(move |pid| if pid == eldest_pid { 3 * G } else { 2 * G }),
            floor: FLOOR,
        };
        let side = Side::new(3);
        watch.look(&gauge, &side);
        let stopped: Vec<bool> = watch
            .running
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.stopped)
            .collect();
        let queued = watch.stopped.lock().unwrap().clone();
        reap(&watch);
        assert_eq!(stopped, [false, true], "splittable: {splittable}");
        assert_eq!(side.get(), 2, "splittable: {splittable}");
        let again: &[(usize, String)] = if splittable {
            &[]
        } else {
            &[(1, "task 1".into())]
        };
        assert_eq!(queued, again, "splittable: {splittable}");
    }
}

/// A batch alone, stopped with nothing else of anyone's running, leaves
/// as many side by side as there were: nothing beside it to make room for.
#[test]
fn a_lone_batch_stopped_leaves_side_by_side_as_it_was() {
    let watch = Watch::default();
    watch.running.lock().unwrap().push(sleeping(0, true));
    let gauge = Gauge {
        room: Box::new(|| Ok(FLOOR - G / 2)),
        held: Box::new(|_| 3 * G),
        floor: FLOOR,
    };
    let side = Side::new(3);
    watch.look(&gauge, &side);
    let stopped = watch.running.lock().unwrap()[0].stopped;
    reap(&watch);
    assert!(stopped);
    assert_eq!(side.get(), 3);
    assert!(watch.stopped.lock().unwrap().is_empty());
}

/// `parallel_batches`' pools for `ranges` on a shared machine's state in
/// `dir`, keyed as `eval_key` keys them for one repository.
fn shared_batch_pools(dir: &Path, ranges: &[std::ops::Range<usize>]) -> Vec<Pool> {
    let apart = Pool::in_dir(dir.to_path_buf(), "repo:apart".into());
    batch_pools(&apart, |kind| format!("repo:{kind}"), ranges)
}

/// On a shared machine, a batch of four stopped for memory at 11G
/// leaves `batch-4`'s learned peak past what 10G free less the floor
/// gives. The round's next batch of four, the same size, is refused at
/// once, without running, for `bisect` to split: not left to wait out
/// `max_wait` for room nothing would free, which failed the whole run.
#[test]
fn parallel_batches_refuses_the_rest_of_a_round_after_a_stop_on_a_shared_host() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let state = tempfile::tempdir().unwrap();
    let ranges = [0..4, 4..8];
    let pools = shared_batch_pools(state.path(), &ranges);
    let short = Arc::new(AtomicBool::new(false));
    let short_r = short.clone();
    let gauge = Gauge {
        room: Box::new(move || {
            Ok(if short_r.load(Ordering::SeqCst) {
                FLOOR - G / 2
            } else {
                10 * G
            })
        }),
        held: Box::new(|_| 11 * G),
        floor: FLOOR,
    };
    let runs = AtomicUsize::new(0);
    let max_wait = Duration::from_secs(10);
    let started = Instant::now();
    let res = within_batches_with_pools(
        &gauge,
        &pools,
        &ranges,
        &Side::new(1),
        max_wait,
        |range, slot| {
            runs.fetch_add(1, Ordering::SeqCst);
            short.store(true, Ordering::SeqCst);
            let out = slot.output(cmd("sleep", &["10"]), &format!("batch {range:?}"));
            short.store(false, Ordering::SeqCst);
            out
        },
    )
    .unwrap();
    assert!(started.elapsed() < max_wait / 2, "{:?}", started.elapsed());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(pools[0].expected(), Some(11 * G));
    let stopped = res[0].as_ref().unwrap_err().to_string();
    assert!(stopped.contains("ran short of memory"), "{stopped}");
    let refused = res[1].as_ref().unwrap_err().to_string();
    assert!(
        refused.contains("split rather than waited for"),
        "{refused}"
    );
    assert!(refused.contains("under 11G reserve"), "{refused}");
}

/// A batch of four learned at 11G by an earlier run, on a shared machine
/// with 10G free: `bisect`'s first round is refused at once, and its
/// halves, with their own peaks, evaluate every output, so a warm peak
/// past the room left splits rather than failing the run at `max_wait`.
#[test]
fn parallel_batches_splits_batches_a_warm_peak_leaves_no_room_for() {
    use crate::planner::batch;
    let state = tempfile::tempdir().unwrap();
    shared_batch_pools(state.path(), &[0..4; 1])[0].record_peak(11 * G);
    let gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| 3 * G),
        floor: FLOOR,
    };
    let sizes = Mutex::new(Vec::new());
    let max_wait = Duration::from_secs(10);
    let started = Instant::now();
    let got = batch::bisect(8, batch::chunks(0..8, 4), |round| {
        let pools = shared_batch_pools(state.path(), round);
        within_batches_with_pools(&gauge, &pools, round, &Side::new(2), max_wait, |r, slot| {
            sizes.lock().unwrap().push(r.len());
            slot.output(cmd("true", &[]), &format!("batch {r:?}"))?;
            Ok(r.clone().map(|i| i * 10).collect())
        })
    })
    .unwrap();
    assert!(started.elapsed() < max_wait / 2, "{:?}", started.elapsed());
    let got: Vec<usize> = got.into_iter().map(|r| r.unwrap()).collect();
    assert_eq!(got, (0..8).map(|i| i * 10).collect::<Vec<_>>());
    assert_eq!(sizes.into_inner().unwrap(), [2; 4]);
}

/// Beside a batch of its own still running, a batch with no room yet
/// waits for it to finish and then runs: only one with nothing beside it
/// is refused.
#[test]
fn parallel_batches_waits_beside_its_own_running_batch_rather_than_refusing() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = tempfile::tempdir().unwrap();
    let ranges = [0..4, 4..8];
    let pools = shared_batch_pools(state.path(), &ranges);
    pools[0].record_peak(5 * G);
    let gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| G),
        floor: FLOOR,
    };
    let live = AtomicUsize::new(0);
    let most = AtomicUsize::new(0);
    let res = within_batches_with_pools(
        &gauge,
        &pools,
        &ranges,
        &Side::new(2),
        Duration::from_secs(10),
        |r, slot| {
            most.fetch_max(live.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let out = slot.output(cmd("sleep", &["0.5"]), &format!("batch {r:?}"));
            live.fetch_sub(1, Ordering::SeqCst);
            out
        },
    )
    .unwrap();
    assert!(res.iter().all(|r| r.is_ok()), "{res:?}");
    assert_eq!(most.into_inner(), 1, "the second waits for the first");
}

/// One alone still waits for room and fails the run closed at
/// `max_wait`, as [`parallel`]'s do: it can't be split.
#[test]
fn parallel_batches_keeps_one_alone_waiting_and_failing_closed() {
    let state = tempfile::tempdir().unwrap();
    let pools = shared_batch_pools(state.path(), &[0..1; 1]);
    pools[0].record_peak(11 * G);
    let gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| G),
        floor: FLOOR,
    };
    let res = within_batches_with_pools(
        &gauge,
        &pools,
        &[0..1; 1],
        &Side::new(1),
        Duration::from_millis(300),
        |_, _| -> Result<()> { panic!("admitted without room") },
    );
    let e = res.unwrap_err().to_string();
    assert!(e.contains("timed out"), "{e}");
}

/// Reservations that can't be reached fail a batch's run closed rather
/// than refusing it to be split; and with the job's memory unknown, a
/// batch is split down to outputs alone, which wait and fail the run
/// closed, none evaluating.
#[test]
fn parallel_batches_fails_closed_without_reservations_or_known_memory() {
    use crate::planner::batch;
    let state = tempfile::tempdir().unwrap();
    let absent = Pool::at_socket(state.path().join("absent.sock"), "repo:batch-4".into());
    let gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| G),
        floor: FLOOR,
    };
    let never = |_: &std::ops::Range<usize>, _: &Slot| -> Result<Vec<usize>> {
        panic!("admitted without reservations or known memory")
    };
    let res = within_batches_with_pools(
        &gauge,
        &[absent],
        &[0..4; 1],
        &Side::new(1),
        Duration::from_secs(10),
        never,
    );
    let e = res.unwrap_err().to_string();
    assert!(e.contains("evaluation memory reservation failed"), "{e}");

    let unknown = Gauge {
        room: Box::new(|| Err(err("unreadable"))),
        held: Box::new(|_| G),
        floor: FLOOR,
    };
    let rounds = Mutex::new(Vec::new());
    let res = batch::bisect(4, vec![0..4; 1], |round| {
        rounds.lock().unwrap().push(round.to_vec());
        let pools = shared_batch_pools(state.path(), round);
        let wait = Duration::from_millis(300);
        within_batches_with_pools(&unknown, &pools, round, &Side::new(1), wait, never)
    });
    let e = res.unwrap_err().to_string();
    assert!(e.contains("timed out"), "{e}");
    let rounds = rounds.into_inner().unwrap();
    assert_eq!(
        rounds,
        [
            vec![0..4; 1],
            vec![0..2, 2..4],
            vec![0..1, 1..2, 2..3, 3..4]
        ]
    );
}
