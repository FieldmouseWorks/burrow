//! Machine-wide evaluation memory reservations and learned peaks (#1681).
//!
//! Multiple gates, negatives, and proofs share one reservation directory
//! protected by an flock (configurable via `BURROW_EVAL_STATE_DIR`). Each
//! started evaluation reserves its expected peak memory—learned from recent
//! runs of that flake key with a [`RESERVE`] floor—and updates its actual RSS
//! while running so concurrent runs never double-count consumed memory or
//! overshoot host RAM. Dead owners are pruned via `/proc/<pid>/stat` liveness
//! and start-time checks, and every wait is bounded so a hung or unreadable
//! state directory never deadlocks a run.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Minimum expected peak reserved for any evaluation: 4 GiB.
pub(crate) const RESERVE: i128 = 4 << 30;
/// Base free-memory floor below which the watch stops an evaluation: 2 GiB
/// (raised from 1 GiB so the gate sheds load before the host's OOM guard).
pub(crate) const FLOOR: i128 = 2 << 30;
/// Maximum watch headroom on a shared host (heavy slot or self-hosted runner).
const SHARED_FLOOR_CAP: i128 = 8 << 30;
/// Maximum watch headroom on an unshared host.
const UNSHARED_FLOOR_CAP: i128 = 6 << 30;
/// Recent peak samples kept per evaluation key.
const PEAK_WINDOW: usize = 16;
/// Maximum time to wait for the reservation directory flock before degrading.
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum lease age before pruning as stale even if a PID somehow survived.
const MAX_LEASE_AGE_MS: u64 = 4 * 3600 * 1000;
/// Default upper bound on waiting for machine-wide reservations before letting
/// an idle run make progress.
const DEFAULT_MAX_WAIT: Duration = Duration::from_secs(30 * 60);
/// Minimum RSS delta before rewriting `leases.json` during polling.
const ACTUAL_UPDATE_STEP: i128 = 64 << 20;

static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Free-memory headroom where the watch stops an evaluation to protect the
/// rest of the machine before `systemd-oomd` kills unrelated host work.
pub(crate) fn watch_floor(capacity: Option<i128>, shared: bool) -> i128 {
    let Some(cap) = capacity.filter(|&c| c > 0) else {
        return FLOOR;
    };
    let target = if shared {
        (cap / 8).clamp(FLOOR, SHARED_FLOOR_CAP)
    } else {
        (cap / 10).clamp(FLOOR, UNSHARED_FLOOR_CAP)
    };
    let max_reasonable = (cap / 3).max(FLOOR.min(cap / 2));
    target.min(max_reasonable).max(1)
}

/// Configured upper bound on waiting for other processes' reservations.
pub(crate) fn max_wait() -> Duration {
    env::var("BURROW_EVAL_MAX_WAIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(DEFAULT_MAX_WAIT, Duration::from_millis)
}

/// Atomically and durably replace `path` with `bytes` using restrictive
/// ownership permissions matching `path`'s parent directory, syncing both
/// the staged file and its parent directory so a crash never leaves a
/// half-written record.
pub(crate) fn durable_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent_meta = fs::symlink_metadata(dir)?;
    let mode = file_mode((parent_meta.mode() & 0o020) != 0);
    let pid = std::process::id();
    let mut attempt = 0u32;
    let (tmp_path, mut file) = loop {
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".state-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 64 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    };
    let write_res = (|| -> io::Result<()> {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    drop(file);
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let _ = fs::remove_file(&tmp_path);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} must not be a symlink", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    File::open(dir)?.sync_all()
}

/// Process start time in kernel clock ticks from `/proc/{pid}/stat` (field 22),
/// returning `None` if the process is gone or a zombie (`Z`/`X`).
pub(crate) fn process_start_ticks(pid: u32) -> Option<u64> {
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

fn lease_alive(owner_pid: u32, owner_start: u64, created_ms: u64, now: u64) -> bool {
    if now.saturating_sub(created_ms) > MAX_LEASE_AGE_MS {
        return false;
    }
    matches!(process_start_ticks(owner_pid), Some(start) if owner_start == 0 || start == owner_start)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessCreds {
    euid: u32,
    egid: u32,
    groups: Vec<u32>,
}

impl ProcessCreds {
    fn in_group(&self, gid: u32) -> bool {
        gid == self.egid || self.groups.contains(&gid)
    }
}

fn parse_proc_status_creds(text: &str) -> Option<ProcessCreds> {
    let mut euid = None;
    let mut egid = None;
    let mut groups = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            euid = rest.split_whitespace().nth(1)?.parse().ok();
        } else if let Some(rest) = line.strip_prefix("Gid:") {
            egid = rest.split_whitespace().nth(1)?.parse().ok();
        } else if let Some(rest) = line.strip_prefix("Groups:") {
            groups = Some(
                rest.split_whitespace()
                    .map(str::parse)
                    .collect::<Result<Vec<u32>, _>>()
                    .ok()?,
            );
        }
    }
    Some(ProcessCreds {
        euid: euid?,
        egid: egid?,
        groups: groups.unwrap_or_default(),
    })
}

fn current_creds() -> Option<ProcessCreds> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    parse_proc_status_creds(&text)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirInfo {
    gid: u32,
    group_shared: bool,
}

fn file_mode(group_shared: bool) -> u32 {
    if group_shared { 0o660 } else { 0o600 }
}

fn check_dir_policy(
    owner: u32,
    gid: u32,
    mode: u32,
    is_dir: bool,
    creds: &ProcessCreds,
) -> io::Result<DirInfo> {
    if !is_dir {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "evaluation reservation directory is not a real directory",
        ));
    }
    if (mode & 0o002) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "evaluation reservation directory has unsafe world-writable mode {:#o}",
                mode & 0o7777
            ),
        ));
    }
    if owner == creds.euid {
        return Ok(DirInfo {
            gid,
            group_shared: (mode & 0o020) != 0,
        });
    }
    if owner == 0 {
        if (mode & 0o020) != 0 && creds.in_group(gid) {
            return Ok(DirInfo {
                gid,
                group_shared: true,
            });
        }
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "root-owned evaluation reservation directory is not writable by this user's group",
        ));
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "evaluation reservation directory is owned by uid {owner}, expected {} or 0",
            creds.euid
        ),
    ))
}

fn validate_safe_dir(dir: &Path, creds: &ProcessCreds) -> io::Result<DirInfo> {
    let meta = fs::symlink_metadata(dir)?;
    check_dir_policy(
        meta.uid(),
        meta.gid(),
        meta.mode() & 0o7777,
        meta.file_type().is_dir(),
        creds,
    )
}

fn ensure_private_dir(dir: &Path, creds: &ProcessCreds) -> io::Result<DirInfo> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match DirBuilder::new().recursive(true).mode(0o700).create(dir) {
                Ok(()) => {}
                Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {}
                Err(ce) => return Err(ce),
            }
        }
        Err(e) => return Err(e),
    }
    validate_safe_dir(dir, creds)
}

fn verify_regular_file_meta(
    meta: &fs::Metadata,
    info: &DirInfo,
    creds: &ProcessCreds,
) -> io::Result<()> {
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "reservation state file is not a regular file",
        ));
    }
    let mode = meta.mode() & 0o7777;
    if (mode & 0o002) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("reservation state file has unsafe mode {mode:#o}"),
        ));
    }
    let owner = meta.uid();
    let owner_ok = owner == creds.euid
        || owner == 0
        || (info.group_shared && meta.gid() == info.gid && creds.in_group(info.gid));
    if !owner_ok {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("reservation state file has untrusted owner uid {owner}"),
        ));
    }
    Ok(())
}

fn open_lock_file(dir: &Path, info: &DirInfo, creds: &ProcessCreds) -> io::Result<File> {
    let lock = dir.join(".lock");
    let mode = file_mode(info.group_shared);
    for _ in 0..4 {
        match fs::symlink_metadata(&lock) {
            Ok(meta) => {
                verify_regular_file_meta(&meta, info, creds)?;
                let file = match OpenOptions::new().read(true).write(true).open(&lock) {
                    Ok(f) => f,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                let fmeta = file.metadata()?;
                verify_regular_file_meta(&fmeta, info, creds)?;
                let lmeta = fs::symlink_metadata(&lock)?;
                if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
                    continue;
                }
                return Ok(file);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&lock)
                {
                    Ok(f) => {
                        f.set_permissions(fs::Permissions::from_mode(mode))?;
                        let fmeta = f.metadata()?;
                        verify_regular_file_meta(&fmeta, info, creds)?;
                        let lmeta = fs::symlink_metadata(&lock)?;
                        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
                            continue;
                        }
                        return Ok(f);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "evaluation reservation lock file changed concurrently",
    ))
}

fn try_existing_dir(dir: &Path, creds: &ProcessCreds) -> Option<PathBuf> {
    let info = validate_safe_dir(dir, creds).ok()?;
    open_lock_file(dir, &info, creds).ok()?;
    Some(dir.to_path_buf())
}

fn try_private_dir(dir: &Path, creds: &ProcessCreds) -> Option<PathBuf> {
    let info = ensure_private_dir(dir, creds).ok()?;
    open_lock_file(dir, &info, creds).ok()?;
    Some(dir.to_path_buf())
}

/// Resolves the machine-wide directory backend for evaluation leases and
/// learned peaks.
///
/// Uses `BURROW_EVAL_STATE_DIR` when explicitly set. When tests mock memory
/// via `MEMINFO`/`CGROUP_PROC` without setting `BURROW_EVAL_STATE_DIR`, state
/// is isolated per `RUNNER_TEMP` (or kept in-process) so parallel tests never
/// pollute each other or the host. On real hosts, requires either a host-
/// provisioned controlled `/var/lib/burrow-eval` directory or a private
/// per-user directory (failing closed rather than creating world-writable
/// `/tmp` directories).
fn resolve_backend() -> Backend {
    if let Some(dir) = env::var_os("BURROW_EVAL_STATE_DIR").filter(|v| !v.is_empty()) {
        return Backend::Dir(PathBuf::from(dir));
    }
    if env::var_os("MEMINFO").is_some() || env::var_os("CGROUP_PROC").is_some() {
        return match env::var_os("RUNNER_TEMP").filter(|v| !v.is_empty()) {
            Some(t) => Backend::Dir(PathBuf::from(t).join("eval-state")),
            None => Backend::Memory(Mutex::new(MemoryState::default())),
        };
    }
    let Some(creds) = current_creds() else {
        return Backend::Unavailable(
            "cannot read current process credentials for evaluation reservation state".into(),
        );
    };
    let var_lib = PathBuf::from("/var/lib/burrow-eval");
    let found = if creds.euid == 0 {
        try_private_dir(&var_lib, &creds)
    } else {
        try_existing_dir(&var_lib, &creds)
    }
    .or_else(|| {
        env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .and_then(|d| try_private_dir(&PathBuf::from(d).join("burrow-eval"), &creds))
    })
    .or_else(|| {
        env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .and_then(|d| try_private_dir(&PathBuf::from(d).join("burrow-eval"), &creds))
    })
    .or_else(|| {
        env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|h| h.is_dir())
            .and_then(|h| try_private_dir(&h.join(".local/state/burrow-eval"), &creds))
    })
    .or_else(|| {
        let dir = env::temp_dir().join(format!("burrow-eval-{}", creds.euid));
        try_private_dir(&dir, &creds)
    });
    match found {
        Some(dir) => Backend::Dir(dir),
        None => Backend::Unavailable(
            "no safe writable evaluation reservation directory is available".into(),
        ),
    }
}

/// Stable identifier for learned peak lookup, shared across worktrees of the
/// same repository and separated by evaluation kind (`apart` vs `whole`).
pub(crate) fn eval_key(kind: &str) -> String {
    if let Some(explicit) = env::var("BURROW_EVAL_KEY").ok().filter(|s| !s.is_empty()) {
        return if explicit.contains(':') {
            explicit
        } else {
            format!("{explicit}:{kind}")
        };
    }
    if let Some(repo) = env::var("GITHUB_REPOSITORY").ok().filter(|s| !s.is_empty()) {
        return format!("repo:{repo}:{kind}");
    }
    let anchor = env::current_dir()
        .ok()
        .and_then(|cwd| repo_common_root(&cwd).or(Some(cwd)))
        .map_or_else(
            || "default".to_owned(),
            |p| p.to_string_lossy().into_owned(),
        );
    let digest = Sha256::digest(anchor.as_bytes());
    let short: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("tree:{short}:{kind}")
}

/// Walks upward from `start` to find the repository's common `.git` directory
/// (resolving worktree `.git` pointer files) so worktrees share one key.
fn repo_common_root(start: &Path) -> Option<PathBuf> {
    let mut cur = start.canonicalize().ok()?;
    loop {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return Some(cur);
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
pub(crate) struct LeaseRecord {
    pub(crate) id: String,
    pub(crate) owner_pid: u32,
    pub(crate) owner_start: u64,
    pub(crate) key: String,
    pub(crate) expected: i128,
    pub(crate) actual: i128,
    pub(crate) created_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LeaseFile {
    leases: Vec<LeaseRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PeakEntry {
    recent: Vec<i128>,
    max: i128,
    updated_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PeakFile {
    peaks: BTreeMap<String, PeakEntry>,
}

impl PeakFile {
    fn expected(&self, key: &str) -> Option<i128> {
        let entry = self.peaks.get(key)?;
        (!entry.recent.is_empty()).then(|| entry.max.max(RESERVE))
    }

    fn record(&mut self, key: &str, peak: i128, now: u64) {
        let entry = self.peaks.entry(key.to_owned()).or_default();
        entry.recent.push(peak.max(RESERVE));
        if entry.recent.len() > PEAK_WINDOW {
            let drop_count = entry.recent.len() - PEAK_WINDOW;
            entry.recent.drain(..drop_count);
        }
        entry.max = entry.recent.iter().copied().max().unwrap_or(RESERVE);
        entry.updated_ms = now;
    }
}

#[derive(Debug, Default)]
struct MemoryState {
    leases: LeaseFile,
    peaks: PeakFile,
}

#[derive(Debug)]
enum Backend {
    Dir(PathBuf),
    Memory(Mutex<MemoryState>),
    Unavailable(String),
}

/// Shared reservation and learned-peak coordinator for one evaluation key.
#[derive(Debug, Clone)]
pub(crate) struct Pool {
    key: String,
    backend: Arc<Backend>,
}

/// RAII handle for one active reservation lease.
#[derive(Debug)]
pub(crate) struct LeaseGuard {
    pool: Pool,
    id: String,
    last_actual: Mutex<i128>,
}

impl LeaseGuard {
    pub(crate) fn update_actual(&self, held: i128) {
        let mut last = self.last_actual.lock().unwrap();
        if (held - *last).abs() < ACTUAL_UPDATE_STEP && held <= *last {
            return;
        }
        *last = held;
        drop(last);
        self.pool.update_actual(&self.id, held);
    }

    pub(crate) fn record_peak(&self, peak: i128) {
        self.pool.record_peak(peak);
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        self.pool.release(&self.id);
    }
}

/// Context passed into admission to decide whether a new evaluation fits now.
pub(crate) struct Admit<'a> {
    pub(crate) room: &'a Result<i128, String>,
    pub(crate) headroom: i128,
    pub(crate) busy_local: usize,
    pub(crate) side_cap: usize,
    pub(crate) wait_elapsed: Duration,
    pub(crate) max_wait: Duration,
}

impl Pool {
    pub(crate) fn machine(kind: &str) -> Self {
        Pool {
            key: eval_key(kind),
            backend: Arc::new(resolve_backend()),
        }
    }

    #[cfg(test)]
    pub(crate) fn in_dir(dir: PathBuf, key: String) -> Self {
        Pool {
            key,
            backend: Arc::new(Backend::Dir(dir)),
        }
    }

    #[cfg(test)]
    pub(crate) fn ephemeral(key: String) -> Self {
        Pool {
            key,
            backend: Arc::new(Backend::Memory(Mutex::new(MemoryState::default()))),
        }
    }

    pub(crate) fn expected(&self) -> Option<i128> {
        self.with_state(false, |_, peaks| Ok(peaks.expected(&self.key)))
            .unwrap_or(None)
    }

    /// Tries to reserve memory for one new evaluation under the machine-wide
    /// lock. Returns `Ok(None)` if admission should wait, or `Err` if the
    /// shared reservation state cannot be locked/read/written.
    pub(crate) fn try_acquire(&self, req: &Admit<'_>) -> io::Result<Option<LeaseGuard>> {
        if req.busy_local >= req.side_cap && req.busy_local > 0 {
            return Ok(None);
        }
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let now = now_ms();
        let lock_timeout = LOCK_TIMEOUT.min(
            req.max_wait
                .saturating_sub(req.wait_elapsed)
                .max(Duration::from_millis(50)),
        );
        let acquired = self.with_state_timeout(true, lock_timeout, |leases, peaks| {
            let learned = peaks.expected(&self.key);
            let is_unseen = learned.is_none();
            let expected = learned.unwrap_or(RESERVE);
            let machine_active = leases.leases.len();
            let other_unspent: i128 = leases
                .leases
                .iter()
                .map(|l| (l.expected - l.actual).max(0))
                .sum();
            let can_admit = if is_unseen {
                if req.busy_local > 0 {
                    false
                } else if machine_active == 0 || req.wait_elapsed >= req.max_wait {
                    true
                } else if let Ok(r) = req.room {
                    *r - other_unspent - expected >= req.headroom
                } else {
                    false
                }
            } else if req.busy_local == 0 && machine_active == 0 {
                true
            } else if let Ok(r) = req.room {
                *r - other_unspent - expected >= req.headroom
                    || (req.busy_local == 0 && req.wait_elapsed >= req.max_wait)
            } else {
                req.busy_local == 0 && req.wait_elapsed >= req.max_wait
            };
            if !can_admit {
                return Ok(None);
            }
            let id = format!("{pid}-{}-{now}", NEXT_SEQ.fetch_add(1, Ordering::Relaxed));
            leases.leases.push(LeaseRecord {
                id: id.clone(),
                owner_pid: pid,
                owner_start: start,
                key: self.key.clone(),
                expected,
                actual: 0,
                created_ms: now,
            });
            Ok(Some(id))
        })?;
        Ok(acquired.map(|id| LeaseGuard {
            pool: self.clone(),
            id,
            last_actual: Mutex::new(0),
        }))
    }

    /// Reserves a solo evaluation (used when retrying a stopped task alone so
    /// concurrent processes still see its expected peak). Fails closed if the
    /// reservation state cannot be locked or written within `max_wait`.
    pub(crate) fn acquire_solo(
        &self,
        stop: &std::sync::atomic::AtomicBool,
        max_wait: Duration,
    ) -> io::Result<Option<LeaseGuard>> {
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let wait_started = Instant::now();
        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(None);
            }
            let now = now_ms();
            let remaining = max_wait.saturating_sub(wait_started.elapsed());
            let lock_timeout = LOCK_TIMEOUT.min(remaining.max(Duration::from_millis(50)));
            let res = self.with_state_timeout(true, lock_timeout, |leases, peaks| {
                let expected = peaks.expected(&self.key).unwrap_or(RESERVE);
                let id = format!("{pid}-{}-{now}", NEXT_SEQ.fetch_add(1, Ordering::Relaxed));
                leases.leases.push(LeaseRecord {
                    id: id.clone(),
                    owner_pid: pid,
                    owner_start: start,
                    key: self.key.clone(),
                    expected,
                    actual: 0,
                    created_ms: now,
                });
                Ok(id)
            });
            match res {
                Ok(id) => {
                    return Ok(Some(LeaseGuard {
                        pool: self.clone(),
                        id,
                        last_actual: Mutex::new(0),
                    }));
                }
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
    pub(crate) fn try_acquire_guarded(
        &self,
        room: Result<i128, String>,
        headroom: i128,
        what: &str,
    ) -> Result<LeaseGuard, String> {
        let free = room.map_err(|e| format!("{what}: memory limit is unknown ({e})"))?;
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let now = now_ms();
        let res = self.with_state(true, |leases, peaks| {
            let expected = peaks.expected(&self.key).unwrap_or(RESERVE);
            let other_unspent: i128 = leases
                .leases
                .iter()
                .map(|l| (l.expected - l.actual).max(0))
                .sum();
            let available = free - other_unspent;
            if available < expected {
                return Ok(Err(format!(
                    "{what}: {}G free, under {}G reserve",
                    available >> 30,
                    expected >> 30
                )));
            }
            if !leases.leases.is_empty() && available - expected < headroom {
                return Ok(Err(format!(
                    "{what}: {}G free after reservations, under {}G reserve",
                    (available - expected) >> 30,
                    expected >> 30
                )));
            }
            let id = format!("{pid}-{}-{now}", NEXT_SEQ.fetch_add(1, Ordering::Relaxed));
            leases.leases.push(LeaseRecord {
                id: id.clone(),
                owner_pid: pid,
                owner_start: start,
                key: self.key.clone(),
                expected,
                actual: 0,
                created_ms: now,
            });
            Ok(Ok(id))
        });
        match res {
            Ok(Ok(id)) => Ok(LeaseGuard {
                pool: self.clone(),
                id,
                last_actual: Mutex::new(0),
            }),
            Ok(Err(msg)) => Err(msg),
            Err(e) => Err(format!(
                "{what}: evaluation reservation state unavailable ({e}); cannot verify reserve"
            )),
        }
    }

    pub(crate) fn update_actual(&self, id: &str, held: i128) {
        let _ = self.with_state(true, |leases, _| {
            if let Some(l) = leases.leases.iter_mut().find(|l| l.id == id) {
                l.actual = held;
                if held > l.expected {
                    l.expected = held;
                }
            }
            Ok(())
        });
    }

    pub(crate) fn record_peak(&self, peak: i128) {
        let now = now_ms();
        let _ = self.with_state(true, |_, peaks| {
            peaks.record(&self.key, peak, now);
            Ok(())
        });
    }

    fn release(&self, id: &str) {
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
        match &*self.backend {
            Backend::Unavailable(msg) => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, msg.clone()))
            }
            Backend::Memory(m) => {
                let mut guard = m.lock().unwrap();
                prune_dead(&mut guard.leases, now);
                let MemoryState { leases, peaks } = &mut *guard;
                f(leases, peaks)
            }
            Backend::Dir(dir) => {
                let _lock = acquire_flock(dir, lock_timeout)?;
                let leases_path = dir.join("leases.json");
                let peaks_path = dir.join("peaks.json");
                let mut leases: LeaseFile = read_json_file(&leases_path)?;
                let before_leases = leases.leases.len();
                prune_dead(&mut leases, now);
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

fn prune_dead(leases: &mut LeaseFile, now: u64) {
    leases
        .leases
        .retain(|l| lease_alive(l.owner_pid, l.owner_start, l.created_ms, now));
}

fn read_json_file<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} must be a regular file", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e),
    }
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn acquire_flock(dir: &Path, timeout: Duration) -> io::Result<File> {
    let creds = current_creds().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot read current process credentials from /proc/self/status",
        )
    })?;
    let info = ensure_private_dir(dir, &creds)?;
    let mut file = open_lock_file(dir, &info, &creds)?;
    let lock = dir.join(".lock");
    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => {
                let info = validate_safe_dir(dir, &creds)?;
                let fmeta = file.metadata()?;
                verify_regular_file_meta(&fmeta, &info, &creds)?;
                match fs::symlink_metadata(&lock) {
                    Ok(lmeta)
                        if lmeta.file_type().is_file()
                            && lmeta.dev() == fmeta.dev()
                            && lmeta.ino() == fmeta.ino() =>
                    {
                        return Ok(file);
                    }
                    _ => {
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "timed out verifying evaluation reservation lock inode",
                            ));
                        }
                        file = open_lock_file(dir, &info, &creds)?;
                    }
                }
            }
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for evaluation reservation lock",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: i128 = 1 << 30;

    #[test]
    fn durable_write_replaces_atomically_and_leaves_no_staging() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("peaks.json");
        durable_write(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        durable_write(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, ["peaks.json"]);

        let shared_dir = dir.path().join("shared");
        fs::create_dir(&shared_dir).unwrap();
        fs::set_permissions(&shared_dir, fs::Permissions::from_mode(0o770)).unwrap();
        let shared_target = shared_dir.join("leases.json");
        durable_write(&shared_target, b"{}").unwrap();
        assert_eq!(
            fs::metadata(&shared_target).unwrap().permissions().mode() & 0o777,
            0o660
        );
    }

    #[test]
    fn dead_pid_leases_are_pruned_on_next_read() {
        let dir = tempfile::tempdir().unwrap();
        let leases_path = dir.path().join("leases.json");
        let stale = LeaseFile {
            leases: vec![LeaseRecord {
                id: "dead-1".into(),
                owner_pid: u32::MAX / 2,
                owner_start: 12345,
                key: "k".into(),
                expected: 8 * G,
                actual: 0,
                created_ms: now_ms(),
            }],
        };
        durable_write(&leases_path, &serde_json::to_vec(&stale).unwrap()).unwrap();
        let pool = Pool::in_dir(dir.path().to_path_buf(), "k".into());
        pool.record_peak(6 * G);
        // With the dead 8G lease pruned, a 10G machine admits a 6G lease.
        let room = Ok(10 * G);
        let g = pool
            .try_acquire(&Admit {
                room: &room,
                headroom: 2 * G,
                busy_local: 0,
                side_cap: 4,
                wait_elapsed: Duration::ZERO,
                max_wait: Duration::from_secs(60),
            })
            .unwrap();
        assert!(g.is_some());
        drop(g);
        let after: LeaseFile = read_json_file(&leases_path).unwrap();
        assert!(after.leases.is_empty(), "{after:?}");
    }

    #[test]
    fn dir_policy_accepts_controlled_owners_and_rejects_untrusted_or_world_writable() {
        let status = "\
Name:\tburrow-flake-check
Uid:\t1000\t1000\t1000\t1000
Gid:\t100\t100\t100\t100
Groups:\t100 997 998
";
        let creds = parse_proc_status_creds(status).unwrap();
        assert_eq!(
            creds,
            ProcessCreds {
                euid: 1000,
                egid: 100,
                groups: vec![100, 997, 998],
            }
        );

        assert_eq!(
            check_dir_policy(1000, 100, 0o700, true, &creds).unwrap(),
            DirInfo {
                gid: 100,
                group_shared: false,
            }
        );
        assert_eq!(
            check_dir_policy(0, 997, 0o2770, true, &creds).unwrap(),
            DirInfo {
                gid: 997,
                group_shared: true,
            }
        );
        for (owner, gid, mode, is_dir) in [
            (0, 999, 0o2770, true),
            (2000, 100, 0o770, true),
            (1000, 100, 0o777, true),
            (0, 997, 0o1777, true),
            (1000, 100, 0o700, false),
        ] {
            let err = check_dir_policy(owner, gid, mode, is_dir, &creds).unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::PermissionDenied,
                "owner={owner} gid={gid} mode={mode:#o} is_dir={is_dir}"
            );
        }
    }

    #[test]
    fn refuses_world_writable_and_symlink_state_dirs() {
        let root = tempfile::tempdir().unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let room = Ok(16 * G);
        let req = Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_millis(80),
        };

        let fresh = root.path().join("fresh/state");
        let fresh_pool = Pool::in_dir(fresh.clone(), "k".into());
        let guard = fresh_pool.try_acquire(&req).unwrap().unwrap();
        assert_eq!(fs::symlink_metadata(&fresh).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::symlink_metadata(fresh.join(".lock")).unwrap().mode() & 0o777,
            0o600
        );
        drop(guard);

        for mode in [0o777, 0o1777] {
            let bad = root.path().join(format!("bad-{mode:o}"));
            fs::create_dir(&bad).unwrap();
            fs::set_permissions(&bad, fs::Permissions::from_mode(mode)).unwrap();
            let pool = Pool::in_dir(bad, "k".into());
            assert_eq!(
                pool.try_acquire(&req).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                pool.acquire_solo(&stop, Duration::from_millis(80))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            let guarded_err = pool
                .try_acquire_guarded(Ok(16 * G), 2 * G, "bulk eval")
                .unwrap_err();
            assert!(
                guarded_err.contains("reserve") && guarded_err.contains("unavailable"),
                "{guarded_err}"
            );
        }

        let target = root.path().join("real");
        fs::create_dir(&target).unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let sym_pool = Pool::in_dir(link, "k".into());
        assert_eq!(
            sym_pool.try_acquire(&req).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            sym_pool
                .acquire_solo(&stop, Duration::from_millis(80))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(
            sym_pool
                .try_acquire_guarded(Ok(16 * G), 2 * G, "bulk eval")
                .is_err()
        );
    }

    #[test]
    fn lock_timeout_and_write_failure_fail_closed_across_pools() {
        let dir = tempfile::tempdir().unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join(".lock"))
            .unwrap();
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        lock.try_lock().unwrap();

        let p1 = Pool::in_dir(dir.path().to_path_buf(), "k1".into());
        let p2 = Pool::in_dir(dir.path().to_path_buf(), "k2".into());
        let stop = std::sync::atomic::AtomicBool::new(false);
        let room = Ok(16 * G);
        let req = Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_millis(80),
        };
        for pool in [&p1, &p2] {
            assert_eq!(
                pool.try_acquire(&req).unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(
                pool.acquire_solo(&stop, Duration::from_millis(80))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            let msg = pool
                .try_acquire_guarded(Ok(16 * G), 2 * G, "bulk eval")
                .unwrap_err();
            assert!(
                msg.contains("timed out") || msg.contains("unavailable"),
                "{msg}"
            );
        }
        drop(lock);

        let broken = tempfile::tempdir().unwrap();
        fs::create_dir_all(broken.path().join("leases.json/nested")).unwrap();
        let broken_pool = Pool::in_dir(broken.path().to_path_buf(), "k".into());
        assert!(broken_pool.try_acquire(&req).is_err());
        assert!(
            broken_pool
                .acquire_solo(&stop, Duration::from_millis(80))
                .is_err()
        );
        assert!(
            broken_pool
                .try_acquire_guarded(Ok(16 * G), 2 * G, "bulk eval")
                .is_err()
        );
    }

    #[test]
    fn watch_floor_scales_above_oomd_threshold_on_large_hosts() {
        assert_eq!(watch_floor(None, false), 2 * G);
        assert_eq!(watch_floor(Some(16 * G), false), 2 * G);
        assert_eq!(watch_floor(Some(30 * G), false), 3 * G);
        assert_eq!(watch_floor(Some(62 * G), false), 6 * G);
        // On a 62 GiB shared machine, headroom is > 6 GiB (well above the 4.3G oomd kill).
        let shared_62 = watch_floor(Some(62 * G), true);
        assert!((6 * G..=8 * G).contains(&shared_62), "{shared_62}");
    }

    #[test]
    fn stat_parser_handles_spaces_in_comm_and_rejects_zombies() {
        let alive = "1234 (nix (eval) 1) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 20";
        assert_eq!(parse_stat_start_ticks(alive), Some(987_654));
        let zombie = "1234 (nix eval) Z 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 20";
        assert_eq!(parse_stat_start_ticks(zombie), None);
    }

    #[test]
    fn peaks_learn_recent_max_with_reserve_floor_and_window() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::in_dir(dir.path().to_path_buf(), "repo:test:apart".into());
        assert_eq!(pool.expected(), None);
        pool.record_peak(2 * G);
        assert_eq!(pool.expected(), Some(RESERVE));
        pool.record_peak(7 * G);
        assert_eq!(pool.expected(), Some(7 * G));
        // After PEAK_WINDOW smaller runs, the old 7G peak rolls off.
        for _ in 0..PEAK_WINDOW {
            pool.record_peak(5 * G);
        }
        assert_eq!(pool.expected(), Some(5 * G));
    }
}
