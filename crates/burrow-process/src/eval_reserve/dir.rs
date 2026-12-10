//! Controlled reservation directory validation, locking, and durable state writes.

use std::{
    env,
    ffi::OsStr,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use super::MemoryState;

static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub(super) enum Backend {
    Dir(PathBuf),
    Socket(PathBuf),
    Memory(Mutex<MemoryState>),
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProcessCreds {
    pub(super) euid: u32,
    pub(super) egid: u32,
    pub(super) groups: Vec<u32>,
}

impl ProcessCreds {
    pub(super) fn in_group(&self, gid: u32) -> bool {
        gid == self.egid || self.groups.contains(&gid)
    }
}

pub(super) fn parse_proc_status_creds(text: &str) -> Option<ProcessCreds> {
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

pub(super) fn current_creds() -> Option<ProcessCreds> {
    let text = fs::read_to_string("/proc/self/status").ok()?;
    parse_proc_status_creds(&text)
}

/// Whether `/proc` hides processes owned by other UIDs (`ProtectProc=invisible`
/// or `hidepid`), detected by probing `/proc/1/stat` readability.
pub(super) fn proc_hides_other_users() -> bool {
    fs::read_to_string("/proc/1/stat").is_err()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DirInfo {
    pub(super) gid: u32,
    pub(super) group_shared: bool,
}

fn file_mode(group_shared: bool) -> u32 {
    if group_shared { 0o660 } else { 0o600 }
}

pub(super) fn check_dir_policy(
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

/// systemd's dynamic UID range (`DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX`).
const DYNAMIC_UID_MIN: u32 = 61_184;
const DYNAMIC_UID_MAX: u32 = 65_519;

pub(super) fn is_dynamic_uid(euid: u32) -> bool {
    (DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX).contains(&euid)
}

pub(super) fn requires_shared_machine_dir(
    euid: u32,
    heavy_slot: Option<&OsStr>,
    runner_env: Option<&OsStr>,
) -> bool {
    is_dynamic_uid(euid)
        || heavy_slot.is_some_and(|v| !v.is_empty())
        || runner_env.is_some_and(|v| v == "self-hosted")
}

fn try_private_dir(dir: &Path, creds: &ProcessCreds) -> Option<PathBuf> {
    let info = ensure_private_dir(dir, creds).ok()?;
    open_lock_file(dir, &info, creds).ok()?;
    Some(dir.to_path_buf())
}

fn probe_default_socket(socket_path: &Path) -> Option<(Backend, bool)> {
    match fs::symlink_metadata(socket_path) {
        Ok(_) => Some(match super::server::validate_socket_path(socket_path) {
            Ok(()) => (Backend::Socket(socket_path.to_path_buf()), true),
            Err(why) => (
                Backend::Unavailable(format!("{}: {why}", socket_path.display())),
                true,
            ),
        }),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Some((
            Backend::Unavailable(format!("{}: {e}", socket_path.display())),
            true,
        )),
        Err(_) => None,
    }
}

pub(super) fn resolve_machine_backend(
    socket_path: &Path,
    creds: &ProcessCreds,
    heavy_slot: Option<&OsStr>,
    runner_env: Option<&OsStr>,
    private_fallbacks: &[PathBuf],
) -> (Backend, bool) {
    if let Some(socket_backend) = probe_default_socket(socket_path) {
        return socket_backend;
    }

    if requires_shared_machine_dir(creds.euid, heavy_slot, runner_env) {
        return (
            Backend::Unavailable(format!(
                "{} is absent on a shared or dynamic-user host; refusing isolated per-user fallback",
                socket_path.display()
            )),
            true,
        );
    }

    match private_fallbacks
        .iter()
        .find_map(|dir| try_private_dir(dir, creds))
    {
        Some(dir) => (Backend::Dir(dir), false),
        None => (
            Backend::Unavailable(
                "no safe writable evaluation reservation directory is available".into(),
            ),
            false,
        ),
    }
}

pub(super) struct ResolveEnv<'a> {
    pub(super) heavy_slot: Option<&'a OsStr>,
    pub(super) runner_env: Option<&'a OsStr>,
    pub(super) eval_socket: Option<&'a OsStr>,
    pub(super) eval_state_dir: Option<&'a OsStr>,
    pub(super) allow_test_mock: bool,
    pub(super) mock_mem: bool,
    pub(super) runner_temp: Option<&'a OsStr>,
    /// A test's stand-in for the machine's coordinator ([`stand_in_machine`]).
    pub(super) stand_in: Option<&'a Path>,
}

/// The variable a debug build's program reads a stand-in for the machine's
/// coordinator from ([`stand_in_machine`]): a test sets it on each program
/// it runs. A release build never reads it.
pub const TEST_MACHINE_DIR_ENV: &str = "BURROW_EVAL_TEST_MACHINE_DIR";

static STAND_IN: OnceLock<PathBuf> = OnceLock::new();

/// For tests: every machine pool this process makes from now on
/// ([`super::Pool::machine`], [`super::Pool::machine_for_key`]) reserves and
/// learns in `dir`, a reservation directory standing in for the machine's
/// coordinator wherever the machine's own reservations would be used (its
/// socket, in a heavy slot or on a self-hosted runner too, or a private
/// per-user directory); so no test reserves or learns peaks on the machine
/// it runs on. Its pools are shared in a heavy slot or on a self-hosted
/// runner and unshared outside them, as a machine without a coordinator
/// (CI's) gives them, whether or not the machine running the test has one,
/// so a test admits the same wherever it runs. A state the test
/// sets itself outside those contexts (`BURROW_EVAL_SOCKET`,
/// `BURROW_EVAL_STATE_DIR`, or mocked memory) still wins, and a dynamic
/// user never gets a stand-in. The first call's `dir` holds for the
/// process, and each call returns it. A debug build's program reads the
/// same from [`TEST_MACHINE_DIR_ENV`], which a test sets on what it runs.
pub fn stand_in_machine(dir: PathBuf) -> &'static Path {
    STAND_IN.get_or_init(|| dir)
}

/// The stand-in: the process's own ([`stand_in_machine`]), else its
/// environment's where test mocks are allowed (debug builds).
pub(super) fn stand_in_dir(
    set: Option<&Path>,
    from_env: Option<&OsStr>,
    allow_test_mock: bool,
) -> Option<PathBuf> {
    set.map(Path::to_path_buf).or_else(|| {
        from_env
            .filter(|v| allow_test_mock && !v.is_empty())
            .map(PathBuf::from)
    })
}

fn isolated_mock_backend(runner_temp: Option<&OsStr>, shared: bool) -> (Backend, bool) {
    match runner_temp.filter(|v| !v.is_empty()) {
        Some(t) => (Backend::Dir(PathBuf::from(t).join("eval-state")), shared),
        None => (Backend::Memory(Mutex::new(MemoryState::default())), shared),
    }
}

pub(super) fn resolve_backend_with(
    default_socket: &Path,
    creds: Option<&ProcessCreds>,
    env: &ResolveEnv<'_>,
    private_fallbacks: &[PathBuf],
) -> (Backend, bool) {
    let Some(creds) = creds else {
        return (
            Backend::Unavailable(
                "cannot read current process credentials for evaluation reservation state".into(),
            ),
            true,
        );
    };
    fn non_empty(v: Option<&OsStr>) -> Option<&OsStr> {
        v.filter(|s| !s.is_empty())
    }
    let stand_in = env.stand_in.filter(|_| !is_dynamic_uid(creds.euid));
    if requires_shared_machine_dir(creds.euid, env.heavy_slot, env.runner_env) {
        if let Some(dir) = stand_in {
            return (Backend::Dir(dir.to_path_buf()), true);
        }
        if let Some(socket_backend) = probe_default_socket(default_socket) {
            return socket_backend;
        }
        // Test harnesses set MEMINFO/CGROUP_PROC in debug/test builds on
        // non-dynamic UIDs when exercising shared-host concurrency without a
        // system daemon socket. Release builds never enable `allow_test_mock`.
        if env.allow_test_mock && !is_dynamic_uid(creds.euid) && env.mock_mem {
            return isolated_mock_backend(env.runner_temp, true);
        }
        return (
            Backend::Unavailable(format!(
                "{} is absent on a shared or dynamic-user host; refusing isolated per-user fallback",
                default_socket.display()
            )),
            true,
        );
    }
    if let Some(sock) = non_empty(env.eval_socket) {
        return (Backend::Socket(PathBuf::from(sock)), true);
    }
    if let Some(dir) = non_empty(env.eval_state_dir) {
        return (Backend::Dir(PathBuf::from(dir)), true);
    }
    if env.allow_test_mock && env.mock_mem {
        return isolated_mock_backend(env.runner_temp, false);
    }
    if let Some(dir) = stand_in {
        return (Backend::Dir(dir.to_path_buf()), false);
    }
    resolve_machine_backend(
        default_socket,
        creds,
        env.heavy_slot,
        env.runner_env,
        private_fallbacks,
    )
}

/// Resolves the machine-wide backend for evaluation leases and learned peaks.
///
/// On shared (`HEAVY_SLOT` or `RUNNER_ENVIRONMENT=self-hosted`) or dynamic-UID
/// hosts, enforces the trusted coordinator socket `/run/burrow-eval/reserve.sock`
/// before honoring `BURROW_EVAL_SOCKET` or `BURROW_EVAL_STATE_DIR` (refusing
/// env-var overrides or per-user fallbacks). Outside shared/dynamic contexts,
/// honors `BURROW_EVAL_SOCKET` or `BURROW_EVAL_STATE_DIR` when set, uses
/// isolated test state in debug/test builds (`cfg!(debug_assertions)`) when
/// `MEMINFO`/`CGROUP_PROC` are set, and otherwise falls back to the coordinator
/// socket or a private per-user directory. A test's stand-in for the machine
/// ([`stand_in_machine`]) takes the place of the machine's own reservations
/// in either context.
pub(super) fn resolve_backend() -> (Backend, bool) {
    let creds = current_creds();
    let heavy_slot = env::var_os("HEAVY_SLOT");
    let runner_env = env::var_os("RUNNER_ENVIRONMENT");
    let eval_socket = env::var_os("BURROW_EVAL_SOCKET");
    let eval_state_dir = env::var_os("BURROW_EVAL_STATE_DIR");
    let allow_test_mock = cfg!(debug_assertions);
    let mock_mem = allow_test_mock
        && (env::var_os("MEMINFO").is_some() || env::var_os("CGROUP_PROC").is_some());
    let runner_temp = env::var_os("RUNNER_TEMP");
    let stand_in = stand_in_dir(
        STAND_IN.get().map(PathBuf::as_path),
        env::var_os(TEST_MACHINE_DIR_ENV).as_deref(),
        allow_test_mock,
    );
    let resolve_env = ResolveEnv {
        heavy_slot: heavy_slot.as_deref(),
        runner_env: runner_env.as_deref(),
        eval_socket: eval_socket.as_deref(),
        eval_state_dir: eval_state_dir.as_deref(),
        allow_test_mock,
        mock_mem,
        runner_temp: runner_temp.as_deref(),
        stand_in: stand_in.as_deref(),
    };
    let mut fallbacks = Vec::new();
    if let Some(d) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        fallbacks.push(PathBuf::from(d).join("burrow-eval"));
    }
    if let Some(d) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        fallbacks.push(PathBuf::from(d).join("burrow-eval"));
    }
    if let Some(h) = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|h| h.is_dir())
    {
        fallbacks.push(h.join(".local/state/burrow-eval"));
    }
    if let Some(creds) = &creds {
        fallbacks.push(env::temp_dir().join(format!("burrow-eval-{}", creds.euid)));
    }
    resolve_backend_with(
        Path::new(super::DEFAULT_SOCKET),
        creds.as_ref(),
        &resolve_env,
        &fallbacks,
    )
}

/// Atomically and durably replace `path` with `bytes` using restrictive
/// ownership permissions matching `path`'s parent directory, syncing both
/// the staged file and its parent directory so a crash never leaves a
/// half-written record.
pub fn durable_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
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

pub(super) fn read_json_file<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> io::Result<T> {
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

pub(super) fn acquire_flock(dir: &Path, timeout: Duration) -> io::Result<File> {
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
        let remaining = deadline.saturating_duration_since(Instant::now());
        crate::lock::lock_exclusive(&file, remaining)?;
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
}

#[cfg(test)]
#[path = "dir_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "resolve_tests.rs"]
mod resolve_tests;
