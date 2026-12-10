//! Target scheduling for negative check builds: pause sibling launches while
//! any caught failure is being verified (`caught` / `tests_own`), each
//! build's next step included, stop what siblings still run once a catch is
//! confirmed (`stop_rest`), and resume cleanly on false alarms.
use super::*;
use std::sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};

enum Built {
    Passed,
    Caught,
    Unsure,
    Skipped,
}

struct GateState {
    /// Workers that have caught a failure and are waiting for or running
    /// verification. While > 0, sibling workers pause before starting new
    /// targets.
    pending_verifiers: usize,
    /// Whether one worker currently holds the exclusive verification turn.
    verifying: bool,
    /// Whether verification confirmed a catch (or a verifier panicked), so
    /// remaining targets are skipped and paused workers exit immediately.
    stopped: bool,
}

struct VerifyGate<'a> {
    state: Mutex<GateState>,
    changed: Condvar,
    stop: &'a AtomicBool,
}

struct VerifyGuard<'g, 'a> {
    gate: &'g VerifyGate<'a>,
    caught: bool,
}

impl VerifyGuard<'_, '_> {
    fn mark_caught(&mut self) {
        self.caught = true;
    }
}

impl Drop for VerifyGuard<'_, '_> {
    fn drop(&mut self) {
        let mut st = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        st.verifying = false;
        st.pending_verifiers = st.pending_verifiers.saturating_sub(1);
        if self.caught || std::thread::panicking() {
            st.stopped = true;
            self.gate.stop.store(true, Ordering::Release);
        }
        self.gate.changed.notify_all();
    }
}

impl<'a> VerifyGate<'a> {
    fn new(stop: &'a AtomicBool) -> Self {
        Self {
            state: Mutex::new(GateState {
                pending_verifiers: 0,
                verifying: false,
                stopped: false,
            }),
            changed: Condvar::new(),
            stop,
        }
    }

    /// Block while any worker is verifying (or waiting to verify) a caught
    /// failure. Returns `true` if the caller may launch the next target, or
    /// `false` if a catch (or panic) stopped the run.
    fn wait_to_start(&self) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.pending_verifiers > 0 && !st.stopped {
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        !st.stopped && !self.stop.load(Ordering::Acquire)
    }

    /// Pause sibling launches immediately and acquire the exclusive turn to
    /// verify a failed target. Returns `None` if a catch already stopped the
    /// run before this worker's turn.
    fn begin_verify(&self) -> Option<VerifyGuard<'_, 'a>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped || self.stop.load(Ordering::Acquire) {
            return None;
        }
        st.pending_verifiers += 1;
        while st.verifying && !st.stopped {
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if st.stopped || self.stop.load(Ordering::Acquire) {
            st.pending_verifiers = st.pending_verifiers.saturating_sub(1);
            self.changed.notify_all();
            return None;
        }
        st.verifying = true;
        Some(VerifyGuard {
            gate: self,
            caught: false,
        })
    }
}

type ReadyFn<'a> = &'a (dyn Fn() -> bool + Sync + 'a);
type WorkerFn<'a, T> = &'a (dyn Fn(&T, &memory::Slot) -> Result<Built> + Sync + 'a);

/// Build `targets` across `side` workers, pausing new launches whenever any
/// worker enters failure verification (`caught`). `build` asks the `go_on`
/// it's given before each step it starts, which waits out a verification and
/// says no once a catch is confirmed; then `stop_rest` is called once, to
/// stop what the other workers still have running.
pub(super) fn run<T: Sync>(
    targets: &[T],
    side: &memory::Side,
    build: impl Fn(&T, &dyn Fn() -> bool) -> Result<Alone> + Sync,
    caught: impl Fn(&T, &[u8], &memory::Slot) -> Result<bool> + Sync,
    stop_rest: impl Fn() + Sync,
) -> Result<(bool, bool)> {
    run_with(
        targets,
        side,
        |items, side, stop, ready, f| memory::parallel_until(items, side, stop, ready, f),
        build,
        caught,
        stop_rest,
    )
}

fn run_with<T: Sync, P>(
    targets: &[T],
    side: &memory::Side,
    parallel: P,
    build: impl Fn(&T, &dyn Fn() -> bool) -> Result<Alone> + Sync,
    caught: impl Fn(&T, &[u8], &memory::Slot) -> Result<bool> + Sync,
    stop_rest: impl Fn() + Sync,
) -> Result<(bool, bool)>
where
    P: for<'a> FnOnce(
        &[T],
        &memory::Side,
        &AtomicBool,
        ReadyFn<'a>,
        WorkerFn<'a, T>,
    ) -> Result<Vec<Option<Result<Built>>>>,
{
    let stop = AtomicBool::new(false);
    let gate = VerifyGate::new(&stop);
    let ready = || gate.wait_to_start();
    let worker = |t: &T, slot: &memory::Slot| -> Result<Built> {
        if !gate.wait_to_start() {
            return Ok(Built::Skipped);
        }
        match build(t, &ready)? {
            Alone::Passed => Ok(Built::Passed),
            Alone::Unsure => Ok(Built::Unsure),
            Alone::Stopped => Ok(Built::Skipped),
            Alone::Failed(log) => {
                let Some(mut guard) = gate.begin_verify() else {
                    return Ok(Built::Skipped);
                };
                if caught(t, &log, slot)? {
                    guard.mark_caught();
                    // The run is stopped first, so a build stopped here
                    // can never be taken for a failure to verify.
                    drop(guard);
                    stop_rest();
                    Ok(Built::Caught)
                } else {
                    Ok(Built::Unsure)
                }
            }
        }
    };
    let built = parallel(targets, side, &stop, &ready, &worker)?;
    let mut found_caught = false;
    let mut unsure = false;
    for b in built.into_iter().flatten() {
        match b? {
            Built::Passed | Built::Skipped => {}
            Built::Caught => found_caught = true,
            Built::Unsure => unsure = true,
        }
    }
    Ok((found_caught, unsure))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    fn run_test<T: Sync>(
        targets: &[T],
        workers: usize,
        build: impl Fn(&T) -> Result<Alone> + Sync,
        caught: impl Fn(&T, &[u8], &memory::Slot) -> Result<bool> + Sync,
    ) -> Result<(bool, bool)> {
        run_steps(targets, workers, |t, _| build(t), caught, || {})
    }

    fn run_steps<T: Sync>(
        targets: &[T],
        workers: usize,
        build: impl Fn(&T, &dyn Fn() -> bool) -> Result<Alone> + Sync,
        caught: impl Fn(&T, &[u8], &memory::Slot) -> Result<bool> + Sync,
        stop_rest: impl Fn() + Sync,
    ) -> Result<(bool, bool)> {
        let side = memory::test_side(workers);
        run_with(
            targets,
            &side,
            |items, side, stop, ready, f| memory::parallel_until_test(items, side, stop, ready, f),
            build,
            caught,
            stop_rest,
        )
    }

    /// A sibling past its first step when a failure is caught waits, before
    /// its next step, for the verification to end; and once the catch is
    /// confirmed, `stop_rest` is called once, after the run is stopped, so
    /// the sibling it stops says nothing and starts no next step.
    #[test]
    fn a_siblings_next_step_waits_for_verification_and_a_confirmed_catch_stops_the_rest() {
        let targets = [0usize, 1];
        let in_flight = std::sync::Barrier::new(2);
        let entered_verify = Latch::new();
        let sibling_waiting = Latch::new();
        let release_verify = Latch::new();
        let stops = AtomicUsize::new(0);
        let second_steps = AtomicUsize::new(0);
        let res = std::thread::scope(|s| {
            let h = s.spawn(|| {
                run_steps(
                    &targets,
                    2,
                    |&t, go_on| {
                        in_flight.wait();
                        if t == 0 {
                            return Ok(Alone::Failed(b"boom".to_vec()));
                        }
                        // Its first step done as verification starts.
                        entered_verify.wait();
                        sibling_waiting.open();
                        if !go_on() {
                            return Ok(Alone::Stopped);
                        }
                        second_steps.fetch_add(1, Ordering::SeqCst);
                        Ok(Alone::Passed)
                    },
                    |_, _, _| {
                        entered_verify.open();
                        release_verify.wait();
                        Ok(true)
                    },
                    || {
                        stops.fetch_add(1, Ordering::SeqCst);
                    },
                )
            });
            sibling_waiting.wait();
            std::thread::sleep(Duration::from_millis(50));
            // Looked at before the verification ends, asserted after, so
            // a broken claim fails rather than leaves the run waiting.
            let during = second_steps.load(Ordering::SeqCst);
            release_verify.open();
            (during, h.join().unwrap())
        });
        let (during, res) = (res.0, res.1.unwrap());
        assert_eq!(
            during, 0,
            "a sibling's next step started while a catch was verified"
        );
        assert_eq!(res, (true, false));
        assert_eq!(second_steps.load(Ordering::SeqCst), 0);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
    }

    /// A false alarm stops nothing: the sibling's next step goes on once
    /// the verification ends.
    #[test]
    fn a_false_alarm_stops_nothing_and_the_next_step_goes_on() {
        let targets = [0usize, 1];
        let in_flight = std::sync::Barrier::new(2);
        let entered_verify = Latch::new();
        let stops = AtomicUsize::new(0);
        let res = run_steps(
            &targets,
            2,
            |&t, go_on| {
                in_flight.wait();
                if t == 0 {
                    return Ok(Alone::Failed(b"base-broken".to_vec()));
                }
                entered_verify.wait();
                assert!(go_on(), "a false alarm stopped a sibling");
                Ok(Alone::Passed)
            },
            |_, _, _| {
                entered_verify.open();
                std::thread::sleep(Duration::from_millis(20));
                Ok(false)
            },
            || {
                stops.fetch_add(1, Ordering::SeqCst);
            },
        )
        .unwrap();
        assert_eq!(res, (false, true));
        assert_eq!(stops.load(Ordering::SeqCst), 0);
    }

    struct Latch {
        done: Mutex<bool>,
        cv: Condvar,
    }

    impl Latch {
        fn new() -> Self {
            Self {
                done: Mutex::new(false),
                cv: Condvar::new(),
            }
        }
        fn open(&self) {
            *self.done.lock().unwrap() = true;
            self.cv.notify_all();
        }
        fn wait(&self) {
            let mut g = self.done.lock().unwrap();
            while !*g {
                g = self.cv.wait(g).unwrap();
            }
        }
    }

    #[test]
    fn sibling_workers_wait_during_verify_and_skip_queued_targets_when_caught() {
        let targets = [0usize, 1, 2, 3, 4];
        let started = Mutex::new(Vec::new());
        let in_flight = std::sync::Barrier::new(3);
        let entered_verify = Latch::new();
        let siblings_finished = AtomicUsize::new(0);
        let release_verify = Latch::new();

        let res = std::thread::scope(|s| {
            let h = s.spawn(|| {
                run_test(
                    &targets,
                    3,
                    |&t| {
                        started.lock().unwrap().push(t);
                        if t < 3 {
                            in_flight.wait();
                        }
                        if t == 0 {
                            Ok(Alone::Failed(b"boom".to_vec()))
                        } else {
                            // Let target 0 enter verification before siblings finish.
                            entered_verify.wait();
                            siblings_finished.fetch_add(1, Ordering::SeqCst);
                            Ok(Alone::Passed)
                        }
                    },
                    |&t, log, _| {
                        assert_eq!(t, 0);
                        assert_eq!(log, b"boom");
                        entered_verify.open();
                        release_verify.wait();
                        Ok(true)
                    },
                )
            });

            // Wait until both in-flight siblings (1 and 2) have finished and
            // are paused at the gate, then verify queued targets 3 and 4 did
            // not launch during verification.
            entered_verify.wait();
            while siblings_finished.load(Ordering::SeqCst) < 2 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(50));
            {
                let seen = started.lock().unwrap();
                assert!(
                    !seen.contains(&3) && !seen.contains(&4),
                    "queued targets launched while verifying: {seen:?}"
                );
            }
            release_verify.open();
            h.join().unwrap()
        })
        .unwrap();

        assert_eq!(res, (true, false));
        let seen = started.into_inner().unwrap();
        assert!(
            !seen.contains(&3) && !seen.contains(&4),
            "queued targets should never launch after confirmed catch: {seen:?}"
        );
    }

    #[test]
    fn sibling_workers_resume_remaining_targets_when_verify_returns_false() {
        let targets = [0usize, 1, 2, 3, 4, 5];
        let started = Mutex::new(Vec::new());
        let in_flight = std::sync::Barrier::new(3);
        let entered_verify = Latch::new();
        let siblings_finished = AtomicUsize::new(0);
        let release_verify = Latch::new();

        let res = std::thread::scope(|s| {
            let h = s.spawn(|| {
                run_test(
                    &targets,
                    3,
                    |&t| {
                        started.lock().unwrap().push(t);
                        if t < 3 {
                            in_flight.wait();
                        }
                        if t == 0 {
                            Ok(Alone::Failed(b"base-broken".to_vec()))
                        } else {
                            if t < 3 {
                                entered_verify.wait();
                                siblings_finished.fetch_add(1, Ordering::SeqCst);
                            }
                            Ok(Alone::Passed)
                        }
                    },
                    |&t, _, _| {
                        assert_eq!(t, 0);
                        entered_verify.open();
                        release_verify.wait();
                        Ok(false)
                    },
                )
            });

            entered_verify.wait();
            while siblings_finished.load(Ordering::SeqCst) < 2 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(50));
            {
                let seen = started.lock().unwrap();
                assert!(
                    seen.iter().all(|&t| t < 3),
                    "queued targets launched while verifying: {seen:?}"
                );
            }
            release_verify.open();
            h.join().unwrap()
        })
        .unwrap();

        assert_eq!(res, (false, true));
        let mut seen = started.into_inner().unwrap();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn concurrent_failures_serialize_and_keep_siblings_paused_until_all_finish() {
        let targets = [0usize, 1, 2, 3, 4];
        let started = Mutex::new(Vec::new());
        let in_flight = std::sync::Barrier::new(3);
        let verify_entered = Latch::new();
        let active_verifiers = AtomicUsize::new(0);
        let max_verifiers = AtomicUsize::new(0);
        let verified_count = AtomicUsize::new(0);

        let res = run_test(
            &targets,
            3,
            |&t| {
                started.lock().unwrap().push(t);
                if t < 3 {
                    in_flight.wait();
                }
                if t == 0 || t == 1 {
                    Ok(Alone::Failed(vec![t as u8]))
                } else {
                    verify_entered.wait();
                    Ok(Alone::Passed)
                }
            },
            |_, _, _| {
                verify_entered.open();
                let now = active_verifiers.fetch_add(1, Ordering::SeqCst) + 1;
                max_verifiers.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                let n = verified_count.fetch_add(1, Ordering::SeqCst);
                active_verifiers.fetch_sub(1, Ordering::SeqCst);
                // First verifier is a false alarm; second confirms the catch.
                Ok(n == 1)
            },
        )
        .unwrap();

        assert_eq!(res, (true, true));
        assert_eq!(max_verifiers.load(Ordering::SeqCst), 1);
        assert_eq!(verified_count.load(Ordering::SeqCst), 2);
        let seen = started.into_inner().unwrap();
        assert!(
            !seen.contains(&3) && !seen.contains(&4),
            "siblings should stay paused across back-to-back verifiers: {seen:?}"
        );
    }

    #[test]
    fn error_in_verify_unpauses_siblings_and_propagates_error() {
        let targets = [0usize, 1, 2, 3];
        let in_flight = std::sync::Barrier::new(2);
        let entered_verify = Latch::new();
        let sibling_done = Latch::new();

        let res = run_test(
            &targets,
            2,
            |&t| {
                if t < 2 {
                    in_flight.wait();
                }
                if t == 0 {
                    Ok(Alone::Failed(b"err".to_vec()))
                } else if t == 1 {
                    entered_verify.wait();
                    sibling_done.open();
                    Ok(Alone::Passed)
                } else {
                    Ok(Alone::Passed)
                }
            },
            |_, _, _| {
                entered_verify.open();
                sibling_done.wait();
                std::thread::sleep(Duration::from_millis(20));
                Err(err("verify blew up"))
            },
        );

        let e = res.unwrap_err();
        assert!(e.to_string().contains("verify blew up"), "{e}");
    }

    #[test]
    fn panic_inside_verify_wakes_paused_siblings_without_launching_queued_targets() {
        let targets = [0usize, 1, 2, 3, 4];
        let started = Mutex::new(Vec::new());
        let in_flight = std::sync::Barrier::new(3);
        let entered_verify = Latch::new();
        let siblings_finished = AtomicUsize::new(0);
        let release_verify = Latch::new();

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                let h = s.spawn(|| {
                    run_test(
                        &targets,
                        3,
                        |&t| {
                            started.lock().unwrap().push(t);
                            if t < 3 {
                                in_flight.wait();
                            }
                            if t == 0 {
                                Ok(Alone::Failed(b"panic".to_vec()))
                            } else {
                                entered_verify.wait();
                                siblings_finished.fetch_add(1, Ordering::SeqCst);
                                Ok(Alone::Passed)
                            }
                        },
                        |_, _, _| {
                            entered_verify.open();
                            release_verify.wait();
                            panic!("synthetic tests_own panic");
                        },
                    )
                });

                entered_verify.wait();
                while siblings_finished.load(Ordering::SeqCst) < 2 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(30));
                release_verify.open();
                let _ = h.join().unwrap();
            });
        }));

        assert!(outcome.is_err(), "panic should propagate cleanly");
        let seen = started.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !seen.contains(&3) && !seen.contains(&4),
            "queued targets should not launch after verifier panic: {seen:?}"
        );
    }
}
