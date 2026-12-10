//! Machine-wide evaluation memory reservations and learned peaks (#1681).
//!
//! Multiple gates, negatives, and proofs share one reservation directory
//! protected by an flock (configurable via `BURROW_EVAL_STATE_DIR`). Each
//! started evaluation reserves its expected peak memory—learned from recent
//! runs of that flake key with a [`RESERVE`] floor—and updates its actual RSS
//! while running so concurrent runs never double-count consumed memory or
//! overshoot host RAM. Dead owners are pruned via `/proc/<pid>/stat` liveness
//! and start-time checks, and every wait is bounded so an unreadable or
//! locked state directory fails closed.
//!
//! On a machine with `burrow.evalReserve.enable`, one coordinator
//! (`burrow-eval-reserve`, [`DEFAULT_SOCKET`]) holds every reservation.
//! `burrow-eval-reserve status [--json]` says what it holds: each lease's
//! key, owner, reserved and used memory and age, the room left after
//! reservations, and how many peaks it has learned (each key to root or the
//! coordinator's own user; anyone else sees their own leases by name). A
//! reservation that times out says why in the same terms. The learned-peak
//! table is bounded: `tree:` keys (a checkout with no repository name) are
//! capped and evict each other oldest first, and never displace a repo's,
//! proof's or VM test's key. Tests never reserve on the machine
//! they run on: each reserves in a stand-in ([`stand_in_machine`]).

mod admit;
mod cgroup;
mod daemon;
mod dir;
mod peaks;
mod server;
mod splittable;
mod status;

pub use cgroup::room_and_capacity_from;
pub use dir::{TEST_MACHINE_DIR_ENV, durable_write, stand_in_machine};
pub use server::{DEFAULT_SOCKET, EvalCommitments, serve, socket_commitments};
pub use splittable::SplittableAdmit;
pub use status::{EvalStatus, LeaseStatus, PeakStatus, PeaksStatus, render_status, socket_status};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    env, fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use admit::{Viewer, admit_decision, guarded_admit_decision, other_unspent, retry_admit_decision};
use dir::{Backend, acquire_flock, current_creds, proc_hides_other_users, read_json_file};
use peaks::PeakFile;

/// Minimum expected peak reserved for any evaluation: 4 GiB.
pub const RESERVE: i128 = 4 << 30;
/// Base free-memory floor below which the watch stops an evaluation: 2 GiB
/// (raised from 1 GiB so the gate sheds load before the host's OOM guard).
pub const FLOOR: i128 = 2 << 30;
/// Maximum watch headroom on a shared host (heavy slot or self-hosted runner).
const SHARED_FLOOR_CAP: i128 = 8 << 30;
/// Maximum watch headroom on an unshared host.
const UNSHARED_FLOOR_CAP: i128 = 6 << 30;
/// Maximum time to wait for the reservation directory flock before failing closed.
pub(super) const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// Fallback age limit when a lease's owner process start time cannot be
/// verified via `/proc/<pid>/stat` (legacy `owner_start == 0` or `hidepid`).
const MAX_LEASE_AGE_MS: u64 = 4 * 3600 * 1000;
/// Periodic heartbeat interval for refreshing a live lease's timestamp even
/// when RSS stays steady (protecting long-running leases under `hidepid`).
pub(super) const HEARTBEAT_INTERVAL_MS: u64 = 30 * 60 * 1000;
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
/// Default upper bound on waiting for machine-wide reservations.
const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(30 * 60);
/// Minimum RSS delta (positive or negative) before rewriting `leases.json`.
pub(super) const ACTUAL_UPDATE_STEP: i128 = 64 << 20;

static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Free-memory headroom where the watch stops an evaluation to protect the
/// rest of the machine before `systemd-oomd` kills unrelated host work.
pub fn watch_floor(capacity: Option<i128>, shared: bool) -> i128 {
    let Some(cap) = capacity.filter(|&c| c > 0) else {
        return FLOOR;
    };
    let target = if shared {
        (cap / 8).clamp(FLOOR, SHARED_FLOOR_CAP)
    } else {
        (cap / 10).clamp(FLOOR, UNSHARED_FLOOR_CAP)
    };
    let max_reasonable = cap / 3;
    target.min(max_reasonable).max(1)
}

/// Configured upper bound on waiting for other processes' reservations.
pub fn max_wait() -> Duration {
    env::var("BURROW_EVAL_MAX_WAIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(DEFAULT_MAX_WAIT, Duration::from_millis)
}

fn proc_field_kb(text: &str, key: &str) -> Option<i128> {
    text.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        if w.next() == Some(key) {
            w.next()?
                .parse::<u64>()
                .ok()
                .map(|kb| i128::from(kb) * 1024)
        } else {
            None
        }
    })
}

/// Host `MemAvailable` and `MemTotal` in bytes from `meminfo`.
pub fn host_room_and_capacity_from(meminfo: &Path) -> Result<(i128, Option<i128>), String> {
    let text = fs::read_to_string(meminfo).map_err(|e| format!("{}: {e}", meminfo.display()))?;
    let free = proc_field_kb(&text, "MemAvailable:")
        .ok_or_else(|| format!("{}: missing MemAvailable:", meminfo.display()))?;
    let cap = proc_field_kb(&text, "MemTotal:");
    Ok((free, cap))
}

/// Host `MemAvailable` and `MemTotal` in bytes (respecting `MEMINFO` in tests).
pub fn host_room_and_capacity() -> Result<(i128, Option<i128>), String> {
    let meminfo = env::var_os("MEMINFO")
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("/proc/meminfo"), PathBuf::from);
    host_room_and_capacity_from(&meminfo)
}

/// Current RSS (`VmRSS:`) in bytes for `pid`, or `0` if unavailable.
pub fn read_rss_bytes(pid: u32) -> i128 {
    fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|t| proc_field_kb(&t, "VmRSS:"))
        .unwrap_or(0)
}

fn push_task_children(pid: u32, seen: &HashSet<u32>, queue: &mut Vec<u32>, max_pids: usize) {
    let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return;
    };
    for entry in tasks.flatten() {
        let Ok(children) = fs::read_to_string(entry.path().join("children")) else {
            continue;
        };
        for word in children.split_whitespace() {
            if seen.len() + queue.len() >= max_pids {
                return;
            }
            if let Ok(child) = word.parse::<u32>()
                && !seen.contains(&child)
            {
                queue.push(child);
            }
        }
    }
}

/// Current total RSS (`VmRSS:`) in bytes for `root_pid` and its live
/// descendants discovered via `/proc/{pid}/task/*/children`.
pub fn read_tree_rss_bytes(root_pid: u32) -> i128 {
    const MAX_PIDS: usize = 512;
    let mut seen = HashSet::new();
    let mut queue = vec![root_pid];
    let mut total: i128 = 0;
    while let Some(pid) = queue.pop() {
        if !seen.insert(pid) {
            continue;
        }
        total = total.saturating_add(read_rss_bytes(pid));
        if seen.len() >= MAX_PIDS {
            break;
        }
        push_task_children(pid, &seen, &mut queue, MAX_PIDS);
    }
    total
}

/// Process start time in kernel clock ticks from `/proc/{pid}/stat` (field 22),
/// returning `None` if the process is gone or a zombie (`Z`/`X`).
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_start_ticks(&text)
}

fn parse_stat_start_ticks(stat: &str) -> Option<u64> {
    let (_, rest) = stat.rsplit_once(") ")?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    // After `state` (field 3), `starttime` (field 22) is 19 fields later (index 18).
    fields.nth(18)?.parse::<u64>().ok()
}

fn lease_alive(record: &LeaseRecord, my_uid: Option<u32>, hidepid: bool, now: u64) -> bool {
    let within_age = now.saturating_sub(record.created_ms) <= MAX_LEASE_AGE_MS;
    match process_start_ticks(record.owner_pid) {
        Some(start) if record.owner_start != 0 => start == record.owner_start,
        Some(_) => within_age,
        None => within_age && hidepid && my_uid.is_some() && record.owner_uid != my_uid,
    }
}

fn now_ms() -> u64 {
    crate::stamp().as_millis() as u64
}

/// Key prefix shared by fallback work-tree peak keys without a repository name.
pub(super) const TREE_KEY_PREFIX: &str = "tree:";

/// Stable identifier for learned peak lookup, shared across worktrees of the
/// same repository and separated by evaluation kind (`apart` vs `whole`).
pub fn eval_key(kind: &str) -> String {
    let explicit = env::var("BURROW_EVAL_KEY").ok();
    let repo = env::var("GITHUB_REPOSITORY").ok();
    let cwd = env::current_dir().ok();
    eval_key_from(kind, explicit.as_deref(), repo.as_deref(), cwd.as_deref())
}

pub(super) fn eval_key_from(
    kind: &str,
    explicit: Option<&str>,
    repo: Option<&str>,
    cwd: Option<&Path>,
) -> String {
    if let Some(explicit) = explicit.filter(|s| !s.is_empty()) {
        return if explicit.contains(':') {
            explicit.to_owned()
        } else {
            format!("{explicit}:{kind}")
        };
    }
    if let Some(repo) = repo.filter(|s| !s.is_empty()) {
        return format!("repo:{repo}:{kind}");
    }
    let anchor = cwd
        .and_then(|dir| repo_common_root(dir).or_else(|| Some(dir.to_path_buf())))
        .map_or_else(
            || "default".to_owned(),
            |p| p.to_string_lossy().into_owned(),
        );
    let digest = Sha256::digest(anchor.as_bytes());
    let short: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("{TREE_KEY_PREFIX}{short}:{kind}")
}

/// Walks upward from `start` to find the repository's common `.git` directory
/// (resolving worktree `.git` pointer files) so worktrees share one key.
fn repo_common_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.canonicalize().ok()?;
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return dot_git.canonicalize().ok();
        }
        if dot_git.is_file() {
            let text = fs::read_to_string(&dot_git).ok()?;
            let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
            let resolved = if Path::new(gitdir).is_absolute() {
                PathBuf::from(gitdir)
            } else {
                cur.join(gitdir)
            };
            let commondir_file = resolved.join("commondir");
            if let Ok(common) = fs::read_to_string(&commondir_file) {
                let common = common.trim();
                let common_path = if Path::new(common).is_absolute() {
                    PathBuf::from(common)
                } else {
                    resolved.join(common)
                };
                if let Ok(canon) = common_path.canonicalize() {
                    return Some(canon);
                }
            }
            return resolved.canonicalize().ok();
        }
        if !cur.pop() {
            return None;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub id: String,
    pub owner_pid: u32,
    pub owner_start: u64,
    #[serde(default)]
    pub owner_uid: Option<u32>,
    pub key: String,
    pub expected: i128,
    pub actual: i128,
    pub created_ms: u64,
    #[serde(default)]
    pub observed_peak: i128,
    #[serde(default)]
    pub peak_recorded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(super) struct LeaseFile {
    pub(super) leases: Vec<LeaseRecord>,
}

#[derive(Debug, Default)]
struct MemoryState {
    leases: LeaseFile,
    peaks: PeakFile,
}

/// Shared reservation and learned-peak coordinator for one evaluation key.
#[derive(Debug, Clone)]
pub struct Pool {
    key: String,
    backend: Arc<Backend>,
    shared: bool,
}

/// RAII handle for one active reservation lease.
#[derive(Debug)]
pub struct LeaseGuard {
    pool: Pool,
    id: String,
    last_actual: Mutex<(i128, Instant)>,
}

impl LeaseGuard {
    fn new(pool: Pool, id: String) -> Self {
        Self {
            pool,
            id,
            last_actual: Mutex::new((0, Instant::now())),
        }
    }

    pub fn update_actual(&self, held: i128) {
        let mut last = self.last_actual.lock().unwrap();
        if (held - last.0).abs() < ACTUAL_UPDATE_STEP && last.1.elapsed() < HEARTBEAT_INTERVAL {
            return;
        }
        *last = (held, Instant::now());
        drop(last);
        self.pool.update_actual(&self.id, held);
    }

    pub fn record_peak(&self, peak: i128) {
        self.pool.record_peak_for_lease(&self.id, peak);
    }

    /// Returns `true` when this lease belongs to a shared-host pool rather
    /// than a dedicated single-job pool.
    pub fn is_shared(&self) -> bool {
        self.pool.shared
    }

    /// Returns `true` if any other live lease is currently active in the
    /// machine-wide reservation state (or conservatively `true` if state cannot
    /// be read).
    pub fn has_other_active_leases(&self) -> bool {
        if let Backend::Socket(sock) = &*self.pool.backend {
            return match server::send_request(
                sock,
                &daemon::Request::HasOtherActive {
                    id: self.id.clone(),
                },
                LOCK_TIMEOUT,
            ) {
                Ok(daemon::Response::Bool { value }) => value,
                _ => true,
            };
        }
        self.pool
            .with_state(false, |leases, _| {
                Ok(leases.leases.iter().any(|l| l.id != self.id))
            })
            .unwrap_or(true)
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.pool.release(&self.id);
    }
}

/// Context passed into admission to decide whether a new evaluation fits now.
/// `room` is sampled inside the reservation lock so available memory is paired
/// with the exact lease snapshot that governs unspent reservations.
pub struct Admit<'a> {
    pub room: &'a dyn Fn() -> Result<i128, String>,
    pub headroom: i128,
    pub busy_local: usize,
    pub side_cap: usize,
    pub wait_elapsed: Duration,
    pub max_wait: Duration,
}

pub(super) fn acquire_lock_timeout(req: &Admit<'_>) -> Duration {
    LOCK_TIMEOUT.min(
        req.max_wait
            .saturating_sub(req.wait_elapsed)
            .max(Duration::from_millis(50)),
    )
}

impl Pool {
    pub fn machine(kind: &str) -> Self {
        Self::machine_for_key(eval_key(kind))
    }

    pub fn machine_for_key(key: String) -> Self {
        let (backend, shared) = dir::resolve_backend();
        Pool {
            key,
            backend: Arc::new(backend),
            shared,
        }
    }

    pub fn in_dir(dir: PathBuf, key: String) -> Self {
        Pool {
            key,
            backend: Arc::new(Backend::Dir(dir)),
            shared: true,
        }
    }

    pub fn at_socket(socket: PathBuf, key: String) -> Self {
        Pool {
            key,
            backend: Arc::new(Backend::Socket(socket)),
            shared: true,
        }
    }

    pub fn ephemeral(key: String) -> Self {
        Pool {
            key,
            backend: Arc::new(Backend::Memory(Mutex::new(MemoryState::default()))),
            shared: false,
        }
    }

    pub fn is_shared(&self) -> bool {
        self.shared
    }

    pub fn expected(&self) -> Option<i128> {
        if let Backend::Socket(sock) = &*self.backend {
            return match server::send_request(
                sock,
                &daemon::Request::Expected {
                    key: self.key.clone(),
                },
                LOCK_TIMEOUT,
            ) {
                Ok(daemon::Response::Expected { expected }) => expected,
                _ => None,
            };
        }
        self.with_state(false, |_, peaks| Ok(peaks.expected(&self.key, RESERVE)))
            .unwrap_or(None)
    }

    fn acquire_via_socket(
        &self,
        sock: &Path,
        req: &daemon::Request,
    ) -> io::Result<Option<LeaseGuard>> {
        match server::send_request(sock, req, LOCK_TIMEOUT)? {
            daemon::Response::Acquired { id } => Ok(Some(LeaseGuard::new(self.clone(), id))),
            daemon::Response::Wait => Ok(None),
            daemon::Response::Refused { message } => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
            }
            daemon::Response::Error { kind, message } => {
                Err(io::Error::new(daemon::parse_error_kind(&kind), message))
            }
            other => Err(io::Error::other(format!(
                "unexpected coordinator reply: {other:?}"
            ))),
        }
    }

    /// Tries to reserve memory for one new evaluation under the machine-wide
    /// lock. Returns `Ok(None)` if admission should wait, or `Err` if the
    /// shared reservation state cannot be locked/read/written.
    pub fn try_acquire(&self, req: &Admit<'_>) -> io::Result<Option<LeaseGuard>> {
        if req.busy_local >= req.side_cap && req.busy_local > 0 {
            return Ok(None);
        }
        if let Backend::Socket(sock) = &*self.backend {
            let room = (req.room)().ok();
            return self.acquire_via_socket(
                sock,
                &daemon::Request::TryAcquire {
                    key: self.key.clone(),
                    headroom: req.headroom,
                    busy_local: req.busy_local,
                    side_cap: req.side_cap,
                    wait_elapsed_ms: req.wait_elapsed.as_millis() as u64,
                    max_wait_ms: req.max_wait.as_millis() as u64,
                    room,
                },
            );
        }
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let owner_uid = current_creds().map(|c| c.euid);
        let now = now_ms();
        let lock_timeout = acquire_lock_timeout(req);
        let acquired = self.with_state_timeout(true, lock_timeout, |leases, peaks| {
            let room = (req.room)();
            let Some(expected) = admit_decision(
                leases,
                peaks,
                &self.key,
                &room,
                req.headroom,
                req.busy_local,
                req.wait_elapsed,
                req.max_wait,
                self.shared,
                RESERVE,
                Viewer::All,
            )?
            else {
                return Ok(None);
            };
            Ok(Some(
                self.push_lease(leases, expected, pid, start, owner_uid, now),
            ))
        })?;
        Ok(acquired.map(|id| LeaseGuard::new(self.clone(), id)))
    }

    /// Capacity-checked admission for a solo/retry or standalone evaluation
    /// (used for stopped retries and proof evaluations). Shared pools always
    /// require `room - unspent - expected >= headroom` (and fail closed when
    /// `room` is unknown) even when empty, while dedicated single-job pools
    /// admit one task when `machine_active == 0`. Fails closed with
    /// [`io::ErrorKind::TimedOut`] at `req.max_wait`.
    pub fn try_acquire_retry(&self, req: &Admit<'_>) -> io::Result<Option<LeaseGuard>> {
        if let Backend::Socket(sock) = &*self.backend {
            let room = (req.room)().ok();
            return self.acquire_via_socket(
                sock,
                &daemon::Request::TryAcquireRetry {
                    key: self.key.clone(),
                    headroom: req.headroom,
                    wait_elapsed_ms: req.wait_elapsed.as_millis() as u64,
                    max_wait_ms: req.max_wait.as_millis() as u64,
                    room,
                },
            );
        }
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let owner_uid = current_creds().map(|c| c.euid);
        let now = now_ms();
        let lock_timeout = acquire_lock_timeout(req);
        let acquired = self.with_state_timeout(true, lock_timeout, |leases, peaks| {
            let room = (req.room)();
            let Some(expected) = retry_admit_decision(
                leases,
                peaks,
                &self.key,
                &room,
                req.headroom,
                req.wait_elapsed,
                req.max_wait,
                self.shared,
                RESERVE,
                Viewer::All,
            )?
            else {
                return Ok(None);
            };
            Ok(Some(
                self.push_lease(leases, expected, pid, start, owner_uid, now),
            ))
        })?;
        Ok(acquired.map(|id| LeaseGuard::new(self.clone(), id)))
    }

    /// Waits for machine-wide capacity via [`Self::try_acquire_retry`] up to
    /// `max_wait` (returning `Ok(None)` if `stop` becomes `true`), failing
    /// closed on state/lock errors or capacity timeout.
    pub fn acquire_blocking(
        &self,
        room_fn: impl Fn() -> Result<i128, String>,
        headroom: i128,
        stop: &AtomicBool,
        max_wait: Duration,
    ) -> io::Result<Option<LeaseGuard>> {
        let wait_started = Instant::now();
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            let asked_at = wait_started.elapsed();
            let req = Admit {
                room: &room_fn,
                headroom,
                busy_local: 0,
                side_cap: 1,
                wait_elapsed: asked_at,
                max_wait,
            };
            match self.try_acquire_retry(&req) {
                Ok(Some(lease)) => return Ok(Some(lease)),
                // Asked at max_wait, the decision itself times out, saying
                // why ([`retry_admit_decision`]): a wait there is a
                // coordinator that never will.
                Ok(None) if asked_at >= max_wait => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for machine-wide evaluation memory capacity: the coordinator still answered wait at max_wait",
                    ));
                }
                // Past max_wait since it was asked: ask once more at it, for
                // the decision's own timeout and why.
                Ok(None) if wait_started.elapsed() >= max_wait => {}
                Ok(None) => std::thread::sleep(Duration::from_millis(200)),
                Err(e)
                    if e.kind() == io::ErrorKind::TimedOut && wait_started.elapsed() < max_wait =>
                {
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Admission check for an optional bulk evaluation (`memory::guarded`):
    /// refuses immediately if room after existing reservations is insufficient
    /// or if the shared reservation state cannot be verified.
    pub fn try_acquire_guarded(
        &self,
        room_fn: impl Fn() -> Result<i128, String>,
        headroom: i128,
        what: &str,
    ) -> Result<LeaseGuard, String> {
        if let Backend::Socket(sock) = &*self.backend {
            let client_room =
                room_fn().map_err(|e| format!("{what}: memory limit is unknown ({e})"))?;
            return match server::send_request(
                sock,
                &daemon::Request::TryAcquireGuarded {
                    key: self.key.clone(),
                    headroom,
                    what: what.to_owned(),
                    room: Some(client_room),
                },
                LOCK_TIMEOUT,
            ) {
                Ok(daemon::Response::Acquired { id }) => Ok(LeaseGuard::new(self.clone(), id)),
                Ok(daemon::Response::Refused { message }) => Err(message),
                Ok(daemon::Response::Error { message, .. }) => Err(format!(
                    "{what}: evaluation reservation state unavailable ({message}); cannot verify reserve"
                )),
                Ok(other) => Err(format!(
                    "{what}: evaluation reservation state unavailable (unexpected reply: {other:?}); cannot verify reserve"
                )),
                Err(e) => Err(format!(
                    "{what}: evaluation reservation state unavailable ({e}); cannot verify reserve"
                )),
            };
        }
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let owner_uid = current_creds().map(|c| c.euid);
        let now = now_ms();
        let res = self.with_state(true, |leases, peaks| {
            let room = room_fn();
            let expected = match guarded_admit_decision(
                leases,
                peaks,
                &self.key,
                room,
                headroom,
                what,
                self.shared,
                RESERVE,
            ) {
                Ok(expected) => expected,
                Err(msg) => return Ok(Err(msg)),
            };
            Ok(Ok(
                self.push_lease(leases, expected, pid, start, owner_uid, now)
            ))
        });
        match res {
            Ok(Ok(id)) => Ok(LeaseGuard::new(self.clone(), id)),
            Ok(Err(msg)) => Err(msg),
            Err(e) => Err(format!(
                "{what}: evaluation reservation state unavailable ({e}); cannot verify reserve"
            )),
        }
    }

    pub fn update_actual(&self, id: &str, held: i128) {
        if let Backend::Socket(sock) = &*self.backend {
            let _ = server::send_request(
                sock,
                &daemon::Request::UpdateActual {
                    id: id.to_owned(),
                    held,
                },
                LOCK_TIMEOUT,
            );
            return;
        }
        let now = now_ms();
        let _ = self.with_state(true, |leases, _| {
            if let Some(l) = leases.leases.iter_mut().find(|l| l.id == id) {
                l.actual = held;
                if held > l.expected {
                    l.expected = held;
                }
                l.created_ms = now;
            }
            Ok(())
        });
    }

    pub fn record_peak(&self, peak: i128) {
        if let Backend::Socket(sock) = &*self.backend {
            let _ = server::send_request(
                sock,
                &daemon::Request::RecordPeak {
                    key: self.key.clone(),
                    lease_id: None,
                    peak,
                },
                LOCK_TIMEOUT,
            );
            return;
        }
        let now = now_ms();
        let _ = self.with_state(true, |_, peaks| {
            // A key the table's bounds keep out stays unlearned, as on the
            // coordinator ([`PeakFile::learn`]).
            let _ = peaks.learn(&self.key, peak, RESERVE, now, true);
            Ok(())
        });
    }

    fn record_peak_for_lease(&self, id: &str, peak: i128) {
        if let Backend::Socket(sock) = &*self.backend {
            let _ = server::send_request(
                sock,
                &daemon::Request::RecordPeak {
                    key: self.key.clone(),
                    lease_id: Some(id.to_owned()),
                    peak,
                },
                LOCK_TIMEOUT,
            );
            return;
        }
        self.record_peak(peak);
    }

    pub(super) fn push_lease(
        &self,
        leases: &mut LeaseFile,
        expected: i128,
        pid: u32,
        start: u64,
        owner_uid: Option<u32>,
        now: u64,
    ) -> String {
        let id = format!("{pid}-{}-{now}", NEXT_SEQ.fetch_add(1, Ordering::Relaxed));
        leases.leases.push(LeaseRecord {
            id: id.clone(),
            owner_pid: pid,
            owner_start: start,
            owner_uid,
            key: self.key.clone(),
            expected,
            actual: 0,
            created_ms: now,
            observed_peak: 0,
            peak_recorded: false,
        });
        id
    }

    fn release(&self, id: &str) {
        if let Backend::Socket(sock) = &*self.backend {
            let _ = server::send_request(
                sock,
                &daemon::Request::Release { id: id.to_owned() },
                LOCK_TIMEOUT,
            );
            return;
        }
        let _ = self.with_state(true, |leases, _| {
            leases.leases.retain(|l| l.id != id);
            Ok(())
        });
    }

    fn with_state<T>(
        &self,
        write: bool,
        f: impl FnOnce(&mut LeaseFile, &mut PeakFile) -> io::Result<T>,
    ) -> io::Result<T> {
        self.with_state_timeout(write, LOCK_TIMEOUT, f)
    }

    fn with_state_timeout<T>(
        &self,
        write: bool,
        lock_timeout: Duration,
        f: impl FnOnce(&mut LeaseFile, &mut PeakFile) -> io::Result<T>,
    ) -> io::Result<T> {
        let now = now_ms();
        let my_uid = current_creds().map(|c| c.euid);
        let hidepid = proc_hides_other_users();
        match &*self.backend {
            Backend::Unavailable(msg) => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.clone()))
            }
            Backend::Socket(_) => Err(io::Error::other(
                "socket backend must be dispatched directly before with_state_timeout",
            )),
            Backend::Memory(m) => {
                let mut guard = m.lock().unwrap();
                prune_dead(&mut guard.leases, my_uid, hidepid, now);
                let MemoryState { leases, peaks } = &mut *guard;
                f(leases, peaks)
            }
            Backend::Dir(dir) => {
                let _lock = acquire_flock(dir, lock_timeout)?;
                let leases_path = dir.join("leases.json");
                let peaks_path = dir.join("peaks.json");
                let mut leases: LeaseFile = read_json_file(&leases_path)?;
                let before_leases = leases.leases.len();
                prune_dead(&mut leases, my_uid, hidepid, now);
                let pruned = leases.leases.len() != before_leases;
                let mut peaks: PeakFile = read_json_file(&peaks_path)?;
                let peaks_before = if write {
                    serde_json::to_vec(&peaks).ok()
                } else {
                    None
                };
                let leases_before = if write {
                    serde_json::to_vec(&leases).ok()
                } else {
                    None
                };
                let out = f(&mut leases, &mut peaks)?;
                if write || pruned {
                    let leases_after = serde_json::to_vec(&leases)?;
                    if pruned || leases_before.as_deref() != Some(leases_after.as_slice()) {
                        durable_write(&leases_path, &leases_after)?;
                    }
                }
                if write {
                    let peaks_after = serde_json::to_vec(&peaks)?;
                    if peaks_before.as_deref() != Some(peaks_after.as_slice()) {
                        durable_write(&peaks_path, &peaks_after)?;
                    }
                }
                Ok(out)
            }
        }
    }
}

fn prune_dead(leases: &mut LeaseFile, my_uid: Option<u32>, hidepid: bool, now: u64) {
    leases
        .leases
        .retain(|l| lease_alive(l, my_uid, hidepid, now));
}
#[cfg(test)]
mod tests;
