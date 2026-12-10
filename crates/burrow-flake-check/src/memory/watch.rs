//! Process RSS/memory watch and per-worker execution [`Slot`].
use super::{Gauge, POLL, Side, note};
use crate::reserve::{LeaseGuard, RESERVE};
use crate::{Command, Output, Result, Stdio, err, io};
use std::sync::{Arc, Mutex};

/// A process a task runs under the watch.
pub(super) struct Running {
    pub(super) task: usize,
    pub(super) pid: u32,
    pub(super) child: Arc<Mutex<std::process::Child>>,
    pub(super) what: String,
    pub(super) stopped: bool,
    pub(super) splittable: bool,
    pub(super) peak: i128,
    pub(super) lease: Option<Arc<LeaseGuard>>,
}
#[derive(Default)]
pub(super) struct Watch {
    pub(super) running: Mutex<Vec<Running>>,
    /// Each task stopped, and what it was running.
    pub(super) stopped: Mutex<Vec<(usize, String)>>,
}
/// Which of these to stop when the room runs out, by what each holds, in
/// the order they started: the biggest but the eldest, which is the furthest
/// on. None while there's one alone: nothing else of the job's to blame.
pub(super) fn victim(held: &[i128]) -> Option<usize> {
    (1..held.len()).max_by_key(|&i| (held[i], i))
}
impl Watch {
    /// One look at the room left: updates each running evaluation's observed
    /// RSS/peak and, below `gauge.floor`, stops the biggest non-eldest
    /// evaluation, or a lone one alongside another active lease, on a shared
    /// host, or batching several. A stopped batch goes back to be split, any
    /// other stopped beside another runs again alone later, and a stop beside
    /// another leaves one fewer side by side.
    pub(super) fn look(&self, gauge: &Gauge, side: &Side) {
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
    pub(super) fn parallel(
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
    pub(super) fn solo(lease: Arc<LeaseGuard>, gauge: &'a Gauge) -> Slot<'a> {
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
    pub(super) fn was_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn record_observed(&self, peak: i128) {
        let mut p = self.peak.lock().unwrap();
        *p = (*p).max(peak);
    }
    pub(super) fn peak(&self) -> i128 {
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
