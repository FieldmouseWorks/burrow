//! S3 admission for judge looks and builds:
//! - Settings admission (`burrow_settings::Config::decision` + `Layer::Review`),
//!   failing closed when settings or the pipeline switch are unreadable;
//! - Usage holds (`jobs/.usage-holds.json` / `.usage.json`) and live meters
//!   (`burrow_usage_reset::meter::Snapshot`);
//! - Bounded concurrency under S3 (`parallel` and `proj.maxJobs`, counting
//!   active `proj` slots via read-only non-blocking `flock` probes so judge
//!   looks never start unboundedly);
//! - Active-unit tracking and pause vacating so per-repo pauses, scoped holds,
//!   and global pipeline drops immediately stop every active or re-adopted
//!   judge look/build unit (zero wakeups / zero CPU when idle, I4).

use burrow_producer::serve::Work;
use burrow_settings::pipeline::Layer;
use burrow_usage_reset::meter::Snapshot;
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HOLDS_FILE: &str = ".usage-holds.json";
const LEGACY_HOLDS_FILE: &str = ".usage.json";
const LEGACY_OWNER_PREFIX: &str = ".usage-owner-";
const SLOT_POLL: Duration = Duration::from_millis(100);
const VACATE_POLL: Duration = Duration::from_millis(100);

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Check whether `repo` is admitted for `Layer::Review` under live settings:
/// pipeline level at or above `review`, repo permitted, and not vacated.
/// Unreadable settings or pipeline level fail closed.
pub fn repo_admitted(settings: &burrow_settings::Config, repo: &str) -> Result<(), String> {
    let decision = settings.decision(repo)?;
    if !decision.admits(Layer::Review) {
        return Err(format!(
            "{repo} is not admitted in review layer (pipeline {}, permitted {})",
            decision.level, decision.permitted
        ));
    }
    if decision.vacate {
        return Err(format!("{repo} is paused in settings"));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
struct HoldRecord {
    #[serde(default)]
    owner: bool,
    until: i64,
    #[serde(default)]
    job: String,
    at: i64,
    #[serde(default)]
    back: Option<i64>,
    #[serde(default)]
    last: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct HoldStore {
    holds: BTreeMap<String, HoldRecord>,
}

fn meter_recovered(meters: Option<&Path>, engine: &str, refused_at: i64, now: i64) -> bool {
    let Some(dir) = meters else {
        return false;
    };
    Snapshot::read(dir, engine, now as f64)
        .is_some_and(|m| m.room() && m.requested_at.is_some_and(|req| req > refused_at as f64))
}

fn read_holds(dir: Option<&Path>) -> BTreeMap<String, HoldRecord> {
    let Some(dir) = dir else {
        return BTreeMap::new();
    };
    if let Ok(bytes) = fs::read(dir.join(HOLDS_FILE))
        && let Ok(store) = serde_json::from_slice::<HoldStore>(&bytes)
    {
        return store.holds;
    }
    let Ok(bytes) = fs::read(dir.join(LEGACY_HOLDS_FILE)) else {
        return BTreeMap::new();
    };
    if let Ok(store) = serde_json::from_slice::<HoldStore>(&bytes) {
        return store.holds;
    }
    let Ok(mut legacy) = serde_json::from_slice::<HoldRecord>(&bytes) else {
        return BTreeMap::new();
    };
    let is_owner_mirror = legacy
        .job
        .strip_prefix(LEGACY_OWNER_PREFIX)
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()));
    if is_owner_mirror {
        legacy.owner = true;
        BTreeMap::from([("*".to_owned(), legacy)])
    } else {
        BTreeMap::from([("claude".to_owned(), legacy)])
    }
}

/// Check whether `engine` is free of active usage holds and meter exhaustion.
pub fn usage_admitted(
    usage_holds: Option<&Path>,
    meters: Option<&Path>,
    engine: &str,
    now: i64,
) -> Result<(), String> {
    let holds = read_holds(usage_holds);
    if let Some(h) = holds.get("*").filter(|h| h.back.is_none() && h.until > now) {
        return Err(format!(
            "usage is paused across all engines until {}",
            h.until
        ));
    }
    if let Some(h) = holds
        .get(engine)
        .filter(|h| h.back.is_none() && h.until > now)
    {
        let refused_at = h.last.unwrap_or(h.at);
        if h.owner || !meter_recovered(meters, engine, refused_at, now) {
            return Err(format!(
                "{engine} is held by a usage limit until {}",
                h.until
            ));
        }
    }
    if let Some(dir) = meters
        && let Some(snap) = Snapshot::read(dir, engine, now as f64)
        && snap.short(100.0)
    {
        return Err(format!("{engine} usage meter reports no room"));
    }
    Ok(())
}

/// Count how many `proj` slots (`jobs/.slots/1..=max_jobs`) are currently held
/// by active `proj` turns, using non-blocking read-only shared `flock` probes
/// that release immediately.
pub fn count_proj_busy_slots(jobs_dir: &Path, max_jobs: usize) -> usize {
    let slots_dir = jobs_dir.join(".slots");
    let mut busy = 0;
    for i in 1..=max_jobs {
        let path = slots_dir.join(i.to_string());
        let Ok(file) = File::open(&path) else {
            continue;
        };
        if matches!(
            flock(&file, FlockOperation::NonBlockingLockShared),
            Err(Errno::WOULDBLOCK)
        ) {
            busy += 1;
        }
    }
    busy
}

struct SlotState {
    active: usize,
    next_ticket: u64,
    line: VecDeque<u64>,
}

/// FIFO concurrency gate bounding judge looks under S3 (`parallel` and
/// `max_jobs`, accounting for active `proj` slots when configured).
pub struct SlotGate {
    parallel: usize,
    max_jobs: usize,
    jobs_dir: Option<PathBuf>,
    state: Mutex<SlotState>,
    changed: Condvar,
}

impl SlotGate {
    pub fn new(parallel: usize, max_jobs: usize, jobs_dir: Option<PathBuf>) -> Self {
        let parallel = parallel.max(1);
        let max_jobs = max_jobs.max(1);
        Self {
            parallel,
            max_jobs,
            jobs_dir,
            state: Mutex::new(SlotState {
                active: 0,
                next_ticket: 0,
                line: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
    }

    /// Reserve a slot immediately for a re-adopted live look so restarted
    /// producers never exceed concurrency caps while adopted looks still run.
    pub fn reserve_adopted(self: &Arc<Self>) -> SlotLease {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.active += 1;
        SlotLease {
            gate: Arc::clone(self),
        }
    }

    /// Acquire a look slot in FIFO order, re-checking settings admission,
    /// usage holds, and `work` cancellation while waiting.
    #[allow(clippy::too_many_arguments)]
    pub fn acquire(
        self: &Arc<Self>,
        repo: &str,
        settings: &burrow_settings::Config,
        usage_holds: Option<&Path>,
        meters: Option<&Path>,
        engine: &str,
        work: &Work,
        until: Instant,
    ) -> Result<SlotLease, String> {
        let ticket = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let t = s.next_ticket;
            s.next_ticket += 1;
            s.line.push_back(t);
            t
        };
        let _ticket_guard = TicketGuard { gate: self, ticket };
        loop {
            if work.draining() {
                return Err("producer is draining for restart".into());
            }
            if work.abandoned() {
                return Err("its request was abandoned".into());
            }
            repo_admitted(settings, repo)?;
            usage_admitted(usage_holds, meters, engine, now_secs())?;
            let proj_busy = self
                .jobs_dir
                .as_deref()
                .map_or(0, |d| count_proj_busy_slots(d, self.max_jobs));
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let at_front = s.line.front() == Some(&ticket);
            if at_front && s.active < self.parallel && proj_busy + s.active < self.max_jobs {
                s.line.pop_front();
                s.active += 1;
                self.changed.notify_all();
                return Ok(SlotLease {
                    gate: Arc::clone(self),
                });
            }
            let now = Instant::now();
            if now >= until {
                return Err("timed out waiting for a judge look slot".into());
            }
            let nap = until.saturating_duration_since(now).min(SLOT_POLL);
            let _ = self
                .changed
                .wait_timeout(s, nap)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct TicketGuard<'a> {
    gate: &'a SlotGate,
    ticket: u64,
}

impl Drop for TicketGuard<'_> {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = s.line.iter().position(|&t| t == self.ticket) {
            s.line.remove(pos);
            self.gate.changed.notify_all();
        }
    }
}

/// RAII slot lease releasing a judge look slot on drop.
pub struct SlotLease {
    gate: Arc<SlotGate>,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        s.active = s.active.saturating_sub(1);
        self.gate.changed.notify_all();
    }
}

/// Callback invoked when pause vacating cancels a registered unit.
pub type VacateAction = Box<dyn Fn() + Send + Sync>;

struct TrackedUnit {
    repo: String,
    cancel: Arc<AtomicBool>,
    vacated: Arc<AtomicBool>,
    on_vacate: VacateAction,
    stopped: bool,
}

struct WatcherState {
    shutdown: bool,
    units: BTreeMap<String, TrackedUnit>,
}

/// Watches live settings whenever at least one look or build unit is active
/// (sleeping on a condvar with zero wakeups when idle, I4) and immediately
/// vacates any unit whose repository is paused or whose layer is lowered.
pub struct VacateWatcher {
    shared: Arc<(Mutex<WatcherState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl VacateWatcher {
    pub fn start(settings: burrow_settings::Config) -> Self {
        let shared = Arc::new((
            Mutex::new(WatcherState {
                shutdown: false,
                units: BTreeMap::new(),
            }),
            Condvar::new(),
        ));
        let bg = Arc::clone(&shared);
        let thread = thread::spawn(move || {
            let mut state = bg.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if state.shutdown {
                    return;
                }
                if state.units.is_empty() {
                    state = bg.1.wait(state).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let check: Vec<(String, String)> = state
                    .units
                    .iter()
                    .filter(|(_, u)| !u.stopped)
                    .map(|(k, u)| (k.clone(), u.repo.clone()))
                    .collect();
                drop(state);

                let mut to_vacate = Vec::new();
                for (key, repo) in check {
                    if repo_admitted(&settings, &repo).is_err() {
                        to_vacate.push(key);
                    }
                }

                let mut actions: Vec<(Arc<AtomicBool>, Arc<AtomicBool>, VacateAction)> = Vec::new();
                state = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                for key in to_vacate {
                    if let Some(mut entry) = state.units.remove(&key) {
                        entry.stopped = true;
                        actions.push((entry.cancel, entry.vacated, entry.on_vacate));
                    }
                }
                if !actions.is_empty() {
                    drop(state);
                    for (cancel, vacated, action) in actions {
                        vacated.store(true, Ordering::SeqCst);
                        cancel.store(true, Ordering::SeqCst);
                        action();
                    }
                    state = bg.0.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                if state.shutdown {
                    return;
                }
                let (next, _) =
                    bg.1.wait_timeout(state, VACATE_POLL)
                        .unwrap_or_else(|e| e.into_inner());
                state = next;
            }
        });
        Self {
            shared,
            thread: Some(thread),
        }
    }

    /// Register a live unit for pause vacating. Returns a registration token
    /// (unregistered on drop or via [`VacateWatcher::unregister`]).
    pub fn register(
        &self,
        key: String,
        repo: String,
        cancel: Arc<AtomicBool>,
        vacated: Arc<AtomicBool>,
        on_vacate: VacateAction,
    ) {
        let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        state.units.insert(
            key,
            TrackedUnit {
                repo,
                cancel,
                vacated,
                on_vacate,
                stopped: false,
            },
        );
        self.shared.1.notify_all();
    }

    /// Remove a unit from pause watching once it has ended or been drained.
    pub fn unregister(&self, key: &str) {
        let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        state.units.remove(key);
    }
}

impl Drop for VacateWatcher {
    fn drop(&mut self) {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            self.shared.1.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}
