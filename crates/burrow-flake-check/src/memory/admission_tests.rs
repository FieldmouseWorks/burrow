//! Admission across pools and processes: learned peaks, shared machines,
//! retries, and failing closed (#1681).
use super::guarded::guarded_within;
use super::parallel::within_with_pool;
use super::tests::G;
use super::*;
use crate::reserve::{Admit, FLOOR, LeaseGuard, Pool, watch_floor};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// #1681: Eight evaluations that each grow to 6 GiB on a 30 GiB machine
/// never run more at once than fit at their peak (4 at 6 GiB = 24 GiB,
/// leaving headroom), both on a cold start (unseen key probed alone first)
/// and on a subsequent warm run with the learned peak persisted.
#[test]
fn eight_growing_evaluations_on_30g_machine_never_exceed_peak_fit() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const ROOM: i128 = 30 * G;
    const PEAK: i128 = 6 * G;
    // Leave > POLL (200ms) at peak before exit so the cold probe always
    // observes the full 6G plateau before subsequent items admit.
    const GROW_SECS: f64 = 0.20;
    let state = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(state.path().to_path_buf(), "repo:burrow:apart".into());
    let starts: Arc<Mutex<HashMap<u32, Instant>>> = Arc::new(Mutex::new(HashMap::new()));
    let growth = {
        let starts = starts.clone();
        move |pid: u32| -> i128 {
            let map = starts.lock().unwrap();
            let Some(t0) = map.get(&pid) else {
                return 0;
            };
            let frac = (t0.elapsed().as_secs_f64() / GROW_SECS).min(1.0);
            (PEAK as f64 * frac) as i128
        }
    };
    let starts_room = starts.clone();
    let gauge = Gauge {
        room: Box::new(move || {
            let map = starts_room.lock().unwrap();
            let used: i128 = map
                .values()
                .map(|t0| {
                    let frac = (t0.elapsed().as_secs_f64() / GROW_SECS).min(1.0);
                    (PEAK as f64 * frac) as i128
                })
                .sum();
            Ok(ROOM - used)
        }),
        held: Box::new(growth),
        floor: watch_floor(Some(ROOM), false),
    };
    // Pass 1 (cold start, unseen key) and Pass 2 (warm start, learned 6G peak).
    for pass in 0..2 {
        let now = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let results = within_with_pool(
            &gauge,
            &pool,
            &[(); 8],
            &Side::new(8),
            Duration::from_secs(30),
            |(), slot| {
                let cur = now.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(cur, Ordering::SeqCst);
                let marker = state
                    .path()
                    .join(format!("pid-{pass}-{:?}", std::thread::current().id()));
                let script = format!("echo $$ > '{}'; exec sleep 0.55", s(&marker));
                let starts_c = starts.clone();
                let marker_c = marker.clone();
                let reg = std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < deadline {
                        if let Ok(text) = fs::read_to_string(&marker_c)
                            && let Ok(pid) = text.trim().parse::<u32>()
                        {
                            starts_c.lock().unwrap().insert(pid, Instant::now());
                            return Some(pid);
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    None
                });
                let o = slot.output(cmd("sh", &["-c", &script]), "6G growing eval");
                let pid = reg.join().unwrap();
                // Decrement `now` before releasing simulated memory so a
                // successor admitted on the freed RAM cannot overlap with
                // this finished evaluation's count.
                now.fetch_sub(1, Ordering::SeqCst);
                if let Some(pid) = pid {
                    starts.lock().unwrap().remove(&pid);
                }
                let _ = fs::remove_file(&marker);
                o.is_ok_and(|o| o.status.success())
            },
        )
        .unwrap();
        assert_eq!(results, vec![true; 8], "pass {pass}");
        let max_at_once = most.into_inner();
        assert!(
            max_at_once <= 4,
            "pass {pass}: ran {max_at_once} at once, exceeding 4x6G fit on 30G"
        );
        assert_eq!(pool.expected(), Some(PEAK), "pass {pass} learned peak");
    }
}
/// #1681: Two concurrent gates share one machine reservation count and
/// together never exceed what fits at peak on a 30 GiB machine.
#[test]
fn two_concurrent_gates_share_one_machine_reservation_count() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    const ROOM: i128 = 30 * G;
    const PEAK: i128 = 6 * G;
    let state = tempfile::tempdir().unwrap();
    let seed = Pool::in_dir(state.path().to_path_buf(), "shared-flake:apart".into());
    seed.record_peak(PEAK);
    let active_total = Arc::new(AtomicUsize::new(0));
    let max_total = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let dir = state.path().to_path_buf();
            let active = active_total.clone();
            let max_t = max_total.clone();
            scope.spawn(move || {
                let pool = Pool::in_dir(dir, "shared-flake:apart".into());
                let gauge = Gauge {
                    room: Box::new(|| Ok(ROOM)),
                    held: Box::new(|_| 0),
                    floor: watch_floor(Some(ROOM), false),
                };
                let res = within_with_pool(
                    &gauge,
                    &pool,
                    &[(); 4],
                    &Side::new(4),
                    Duration::from_secs(30),
                    |(), _| {
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_t.fetch_max(cur, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(350));
                        active.fetch_sub(1, Ordering::SeqCst);
                        true
                    },
                )
                .unwrap();
                assert_eq!(res, vec![true; 4]);
            });
        }
    });
    let peak_concurrent = max_total.load(Ordering::SeqCst);
    // Combined across both gates: at most 4 (4 x 6G = 24G, leaving 6G >= 3G floor).
    assert!(
        peak_concurrent <= 4,
        "two gates ran {peak_concurrent} concurrently across one 30G machine"
    );
}
/// #1681: Watch stops a running evaluation well before oomd on a 62 GiB
/// shared host (floor > 6 GiB, so falling to 4.3 GiB triggers a stop).
#[test]
fn shared_host_watch_acts_before_oomd_threshold() {
    let floor = watch_floor(Some(62 * G), true);
    assert!(floor > 5 * G, "floor {floor} must act above 4.3 GiB");
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let gauge = Gauge {
        room: Box::new(move || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(20 * G)
            } else {
                // 4.3 GiB free: where systemd-oomd killed HOST-update in #1681.
                Ok(4 * G + (G * 3) / 10)
            }
        }),
        held: Box::new(|_| 0),
        floor,
    };
    let e = guarded_within(&gauge, cmd("sleep", &["10"]), "shared eval").unwrap_err();
    assert!(e.to_string().contains("ran short of memory"), "{e}");
}
#[test]
fn within_with_pool_fails_closed_when_reservation_lock_is_held() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = tempfile::tempdir().unwrap();
    let lock_path = state.path().join(".lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    burrow_test::permissions(&lock_path, 0o600);
    lock.try_lock().unwrap();
    let pool = Pool::in_dir(state.path().to_path_buf(), "locked:apart".into());
    let gauge = Gauge {
        room: Box::new(|| Ok(16 * G)),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let ran = AtomicUsize::new(0);
    let err = within_with_pool(
        &gauge,
        &pool,
        &[(); 2],
        &Side::new(2),
        Duration::from_millis(200),
        |(), _| {
            ran.fetch_add(1, Ordering::SeqCst);
        },
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("evaluation memory reservation failed"),
        "{err}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}
#[test]
fn retry_waits_for_other_pools_capacity_before_running() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let state = tempfile::tempdir().unwrap();
    let pool_a = Pool::in_dir(state.path().to_path_buf(), "gate-a:apart".into());
    let pool_b = Pool::in_dir(state.path().to_path_buf(), "gate-b:apart".into());
    pool_a.record_peak(4 * G);
    pool_b.record_peak(8 * G);

    let keeper_flag = state.path().join("keeper-running");
    let victim_stopped_flag = state.path().join("victim-stopped");
    let pressure = Arc::new(AtomicBool::new(false));
    let victim_first = Arc::new(AtomicBool::new(true));
    let victim_lease_dropped = Arc::new(AtomicBool::new(false));
    let b_released_at = Arc::new(Mutex::new(None::<Instant>));
    let retry_started_at = Arc::new(Mutex::new(None::<Instant>));
    let holder_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> = Arc::new(Mutex::new(None));

    let pressure_r = pressure.clone();
    let gauge = Gauge {
        room: Box::new(move || {
            if pressure_r.load(Ordering::SeqCst) {
                Ok(FLOOR - G / 2)
            } else {
                Ok(13 * G)
            }
        }),
        held: Box::new(|pid| {
            let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let line = String::from_utf8_lossy(&line);
            if line.contains("keeper-running") {
                4 * G
            } else {
                5 * G
            }
        }),
        floor: FLOOR,
    };

    let items = ["keeper", "victim"];
    let results = within_with_pool(
    &gauge,
    &pool_a,
    &items,
    &Side::new(2),
    Duration::from_secs(10),
    |what, slot| {
        if *what == "keeper" {
            let script = format!(
                "touch '{}'; i=0; while [ ! -f '{}' ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done",
                s(&keeper_flag),
                s(&victim_stopped_flag)
            );
            let o = slot.output(cmd("sh", &["-c", &script]), "keeper").unwrap();
            assert!(o.status.success());
            // Wait until victim's stopped attempt finishes returning
            // before acquiring Pool B's 8G lease alongside keeper.
            let wait = Instant::now() + Duration::from_secs(5);
            while !victim_lease_dropped.load(Ordering::SeqCst) && Instant::now() < wait {
                std::thread::sleep(Duration::from_millis(20));
            }
            let stop_b = AtomicBool::new(false);
            let lease_b = pool_b
                .acquire_blocking(|| Ok(16 * G), FLOOR, &stop_b, Duration::from_secs(5))
                .unwrap()
                .expect("pool B fits once victim dropped");
            let rel = b_released_at.clone();
            let handle = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(450));
                *rel.lock().unwrap() = Some(Instant::now());
                drop(lease_b);
            });
            *holder_thread.lock().unwrap() = Some(handle);
            return true;
        }
        if !victim_first.swap(false, Ordering::SeqCst) {
            *retry_started_at.lock().unwrap() = Some(Instant::now());
            let o = slot.output(cmd("sleep", &["0.05"]), "retried").unwrap();
            return o.status.success();
        }
        // Wait until keeper is in `watch.running[0]` so Watch selects
        // `victim` (`running[1]`) when pressure drops below `FLOOR`.
        let wait = Instant::now() + Duration::from_secs(5);
        while !keeper_flag.exists() && Instant::now() < wait {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(50));
        pressure.store(true, Ordering::SeqCst);
        let o = slot.output(cmd("sleep", &["5"]), "victim");
        pressure.store(false, Ordering::SeqCst);
        let _ = fs::write(&victim_stopped_flag, b"");
        victim_lease_dropped.store(true, Ordering::SeqCst);
        o.is_ok()
    },
)
.unwrap();
    if let Some(h) = holder_thread.lock().unwrap().take() {
        h.join().unwrap();
    }
    assert_eq!(results, vec![true, true]);
    let released = b_released_at.lock().unwrap().expect("pool B ran");
    let retried = retry_started_at.lock().unwrap().expect("retry ran");
    assert!(
        retried >= released,
        "retry ran at {retried:?} before Pool B released at {released:?}"
    );
}
#[test]
fn solo_slot_stops_below_floor_when_other_lease_is_active_but_runs_when_alone() {
    let state = tempfile::tempdir().unwrap();
    let pool_a = Pool::in_dir(state.path().to_path_buf(), "a:apart".into());
    let pool_b = Pool::in_dir(state.path().to_path_buf(), "b:apart".into());
    let roomy = || Ok(16 * G);
    let req = Admit {
        room: &roomy,
        headroom: FLOOR,
        busy_local: 0,
        side_cap: 2,
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_secs(5),
    };
    let lease_a = Arc::new(pool_a.try_acquire(&req).unwrap().unwrap());
    let lease_b = pool_b.try_acquire(&req).unwrap().unwrap();
    let tight = Gauge {
        room: Box::new(|| Ok(FLOOR - G / 2)),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let e = Slot::solo(lease_a, &tight)
        .output(cmd("sleep", &["10"]), "solo eval")
        .unwrap_err();
    assert!(e.to_string().contains("ran short of memory"), "{e}");

    // Still on a shared pool with no other eval lease: stops below floor.
    drop(lease_b);
    let lease_a2 = Arc::new(pool_a.try_acquire(&req).unwrap().unwrap());
    let e2 = Slot::solo(lease_a2, &tight)
        .output(cmd("sleep", &["10"]), "solo eval on shared host")
        .unwrap_err();
    assert!(e2.to_string().contains("ran short of memory"), "{e2}");

    // Dedicated single-job pool (unshared) with no other lease: runs to completion.
    let dedicated = Pool::ephemeral("dedicated:apart".into());
    let lease_dedicated = Arc::new(dedicated.try_acquire(&req).unwrap().unwrap());
    let o = Slot::solo(lease_dedicated, &tight)
        .output(cmd("sh", &["-c", "sleep 0.3; echo alone-ok"]), "solo eval")
        .unwrap();
    assert_eq!(o.stdout, b"alone-ok\n");
}

#[test]
fn lone_worker_stops_below_floor_on_shared_host_and_records_peak() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(dir.path().to_path_buf(), "lone-shared:apart".into());
    let pressure = Arc::new(AtomicBool::new(false));
    let pressure_r = pressure.clone();
    let gauge = Gauge {
        room: Box::new(move || {
            if pressure_r.load(Ordering::SeqCst) {
                Ok(FLOOR - G / 2)
            } else {
                Ok(12 * G)
            }
        }),
        held: Box::new(|_| 7 * G),
        floor: FLOOR,
    };
    let results = within_with_pool(
        &gauge,
        &pool,
        &[()],
        &Side::new(1),
        Duration::from_secs(5),
        |(), slot| {
            pressure.store(true, Ordering::SeqCst);
            let res = slot.output(cmd("sleep", &["10"]), "shared lone eval");
            pressure.store(false, Ordering::SeqCst);
            res.map(|o| o.status.success())
        },
    )
    .unwrap();
    assert_eq!(results.len(), 1);
    let err = results.into_iter().next().unwrap().unwrap_err();
    assert!(err.to_string().contains("ran short of memory"), "{err}");
    assert_eq!(pool.expected(), Some(7 * G));
}

#[test]
fn lone_worker_yields_and_retries_when_other_pool_is_active() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let pool_a = Pool::in_dir(dir.path().to_path_buf(), "a:apart".into());
    let pool_b = Pool::in_dir(dir.path().to_path_buf(), "b:apart".into());
    pool_a.record_peak(4 * G);
    pool_b.record_peak(6 * G);

    let held_b = Mutex::new(Some(
        pool_b
            .try_acquire(&Admit {
                room: &|| Ok(14 * G),
                headroom: FLOOR,
                busy_local: 0,
                side_cap: 1,
                wait_elapsed: Duration::ZERO,
                max_wait: Duration::from_secs(5),
            })
            .unwrap()
            .unwrap(),
    ));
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
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let attempts = AtomicUsize::new(0);
    let results = within_with_pool(
        &gauge,
        &pool_a,
        &[()],
        &Side::new(1),
        Duration::from_secs(10),
        |(), slot| {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                pressure.store(true, Ordering::SeqCst);
                let res = slot.output(cmd("sleep", &["10"]), "lone eval");
                assert!(res.is_err());
                pressure.store(false, Ordering::SeqCst);
                *held_b.lock().unwrap() = None;
                return false;
            }
            slot.output(cmd("sleep", &["0.05"]), "retried lone eval")
                .is_ok_and(|o| o.status.success())
        },
    )
    .unwrap();
    assert_eq!(results, vec![true]);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[test]
fn within_with_pool_fails_closed_when_capacity_wait_expires() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let pool_a = Pool::in_dir(dir.path().to_path_buf(), "a:apart".into());
    let pool_b = Pool::in_dir(dir.path().to_path_buf(), "b:apart".into());
    pool_a.record_peak(4 * G);
    pool_b.record_peak(6 * G);

    let _held = pool_b
        .try_acquire(&Admit {
            room: &|| Ok(10 * G),
            headroom: FLOOR,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();

    let gauge = Gauge {
        room: Box::new(|| Ok(10 * G)),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let ran = AtomicUsize::new(0);
    let err = within_with_pool(
        &gauge,
        &pool_a,
        &[(); 2],
        &Side::new(2),
        Duration::from_millis(150),
        |(), _| {
            ran.fetch_add(1, Ordering::SeqCst);
        },
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("evaluation memory reservation failed"),
        "{err}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[test]
fn within_with_pool_exits_without_extra_lease_when_work_is_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let pool_a = Pool::in_dir(dir.path().to_path_buf(), "a:apart".into());
    let pool_b = Pool::in_dir(dir.path().to_path_buf(), "b:apart".into());
    pool_a.record_peak(4 * G);
    pool_b.record_peak(6 * G);

    let room = Arc::new(Mutex::new(18 * G));
    let room_r = room.clone();
    let gauge = Gauge {
        room: Box::new(move || Ok(*room_r.lock().unwrap())),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let both_started = std::sync::Barrier::new(2);
    let both_blocked = std::sync::Barrier::new(2);
    let held_b: Mutex<Option<LeaseGuard>> = Mutex::new(None);
    let results = within_with_pool(
        &gauge,
        &pool_a,
        &[0usize, 1usize],
        &Side::new(2),
        Duration::from_millis(150),
        |item, _| {
            both_started.wait();
            if *item == 0 {
                let lease_b = pool_b
                    .try_acquire(&Admit {
                        room: &|| Ok(*room.lock().unwrap()),
                        headroom: FLOOR,
                        busy_local: 0,
                        side_cap: 1,
                        wait_elapsed: Duration::ZERO,
                        max_wait: Duration::from_secs(5),
                    })
                    .unwrap()
                    .unwrap();
                *held_b.lock().unwrap() = Some(lease_b);
                *room.lock().unwrap() = 10 * G;
            }
            both_blocked.wait();
            *item * 10
        },
    )
    .unwrap();
    assert_eq!(results, vec![0, 10]);
    assert!(held_b.lock().unwrap().is_some());
}

/// Admission must sample available memory after acquiring the reservation
/// lock so concurrent `update_actual` writes cannot pair fresh zero-unspent
/// leases with a stale pre-growth room reading (#1716).
#[test]
fn admission_samples_room_inside_reservation_lock() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    const ROOM: i128 = 30 * G;
    const PEAK: i128 = 6 * G;
    let state = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(state.path().to_path_buf(), "toctou:apart".into());
    pool.record_peak(PEAK);
    let floor = watch_floor(Some(ROOM), false);
    let mut active = Vec::new();
    for busy in 0..4 {
        active.push(
            pool.try_acquire(&Admit {
                room: &|| Ok(ROOM),
                headroom: floor,
                busy_local: busy,
                side_cap: 8,
                wait_elapsed: Duration::ZERO,
                max_wait: Duration::from_secs(5),
            })
            .unwrap()
            .expect("first four 6G leases fit on 30G"),
        );
    }

    let lock_path = state.path().join(".lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock.try_lock().unwrap();

    let room_now = Arc::new(Mutex::new(ROOM));
    let room_r = room_now.clone();
    let ran = Arc::new(AtomicUsize::new(0));
    let ran_w = ran.clone();
    let pool_w = pool.clone();

    let waiter = std::thread::spawn(move || {
        let gauge = Gauge {
            room: Box::new(move || Ok(*room_r.lock().unwrap())),
            held: Box::new(|_| 0),
            floor,
        };
        within_with_pool(
            &gauge,
            &pool_w,
            &[()],
            &Side::new(1),
            Duration::from_millis(300),
            |(), _| {
                ran_w.fetch_add(1, Ordering::SeqCst);
            },
        )
    });

    // Wait until the admitting thread is blocked on the reservation lock.
    std::thread::sleep(Duration::from_millis(60));

    // While holding the lock, advance all four leases to their 6G actual
    // RSS and drop available room accordingly, mirroring Watch::look.
    let leases_path = state.path().join("leases.json");
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&leases_path).unwrap()).unwrap();
    for lease in json["leases"].as_array_mut().unwrap() {
        lease["actual"] = serde_json::json!(PEAK);
    }
    fs::write(&leases_path, serde_json::to_vec(&json).unwrap()).unwrap();
    *room_now.lock().unwrap() = ROOM - 4 * PEAK;
    drop(lock);

    let res = waiter.join().unwrap();
    drop(active);
    assert!(
        res.is_err(),
        "5th 6G eval must not be admitted on 30G while 4 active leases hold 24G"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}
