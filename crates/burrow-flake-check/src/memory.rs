//! Bound concurrent evaluations by both the machine and every visible
//! cgroup ancestor. An unreadable limit means one evaluation, never infinity.
//! What one evaluation holds isn't known before it runs, so the room left
//! is watched while they do: a new one starts only with [`RESERVE`] free,
//! and below [`FLOOR`] the biggest but the eldest is stopped, to run again alone.
use super::*;
use std::ffi::OsStr;
fn read(p: &Path) -> Result<String> {
    Ok(fs::read_to_string(p)?)
}
fn number(p: &Path) -> Result<i128> {
    Ok(i128::from(read(p)?.trim().parse::<u64>()?))
}
fn field(text: &str, key: &str) -> Result<i128> {
    text.lines()
        .find_map(|l| {
            let mut w = l.split_whitespace();
            if w.next() == Some(key) {
                w.next()?.parse::<u64>().ok().map(i128::from)
            } else {
                None
            }
        })
        .ok_or_else(|| err(format!("missing {key}")))
}
fn unescape(s: &str) -> String {
    s.replace("\\040", " ").replace("\\011", "\t")
}
fn room() -> Result<i128> {
    // MEMINFO and CGROUP_PROC stand in for /proc/meminfo and /proc/self in
    // tests, which give the machine's free memory rather than read it.
    let meminfo = env::var_os("MEMINFO")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/proc/meminfo".into());
    let mut free = field(&read(&meminfo)?, "MemAvailable:")? * 1024;
    let proc = env::var_os("CGROUP_PROC")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/proc/self".into());
    if !proc.join("cgroup").try_exists()? {
        return Ok(free);
    }
    let cg = read(&proc.join("cgroup")).map_err(|_| err("its cgroups couldn't be read"))?;
    let mounts = read(&proc.join("mountinfo")).map_err(|_| err("its cgroups couldn't be read"))?;
    let mut selected = None;
    for l in cg.lines() {
        let p: Vec<_> = l.splitn(3, ':').collect();
        if p.len() != 3 {
            return Err(err("bad cgroup"));
        }
        if p[1].split(',').any(|x| x == "memory") {
            selected = Some((false, p[2]));
            break;
        } else if p[1].is_empty() {
            selected = Some((true, p[2]));
        }
    }
    let Some((v2, job)) = selected else {
        return Ok(free);
    };
    let mut best: Option<(String, PathBuf)> = None;
    for l in mounts.lines() {
        let p: Vec<_> = l.split_whitespace().collect();
        let Some(dash) = p.iter().position(|x| *x == "-") else {
            continue;
        };
        if p.len() <= dash + 3 || p.len() < 6 {
            continue;
        }
        if v2 {
            if p[dash + 1] != "cgroup2" {
                continue;
            }
        } else if p[dash + 1] != "cgroup" || !p[dash + 3].split(',').any(|x| x == "memory") {
            continue;
        }
        let r = unescape(p[3]);
        let r = if r == "/" { String::new() } else { r };
        if job != r && !job.starts_with(&format!("{r}/")) {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| r.len() < b.len()) {
            best = Some((r, PathBuf::from(unescape(p[4]))));
        }
    }
    let (r, top) = best.ok_or_else(|| err("memory cgroup isn't mounted here"))?;
    let mut at = top.join(job[r.len()..].trim_start_matches('/'));
    if !at.is_dir() {
        return Err(err(format!("memory cgroup isn't at {}", s(&at))));
    }
    let (max, held, cache) = if v2 {
        ("memory.max", "memory.current", "inactive_file")
    } else {
        (
            "memory.limit_in_bytes",
            "memory.usage_in_bytes",
            "total_inactive_file",
        )
    };
    loop {
        let file = at.join(max);
        if file.try_exists()? {
            let limit = read(&file).map_err(|_| err(format!("{} can't be read", s(&file))))?;
            if limit.trim() != "max" {
                let limit: i128 = limit
                    .trim()
                    .parse::<u64>()
                    .map(i128::from)
                    .map_err(|_| err(format!("{} can't be read", s(&file))))?;
                if limit < 1i128 << 62 {
                    let remaining = (|| -> Result<i128> {
                        Ok(limit - number(&at.join(held))?
                            + field(&read(&at.join("memory.stat"))?, cache)?)
                    })()
                    .map_err(|_| {
                        err(format!(
                            "{} has a limit but doesn't say what it holds",
                            s(&at)
                        ))
                    })?;
                    free = free.min(remaining);
                }
            }
        }
        if at == top {
            break;
        }
        if !at.pop() {
            return Err(err("cgroup ancestor escaped mount"));
        }
    }
    Ok(free)
}
/// What an evaluation needs free to start, and so what `side` gives each.
/// Evaluations grow as they run, so this is what one comes to hold, not what
/// it starts with. On a 16G hosted runner, four side by side ran it out
/// nineteen times in one negative (#1667's, on 2026-11-28): the watch
/// stopped evaluations holding up to 4G (rounded down), nine of them 3G or
/// more, and they ran again alone for 33 minutes. To measure again, grep a
/// gate's or negative's log for `side by side: stopped` and read the figure
/// in brackets: a floor, as the watch stops one before it's done growing.
const RESERVE: i128 = 4 << 30;
/// Below this much free the evaluations side by side hold more than the
/// job has: two `agents` together ran a 16G hosted runner out (#1484).
const FLOOR: i128 = 1 << 30;
/// How often the watch reads the room left. An evaluation grows by tens of
/// megabytes a second, well inside [`FLOOR`] between two reads.
const POLL: std::time::Duration = std::time::Duration::from_millis(200);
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
/// How many evaluations side by side `free` and `cores` give: a core and
/// [`RESERVE`] each, and always one.
fn fits(free: i128, cores: usize) -> usize {
    cores.min((free / RESERVE).max(1) as usize).max(1)
}
/// How many run side by side, for the rest of the run: what the job's
/// memory and cores give at its start, one fewer after each stop, never
/// fewer than one. A stop says the run's evaluations hold more than
/// [`RESERVE`], so starting as many again would only stop another.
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
/// most, however much is free. Other runs share it too (slots' gates,
/// runners' jobs, proofs, the system's update), and the room free when a run
/// starts is room their evaluations, and its own, have yet to grow into: on
/// a 62G machine with two slots, one gate there started eight, which grew to
/// 30G beside others' 23G, and the system's guard killed the update; a
/// self-hosted runner's job there, sized as if alone, reached 48G (#1681).
/// One of a gate's plan has reached 6G, one of a whole check 8 to 10G, so
/// two keep a run near 20G at worst. A stopgap: #1681's bound replaces it.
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
/// What `free` and `cores` give, within what a run that shares its machine
/// may have.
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
    Side::new(sized(
        room(),
        cores,
        shared(
            env::var_os("HEAVY_SLOT").as_deref(),
            env::var_os("RUNNER_ENVIRONMENT").as_deref(),
        ),
    ))
}
/// What the watch reads: the room left, and what a process holds.
pub struct Gauge {
    room: Box<dyn Fn() -> Result<i128> + Sync>,
    held: Box<dyn Fn(u32) -> i128 + Sync>,
}
impl Gauge {
    fn machine() -> Self {
        Gauge {
            room: Box::new(room),
            held: Box::new(|pid| {
                read(Path::new(&format!("/proc/{pid}/status")))
                    .ok()
                    .and_then(|t| field(&t, "VmRSS:").ok())
                    .map_or(0, |kb| kb * 1024)
            }),
        }
    }
}
/// A process a task runs under the watch.
struct Running {
    task: usize,
    pid: u32,
    child: std::sync::Arc<std::sync::Mutex<std::process::Child>>,
    what: String,
    stopped: bool,
}
#[derive(Default)]
struct Watch {
    running: std::sync::Mutex<Vec<Running>>,
    /// Each task stopped, and what it was running.
    stopped: std::sync::Mutex<Vec<(usize, String)>>,
}
/// Which of these to stop when the room runs out, by what each holds, in
/// the order they started: the biggest but the eldest, which is the furthest
/// on. None while there's one alone: nothing else of the job's to blame.
fn victim(held: &[i128]) -> Option<usize> {
    (1..held.len()).max_by_key(|&i| (held[i], i))
}
impl Watch {
    /// One look at the room left: below [`FLOOR`], stop one, and run one
    /// fewer side by side from here on. Not while one stopped still holds
    /// its memory, or the next look would stop another for what that one is
    /// already giving back.
    fn look(&self, gauge: &Gauge, side: &Side) {
        let Ok(room) = (gauge.room)() else {
            return;
        };
        if room >= FLOOR {
            return;
        }
        let mut running = self.running.lock().unwrap();
        if running.iter().any(|r| r.stopped) {
            return;
        }
        let held: Vec<_> = running.iter().map(|r| (gauge.held)(r.pid)).collect();
        let Some(i) = victim(&held) else {
            return;
        };
        let r = &mut running[i];
        if r.child.lock().unwrap().kill().is_ok() {
            r.stopped = true;
            self.stopped.lock().unwrap().push((r.task, r.what.clone()));
            note(format_args!(
                "{}G free, under {}G, with {} side by side: stopped {} ({}G), to run again alone once the rest have",
                room >> 30,
                FLOOR >> 30,
                held.len(),
                r.what,
                held[i] >> 30
            ));
            if let Some(n) = side.fewer() {
                note(format_args!("{n} side by side from here on"));
            }
        }
    }
}
/// The task one worker runs, for what it runs under the watch.
pub struct Slot<'a> {
    task: usize,
    watch: Option<&'a Watch>,
}
impl Slot<'_> {
    /// Outside [`parallel`]: nothing to share the room with, so no watch.
    pub fn alone() -> Slot<'static> {
        Slot {
            task: 0,
            watch: None,
        }
    }
    /// The command's output, as [`Command::output`] gives it, `what` naming
    /// it should the watch stop it, which makes it an error.
    pub fn output(&self, mut c: Command, what: &str) -> Result<Output> {
        let Some(watch) = self.watch else {
            return output(c);
        };
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn()?;
        let pid = child.id();
        let (mut out, mut errs) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let child = std::sync::Arc::new(std::sync::Mutex::new(child));
        watch.running.lock().unwrap().push(Running {
            task: self.task,
            pid,
            child: child.clone(),
            what: what.to_string(),
            stopped: false,
        });
        let read = |r: &mut dyn io::Read| {
            let mut v = Vec::new();
            r.read_to_end(&mut v).map(|_| v)
        };
        let (stdout, stderr) = std::thread::scope(|s| {
            let e = s.spawn(|| read(&mut errs));
            (read(&mut out), e.join().unwrap())
        });
        let status = loop {
            if let Some(status) = child.lock().unwrap().try_wait()? {
                break status;
            }
            std::thread::sleep(POLL);
        };
        let stopped = {
            let mut running = watch.running.lock().unwrap();
            let i = running.iter().position(|r| r.pid == pid).unwrap();
            running.remove(i).stopped
        };
        if stopped {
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
/// order. Each worker owns its evaluator and roots, never a shell job table.
/// A task starts only while [`RESERVE`] is free and fewer than [`Side`]
/// run (or nothing else runs), and one the watch stopped runs again, alone,
/// once the rest have.
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    side: &Side,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Vec<R> {
    within(&Gauge::machine(), items, side, f)
}
/// Like [`parallel`], but stops admitting or retrying remaining items once
/// `stop` becomes `true`. Unstarted items return `None`.
pub fn parallel_until<T: Sync, R: Send>(
    items: &[T],
    side: &Side,
    stop: &std::sync::atomic::AtomicBool,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Vec<Option<R>> {
    within_until(&Gauge::machine(), items, side, stop, f)
}
fn within<T: Sync, R: Send>(
    gauge: &Gauge,
    items: &[T],
    side: &Side,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Vec<R> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    within_until(gauge, items, side, &stop, f)
        .into_iter()
        .map(|r| r.expect("unstoppable run produces every item"))
        .collect()
}
fn within_until<T: Sync, R: Send>(
    gauge: &Gauge,
    items: &[T],
    side: &Side,
    stop: &std::sync::atomic::AtomicBool,
    f: impl Fn(&T, &Slot) -> R + Sync,
) -> Vec<Option<R>> {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let next = AtomicUsize::new(0);
    let busy = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let admit = Mutex::new(());
    let watch = Watch::default();
    let results: Vec<_> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..side.get().min(items.len()))
            .map(|_| {
                scope.spawn(|| {
                    loop {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        // One worker at a time looks and takes its place, so
                        // only one takes the start an idle job allows.
                        let turn = admit.lock().unwrap();
                        let mut aborted = false;
                        loop {
                            if stop.load(Ordering::Acquire) {
                                aborted = true;
                                break;
                            }
                            let busy = busy.load(Ordering::SeqCst);
                            let idle = busy == 0;
                            let full = busy >= side.get();
                            let short = (gauge.room)().is_ok_and(|r| r < RESERVE);
                            if idle || !(full || short) {
                                break;
                            }
                            std::thread::sleep(POLL);
                        }
                        if aborted || stop.load(Ordering::Acquire) {
                            drop(turn);
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        if i >= items.len() {
                            break;
                        }
                        busy.fetch_add(1, Ordering::SeqCst);
                        drop(turn);
                        let slot = Slot {
                            task: i,
                            watch: Some(&watch),
                        };
                        let r = f(&items[i], &slot);
                        busy.fetch_sub(1, Ordering::SeqCst);
                        if !watch.stopped.lock().unwrap().iter().any(|(t, _)| *t == i) {
                            *results[i].lock().unwrap() = Some(r);
                        }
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
    for (i, what) in watch.stopped.into_inner().unwrap() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        note(format_args!("running {what} again, alone"));
        *results[i].lock().unwrap() = Some(f(&items[i], &Slot::alone()));
    }
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap())
        .collect()
}
/// Run a single memory-heavy command under admission (`room() >= RESERVE`)
/// and a runtime watch (`room() < FLOOR` stops it), so a bulk evaluation never
/// starves the machine before falling back.
pub fn guarded(c: Command, what: &str) -> Result<Output> {
    guarded_within(&Gauge::machine(), c, what)
}
fn guarded_within(gauge: &Gauge, mut c: Command, what: &str) -> Result<Output> {
    use std::sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    struct Done<'a>(&'a (Mutex<bool>, Condvar));
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    match (gauge.room)() {
        Ok(free) if free < RESERVE => {
            return Err(err(format!(
                "{what}: {}G free, under {}G reserve",
                free >> 30,
                RESERVE >> 30
            )));
        }
        Err(e) => return Err(err(format!("{what}: memory limit is unknown ({e})"))),
        Ok(_) => {}
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn()?;
    let (mut out, mut errs) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let child = Arc::new(Mutex::new(child));
    let done = (Mutex::new(false), Condvar::new());
    let stopped = AtomicBool::new(false);
    let read = |r: &mut dyn io::Read| {
        let mut v = Vec::new();
        r.read_to_end(&mut v).map(|_| v)
    };
    let (stdout, stderr, status) = std::thread::scope(|s| -> Result<_> {
        let _finish = Done(&done);
        let e = s.spawn(|| read(&mut errs));
        s.spawn(|| {
            let mut guard = done.0.lock().unwrap();
            loop {
                let (g, _) = done.1.wait_timeout_while(guard, POLL, |d| !*d).unwrap();
                if *g {
                    break;
                }
                drop(g);
                if let Ok(r) = (gauge.room)()
                    && r < FLOOR
                {
                    if child.lock().unwrap().kill().is_ok() {
                        stopped.store(true, Ordering::SeqCst);
                        note(format_args!(
                            "{}G free, under {}G: stopped {what}",
                            r >> 30,
                            FLOOR >> 30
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
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        Ok((stdout, stderr, status))
    })?;
    if stopped.load(Ordering::SeqCst) {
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
#[cfg(test)]
mod tests {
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
    /// Evaluations that each grow to 4G after they start (as #1667's did),
    /// in a job with room for two of them and not three, started three side by
    /// side, as an estimate one too many would. Each start finds the room
    /// it needs, as the others are still growing, so the watch stops one;
    /// from then on two run, which always fit, and nothing else is
    /// stopped. Every task ends, the one stopped once more alone.
    ///
    /// What a task holds is what its process has grown to by now, from when
    /// it wrote its pid until it dies (a zombie holds nothing), so a
    /// stopped one gives its memory back when it's killed, as it would.
    #[test]
    fn a_stop_leaves_the_run_fewer_side_by_side() {
        use std::time::SystemTime;
        const ROOM: i128 = 10 * G;
        const HOLDS: i128 = 4 * G;
        const GROW: f64 = 0.5;
        let dir = std::env::temp_dir().join(format!("memory-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let pids = dir.clone();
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
        };
        let stops = std::sync::atomic::AtomicUsize::new(0);
        let results = within(&gauge, &[(); 8], &Side::new(3), |(), slot| {
            let at = dir.join(format!("{:?}", std::thread::current().id()));
            let script = format!("echo $$ > '{}'; exec sleep 1", s(&at));
            let o = slot.output(cmd("sh", &["-c", &script]), "a growing evaluation");
            let _ = fs::remove_file(&at);
            if o.is_err() {
                stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            o.is_ok_and(|o| o.status.success())
        });
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(results, vec![true; 8]);
        let stops = stops.into_inner();
        assert!(stops <= 1, "{stops} stopped");
    }
    /// A job with 15G (a 16G hosted runner's) and four cores evaluating two
    /// checks of 8G and three of 1G, the two big ones first, as the negative
    /// put `agents`'s base and negative tree side by side (#1484). A task
    /// holds its weight while its process runs, a big one for longer; the
    /// gauge says what the job's tasks leave, and what a process holds by
    /// how long it sleeps.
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
        };
        // Each task that ran to its end: its weight, and what the job held.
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
        });
        assert_eq!(results, vec![true; 5]);
        let ends = ends.into_inner().unwrap();
        assert_eq!(ends.len(), 5, "{ends:?}");
        // A small one can end before the watch has looked; a big one can't.
        assert!(
            ends.iter().all(|&(w, held)| w < 8 || held <= 15),
            "{ends:?}"
        );
        // The one stopped ran again alone.
        assert!(ends.contains(&(8, 8)), "{ends:?}");
    }
    /// With less than [`RESERVE`] free (but more than [`FLOOR`], so the
    /// watch stops nothing), only one task may take the start an idle job
    /// allows, however many workers find it idle at once. The gauge holds
    /// each worker that reads the room until all four are reading it, or
    /// a while has passed: four that each saw the job idle would then all
    /// start.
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
                let wait = std::time::Duration::from_millis(100);
                n = all.wait_timeout_while(n, wait, |n| *n < SIDE).unwrap().0;
                *n -= 1;
                Ok(RESERVE - G / 2)
            }),
            held: Box::new(|_| 0),
        };
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        within(&gauge, &[(); SIDE], &Side::new(SIDE), |_, _| {
            most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(50));
            now.fetch_sub(1, Ordering::SeqCst);
        });
        assert_eq!(most.into_inner(), 1);
    }
    /// Without the watch, as one evaluation alone, a command runs as
    /// [`Command::output`] would run it.
    #[test]
    fn alone_is_plain_output() {
        let o = Slot::alone()
            .output(cmd("sh", &["-c", "echo out; echo err >&2; exit 3"]), "it")
            .unwrap();
        assert_eq!((o.stdout, o.stderr), (b"out\n".to_vec(), b"err\n".to_vec()));
        assert_eq!(o.status.code(), Some(3));
    }
    #[test]
    fn guarded_refuses_when_room_is_under_reserve_or_unknown() {
        let sentinel = std::env::temp_dir().join(format!("guarded-refuse-{}", std::process::id()));
        let _ = fs::remove_file(&sentinel);
        let short = Gauge {
            room: Box::new(|| Ok(RESERVE - G)),
            held: Box::new(|_| 0),
        };
        let e = guarded_within(&short, cmd("touch", &[s(&sentinel)]), "bulk eval").unwrap_err();
        assert!(e.to_string().contains("reserve"), "{e}");
        assert!(!sentinel.exists());
        let unknown = Gauge {
            room: Box::new(|| Err(err("no cgroup"))),
            held: Box::new(|_| 0),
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
        let ran = parallel_until(&items, &side, &stop, |item, _| {
            if *item == 0 {
                stop.store(true, Ordering::Release);
            }
            *item
        });
        assert_eq!(ran, vec![Some(0), None, None, None, None]);
    }
}
