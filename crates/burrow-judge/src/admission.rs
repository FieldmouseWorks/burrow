//! S3 admission for judge looks and builds:
//! - Settings admission (`burrow_settings::Config::decision` + `Layer::Review`),
//!   failing closed when settings or the pipeline switch are unreadable;
//! - Usage holds (`jobs/.usage-holds.json` / `.usage.json`) and live meters
//!   (`burrow_usage_reset::meter::Snapshot`);
//! - Bounded concurrency under S3 (`parallel` and `proj.maxJobs`, acquiring
//!   read-only `flock(LOCK_EX | LOCK_NB)` leases on `jobs/.slots/1..=max_jobs`
//!   so `proj` and `autoland-judge` serialize atomically without exceeding
//!   `max_jobs`);
//! - Active-unit tracking and pause vacating so per-repo pauses, scoped holds,
//!   and global pipeline drops immediately stop every active or re-adopted
//!   judge look/build unit (zero wakeups / zero CPU when idle, I4).

pub use crate::vacate::{VacateAction, VacateWatcher};
use burrow_producer::serve::Work;
use burrow_settings::pipeline::Layer;
use burrow_usage_reset::meter::{FRESH, Snapshot};
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HOLDS_FILE: &str = ".usage-holds.json";
const LEGACY_HOLDS_FILE: &str = ".usage.json";
const LEGACY_OWNER_PREFIX: &str = ".usage-owner-";
const LEGACY_ADMISSION_PREFIX: &str = ".usage-release-";
const ALL_ENGINES: &str = "*";
const DEFAULT_ENGINE: &str = "claude";
const LEGACY_API_ENGINE: &str = "claude-api";
const STORE_VERSION: u32 = 2;
const SLOT_POLL: Duration = Duration::from_millis(100);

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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldRecord {
    #[serde(default)]
    owner: bool,
    #[serde(default)]
    login: bool,
    until: i64,
    #[serde(default)]
    said: String,
    #[serde(default)]
    job: String,
    at: i64,
    #[serde(default)]
    back: Option<i64>,
    #[serde(default)]
    admission: Option<i64>,
    #[serde(default)]
    told: i64,
    #[serde(default)]
    last: Option<i64>,
}

impl HoldRecord {
    fn refused(&self) -> i64 {
        self.last.unwrap_or(self.at)
    }

    fn release_cutoff(&self) -> Option<i64> {
        self.back.map(|back| {
            if self.owner && back == self.until {
                back - 1
            } else {
                back
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HoldStore {
    version: u32,
    #[serde(default)]
    holds: BTreeMap<String, HoldRecord>,
}

/// Strict pre-change single-hold `.usage.json` record written by retained
/// pre-change `proj` turns during a deploy overlap.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacySpent {
    until: i64,
    #[serde(default)]
    said: String,
    #[serde(default)]
    job: String,
    at: i64,
    #[serde(default)]
    back: Option<i64>,
    #[serde(default)]
    admission: Option<i64>,
    #[serde(default)]
    told: i64,
    #[serde(default)]
    last: Option<i64>,
}

fn legacy_owner_ref(job: &str) -> bool {
    job.strip_prefix(LEGACY_OWNER_PREFIX)
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn legacy_owner_mirror_name(engine: &str, s: &HoldRecord) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in engine
        .as_bytes()
        .iter()
        .copied()
        .chain([0])
        .chain(s.until.to_le_bytes())
        .chain(s.at.to_le_bytes())
        .chain(s.said.as_bytes().iter().copied())
    {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{LEGACY_OWNER_PREFIX}{hash:016x}")
}

fn legacy_source(holds: &BTreeMap<String, HoldRecord>) -> Option<(&str, &HoldRecord, bool)> {
    let active_owner = |s: &&HoldRecord| s.owner && s.back.is_none();
    if let Some(global) = holds.get(ALL_ENGINES).filter(|s| s.back.is_none()) {
        return Some((ALL_ENGINES, global, global.owner));
    }
    if let Some(api) = holds.get(LEGACY_API_ENGINE).filter(active_owner) {
        return Some((LEGACY_API_ENGINE, api, true));
    }
    if let Some(claude) = holds.get(DEFAULT_ENGINE) {
        return Some((DEFAULT_ENGINE, claude, false));
    }
    holds.get(ALL_ENGINES).map(|s| (ALL_ENGINES, s, false))
}

fn project_legacy(holds: &BTreeMap<String, HoldRecord>) -> Option<LegacySpent> {
    let (engine, pick, mirror) = legacy_source(holds)?;
    let job = if mirror {
        legacy_owner_mirror_name(engine, pick)
    } else {
        pick.job.clone()
    };
    let last = if pick.owner && pick.back.is_none() {
        Some(pick.until.saturating_sub(1).max(pick.at))
    } else {
        pick.last
    };
    Some(LegacySpent {
        until: pick.until,
        said: pick.said.clone(),
        job,
        at: pick.at,
        back: pick.back,
        admission: None,
        told: pick.told,
        last,
    })
}

fn legacy_mirror_of(holds: &BTreeMap<String, HoldRecord>) -> Option<(String, String)> {
    let (engine, pick, mirror) = legacy_source(holds)?;
    (mirror && engine != ALL_ENGINES)
        .then(|| (engine.to_owned(), legacy_owner_mirror_name(engine, pick)))
}

fn decode_legacy(dir: &Path, legacy: LegacySpent) -> Result<(String, HoldRecord), String> {
    let mut s = HoldRecord {
        owner: false,
        login: false,
        until: legacy.until,
        said: legacy.said,
        job: legacy.job,
        at: legacy.at,
        back: legacy.back,
        admission: legacy.admission,
        told: legacy.told,
        last: legacy.last,
    };
    if s.back.is_some()
        && let Some((cutoff, job)) = s
            .job
            .strip_prefix(LEGACY_ADMISSION_PREFIX)
            .and_then(|r| r.split_once('-'))
        && let Ok(cutoff) = cutoff.parse::<i64>()
    {
        s.admission = Some(cutoff);
        s.job = job.to_owned();
    }
    if legacy_owner_ref(&s.job) {
        let meta_path = dir.join(&s.job);
        let bytes = fs::read(&meta_path).map_err(|e| {
            format!(
                "cannot read usage hold metadata {}: {e}",
                meta_path.display()
            )
        })?;
        let meta: LegacySpent = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "cannot parse usage hold metadata {}: {e}",
                meta_path.display()
            )
        })?;
        if s.refused() >= meta.until {
            return Ok((DEFAULT_ENGINE.to_owned(), s));
        }
        return Ok((
            ALL_ENGINES.to_owned(),
            HoldRecord {
                owner: true,
                login: false,
                until: meta.until,
                said: meta.said,
                job: meta.job,
                at: meta.at,
                back: s.back,
                admission: s.admission,
                told: s.told,
                last: meta.last,
            },
        ));
    }
    Ok((DEFAULT_ENGINE.to_owned(), s))
}

/// Merge an update written to legacy `.usage.json` by a retained pre-change
/// `proj` turn into the authoritative v2 hold map, matching
/// `burrow-proj::usage::store::read_store`.
fn merge_legacy(
    holds: &mut BTreeMap<String, HoldRecord>,
    legacy_engine: String,
    legacy: HoldRecord,
) {
    if legacy_engine == ALL_ENGINES {
        match holds.get(ALL_ENGINES) {
            None => {
                holds.insert(ALL_ENGINES.to_owned(), legacy);
            }
            Some(cur) if legacy.until > cur.until || legacy.at > cur.at => {
                holds.insert(ALL_ENGINES.to_owned(), legacy);
            }
            _ => {}
        }
        return;
    }
    if legacy_engine != DEFAULT_ENGINE {
        if let Some(cur) = holds.get_mut(&legacy_engine) {
            cur.told = cur.told.max(legacy.told);
        }
        return;
    }
    if let Some(global) = holds.get_mut(ALL_ENGINES)
        && global.owner
        && global.back.is_none()
        && legacy.refused() < global.until
    {
        global.told = global.told.max(legacy.told);
        return;
    }
    match holds.get_mut(DEFAULT_ENGINE) {
        None => {
            holds.insert(DEFAULT_ENGINE.to_owned(), legacy);
        }
        Some(cur) if cur.owner && cur.back.is_none() => {
            if legacy.refused() >= cur.until && legacy.back.is_none() {
                *cur = legacy;
            } else {
                cur.told = cur.told.max(legacy.told);
            }
        }
        Some(cur) if cur.back.is_none() => {
            if legacy.back.is_some() {
                if legacy.at == cur.at || legacy.back.is_some_and(|b| b >= cur.refused()) {
                    cur.back = legacy.back;
                    cur.admission = legacy.admission;
                    cur.told = cur.told.max(legacy.told);
                }
            } else if legacy.until > cur.until || legacy.refused() > cur.refused() {
                cur.until = cur.until.max(legacy.until);
                cur.last = Some(cur.refused().max(legacy.refused()));
                cur.said = legacy.said;
                cur.job = legacy.job;
                cur.login = legacy.login;
                cur.told = cur.told.max(legacy.told);
            } else {
                cur.told = cur.told.max(legacy.told);
            }
        }
        Some(cur) => {
            if legacy.back.is_none()
                && (legacy.at >= cur.back.unwrap_or(0)
                    || legacy.refused() > cur.release_cutoff().unwrap_or(0)
                    || legacy.until != cur.until)
            {
                *cur = legacy;
            } else {
                cur.told = cur.told.max(legacy.told);
            }
        }
    }
}

/// Whether a fresh meter reading for `engine` proves a non-owner hold
/// (last refused at `refused_at`) is over, matching
/// `burrow-proj::usage::meter_proves`.
fn meter_recovered(meters: Option<&Path>, engine: &str, refused_at: i64, now: i64) -> bool {
    let Some(dir) = meters else {
        return false;
    };
    let now_f = now as f64;
    let Some(meter) = Snapshot::read(dir, engine, now_f) else {
        return false;
    };
    let Some(requested) = meter.requested_at else {
        return false;
    };
    if !requested.is_finite() || requested > meter.read_at || now_f - requested >= FRESH {
        return false;
    }
    let started = requested.floor() as i64;
    started > refused_at && meter.room()
}

fn parse_hold_store(path: &Path, bytes: &[u8]) -> Result<BTreeMap<String, HoldRecord>, String> {
    let store: HoldStore = serde_json::from_slice(bytes)
        .map_err(|e| format!("cannot parse usage hold store {}: {e}", path.display()))?;
    if store.version != STORE_VERSION {
        return Err(format!(
            "{}: unsupported usage hold store version {} (expected {STORE_VERSION})",
            path.display(),
            store.version
        ));
    }
    Ok(store.holds)
}

fn read_holds(dir: Option<&Path>) -> Result<BTreeMap<String, HoldRecord>, String> {
    let Some(dir) = dir else {
        return Ok(BTreeMap::new());
    };
    let v2_path = dir.join(HOLDS_FILE);
    let mut store = match fs::read(&v2_path) {
        Ok(bytes) => Some(parse_hold_store(&v2_path, &bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(format!(
                "cannot read usage hold store {}: {e}",
                v2_path.display()
            ));
        }
    };

    let legacy_path = dir.join(LEGACY_HOLDS_FILE);
    let legacy_bytes = match fs::read(&legacy_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(store.unwrap_or_default()),
        Err(e) => {
            return Err(format!(
                "cannot read legacy usage hold {}: {e}",
                legacy_path.display()
            ));
        }
    };
    let legacy_raw: LegacySpent = serde_json::from_slice(&legacy_bytes).map_err(|e| {
        format!(
            "cannot parse legacy usage hold {}: {e}",
            legacy_path.display()
        )
    })?;
    if let Some(ref holds) = store
        && project_legacy(holds).as_ref() == Some(&legacy_raw)
    {
        return Ok(holds.clone());
    }
    let mirror = store.as_ref().and_then(legacy_mirror_of);
    let (mut legacy_engine, legacy_spent) = decode_legacy(dir, legacy_raw)?;
    if legacy_engine == ALL_ENGINES
        && let Some((engine, name)) = mirror
        && legacy_spent.job == name
    {
        legacy_engine = engine;
    }
    let Some(ref mut holds) = store else {
        return Ok(BTreeMap::from([(legacy_engine, legacy_spent)]));
    };
    merge_legacy(holds, legacy_engine, legacy_spent);
    Ok(store.unwrap())
}

/// Check whether `engine` is free of active usage holds and meter exhaustion.
/// Fails closed if the usage hold store is unreadable, malformed, or has an
/// unsupported schema version.
pub fn usage_admitted(
    usage_holds: Option<&Path>,
    meters: Option<&Path>,
    engine: &str,
    now: i64,
) -> Result<(), String> {
    let holds = read_holds(usage_holds)?;
    if let Some(h) = holds
        .get(ALL_ENGINES)
        .filter(|h| h.back.is_none() && h.until > now)
    {
        return Err(format!(
            "usage is paused across all engines until {}",
            h.until
        ));
    }
    if let Some(h) = holds
        .get(engine)
        .filter(|h| h.back.is_none() && h.until > now)
        && (h.owner || engine == ALL_ENGINES || !meter_recovered(meters, engine, h.refused(), now))
    {
        return Err(format!(
            "{engine} is held by a usage limit until {}",
            h.until
        ));
    }
    if let Some(dir) = meters
        && let Some(snap) = Snapshot::read(dir, engine, now as f64)
        && snap.short(100.0)
    {
        return Err(format!("{engine} usage meter reports no room"));
    }
    Ok(())
}

/// Held kernel `flock(LOCK_EX)` on one of `jobs/.slots/1..=max_jobs` opened
/// read-only so `autoland-judge` and `proj` serialize atomically without
/// `autoland-judge` writing into `burrow.user`'s directory.
struct HeldSlot(File);

impl Drop for HeldSlot {
    fn drop(&mut self) {
        // Explicitly unlock before closing so a concurrently forked child
        // sharing this open file description cannot keep the slot held.
        let _ = flock(&self.0, FlockOperation::Unlock);
    }
}

enum ProbeError {
    Unreadable,
}

/// Probe a single slot file with a non-blocking exclusive `flock`, immediately
/// unlocking if acquired. Returns `Ok(true)` if busy, `Ok(false)` if free or
/// absent (`NotFound`), and `Err(ProbeError::Unreadable)` on unexpected open
/// errors so callers fail closed.
fn probe_slot_busy(path: &Path) -> Result<bool, ProbeError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err(ProbeError::Unreadable),
    };
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            let _ = flock(&file, FlockOperation::Unlock);
            Ok(false)
        }
        Err(_) => Ok(true),
    }
}

/// Count busy numbered slot files strictly above `max_jobs` (`jobs/.slots/N`
/// with `N > max_jobs`) so lowering `proj.maxJobs` while an older `proj` turn
/// still holds a higher-numbered slot cannot let judge exceed `max_jobs`.
fn count_overflow_busy_slots(jobs_dir: &Path, max_jobs: usize) -> Result<usize, ProbeError> {
    let slots_dir = jobs_dir.join(".slots");
    let entries = match fs::read_dir(&slots_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err(ProbeError::Unreadable),
    };
    let mut busy = 0;
    for entry in entries {
        let entry = entry.map_err(|_| ProbeError::Unreadable)?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(n) = name.parse::<usize>() else {
            continue;
        };
        if n > max_jobs && probe_slot_busy(&entry.path())? {
            busy += 1;
        }
    }
    Ok(busy)
}

fn count_in_range_busy_with(
    jobs_dir: &Path,
    max_jobs: usize,
    held_index: usize,
) -> Result<usize, ProbeError> {
    let slots_dir = jobs_dir.join(".slots");
    let mut busy = 1; // `held_index` is already locked by the caller.
    for i in 1..=max_jobs {
        if i == held_index {
            continue;
        }
        if probe_slot_busy(&slots_dir.join(i.to_string()))? {
            busy += 1;
        }
    }
    Ok(busy)
}

fn try_reserve_proj_slot(jobs_dir: &Path, max_jobs: usize) -> Option<(usize, HeldSlot)> {
    let slots_dir = jobs_dir.join(".slots");
    for i in 1..=max_jobs {
        let path = slots_dir.join(i.to_string());
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok() {
            return Some((i, HeldSlot(file)));
        }
    }
    None
}

/// Count how many `proj` slots (`jobs/.slots/1..=max_jobs` plus any lingering
/// numbered slot files `> max_jobs`) are currently held by active `proj` turns
/// or judge looks, using non-blocking read-only `flock` probes that unlock
/// immediately.
pub fn count_proj_busy_slots(jobs_dir: &Path, max_jobs: usize) -> usize {
    let slots_dir = jobs_dir.join(".slots");
    let mut busy = 0;
    for i in 1..=max_jobs {
        match probe_slot_busy(&slots_dir.join(i.to_string())) {
            Ok(true) | Err(ProbeError::Unreadable) => busy += 1,
            Ok(false) => {}
        }
    }
    busy + count_overflow_busy_slots(jobs_dir, max_jobs).unwrap_or(max_jobs)
}

struct SlotState {
    active: usize,
    next_ticket: u64,
    line: VecDeque<u64>,
}

impl SlotState {
    fn try_reserve_slot(
        &mut self,
        jobs_dir: Option<&Path>,
        parallel: usize,
        max_jobs: usize,
    ) -> Option<Option<HeldSlot>> {
        if self.active >= parallel || self.active >= max_jobs {
            return None;
        }
        let Some(dir) = jobs_dir else {
            return Some(None);
        };
        // When `proj` slot coordination is configured, always fail closed
        // unless an actual exclusive `flock` on `jobs/.slots/1..=max_jobs` is
        // acquired and total live locks (including overflow slots `> max_jobs`)
        // stay within `max_jobs`.
        let (index, slot) = try_reserve_proj_slot(dir, max_jobs)?;
        let Ok(overflow_busy) = count_overflow_busy_slots(dir, max_jobs) else {
            return None;
        };
        let Ok(in_range_busy) = count_in_range_busy_with(dir, max_jobs, index) else {
            return None;
        };
        (in_range_busy + overflow_busy <= max_jobs).then_some(Some(slot))
    }
}

/// FIFO concurrency gate bounding judge looks under S3 (`parallel` and
/// `max_jobs`, holding actual `flock(LOCK_EX)` reservations on `jobs/.slots/N`
/// when `proj` is configured so `proj` and `autoland-judge` cannot race past
/// `max_jobs`).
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

    /// Try to reserve a slot for a re-adopted live look while strictly
    /// enforcing the current `parallel` and `max_jobs` (`proj` slot) caps.
    /// Returns `None` when adopting another look would exceed either limit or
    /// no backed `proj` slot can be locked, so startup reconciliation stops
    /// excess surviving looks cleanly.
    pub fn try_reserve_adopted(self: &Arc<Self>) -> Option<SlotLease> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let slot = s.try_reserve_slot(self.jobs_dir.as_deref(), self.parallel, self.max_jobs)?;
        s.active += 1;
        Some(SlotLease {
            gate: Arc::clone(self),
            slot,
        })
    }

    /// Acquire a look slot in FIFO order, atomically reserving a shared `proj`
    /// slot file (`flock(LOCK_EX | LOCK_NB)`) when configured and re-checking
    /// settings admission, usage holds, and `work` cancellation while waiting.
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
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.line.front() == Some(&ticket)
                && let Some(slot) =
                    s.try_reserve_slot(self.jobs_dir.as_deref(), self.parallel, self.max_jobs)
            {
                s.line.pop_front();
                s.active += 1;
                self.changed.notify_all();
                return Ok(SlotLease {
                    gate: Arc::clone(self),
                    slot,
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

/// RAII slot lease releasing a judge look slot (and its held `proj` slot
/// `flock`, if any) on drop.
pub struct SlotLease {
    gate: Arc<SlotGate>,
    slot: Option<HeldSlot>,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        // Release the kernel flock before waking waiters so the next waiter
        // immediately observes the freed slot file.
        drop(self.slot.take());
        s.active = s.active.saturating_sub(1);
        self.gate.changed.notify_all();
    }
}
