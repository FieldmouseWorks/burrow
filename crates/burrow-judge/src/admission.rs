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

use burrow_producer::serve::Work;
use burrow_settings::pipeline::Layer;
use burrow_usage_reset::meter::Snapshot;
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct HoldRecord {
    #[serde(default)]
    owner: bool,
    until: i64,
    #[serde(default)]
    said: String,
    #[serde(default)]
    job: String,
    at: i64,
    #[serde(default)]
    back: Option<i64>,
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
struct HoldStore {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    holds: BTreeMap<String, HoldRecord>,
}

/// Strict pre-change single-hold `.usage.json` record written by retained
/// pre-change `proj` turns during a deploy overlap.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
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
        until: legacy.until,
        said: legacy.said,
        job: legacy.job,
        at: legacy.at,
        back: legacy.back,
        told: legacy.told,
        last: legacy.last,
    };
    if s.back.is_some()
        && let Some((cutoff, job)) = s
            .job
            .strip_prefix(LEGACY_ADMISSION_PREFIX)
            .and_then(|r| r.split_once('-'))
        && cutoff.parse::<i64>().is_ok()
    {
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
                until: meta.until,
                said: meta.said,
                job: meta.job,
                at: meta.at,
                back: s.back,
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
                    cur.told = cur.told.max(legacy.told);
                }
            } else if legacy.until > cur.until || legacy.refused() > cur.refused() {
                cur.until = cur.until.max(legacy.until);
                cur.last = Some(cur.refused().max(legacy.refused()));
                cur.said = legacy.said;
                cur.job = legacy.job;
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

fn meter_recovered(meters: Option<&Path>, engine: &str, refused_at: i64, now: i64) -> bool {
    let Some(dir) = meters else {
        return false;
    };
    Snapshot::read(dir, engine, now as f64)
        .is_some_and(|m| m.room() && m.requested_at.is_some_and(|req| req > refused_at as f64))
}

fn parse_hold_store(path: &Path, bytes: &[u8]) -> Result<BTreeMap<String, HoldRecord>, String> {
    let store: HoldStore = serde_json::from_slice(bytes)
        .map_err(|e| format!("cannot parse usage hold store {}: {e}", path.display()))?;
    if let Some(version) = store.version
        && version != STORE_VERSION
    {
        return Err(format!(
            "{}: unsupported usage hold store version {version} (expected {STORE_VERSION})",
            path.display()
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
    if store.is_none()
        && let Ok(v2_legacy) = serde_json::from_slice::<HoldStore>(&legacy_bytes)
        && (v2_legacy.version.is_some() || !v2_legacy.holds.is_empty())
    {
        if let Some(version) = v2_legacy.version
            && version != STORE_VERSION
        {
            return Err(format!(
                "{}: unsupported usage hold store version {version} (expected {STORE_VERSION})",
                legacy_path.display()
            ));
        }
        return Ok(v2_legacy.holds);
    }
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

enum ProjSlotAttempt {
    Reserved { index: usize, slot: HeldSlot },
    NoneAvailable { existing: usize, busy: usize },
    Unreadable,
}

fn try_reserve_proj_slot(jobs_dir: &Path, max_jobs: usize) -> ProjSlotAttempt {
    let slots_dir = jobs_dir.join(".slots");
    let mut existing = 0;
    let mut busy = 0;
    for i in 1..=max_jobs {
        let path = slots_dir.join(i.to_string());
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return ProjSlotAttempt::Unreadable,
        };
        existing += 1;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                return ProjSlotAttempt::Reserved {
                    index: i,
                    slot: HeldSlot(file),
                };
            }
            Err(_) => busy += 1,
        }
    }
    ProjSlotAttempt::NoneAvailable { existing, busy }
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

type LeaseSlot = Arc<Mutex<Option<HeldSlot>>>;

struct SlotState {
    active: usize,
    next_lease_id: u64,
    /// Active judge leases not yet backed by a kernel `flock` on
    /// `jobs/.slots/N` (for example an adopted look restarted while all `proj`
    /// slots were busy). Newly freed `proj` slots backfill these leases first
    /// so combined `proj` + judge work never exceeds `max_jobs`.
    unbacked_leases: BTreeMap<u64, LeaseSlot>,
    next_ticket: u64,
    line: VecDeque<u64>,
}

impl SlotState {
    /// Attach newly free `jobs/.slots/1..=max_jobs` `flock`s to any unbacked
    /// active leases first, before admitting a new look.
    fn backfill_unbacked(&mut self, jobs_dir: &Path, max_jobs: usize) -> Option<ProjSlotAttempt> {
        while let Some((&lease_id, _)) = self.unbacked_leases.iter().next() {
            match try_reserve_proj_slot(jobs_dir, max_jobs) {
                ProjSlotAttempt::Reserved { slot, .. } => {
                    if let Some(slot_ref) = self.unbacked_leases.remove(&lease_id) {
                        *slot_ref.lock().unwrap_or_else(|e| e.into_inner()) = Some(slot);
                    }
                }
                other => return Some(other),
            }
        }
        None
    }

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
        let probe = match self.backfill_unbacked(dir, max_jobs) {
            Some(stopped) => stopped,
            None => try_reserve_proj_slot(dir, max_jobs),
        };
        let Ok(overflow_busy) = count_overflow_busy_slots(dir, max_jobs) else {
            return None;
        };
        match probe {
            ProjSlotAttempt::Unreadable => None,
            ProjSlotAttempt::Reserved { index, slot } => {
                let Ok(in_range_busy) = count_in_range_busy_with(dir, max_jobs, index) else {
                    return None;
                };
                let total = in_range_busy + overflow_busy + self.unbacked_leases.len();
                (total <= max_jobs).then_some(Some(slot))
            }
            ProjSlotAttempt::NoneAvailable { existing, busy } => {
                let total = busy + overflow_busy + self.unbacked_leases.len();
                (existing < max_jobs && total < max_jobs).then_some(None)
            }
        }
    }

    fn record_lease(&mut self, slot: Option<HeldSlot>) -> (u64, LeaseSlot) {
        let id = self.next_lease_id;
        self.next_lease_id += 1;
        let is_unbacked = slot.is_none();
        let handle = Arc::new(Mutex::new(slot));
        self.active += 1;
        if is_unbacked {
            self.unbacked_leases.insert(id, Arc::clone(&handle));
        }
        (id, handle)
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
                next_lease_id: 0,
                unbacked_leases: BTreeMap::new(),
                next_ticket: 0,
                line: VecDeque::new(),
            }),
            changed: Condvar::new(),
        }
    }

    /// Try to reserve a slot for a re-adopted live look while strictly
    /// enforcing the current `parallel` and `max_jobs` (`proj` slot) caps.
    /// Returns `None` when adopting another look would exceed either limit, so
    /// startup reconciliation stops excess surviving looks cleanly.
    pub fn try_reserve_adopted(self: &Arc<Self>) -> Option<SlotLease> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let slot = s.try_reserve_slot(self.jobs_dir.as_deref(), self.parallel, self.max_jobs)?;
        let (id, handle) = s.record_lease(slot);
        Some(SlotLease {
            gate: Arc::clone(self),
            id,
            slot: handle,
        })
    }

    /// Acquire a look slot in FIFO order, backfilling any unbacked adopted
    /// leases first, then atomically reserving a shared `proj` slot file
    /// (`flock(LOCK_EX | LOCK_NB)`) when present and re-checking settings
    /// admission, usage holds, and `work` cancellation while waiting.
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
                let (id, handle) = s.record_lease(slot);
                self.changed.notify_all();
                return Ok(SlotLease {
                    gate: Arc::clone(self),
                    id,
                    slot: handle,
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
    id: u64,
    slot: LeaseSlot,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        s.unbacked_leases.remove(&self.id);
        let held = self.slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Release the kernel flock before waking waiters so the next waiter
        // immediately observes the freed slot file.
        drop(held);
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
