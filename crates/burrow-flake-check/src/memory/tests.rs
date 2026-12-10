//! What a run sizes side by side, the watch's victim, the guarded command,
//! and a solo or parallel run in a pool of its own.
use super::guarded::guarded_within;
use super::parallel::{solo_with_pool, within};
use super::watch::victim;
use super::*;
use crate::reserve::{Admit, FLOOR, Pool, RESERVE};
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(super) const G: i128 = 1 << 30;

#[test]
fn the_biggest_but_the_eldest_is_stopped() {
    assert_eq!(victim(&[]), None);
    assert_eq!(victim(&[8 * G]), None);
    assert_eq!(victim(&[8 * G, G, 7 * G, G]), Some(2));
    assert_eq!(victim(&[G, 7 * G, 7 * G]), Some(2));
}
/// A core and what an evaluation comes to hold each: a 16G hosted
/// runner with 14G free and four cores runs three, not four, the four
/// that ran it out nineteen times in #1667's negative.
#[test]
fn each_side_by_side_has_what_an_evaluation_holds() {
    assert_eq!(fits(14 * G, 4), 3);
    assert_eq!(fits(15 * G, 4), 3);
    assert_eq!(fits(16 * G, 4), 4);
    assert_eq!(fits(9 * G, 8), 2);
    assert_eq!(fits(100 * G, 12), 12);
    assert_eq!(fits(3 * G, 4), 1);
    assert_eq!(fits(0, 4), 1);
    assert_eq!(fits(-G, 4), 1);
    assert_eq!(fits(100 * G, 0), 1);
    // With headroom preserved on a 30 GiB machine at 6 GiB expected peak: 4 fit, not 5.
    assert_eq!(fits_budget(30 * G, 3 * G, 12, 6 * G), 4);
    // Hosted 16 GiB runner with 14 GiB free and 2 GiB headroom at 4 GiB: 3 fit.
    assert_eq!(fits_budget(14 * G, 2 * G, 4, 4 * G), 3);
}
/// In a heavy slot or on a self-hosted runner, one evaluation at a time,
/// however much is free: the 62G, 12-thread machine of #1681 started eight
/// in a slot, a runner's job there reached 48G, and two of burrow's NixOS
/// checks side by side hold 40G and more. The negative's check builds,
/// the nix daemon's, two at most. On GitHub's own runners, or with
/// neither, what memory and cores give.
#[test]
fn a_run_sharing_its_machine_runs_no_more_than_its_share() {
    let os = |s: &'static str| Some(OsStr::new(s));
    assert!(!shares(None, None));
    assert!(!shares(os(""), None));
    assert!(shares(os("1"), None));
    assert!(shares(os("all"), None));
    assert!(shares(None, os("self-hosted")));
    assert!(!shares(None, os("github-hosted")));
    assert!(!shares(None, os("")));
    assert!(shares(os("1"), os("github-hosted")));
    let evals = |slot, runner| shares(slot, runner).then_some(SHARED);
    let builds = |slot, runner| shares(slot, runner).then_some(SHARED_BUILDS);
    assert_eq!(SHARED, 1);
    assert_eq!(sized(Ok(60 * G), 12, evals(None, os("self-hosted"))), 1);
    assert_eq!(sized(Ok(60 * G), 12, evals(os("1"), None)), 1);
    assert_eq!(sized(Ok(60 * G), 12, evals(None, None)), 12);
    assert_eq!(sized(Ok(6 * G), 12, evals(os("1"), None)), 1);
    assert_eq!(sized(Err(err("unknown")), 12, evals(os("1"), None)), 1);
    assert_eq!(sized(Ok(60 * G), 12, builds(None, os("self-hosted"))), 2);
    assert_eq!(sized(Ok(60 * G), 12, builds(os("all"), None)), 2);
    assert_eq!(sized(Ok(60 * G), 12, builds(None, None)), 12);
    assert_eq!(sized(Ok(6 * G), 12, builds(os("1"), None)), 1);
}
/// #2019: a test's machine pools are its own: none sees a peak the
/// machine's coordinator, or its state, has learned, none is shared, and
/// what one learns no other sees. So no test reserves on the machine or
/// teaches it a peak, as `parallel_until`'s test once did for its checkout.
#[test]
fn a_tests_machine_pool_is_its_own() {
    use crate::reserve::machine_pool;
    assert_eq!(machine_pool("apart").expected(), None);
    let pool = machine_pool("apart");
    assert!(!pool.is_shared());
    let lease = pool
        .try_acquire(&Admit {
            room: &|| Ok(100 * G),
            headroom: FLOOR,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(1),
        })
        .unwrap()
        .expect("an unseen key is admitted alone");
    lease.record_peak(7 * G);
    drop(lease);
    assert_eq!(machine_pool("apart").expected(), None);
}
/// Each stop leaves one fewer side by side, down to one and no lower.
#[test]
fn a_stop_leaves_one_fewer_and_never_none() {
    let side = Side::new(3);
    assert_eq!((side.fewer(), side.get()), (Some(2), 2));
    assert_eq!((side.fewer(), side.get()), (Some(1), 1));
    assert_eq!((side.fewer(), side.get()), (None, 1));
    assert_eq!(Side::new(0).get(), 1);
}
/// Evaluations that each grow to 4G after they start, in a job with room
/// for two of them and not three, never run more than two at once.
#[test]
fn a_stop_leaves_the_run_fewer_side_by_side() {
    use std::time::SystemTime;
    const ROOM: i128 = 10 * G;
    const HOLDS: i128 = 4 * G;
    const GROW: f64 = 0.5;
    let dir = tempfile::tempdir().unwrap();
    let pids = dir.path().to_path_buf();
    let held_now = move || -> i128 {
        let mut held = 0;
        for e in fs::read_dir(&pids).unwrap().flatten() {
            let Ok(pid) = fs::read_to_string(e.path()) else {
                continue;
            };
            let stat = fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
            let alive = stat.is_ok_and(|s| {
                s.rsplit_once(") ")
                    .is_some_and(|(_, rest)| !rest.starts_with('Z'))
            });
            let since = e.metadata().and_then(|m| m.modified()).ok();
            let age = since.and_then(|t| SystemTime::now().duration_since(t).ok());
            if let (true, Some(age)) = (alive, age) {
                let grown = (age.as_secs_f64() / GROW).min(1.0);
                held += (HOLDS as f64 * grown) as i128;
            }
        }
        held
    };
    let gauge = Gauge {
        room: Box::new(move || Ok(ROOM - held_now())),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let stops = std::sync::atomic::AtomicUsize::new(0);
    let results = within(&gauge, &[(); 8], &Side::new(3), |(), slot| {
        let at = dir
            .path()
            .join(format!("{:?}", std::thread::current().id()));
        let script = format!("echo $$ > '{}'; exec sleep 1", s(&at));
        let o = slot.output(cmd("sh", &["-c", &script]), "a growing evaluation");
        let _ = fs::remove_file(&at);
        if o.is_err() {
            stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        o.is_ok_and(|o| o.status.success())
    })
    .unwrap();
    assert_eq!(results, vec![true; 8]);
    let stops = stops.into_inner();
    assert!(stops <= 1, "{stops} stopped");
}
/// A job with 15G (a 16G hosted runner's) and four cores evaluating two
/// checks of 8G and three of 1G, the two big ones first (#1484).
#[test]
fn two_big_evaluations_never_run_out_the_room_together() {
    const BIG: &str = "1.5";
    let weight = |secs: &str| if secs == BIG { 8 * G } else { G };
    let tasks = [BIG, BIG, "0.3", "0.3", "0.3"];
    let used = Arc::new(Mutex::new(0i128));
    let u = used.clone();
    let gauge = Gauge {
        room: Box::new(move || Ok(15 * G - *u.lock().unwrap())),
        held: Box::new(move |pid| {
            let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let line = String::from_utf8_lossy(&line);
            weight(line.split('\0').nth(1).unwrap_or_default())
        }),
        floor: FLOOR,
    };
    let ends = Mutex::new(Vec::new());
    let results = within(&gauge, &tasks, &Side::new(4), |secs, slot| {
        let w = weight(secs);
        *used.lock().unwrap() += w;
        let o = slot.output(cmd("sleep", &[secs]), &format!("a {}G evaluation", w >> 30));
        let held = {
            let mut used = used.lock().unwrap();
            *used -= w;
            *used + w
        };
        if o.is_ok() {
            ends.lock().unwrap().push((w >> 30, held >> 30));
        }
        o.is_ok_and(|o| o.status.success())
    })
    .unwrap();
    assert_eq!(results, vec![true; 5]);
    let ends = ends.into_inner().unwrap();
    assert_eq!(ends.len(), 5, "{ends:?}");
    assert!(
        ends.iter().all(|&(w, held)| w < 8 || held <= 15),
        "{ends:?}"
    );
    assert!(ends.contains(&(8, 8)), "{ends:?}");
}
/// With less than [`RESERVE`] free, only one task runs at a time even if
/// all workers inspect the room together.
#[test]
fn one_task_at_a_time_while_the_room_is_short() {
    use std::sync::Condvar;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const SIDE: usize = 4;
    let reading = Arc::new((Mutex::new(0usize), Condvar::new()));
    let r = reading.clone();
    let gauge = Gauge {
        room: Box::new(move || {
            let (n, all) = &*r;
            let mut n = n.lock().unwrap();
            *n += 1;
            all.notify_all();
            let wait = Duration::from_millis(100);
            n = all.wait_timeout_while(n, wait, |n| *n < SIDE).unwrap().0;
            *n -= 1;
            Ok(RESERVE - G / 2)
        }),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    within(&gauge, &[(); SIDE], &Side::new(SIDE), |_, _| {
        most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        now.fetch_sub(1, Ordering::SeqCst);
    })
    .unwrap();
    assert_eq!(most.into_inner(), 1);
}
#[test]
fn solo_with_pool_leases_watches_and_records_peak() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = tempfile::tempdir().unwrap();
    let pool = Pool::in_dir(state.path().to_path_buf(), "solo-ok:apart".into());
    let roomy = Gauge {
        room: Box::new(|| Ok(16 * G)),
        held: Box::new(|_| 5 * G),
        floor: FLOOR,
    };
    let o = solo_with_pool(&roomy, &pool, Duration::from_secs(5), |slot| {
        slot.output(cmd("sh", &["-c", "echo out; echo err >&2; exit 3"]), "it")
    })
    .unwrap();
    assert_eq!((o.stdout, o.stderr), (b"out\n".to_vec(), b"err\n".to_vec()));
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(pool.expected(), Some(5 * G));

    let other = Pool::in_dir(state.path().to_path_buf(), "other:apart".into());
    let held = other
        .try_acquire(&Admit {
            room: &|| Ok(16 * G),
            headroom: FLOOR,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();
    let tight = Gauge {
        room: Box::new(|| Ok(6 * G)),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let ran = AtomicUsize::new(0);
    let err = solo_with_pool(&tight, &pool, Duration::from_millis(150), |slot| {
        ran.fetch_add(1, Ordering::SeqCst);
        slot.output(cmd("true", &[]), "contended solo")
    })
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("evaluation memory reservation failed"),
        "{err}"
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    drop(held);

    let reads = AtomicUsize::new(0);
    let shrinking = Gauge {
        room: Box::new(move || {
            if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(16 * G)
            } else {
                Ok(FLOOR - G)
            }
        }),
        held: Box::new(|_| 3 * G),
        floor: FLOOR,
    };
    let err = solo_with_pool(&shrinking, &pool, Duration::from_secs(5), |slot| {
        slot.output(cmd("sleep", &["10"]), "shrinking solo")
    })
    .unwrap_err();
    assert!(err.to_string().contains("ran short of memory"), "{err}");
}
#[test]
fn guarded_refuses_when_room_is_under_reserve_or_unknown() {
    let sentinel = std::env::temp_dir().join(format!("guarded-refuse-{}", std::process::id()));
    let _ = fs::remove_file(&sentinel);
    let short = Gauge {
        room: Box::new(|| Ok(RESERVE - G)),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let e = guarded_within(&short, cmd("touch", &[s(&sentinel)]), "bulk eval").unwrap_err();
    assert!(e.to_string().contains("reserve"), "{e}");
    assert!(!sentinel.exists());
    let unknown = Gauge {
        room: Box::new(|| Err(err("no cgroup"))),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let e = guarded_within(&unknown, cmd("touch", &[s(&sentinel)]), "bulk eval").unwrap_err();
    assert!(e.to_string().contains("memory limit is unknown"), "{e}");
    assert!(!sentinel.exists());
}
#[test]
fn guarded_stops_a_running_command_below_floor() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = AtomicUsize::new(0);
    let gauge = Gauge {
        room: Box::new(move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(RESERVE)
            } else {
                Ok(FLOOR - G / 2)
            }
        }),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let e = guarded_within(&gauge, cmd("sleep", &["10"]), "a slow whole evaluation").unwrap_err();
    assert!(e.to_string().contains("ran short of memory"), "{e}");
}
#[test]
fn guarded_runs_normally_with_enough_room() {
    let gauge = Gauge {
        room: Box::new(|| Ok(RESERVE + G)),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let o = guarded_within(
        &gauge,
        cmd("sh", &["-c", "echo out; echo err >&2; exit 3"]),
        "bulk eval",
    )
    .unwrap();
    assert_eq!((o.stdout, o.stderr), (b"out\n".to_vec(), b"err\n".to_vec()));
    assert_eq!(o.status.code(), Some(3));
}
#[test]
fn parallel_until_stops_claiming_new_items_once_stop_is_set() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let items = [0usize, 1, 2, 3, 4];
    let side = Side::new(1);
    let stop = AtomicBool::new(false);
    let ran = parallel_until(
        &items,
        &side,
        &stop,
        || true,
        |item, _| {
            if *item == 0 {
                stop.store(true, Ordering::Release);
            }
            *item
        },
    )
    .unwrap();
    assert_eq!(ran, vec![Some(0), None, None, None, None]);
}
