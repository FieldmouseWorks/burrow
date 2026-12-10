//! Bound concurrent evaluations by both the machine and every visible
//! cgroup ancestor, sharing one reservation count across the machine (#1681).
//! An unreadable limit means one evaluation, never infinity.
//! Each started evaluation reserves its expected peak (learned from recent
//! runs with a [`RESERVE`] floor), an unseen key is probed alone first, a
//! local run in a heavy slot or self-hosted runner is capped at [`SHARED`],
//! and below the watch floor the biggest non-eldest evaluation—or a lone
//! evaluation on a shared host or alongside another active lease—is stopped
//! before the host's OOM guard acts.
use super::*;
#[cfg(test)]
use crate::reserve::FLOOR;
use crate::reserve::{
    Admit, LeaseGuard, Pool, RESERVE, SplittableAdmit, eval_key, read_rss_bytes,
    room_and_capacity_from, watch_floor,
};
use std::ffi::OsStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod batches;
pub use batches::parallel_batches;

/// Available memory and effective memory ceiling (min of `MemTotal` and any
/// finite cgroup limit) for this job.
fn room_and_capacity() -> Result<(i128, Option<i128>)> {
    // MEMINFO and CGROUP_PROC stand in for /proc/meminfo and /proc/self in
    // debug/test builds only. Release builds always read real kernel paths.
    let meminfo = if cfg!(debug_assertions) {
        env::var_os("MEMINFO")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/proc/meminfo".into())
    } else {
        PathBuf::from("/proc/meminfo")
    };
    let proc = if cfg!(debug_assertions) {
        env::var_os("CGROUP_PROC")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/proc/self".into())
    } else {
        PathBuf::from("/proc/self")
    };
    room_and_capacity_from(&meminfo, &proc).map_err(err)
}

fn room() -> Result<i128> {
    room_and_capacity().map(|(free, _)| free)
}

/// Effective memory ceiling (min of `MemTotal` and any finite cgroup limit)
/// for this job, or `None` when unknown.
pub(crate) fn capacity() -> Option<i128> {
    room_and_capacity().ok().and_then(|(_, cap)| cap)
}

/// How often the watch reads the room left. An evaluation grows by tens of
/// megabytes a second, well inside the watch floor between two reads.
const POLL: Duration = Duration::from_millis(200);
/// Route memory-budget diagnostics to stderr when stdout carries structured
/// data (such as `burrow-flake-check plan`'s canonical JSON).
static LOG_TO_STDERR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn log_to_stderr(enabled: bool) {
    LOG_TO_STDERR.store(enabled, std::sync::atomic::Ordering::SeqCst);
}
fn note(msg: impl std::fmt::Display) {
    if LOG_TO_STDERR.load(std::sync::atomic::Ordering::SeqCst) {
        eprintln!("{msg}");
    } else {
        println!("{msg}");
    }
}
/// How many evaluations side by side `free` and `cores` give at `expected`
/// bytes each, and always at least one.
fn fits_with(free: i128, cores: usize, expected: i128) -> usize {
    cores.min((free / expected.max(1)).max(1) as usize).max(1)
}
/// How many evaluations side by side `free` and `cores` give at [`RESERVE`]
/// each, and always one.
#[cfg(test)]
fn fits(free: i128, cores: usize) -> usize {
    fits_with(free, cores, RESERVE)
}
/// How many evaluations fit concurrently while preserving `headroom`.
fn fits_budget(free: i128, headroom: i128, cores: usize, expected: i128) -> usize {
    fits_with((free - headroom).max(0), cores, expected)
}
/// How many run side by side, for the rest of the run: what the job's
/// memory, learned peak, and cores give at its start, one fewer after each
/// stop, never fewer than one.
pub struct Side(std::sync::atomic::AtomicUsize);
impl Side {
    fn new(n: usize) -> Self {
        Side(n.max(1).into())
    }
    pub fn get(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// One fewer from here on, and how many that leaves; none at one.
    fn fewer(&self) -> Option<usize> {
        use std::sync::atomic::Ordering::SeqCst;
        self.0
            .try_update(SeqCst, SeqCst, |n| (n > 1).then(|| n - 1))
            .ok()
            .map(|n| n - 1)
    }
}
/// How many evaluations a run that shares its machine has side by side at
/// most, however much is free.
const SHARED: usize = 2;
/// What a run that shares its machine allows side by side: [`SHARED`] for a
/// run in a heavy slot (`HEAVY_SLOT`, which heavy sets for what it runs, a
/// number or `all`) or a self-hosted runner's job (`RUNNER_ENVIRONMENT`,
/// which the Actions runner sets for each job: `self-hosted` on a machine's
/// own runners). None for any other, such as a job on GitHub's own runners
/// (`github-hosted`), which has its machine to itself.
fn shared(slot: Option<&OsStr>, runner: Option<&OsStr>) -> Option<usize> {
    let slotted = slot.is_some_and(|s| !s.is_empty());
    let self_hosted = runner.is_some_and(|r| r == "self-hosted");
    (slotted || self_hosted).then_some(SHARED)
}
fn current_shared() -> Option<usize> {
    shared(
        env::var_os("HEAVY_SLOT").as_deref(),
        env::var_os("RUNNER_ENVIRONMENT").as_deref(),
    )
}
/// What `free`, `headroom`, `expected`, and `cores` give, within what a run
/// that shares its machine may have.
fn sized_with(
    free: Result<i128>,
    headroom: i128,
    cores: usize,
    expected: i128,
    shared: Option<usize>,
) -> usize {
    let fit = match free {
        Ok(free) => fits_budget(free, headroom, cores, expected),
        Err(e) => {
            note(format_args!(
                "this job's memory limit is unknown ({e}): one evaluation at a time"
            ));
            1
        }
    };
    shared.map_or(fit, |n| fit.min(n))
}
#[cfg(test)]
fn sized(free: Result<i128>, cores: usize, shared: Option<usize>) -> usize {
    let fit = match free {
        Ok(free) => fits(free, cores),
        Err(e) => {
            note(format_args!(
                "this job's memory limit is unknown ({e}): one evaluation at a time"
            ));
            1
        }
    };
    shared.map_or(fit, |n| fit.min(n))
}
pub fn side() -> Side {
    let cores = string(cmd("nproc", &[]))
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let shared = current_shared();
    let pool = Pool::machine("apart");
    let expected = pool.expected().unwrap_or(RESERVE);
    let (free, cap) = match room_and_capacity() {
        Ok((free, cap)) => (Ok(free), cap),
        Err(e) => (Err(e), None),
    };
    let headroom = watch_floor(cap, shared.is_some());
    Side::new(sized_with(free, headroom, cores, expected, shared))
}
/// What the watch reads: the room left, what a process holds, and the floor
/// below which it sheds load.
pub struct Gauge {
    room: Box<dyn Fn() -> Result<i128> + Sync>,
    held: Box<dyn Fn(u32) -> i128 + Sync>,
    floor: i128,
}
impl Gauge {
    fn machine() -> Self {
        let cap = room_and_capacity().ok().and_then(|(_, cap)| cap);
        let floor = watch_floor(cap, current_shared().is_some());
        Gauge {
            room: Box::new(room),
            held: Box::new(read_rss_bytes),
            floor,
        }
    }
}
/// A process a task runs under the watch.
struct Running {
    task: usize,
    pid: u32,
    child: Arc<Mutex<std::process::Child>>,
    what: String,
    stopped: bool,
    splittable: bool,
    peak: i128,
    lease: Option<Arc<LeaseGuard>>,
}
#[derive(Default)]
struct Watch {
    running: Mutex<Vec<Running>>,
    /// Each task stopped, and what it was running.
    stopped: Mutex<Vec<(usize, String)>>,
}
/// Which of these to stop when the room runs out, by what each holds, in
/// the order they started: the biggest but the eldest, which is the furthest
/// on. None while there's one alone: nothing else of the job's to blame.
fn victim(held: &[i128]) -> Option<usize> {
    (1..held.len()).max_by_key(|&i| (held[i], i))
}
impl Watch {
    /// One look at the room left: updates each running evaluation's observed
    /// RSS/peak and, below `gauge.floor`, stops the biggest non-eldest
    /// evaluation, or a lone one alongside another active lease, on a shared
    /// host, or batching several. A stopped batch goes back to be split, any
    /// other stopped beside another runs again alone later, and a stop beside
    /// another leaves one fewer side by side.
    fn look(&self, gauge: &Gauge, side: &Side) {
        let mut running = self.running.lock().unwrap();
        let mut held = Vec::with_capacity(running.len());
        for r in running.iter_mut() {
            let h = (gauge.held)(r.pid);
            r.peak = r.peak.max(h);
            if let Some(lease) = &r.lease {
                lease.update_actual(h);
            }
            held.push(h);
        }
        let Ok(room) = (gauge.room)() else {
            return;
        };
        if room >= gauge.floor || running.iter().any(|r| r.stopped) {
            return;
        }
        let (idx, other_active, retry_alone) = if let Some(i) = victim(&held) {
            (i, false, !running[i].splittable)
        } else if let Some(r) = running.first() {
            let other = r
                .lease
                .as_ref()
                .is_some_and(|l| l.has_other_active_leases());
            let shared = r.lease.as_ref().is_some_and(|l| l.is_shared());
            if !other && !shared && !r.splittable {
                return;
            }
            (0, other, other && !r.splittable)
        } else {
            return;
        };
        let r = &mut running[idx];
        if r.child.lock().unwrap().kill().is_ok() {
            r.stopped = true;
            if r.peak > RESERVE
                && let Some(lease) = &r.lease
            {
                lease.record_peak(r.peak);
            }
            if retry_alone {
                self.stopped.lock().unwrap().push((r.task, r.what.clone()));
            }
            // A stop with another evaluation running, the run's own or
            // another's, leaves one fewer side by side for the rest of the
            // run, whether what it stopped is split or run again alone.
            let why = if other_active {
                " while another evaluation is active".to_owned()
            } else if held.len() > 1 {
                format!(", with {} side by side", held.len())
            } else if r.splittable {
                String::new()
            } else {
                " on a shared host".to_owned()
            };
            let then = if r.splittable {
                " to split"
            } else if retry_alone {
                ", to run again alone once the rest have"
            } else {
                ""
            };
            note(format_args!(
                "{}G free, under {}G{why}: stopped {} ({}G){then}",
                room >> 30,
                gauge.floor >> 30,
                r.what,
                held[idx] >> 30
            ));
            if (other_active || held.len() > 1)
                && let Some(n) = side.fewer()
            {
                note(format_args!("{n} side by side from here on"));
            }
        }
    }
}
struct SoloWatch<'a> {
    gauge: &'a Gauge,
    lease: Arc<LeaseGuard>,
    child: Arc<Mutex<std::process::Child>>,
    pid: u32,
    what: String,
    peak: Arc<Mutex<i128>>,
    done: Arc<std::sync::atomic::AtomicBool>,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl SoloWatch<'_> {
    fn run(self) {
        use std::sync::atomic::Ordering::SeqCst;
        while !self.done.load(SeqCst) {
            let h = (self.gauge.held)(self.pid);
            let peak_now = {
                let mut p = self.peak.lock().unwrap();
                *p = (*p).max(h);
                *p
            };
            self.lease.update_actual(h);
            if let Ok(r) = (self.gauge.room)()
                && r < self.gauge.floor
                && (self.lease.is_shared() || self.lease.has_other_active_leases())
                && self.child.lock().unwrap().kill().is_ok()
            {
                self.stopped.store(true, SeqCst);
                if peak_now > RESERVE {
                    self.lease.record_peak(peak_now);
                }
                note(format_args!(
                    "{}G free, under {}G: stopped {} ({}G)",
                    r >> 30,
                    self.gauge.floor >> 30,
                    self.what,
                    h >> 30
                ));
                break;
            }
            std::thread::sleep(POLL);
        }
    }
}

/// The task one worker runs, for what it runs under a lease and memory watch.
pub struct Slot<'a> {
    task: usize,
    watch: Option<&'a Watch>,
    lease: Arc<LeaseGuard>,
    peak: Mutex<i128>,
    gauge: &'a Gauge,
    splittable: bool,
    stopped: std::sync::atomic::AtomicBool,
}
impl<'a> Slot<'a> {
    fn parallel(
        task: usize,
        watch: &'a Watch,
        lease: Arc<LeaseGuard>,
        gauge: &'a Gauge,
        splittable: bool,
    ) -> Slot<'a> {
        Slot {
            task,
            watch: Some(watch),
            lease,
            peak: Mutex::new(0),
            gauge,
            splittable,
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn solo(lease: Arc<LeaseGuard>, gauge: &'a Gauge) -> Slot<'a> {
        Slot {
            task: 0,
            watch: None,
            lease,
            peak: Mutex::new(0),
            gauge,
            splittable: false,
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn was_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn record_observed(&self, peak: i128) {
        let mut p = self.peak.lock().unwrap();
        *p = (*p).max(peak);
    }
    fn peak(&self) -> i128 {
        *self.peak.lock().unwrap()
    }
    /// The command's output, as [`Command::output`] gives it, `what` naming
    /// it should the watch stop it, which makes it an error.
    pub fn output(&self, mut c: Command, what: &str) -> Result<Output> {
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn()?;
        let pid = child.id();
        let (mut out, mut errs) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let child = Arc::new(Mutex::new(child));
        let initial = (self.gauge.held)(pid);
        if let Some(watch) = self.watch {
            watch.running.lock().unwrap().push(Running {
                task: self.task,
                pid,
                child: child.clone(),
                what: what.to_string(),
                stopped: false,
                splittable: self.splittable,
                peak: initial,
                lease: Some(self.lease.clone()),
            });
        }
        let solo_peak = Arc::new(Mutex::new(initial));
        let solo_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let solo_stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let read = |r: &mut dyn io::Read| {
            let mut v = Vec::new();
            r.read_to_end(&mut v).map(|_| v)
        };
        let (stdout, stderr) = std::thread::scope(|s| {
            let e = s.spawn(|| read(&mut errs));
            let tracker = self.watch.is_none().then(|| {
                let watch = SoloWatch {
                    gauge: self.gauge,
                    lease: self.lease.clone(),
                    child: child.clone(),
                    pid,
                    what: what.to_owned(),
                    peak: solo_peak.clone(),
                    done: solo_done.clone(),
                    stopped: solo_stopped.clone(),
                };
                s.spawn(move || watch.run())
            });
            let out_res = read(&mut out);
            let err_res = e.join().unwrap();
            solo_done.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(t) = tracker {
                let _ = t.join();
            }
            (out_res, err_res)
        });
        let status = loop {
            if let Some(status) = child.lock().unwrap().try_wait()? {
                break status;
            }
            std::thread::sleep(POLL);
        };
        let (stopped, peak) = if let Some(watch) = self.watch {
            let mut running = watch.running.lock().unwrap();
            let i = running.iter().position(|r| r.pid == pid).unwrap();
            let r = running.remove(i);
            (r.stopped, r.peak)
        } else {
            (
                solo_stopped.load(std::sync::atomic::Ordering::SeqCst),
                *solo_peak.lock().unwrap(),
            )
        };
        self.record_observed(peak);
        if stopped {
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(err(format!(
                "{what} was stopped: the job ran short of memory"
            )));
        }
        Ok(Output {
            status,
            stdout: stdout?,
            stderr: stderr?,
        })
    }
}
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
fn within_with_pool<T: Sync, R: Send>(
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
pub(crate) fn test_side(n: usize) -> Side {
    Side::new(n)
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
fn within<T: Sync, R: Send>(
    gauge: &Gauge,
    items: &[T],
    side: &Side,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Result<Vec<R>> {
    let pool = Pool::ephemeral("test:apart".into());
    within_with_pool(gauge, &pool, items, side, Duration::from_secs(60), f)
}
#[derive(Clone, Copy)]
enum Pools<'a> {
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
type Ran<R> = (Vec<Option<R>>, Vec<(usize, String)>);
/// `split` names an item that can be split: admitted with
/// [`Pool::try_acquire_splittable`], refused rather than waited for, stopped
/// alone on an unshared host, and never run again whole once stopped.
#[allow(clippy::too_many_arguments)]
fn within_until_with<T: Sync, R: Send>(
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
        struct Finish<'a>(&'a AtomicBool);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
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
                        let slot =
                            Slot::parallel(i, &watch, lease.clone(), gauge, split[i].is_some());
                        let r = f(&items[i], &slot);
                        busy.fetch_sub(1, Ordering::SeqCst);
                        let queued_retry =
                            watch.stopped.lock().unwrap().iter().any(|(t, _)| *t == i);
                        if !queued_retry {
                            if !slot.was_stopped() {
                                lease.record_peak(slot.peak());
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
fn solo_with_pool<R>(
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
/// Run a single memory-heavy command under reservation admission and a runtime
/// watch (`room() < floor` stops it), so a bulk evaluation never starves the
/// machine before falling back. `key` isolates learned peaks per batch size
/// (e.g. `whole-16`, `whole-8`, `whole-4`, `whole-2`).
pub fn guarded_with_key(c: Command, what: &str, key: &str) -> Result<Output> {
    let gauge = Gauge::machine();
    let pool = Pool::machine(key);
    guarded_within_pool(&gauge, &pool, c, what)
}
#[cfg(test)]
fn guarded_within(gauge: &Gauge, c: Command, what: &str) -> Result<Output> {
    let pool = Pool::ephemeral("test:whole".into());
    guarded_within_pool(gauge, &pool, c, what)
}
fn guarded_within_pool(gauge: &Gauge, pool: &Pool, mut c: Command, what: &str) -> Result<Output> {
    use std::sync::{
        Condvar,
        atomic::{AtomicBool, Ordering},
    };
    struct Done<'a>(&'a (Mutex<bool>, Condvar));
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    let lease = Arc::new(
        pool.try_acquire_guarded(
            || (gauge.room)().map_err(|e| e.to_string()),
            gauge.floor,
            what,
        )
        .map_err(err)?,
    );
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let pid = child.id();
    let (mut out, mut errs) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let child = Arc::new(Mutex::new(child));
    let done = (Mutex::new(false), Condvar::new());
    let stopped = AtomicBool::new(false);
    let peak = Arc::new(Mutex::new((gauge.held)(pid)));
    let read = |r: &mut dyn io::Read| {
        let mut v = Vec::new();
        r.read_to_end(&mut v).map(|_| v)
    };
    let (stdout, stderr, status) = std::thread::scope(|s| -> Result<_> {
        let _finish = Done(&done);
        let e = s.spawn(|| read(&mut errs));
        let lease_ref = &lease;
        let peak_ref = &peak;
        s.spawn(|| {
            let mut guard = done.0.lock().unwrap();
            loop {
                let (g, _) = done.1.wait_timeout_while(guard, POLL, |d| !*d).unwrap();
                if *g {
                    break;
                }
                drop(g);
                let h = (gauge.held)(pid);
                {
                    let mut p = peak_ref.lock().unwrap();
                    *p = (*p).max(h);
                }
                lease_ref.update_actual(h);
                if let Ok(r) = (gauge.room)()
                    && r < gauge.floor
                {
                    if child.lock().unwrap().kill().is_ok() {
                        stopped.store(true, Ordering::SeqCst);
                        note(format_args!(
                            "{}G free, under {}G: stopped {what}",
                            r >> 30,
                            gauge.floor >> 30
                        ));
                    }
                    break;
                }
                guard = done.0.lock().unwrap();
            }
        });
        let stdout = read(&mut out);
        let stderr = e.join().unwrap();
        let status = loop {
            if let Some(status) = child.lock().unwrap().try_wait()? {
                break status;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        Ok((stdout, stderr, status))
    })?;
    let observed_peak = *peak.lock().unwrap();
    if stopped.load(Ordering::SeqCst) {
        if observed_peak > RESERVE {
            lease.record_peak(observed_peak);
        }
        return Err(err(format!(
            "{what} was stopped: the job ran short of memory"
        )));
    }
    lease.record_peak(observed_peak);
    Ok(Output {
        status,
        stdout: stdout?,
        stderr: stderr?,
    })
}
#[cfg(test)]
mod tests {
    use super::batches::{batch_pools, within_batches_with_pools};
    use super::*;
    use std::sync::{Arc, Mutex};
    const G: i128 = 1 << 30;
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
    /// In a heavy slot or on a self-hosted runner, no more side by side
    /// than [`SHARED`], however much is free: the 62G, 12-thread machine of
    /// #1681 started eight in a slot, and a runner's job there reached 48G.
    /// On GitHub's own runners, or with neither, what memory and cores give.
    #[test]
    fn a_run_sharing_its_machine_runs_no_more_than_its_share() {
        let os = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(shared(None, None), None);
        assert_eq!(shared(os(""), None), None);
        assert_eq!(shared(os("1"), None), Some(SHARED));
        assert_eq!(shared(os("all"), None), Some(SHARED));
        assert_eq!(shared(None, os("self-hosted")), Some(SHARED));
        assert_eq!(shared(None, os("github-hosted")), None);
        assert_eq!(shared(None, os("")), None);
        assert_eq!(shared(os("1"), os("github-hosted")), Some(SHARED));
        assert_eq!(sized(Ok(60 * G), 12, shared(None, os("self-hosted"))), 2);
        assert_eq!(sized(Ok(60 * G), 12, shared(os("1"), None)), 2);
        assert_eq!(sized(Ok(60 * G), 12, None), 12);
        assert_eq!(sized(Ok(6 * G), 12, shared(os("1"), None)), 1);
        assert_eq!(sized(Err(err("unknown")), 12, shared(os("1"), None)), 1);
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
        let e =
            guarded_within(&gauge, cmd("sleep", &["10"]), "a slow whole evaluation").unwrap_err();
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
        let holder_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));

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
        let err =
            guarded_within_pool(&gauge, &pool, cmd("sleep", &["10"]), "batch 16").unwrap_err();
        assert!(err.to_string().contains("ran short of memory"), "{err}");
        assert_eq!(pool.expected(), Some(11 * G));
    }

    #[test]
    fn parallel_batches_stops_lone_multi_item_batch_below_floor_on_unshared_host_without_retrying()
    {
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
}
