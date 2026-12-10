//! Concurrent (`parallel`, `parallel_until`) and standalone (`solo`)
//! reservation-admitted execution under the memory watch.
use super::watch::Watch;
use super::{Gauge, POLL, Side, Slot, note};
use crate::reserve::{self, Admit, LeaseGuard, Pool, SplittableAdmit};
#[cfg(test)]
use crate::reserve::{FLOOR, RESERVE};
use crate::{Result, err, io};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// All workers finish before results are consumed; logs are printed in plan
/// order. Each worker reserves its expected peak in the machine-wide pool
/// before starting; one the watch stopped runs again, alone, once the rest
/// have.
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    side: &Side,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Vec<R>> {
    let gauge = Gauge::machine();
    let pool = Pool::machine("apart");
    within_with_pool(&gauge, &pool, items, side, reserve::max_wait(), f)
}
/// Like [`parallel`], but stops admitting or retrying remaining items once
/// `stop` becomes `true`, and calls `ready` before admitting each new item
/// (returning `false` stops claiming further items). Unstarted items return
/// `None`.
pub fn parallel_until<T: Sync, R: Send>(
    items: &[T],
    side: &Side,
    stop: &std::sync::atomic::AtomicBool,
    ready: impl Fn() -> bool + Sync,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Vec<Option<R>>> {
    let gauge = Gauge::machine();
    let pool = Pool::machine("apart");
    within_until_with(
        &gauge,
        Pools::Single(&pool),
        items,
        side,
        stop,
        &ready,
        reserve::max_wait(),
        &|_| None,
        f,
    )
    .map(|(ran, _)| ran)
}
pub(super) fn within_with_pool<T: Sync, R: Send>(
    gauge: &Gauge,
    pool: &Pool,
    items: &[T],
    side: &Side,
    max_wait: Duration,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Vec<R>> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    Ok(within_until_with(
        gauge,
        Pools::Single(pool),
        items,
        side,
        &stop,
        &|| true,
        max_wait,
        &|_| None,
        f,
    )?
    .0
    .into_iter()
    .map(|r| r.expect("unstoppable run produces every item"))
    .collect())
}
#[cfg(test)]
pub(crate) fn parallel_until_test<T: Sync, R: Send>(
    items: &[T],
    side: &Side,
    stop: &std::sync::atomic::AtomicBool,
    ready: impl Fn() -> bool + Sync,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Vec<Option<R>>> {
    let gauge = Gauge {
        room: Box::new(|| Ok(100 * (1i128 << 30))),
        held: Box::new(|_| 0),
        floor: FLOOR,
    };
    let pool = Pool::ephemeral("test:until".into());
    // Seed a learned peak so the pool admits all `side` workers concurrently
    // instead of probing the unseen key alone on the first item.
    if let Ok(Some(lease)) = pool.try_acquire(&Admit {
        room: &|| Ok(100 * (1i128 << 30)),
        headroom: FLOOR,
        busy_local: 0,
        side_cap: side.get(),
        wait_elapsed: Duration::ZERO,
        max_wait: Duration::from_secs(1),
    }) {
        lease.record_peak(RESERVE);
    }
    within_until_with(
        &gauge,
        Pools::Single(&pool),
        items,
        side,
        stop,
        &ready,
        Duration::from_secs(60),
        &|_| None,
        f,
    )
    .map(|(ran, _)| ran)
}
#[cfg(test)]
pub(super) fn within<T: Sync, R: Send>(
    gauge: &Gauge,
    items: &[T],
    side: &Side,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Vec<R>> {
    let pool = Pool::ephemeral("test:apart".into());
    within_with_pool(gauge, &pool, items, side, Duration::from_secs(60), f)
}
#[derive(Clone, Copy)]
pub(super) enum Pools<'a> {
    Single(&'a Pool),
    PerItem(&'a [Pool]),
}
impl Pools<'_> {
    fn get(&self, i: usize) -> &Pool {
        match self {
            Self::Single(p) => p,
            Self::PerItem(ps) => &ps[i],
        }
    }
}
struct AdmitQueue<'a> {
    turn: Mutex<()>,
    gauge: &'a Gauge,
    pools: Pools<'a>,
    /// What each item that can be split is called, `None` for one that can't.
    split: &'a [Option<String>],
    /// Each item that can be split refused admission, and why, to split it.
    refused: Mutex<Vec<(usize, String)>>,
    next: &'a std::sync::atomic::AtomicUsize,
    total: usize,
    busy: &'a std::sync::atomic::AtomicUsize,
    side: &'a Side,
    stop: &'a std::sync::atomic::AtomicBool,
    abort: &'a std::sync::atomic::AtomicBool,
    ready: &'a (dyn Fn() -> bool + Sync),
    max_wait: Duration,
}

impl AdmitQueue<'_> {
    fn next_lease(&self) -> Result<Option<(usize, Arc<LeaseGuard>)>> {
        use std::sync::atomic::Ordering;
        if self.stop.load(Ordering::Acquire)
            || self.abort.load(Ordering::Acquire)
            || self.next.load(Ordering::SeqCst) >= self.total
            || !(self.ready)()
        {
            return Ok(None);
        }
        let _turn = self.turn.lock().unwrap();
        let mut idle_wait_started: Option<Instant> = None;
        loop {
            let i = self.next.load(Ordering::SeqCst);
            if self.stop.load(Ordering::Acquire)
                || self.abort.load(Ordering::Acquire)
                || i >= self.total
                || !(self.ready)()
            {
                return Ok(None);
            }
            let busy_local = self.busy.load(Ordering::SeqCst);
            let wait_elapsed = if busy_local > 0 {
                idle_wait_started = None;
                Duration::ZERO
            } else {
                idle_wait_started.get_or_insert_with(Instant::now).elapsed()
            };
            let room_fn = || (self.gauge.room)().map_err(|e| e.to_string());
            let req = Admit {
                room: &room_fn,
                headroom: self.gauge.floor,
                busy_local,
                side_cap: self.side.get(),
                wait_elapsed,
                max_wait: self.max_wait,
            };
            let pool = self.pools.get(i);
            let got = match &self.split[i] {
                Some(what) => match pool.try_acquire_splittable(&req, what) {
                    Ok(SplittableAdmit::Acquired(lease)) => Ok(Some(lease)),
                    Ok(SplittableAdmit::Wait) => Ok(None),
                    Ok(SplittableAdmit::Refused(why)) => {
                        // Claimed, unstarted, for `bisect` to split.
                        note(format_args!("{why}: splitting it rather than waiting"));
                        self.next.fetch_add(1, Ordering::SeqCst);
                        self.refused.lock().unwrap().push((i, why));
                        idle_wait_started = None;
                        continue;
                    }
                    Err(e) => Err(e),
                },
                None => pool.try_acquire(&req),
            };
            match got {
                Ok(Some(lease)) => {
                    let claimed = self.next.fetch_add(1, Ordering::SeqCst);
                    if claimed >= self.total {
                        drop(lease);
                        return Ok(None);
                    }
                    self.busy.fetch_add(1, Ordering::SeqCst);
                    return Ok(Some((claimed, Arc::new(lease))));
                }
                Ok(None) => std::thread::sleep(POLL),
                Err(e)
                    if e.kind() == io::ErrorKind::TimedOut
                        && (busy_local > 0 || wait_elapsed < self.max_wait) =>
                {
                    std::thread::sleep(POLL);
                }
                Err(e) => return Err(err(format!("evaluation memory reservation failed: {e}"))),
            }
        }
    }
}

/// Each item's result, `None` for one not started, and each item refused
/// admission to be split, with why.
pub(super) type Ran<R> = (Vec<Option<R>>, Vec<(usize, String)>);

struct Finish<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

struct Busy<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// `split` names an item that can be split: admitted with
/// [`Pool::try_acquire_splittable`], refused rather than waited for, stopped
/// alone on an unshared host, and never run again whole once stopped.
#[allow(clippy::too_many_arguments)]
pub(super) fn within_until_with<T: Sync, R: Send>(
    gauge: &Gauge,
    pools: Pools<'_>,
    items: &[T],
    side: &Side,
    stop: &std::sync::atomic::AtomicBool,
    ready: &(dyn Fn() -> bool + Sync),
    max_wait: Duration,
    split: &(dyn Fn(&T) -> Option<String> + Sync),
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Ran<R>> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let busy = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let abort = AtomicBool::new(false);
    let admit_err: Mutex<Option<Box<dyn std::error::Error + Send + Sync>>> = Mutex::new(None);
    let split: Vec<Option<String>> = items.iter().map(split).collect();
    let queue = AdmitQueue {
        turn: Mutex::new(()),
        gauge,
        pools,
        split: &split,
        refused: Mutex::new(Vec::new()),
        next: &next,
        total: items.len(),
        busy: &busy,
        side,
        stop,
        abort: &abort,
        ready,
        max_wait,
    };
    let watch = Watch::default();
    let results: Vec<_> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        let _finish = Finish(&done);
        let workers: Vec<_> = (0..side.get().min(items.len()))
            .map(|_| {
                scope.spawn(|| {
                    loop {
                        let (i, lease) = match queue.next_lease() {
                            Ok(Some(got)) => got,
                            Ok(None) => break,
                            Err(e) => {
                                let mut slot = admit_err.lock().unwrap();
                                if slot.is_none() {
                                    *slot = Some(e);
                                }
                                abort.store(true, Ordering::Release);
                                break;
                            }
                        };
                        let _busy = Busy(&busy);
                        let lease = lease;
                        let (r, was_stopped, peak) = {
                            let slot =
                                Slot::parallel(i, &watch, lease.clone(), gauge, split[i].is_some());
                            let r = f(&items[i], &slot);
                            (r, slot.was_stopped(), slot.peak())
                        };
                        let queued_retry =
                            watch.stopped.lock().unwrap().iter().any(|(t, _)| *t == i);
                        if !queued_retry {
                            if !was_stopped {
                                lease.record_peak(peak);
                            }
                            *results[i].lock().unwrap() = Some(r);
                        }
                        drop(lease);
                    }
                })
            })
            .collect();
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                std::thread::sleep(POLL);
                watch.look(gauge, side);
            }
        });
        for w in workers {
            w.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
    });
    if let Some(e) = admit_err.into_inner().unwrap() {
        return Err(e);
    }
    retry_stopped(
        gauge,
        pools,
        items,
        stop,
        max_wait,
        watch.stopped.into_inner().unwrap(),
        &results,
        &f,
    )?;
    Ok((
        results
            .into_iter()
            .map(|m| m.into_inner().unwrap())
            .collect(),
        queue.refused.into_inner().unwrap(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn retry_stopped<T: Sync, R: Send>(
    gauge: &Gauge,
    pools: Pools<'_>,
    items: &[T],
    stop: &std::sync::atomic::AtomicBool,
    max_wait: Duration,
    stopped: Vec<(usize, String)>,
    results: &[Mutex<Option<R>>],
    f: &(impl Fn(&T, &Slot) -> R + Sync),
) -> Result<()> {
    for (i, what) in stopped {
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        note(format_args!("running {what} again, alone"));
        let Some(lease) = pools
            .get(i)
            .acquire_blocking(
                || (gauge.room)().map_err(|e| e.to_string()),
                gauge.floor,
                stop,
                max_wait,
            )
            .map_err(|e| err(format!("evaluation memory reservation failed: {e}")))?
        else {
            break;
        };
        let lease = Arc::new(lease);
        let slot = Slot::solo(lease.clone(), gauge);
        let r = f(&items[i], &slot);
        if !slot.was_stopped() {
            lease.record_peak(slot.peak());
        }
        *results[i].lock().unwrap() = Some(r);
    }
    Ok(())
}
/// Runs a single standalone evaluation under a machine-wide reservation
/// lease and runtime memory watch, recording its peak on normal completion.
pub fn solo<R>(f: impl FnOnce(&Slot) -> Result<R>) -> Result<R> {
    let gauge = Gauge::machine();
    let pool = Pool::machine("apart");
    solo_with_pool(&gauge, &pool, reserve::max_wait(), f)
}
pub(super) fn solo_with_pool<R>(
    gauge: &Gauge,
    pool: &Pool,
    max_wait: Duration,
    f: impl FnOnce(&Slot) -> Result<R>,
) -> Result<R> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let lease = pool
        .acquire_blocking(
            || (gauge.room)().map_err(|e| e.to_string()),
            gauge.floor,
            &stop,
            max_wait,
        )
        .map_err(|e| err(format!("evaluation memory reservation failed: {e}")))?
        .ok_or_else(|| err("evaluation memory reservation stopped"))?;
    let lease = Arc::new(lease);
    let slot = Slot::solo(lease.clone(), gauge);
    let r = f(&slot);
    if !slot.was_stopped() {
        lease.record_peak(slot.peak());
    }
    r
}
