//! Host-wide microVM memory and concurrency admission for `burrow-agent`.
//!
//! Both interactive sandboxes (`microvm@ID.service`) and plugin microVMs
//! (`plugin/vm.rs`) draw from one host memory budget locked under
//! `/run/burrow-agent/.vm-lock` (outside the `kvm`-writable agent root),
//! so concurrent starts (such as up to 16 plugin socket connections at 8 GiB
//! each) can never overshoot configured host RAM.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use burrow_process::eval_reserve::{self, DEFAULT_SOCKET, EvalCommitments};
use serde::{Deserialize, Serialize};

use crate::{Agent, Config};

const DEFAULT_ADMISSION_DIR: &str = "/run/burrow-agent";
const ONE_GIB: i128 = 1 << 30;
const EIGHT_GIB: i128 = 8 << 30;

/// Maximum wait for the host-wide VM admission lock before failing closed.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

static NEXT_LEASE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LeaseRecord {
    id: String,
    unit: Option<String>,
    pid: u32,
    start_ticks: u64,
    memory_mib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LeaseFile {
    leases: Vec<LeaseRecord>,
}

/// RAII lease held while a plugin microVM runs or while an interactive
/// sandbox's `systemctl start` is in flight.
pub struct VmLease {
    dir: PathBuf,
    id: Option<String>,
}

impl Drop for VmLease {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let _ = remove_lease(&self.dir, &id);
    }
}

fn admission_dir(cfg: &Config) -> &Path {
    cfg.admission_dir
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_ADMISSION_DIR))
}

/// Computes the host-wide memory budget (in MiB) available to concurrent
/// microVMs. An explicit `cfg.max_memory` wins; otherwise uses 60% of host
/// `MemTotal` (leaving at least 2 GiB for host services, Nix, and ZFS).
pub fn budget_mib(cfg: &Config, mem_total_mib: Option<u64>) -> Result<u64, String> {
    if let Some(max) = cfg.max_memory {
        return Ok(max);
    }
    let Some(total) = mem_total_mib else {
        return Err(
            "cannot determine host memory for VM admission (set burrow.agents.maxMemory)"
                .to_owned(),
        );
    };
    let sixty = total.saturating_mul(60) / 100;
    let reserve_host = total.saturating_sub(2048);
    Ok(sixty.min(reserve_host))
}

/// Reads `MemTotal` in MiB from `path` (typically `/proc/meminfo`).
pub fn read_mem_total_mib(path: &Path) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if words.next() == Some("MemTotal:") {
            words.next()?.parse::<u64>().ok().map(|kb| kb / 1024)
        } else {
            None
        }
    })
}

fn host_meminfo_path<'a>(agent: &'a Agent<'a>) -> &'a Path {
    #[cfg(test)]
    if let Some(ref path) = agent.meminfo_override {
        return path.as_path();
    }
    #[cfg(not(test))]
    let _ = agent;
    Path::new("/proc/meminfo")
}

/// Process start time in ticks from `/proc/{pid}/stat` (field 22), or `None`
/// if the process has exited or is a zombie.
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
    fields.nth(18)?.parse::<u64>().ok()
}

fn lease_alive(rec: &LeaseRecord) -> bool {
    matches!(process_start_ticks(rec.pid), Some(ticks) if rec.start_ticks == 0 || ticks == rec.start_ticks)
}

fn check_admission_dir_policy(
    dir_owner: u32,
    dir_mode: u32,
    dir_is_dir: bool,
    parent: Option<(u32, u32, bool)>,
    expected_owner: u32,
) -> Result<(), String> {
    if let Some((parent_owner, pmode, pis_dir)) = parent {
        if !pis_dir {
            return Err("VM admission parent is not a real directory".to_owned());
        }
        if (parent_owner != 0 && parent_owner != expected_owner)
            || ((pmode & 0o022) != 0 && (pmode & 0o1000) == 0)
        {
            return Err(format!(
                "unsafe VM admission parent ownership or permissions (mode {:#o})",
                pmode & 0o7777
            ));
        }
    }
    if !dir_is_dir {
        return Err("VM admission directory is not a real directory".to_owned());
    }
    if dir_owner != expected_owner {
        return Err("VM admission directory is not owned by the current service user".to_owned());
    }
    if (dir_mode & 0o022) != 0 {
        return Err(format!(
            "VM admission directory has unsafe mode {:#o}; must not be group/world-writable",
            dir_mode & 0o7777
        ));
    }
    Ok(())
}

fn ensure_safe_admission_dir(dir: &Path) -> Result<(), String> {
    let expected_owner = rustix::process::geteuid().as_raw();
    let parent_info = if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        let pmeta =
            fs::symlink_metadata(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let pinfo = (pmeta.uid(), pmeta.mode(), pmeta.file_type().is_dir());
        check_admission_dir_policy(expected_owner, 0o700, true, Some(pinfo), expected_owner)?;
        Some(pinfo)
    } else {
        None
    };
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {}
                Err(ce) if ce.kind() == ErrorKind::AlreadyExists => {}
                Err(ce) => return Err(format!("{}: {ce}", dir.display())),
            }
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    check_admission_dir_policy(
        meta.uid(),
        meta.mode(),
        meta.file_type().is_dir(),
        parent_info,
        expected_owner,
    )
    .map_err(|why| format!("{}: {why}", dir.display()))
}

fn open_vm_lock_timeout(dir: &Path, timeout: Duration) -> Result<File, String> {
    ensure_safe_admission_dir(dir)?;
    let lock = dir.join(".vm-lock");
    if let Ok(meta) = fs::symlink_metadata(&lock)
        && !meta.file_type().is_file()
    {
        return Err(format!(
            "{}: lock path is not a regular file",
            lock.display()
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&lock)
        .map_err(|e| format!("{}: {e}", lock.display()))?;
    burrow_process::lock::lock_exclusive(&file, timeout)
        .map_err(|e| format!("{}: {e}", lock.display()))?;
    Ok(file)
}

fn open_vm_lock(dir: &Path) -> Result<File, String> {
    open_vm_lock_timeout(dir, LOCK_TIMEOUT)
}

fn load_leases(dir: &Path) -> Result<LeaseFile, String> {
    let path = dir.join(".vm-leases.json");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "{}: lease file is not a regular file",
                path.display()
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(LeaseFile::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(LeaseFile::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn save_leases(dir: &Path, file: &LeaseFile) -> Result<(), String> {
    let path = dir.join(".vm-leases.json");
    let bytes = serde_json::to_vec(file).map_err(|e| format!("{}: {e}", path.display()))?;
    eval_reserve::durable_write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn remove_lease(dir: &Path, id: &str) -> Result<(), String> {
    let _lock = open_vm_lock(dir)?;
    let mut file = load_leases(dir)?;
    let before = file.leases.len();
    file.leases.retain(|l| l.id != id && lease_alive(l));
    if file.leases.len() != before {
        save_leases(dir, &file)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitState {
    /// Running (`active`, `reloading`, `refreshing`).
    Active,
    /// Starting, stopping, or in maintenance (`activating`, `deactivating`,
    /// `maintenance`): may still hold VM memory.
    Transitioning,
    /// Stopped (`inactive`, `failed`): definitely not holding VM memory.
    Inactive,
}

impl UnitState {
    fn occupies_memory(self) -> bool {
        !matches!(self, Self::Inactive)
    }
}

/// Queries systemd for `unit`'s `ActiveState`, failing closed on exec errors,
/// non-zero exit status (such as an unreachable systemd bus), or unexpected output.
pub(crate) fn unit_state(agent: &Agent, unit: &str) -> Result<UnitState, String> {
    let out = agent
        .command("systemctl")
        .args(["show", "-p", "ActiveState", "--value", "--", unit])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot query systemd state of {unit}: systemctl: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!(
                "cannot query systemd state of {unit}: systemctl show failed ({})",
                out.status
            )
        } else {
            format!(
                "cannot query systemd state of {unit}: systemctl show failed ({}): {detail}",
                out.status
            )
        });
    }
    let state = String::from_utf8_lossy(&out.stdout);
    match state.trim() {
        "active" | "reloading" | "refreshing" => Ok(UnitState::Active),
        "activating" | "deactivating" | "maintenance" => Ok(UnitState::Transitioning),
        "inactive" | "failed" => Ok(UnitState::Inactive),
        other => Err(format!(
            "cannot determine systemd state of {unit}: unexpected ActiveState {other:?}"
        )),
    }
}

fn list_sandbox_units(cfg: &Config) -> Result<Vec<String>, String> {
    let entries = match fs::read_dir(&cfg.root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", cfg.root.display())),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", cfg.root.display()))?;
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if id.starts_with('.') {
            continue;
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => ids.push(id),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    ids.sort();
    Ok(ids
        .into_iter()
        .map(|id| format!("microvm@{id}.service"))
        .collect())
}

#[derive(Debug, Clone, Copy, Default)]
struct ActiveVms {
    count: usize,
    reserved_mib: u64,
    unspent_bytes: i128,
}

fn unit_rss_bytes(agent: &Agent, unit: &str) -> i128 {
    let Ok(out) = agent
        .command("systemctl")
        .args(["show", "-p", "MainPID", "--value", "--", unit])
        .stdin(Stdio::null())
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let Some(pid) = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&pid| pid > 0)
    else {
        return 0;
    };
    eval_reserve::read_tree_rss_bytes(pid).max(0)
}

/// Counts active microVMs, their reserved MiB, and their unfaulted RAM
/// commitments (both live leases and active `microvm@` systemd units,
/// deduplicated by unit name and excluding `skip_unit`).
fn count_active(
    agent: &Agent,
    leases: &LeaseFile,
    skip_unit: Option<&str>,
) -> Result<ActiveVms, String> {
    let cfg = agent.cfg;
    let mut active = ActiveVms::default();
    let mut seen_units = BTreeSet::new();
    for l in &leases.leases {
        if let Some(u) = &l.unit {
            if skip_unit == Some(u.as_str()) {
                continue;
            }
            seen_units.insert(u.clone());
        }
        active.count += 1;
        active.reserved_mib = active.reserved_mib.saturating_add(l.memory_mib);
        let configured = i128::from(l.memory_mib) << 20;
        let mut actual = eval_reserve::read_tree_rss_bytes(l.pid).max(0);
        if let Some(u) = &l.unit {
            actual = actual.max(unit_rss_bytes(agent, u));
        }
        active.unspent_bytes = active
            .unspent_bytes
            .saturating_add(configured.saturating_sub(actual.min(configured)));
    }
    for unit in list_sandbox_units(cfg)? {
        if skip_unit == Some(unit.as_str()) || seen_units.contains(&unit) {
            continue;
        }
        if unit_state(agent, &unit)?.occupies_memory() {
            active.count += 1;
            active.reserved_mib = active.reserved_mib.saturating_add(cfg.memory);
            let configured = i128::from(cfg.memory) << 20;
            let actual = unit_rss_bytes(agent, &unit).clamp(0, configured);
            active.unspent_bytes = active.unspent_bytes.saturating_add(configured - actual);
        }
    }
    Ok(active)
}

fn check_fits(cfg: &Config, active_vms: usize, active_mib: u64, budget: u64) -> Result<(), String> {
    if cfg.memory == 0 {
        return Err("burrow.agents.memory must be positive".to_owned());
    }
    if let Some(max_vms) = cfg.max_vms
        && active_vms >= max_vms
    {
        return Err(format!(
            "cannot start microVM: {active_vms} of {max_vms} concurrent microVMs already active"
        ));
    }
    let next_mib = active_mib.saturating_add(cfg.memory);
    if next_mib > budget {
        return Err(format!(
            "cannot start microVM: {active_vms} active ({active_mib} MiB) plus {} MiB exceeds {budget} MiB VM memory budget",
            cfg.memory
        ));
    }
    Ok(())
}

fn probe_default_eval_socket(default_sock: &Path) -> Result<EvalCommitments, String> {
    match fs::symlink_metadata(default_sock) {
        Ok(_) => eval_reserve::socket_commitments(default_sock),
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(format!("cannot inspect {}: {e}", default_sock.display()))
        }
        Err(_) => {
            let Some(parent) = default_sock.parent() else {
                return Ok(EvalCommitments::default());
            };
            match fs::symlink_metadata(parent) {
                Ok(_) => Err(format!(
                    "{} exists without {}; failing closed for evaluation coordination",
                    parent.display(),
                    default_sock.display()
                )),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(EvalCommitments::default()),
                Err(e) => Err(format!("cannot inspect {}: {e}", parent.display())),
            }
        }
    }
}

fn query_eval_commitments(agent: &Agent) -> Result<EvalCommitments, String> {
    if let Some(ref sock) = agent.cfg.eval_reserve_socket {
        return eval_reserve::socket_commitments(sock);
    }
    #[cfg(test)]
    if agent.meminfo_override.is_some() {
        return Ok(EvalCommitments::default());
    }
    probe_default_eval_socket(Path::new(DEFAULT_SOCKET))
}

fn host_headroom_bytes(total_bytes: Option<i128>, eval_active: bool) -> i128 {
    if eval_active {
        return eval_reserve::watch_floor(total_bytes, true);
    }
    let Some(cap) = total_bytes.filter(|&c| c > 0) else {
        return eval_reserve::FLOOR;
    };
    let target = (cap / 8).clamp(ONE_GIB, EIGHT_GIB);
    let max_reasonable = (cap / 3).max(ONE_GIB.min(cap / 2));
    target.min(max_reasonable).max(1)
}

fn check_host_headroom(
    cfg: &Config,
    avail_bytes: i128,
    total_bytes: Option<i128>,
    eval: EvalCommitments,
    active_vm_unspent_bytes: i128,
) -> Result<(), String> {
    let eval_active = eval.active_leases > 0 || eval.unspent_bytes > 0;
    let headroom = host_headroom_bytes(total_bytes, eval_active);
    let eval_mib = eval.unspent_bytes.max(0) >> 20;
    let active_vm_mib = active_vm_unspent_bytes.max(0) >> 20;
    let new_bytes = i128::from(cfg.memory) << 20;
    let remaining = avail_bytes
        .saturating_sub(eval.unspent_bytes.max(0))
        .saturating_sub(active_vm_unspent_bytes.max(0))
        .saturating_sub(new_bytes);
    if remaining < headroom {
        return Err(format!(
            "cannot start microVM: {} MiB host MemAvailable minus {eval_mib} MiB evaluation commitments, {active_vm_mib} MiB active VM commitments, and {} MiB new VM leaves {} MiB, below {} MiB host headroom",
            avail_bytes >> 20,
            cfg.memory,
            remaining >> 20,
            headroom >> 20,
        ));
    }
    Ok(())
}

fn check_admits_under_lock(
    agent: &Agent,
    leases: &LeaseFile,
    unit: Option<&str>,
) -> Result<(), String> {
    let cfg = agent.cfg;
    let (avail_bytes, total_bytes) =
        eval_reserve::host_room_and_capacity_from(host_meminfo_path(agent))?;
    let total_mib = total_bytes.and_then(|b| u64::try_from(b >> 20).ok());
    let budget = budget_mib(cfg, total_mib)?;
    let active = count_active(agent, leases, unit)?;
    check_fits(cfg, active.count, active.reserved_mib, budget)?;
    let eval = query_eval_commitments(agent)?;
    check_host_headroom(cfg, avail_bytes, total_bytes, eval, active.unspent_bytes)
}

/// Pre-checks whether one more microVM fits inside the host's budget without
/// acquiring a lease (used before creating a ZFS clone).
pub fn check(agent: &Agent, unit: Option<&str>) -> Result<(), String> {
    check_with_timeout(agent, unit, LOCK_TIMEOUT)
}

fn check_with_timeout(agent: &Agent, unit: Option<&str>, timeout: Duration) -> Result<(), String> {
    let cfg = agent.cfg;
    if let Some(u) = unit
        && unit_state(agent, u)? == UnitState::Active
    {
        return Ok(());
    }
    let state_dir = admission_dir(cfg);
    let _lock = open_vm_lock_timeout(state_dir, timeout)?;
    let mut leases = load_leases(state_dir)?;
    let before = leases.leases.len();
    leases.leases.retain(lease_alive);
    if leases.leases.len() != before {
        save_leases(state_dir, &leases)?;
    }
    check_admits_under_lock(agent, &leases, unit)
}

/// Admits one microVM under the host-wide lock and returns an RAII lease.
/// If `unit` is already active, returns a no-op lease without counting it twice.
pub fn acquire(agent: &Agent, unit: Option<&str>) -> Result<VmLease, String> {
    acquire_with_timeout(agent, unit, LOCK_TIMEOUT)
}

fn acquire_with_timeout(
    agent: &Agent,
    unit: Option<&str>,
    timeout: Duration,
) -> Result<VmLease, String> {
    let cfg = agent.cfg;
    let state_dir = admission_dir(cfg);
    if let Some(u) = unit
        && unit_state(agent, u)? == UnitState::Active
    {
        return Ok(VmLease {
            dir: state_dir.to_path_buf(),
            id: None,
        });
    }
    let _lock = open_vm_lock_timeout(state_dir, timeout)?;
    let mut leases = load_leases(state_dir)?;
    leases.leases.retain(lease_alive);
    check_admits_under_lock(agent, &leases, unit)?;
    let pid = std::process::id();
    let start_ticks = process_start_ticks(pid).unwrap_or(0);
    let id = format!("vm-{pid}-{}", NEXT_LEASE.fetch_add(1, Ordering::Relaxed));
    leases.leases.push(LeaseRecord {
        id: id.clone(),
        unit: unit.map(str::to_owned),
        pid,
        start_ticks,
        memory_mib: cfg.memory,
    });
    save_leases(state_dir, &leases)?;
    Ok(VmLease {
        dir: state_dir.to_path_buf(),
        id: Some(id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::new::tests::config;
    use crate::sandbox;

    fn mock_meminfo(dir: &Path, total_mib: u64, avail_mib: u64) -> PathBuf {
        let path = dir.join("meminfo");
        fs::write(
            &path,
            format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\n",
                total_mib * 1024,
                avail_mib * 1024
            ),
        )
        .unwrap();
        path
    }

    fn test_agent<'a>(cfg: &'a Config, meminfo: &Path) -> Agent<'a> {
        let mut agent = Agent::new(cfg, Path::new("/nonexistent.json")).unwrap();
        agent.meminfo_override = Some(meminfo.to_path_buf());
        agent
    }

    struct MockEvalSocket {
        path: PathBuf,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockEvalSocket {
        fn start(path: PathBuf, unspent_bytes: i128, active_leases: usize) -> Self {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixListener;
            use std::sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            };

            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let listener = UnixListener::bind(&path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = stop.clone();
            let handle = std::thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                            let mut req = String::new();
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            if reader.read_line(&mut req).is_ok() {
                                assert!(
                                    req.trim() == "\"unspent_commitments\"",
                                    "unexpected request: {req:?}"
                                );
                                let reply = format!(
                                    "{{\"commitments\":{{\"unspent_bytes\":{unspent_bytes},\"active_leases\":{active_leases}}}}}\n"
                                );
                                let _ = stream.write_all(reply.as_bytes());
                                let _ = stream.flush();
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                path,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for MockEvalSocket {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_file(&self.path);
        }
    }

    #[test]
    fn budget_caps_62g_host_below_unguarded_16x8g_and_fits_6g_vm_test() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        // 62 GiB host (~63000 MiB): 60% = 37800 MiB -> 4 x 8 GiB fit, 5th refused
        // (preventing the 16 x 8 GiB = 128 GiB overshoot).
        let b62 = budget_mib(&cfg, Some(63_000)).unwrap();
        assert_eq!(b62 / cfg.memory, 4, "budget={b62}");
        assert!(check_fits(&cfg, 3, 3 * 8192, b62).is_ok());
        assert!(check_fits(&cfg, 4, 4 * 8192, b62).is_err());

        // 6 GiB NixOS VM test host (~5850 MiB) with 1536 MiB guests: 2 fit, 3rd refused.
        cfg.memory = 1536;
        let b6 = budget_mib(&cfg, Some(5_850)).unwrap();
        assert_eq!(b6 / cfg.memory, 2, "budget={b6}");
        assert!(check_fits(&cfg, 1, 1536, b6).is_ok());
        assert!(check_fits(&cfg, 2, 2 * 1536, b6).is_err());

        // Explicit max_memory overrides derived budget.
        cfg.max_memory = Some(16_384);
        cfg.memory = 8192;
        assert_eq!(budget_mib(&cfg, Some(63_000)).unwrap(), 16_384);
    }

    #[test]
    fn leases_enforce_host_memory_and_max_vms_and_prune_dead_pids() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384); // room for 2 VMs
        let agent = test_agent(&cfg, &meminfo);

        let l1 = acquire(&agent, None).unwrap();
        let l2 = acquire(&agent, None).unwrap();
        let err = acquire(&agent, None).err().expect("3rd VM must be refused");
        assert!(err.contains("exceeds 16384 MiB VM memory budget"), "{err}");

        // Dropping one lease frees its slot immediately.
        drop(l1);
        let l3 = acquire(&agent, None).unwrap();
        drop(l2);
        drop(l3);

        // Explicit max_vms cap is enforced even when memory has room.
        cfg.max_memory = Some(65_536);
        cfg.max_vms = Some(1);
        let agent = test_agent(&cfg, &meminfo);
        let only = acquire(&agent, None).unwrap();
        let err = acquire(&agent, None)
            .err()
            .expect("2nd VM must hit max_vms");
        assert!(err.contains("1 of 1 concurrent microVMs"), "{err}");
        drop(only);

        // Stale lease from a dead PID is pruned automatically on next acquire.
        let dead = LeaseFile {
            leases: vec![LeaseRecord {
                id: "dead-vm".into(),
                unit: None,
                pid: u32::MAX / 2,
                start_ticks: 999,
                memory_mib: 8192,
            }],
        };
        save_leases(admission_dir(&cfg), &dead).unwrap();
        let fresh = acquire(&agent, None).unwrap();
        drop(fresh);
    }

    #[test]
    fn running_systemd_sandboxes_count_toward_vm_memory_budget() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        burrow_test::executable(
            bin.join("systemctl"),
            "#!/bin/sh\n\
             [ \"$1\" = show ] && [ \"$2\" = -p ] && [ \"$3\" = ActiveState ] && [ \"$4\" = --value ] && [ \"$5\" = -- ] || exit 2\n\
             if [ \"$6\" = microvm@web-1.service ]; then\n  printf 'active\\n'\nelse\n  printf 'inactive\\n'\nfi\n",
        );
        let mut cfg = config(dir.path());
        cfg.path = bin.display().to_string();
        cfg.memory = 8192;
        cfg.max_memory = Some(8192); // room for 1 VM total
        let sb_dir = cfg.root.join("web-1");
        fs::create_dir_all(&sb_dir).unwrap();
        fs::write(sb_dir.join(sandbox::PROJECT), "web\n").unwrap();
        let agent = test_agent(&cfg, &meminfo);

        // Starting a new VM (plugin or second sandbox) is refused while web-1 is active.
        let err = acquire(&agent, None)
            .err()
            .expect("must count active web-1");
        assert!(err.contains("1 active (8192 MiB)"), "{err}");
        // Re-starting already-active web-1 is allowed (no double count).
        assert!(acquire(&agent, Some("microvm@web-1.service")).is_ok());
    }

    #[test]
    fn corrupt_or_unreadable_lease_file_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384);
        let agent = test_agent(&cfg, &meminfo);

        let state_dir = admission_dir(&cfg);
        fs::create_dir(state_dir).unwrap();
        burrow_test::permissions(state_dir, 0o700);
        let lease_path = state_dir.join(".vm-leases.json");
        fs::write(&lease_path, b"{not valid json").unwrap();

        let err = check(&agent, None).expect_err("corrupt leases must fail check");
        assert!(err.contains(".vm-leases.json"), "{err}");
        let err = acquire(&agent, None)
            .err()
            .expect("corrupt leases must fail acquire");
        assert!(err.contains(".vm-leases.json"), "{err}");

        // Non-NotFound read error (e.g. a directory at .vm-leases.json) also fails closed.
        fs::remove_file(&lease_path).unwrap();
        fs::create_dir(&lease_path).unwrap();
        let err = check(&agent, None).expect_err("unreadable leases must fail check");
        assert!(err.contains(".vm-leases.json"), "{err}");
        let err = acquire(&agent, None)
            .err()
            .expect("unreadable leases must fail acquire");
        assert!(err.contains(".vm-leases.json"), "{err}");

        // Missing file still admits cleanly.
        fs::remove_dir(&lease_path).unwrap();
        assert!(check(&agent, None).is_ok());
    }

    #[test]
    fn vm_admission_lock_wait_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384);
        let agent = test_agent(&cfg, &meminfo);

        let state_dir = admission_dir(&cfg);
        fs::create_dir(state_dir).unwrap();
        burrow_test::permissions(state_dir, 0o700);
        let lock_path = state_dir.join(".vm-lock");
        let held = burrow_process::lock::open_exclusive(&lock_path, Duration::from_secs(1))
            .expect("hold vm lock");

        let started = std::time::Instant::now();
        let err = check_with_timeout(&agent, None, Duration::from_millis(80))
            .expect_err("contended check must time out");
        assert!(err.contains(".vm-lock"), "{err}");
        let err = acquire_with_timeout(&agent, None, Duration::from_millis(80))
            .err()
            .expect("contended acquire must time out");
        assert!(err.contains(".vm-lock"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "elapsed: {:?}",
            started.elapsed()
        );

        drop(held);
        let lease = acquire_with_timeout(&agent, None, Duration::from_millis(80))
            .expect("succeeds once lock is released");
        drop(lease);
    }

    #[test]
    fn systemd_query_failures_and_transitioning_states_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let mut cfg = config(dir.path());
        cfg.path = bin.display().to_string();
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384);
        for id in ["web-1", "web-2"] {
            let sb = cfg.root.join(id);
            fs::create_dir_all(&sb).unwrap();
            fs::write(sb.join(sandbox::PROJECT), "web\n").unwrap();
        }
        let agent = test_agent(&cfg, &meminfo);
        let systemctl = bin.join("systemctl");

        // Subcase 1: systemctl bus/manager error (exit 1) must fail closed for both check & acquire.
        burrow_test::executable(
            &systemctl,
            "#!/bin/sh\nprintf 'Failed to connect to system scope bus\\n' >&2\nexit 1\n",
        );
        for err in [
            check(&agent, None).expect_err("bus error must fail check"),
            acquire(&agent, None)
                .err()
                .expect("bus error must fail acquire"),
            check(&agent, Some("microvm@web-1.service"))
                .expect_err("bus error must fail unit check"),
            acquire(&agent, Some("microvm@web-1.service"))
                .err()
                .expect("bus error must fail unit acquire"),
        ] {
            assert!(err.contains("systemctl show failed"), "{err}");
            assert!(err.contains("Failed to connect"), "{err}");
        }

        // Subcase 2: unexpected stdout on exit 0 must fail closed instead of assuming inactive.
        burrow_test::executable(&systemctl, "#!/bin/sh\nprintf 'unknown\\n'\n");
        assert!(
            check(&agent, None)
                .expect_err("unknown state must fail check")
                .contains("unexpected ActiveState")
        );
        assert!(
            acquire(&agent, None)
                .err()
                .expect("unknown state must fail acquire")
                .contains("unexpected ActiveState")
        );

        // Subcase 3: transitioning states (`activating` / `deactivating`) count against VM memory.
        burrow_test::executable(
            &systemctl,
            "#!/bin/sh\n\
             case \"$6\" in\n\
               microvm@web-1.service) printf 'activating\\n' ;;\n\
               microvm@web-2.service) printf 'deactivating\\n' ;;\n\
               *) printf 'inactive\\n' ;;\n\
             esac\n",
        );
        let err = acquire(&agent, None)
            .err()
            .expect("transitioning units must occupy memory budget");
        assert!(err.contains("2 active (16384 MiB)"), "{err}");

        // Subcase 4: stopped states (`inactive` / `failed`) do not block admission.
        burrow_test::executable(
            &systemctl,
            "#!/bin/sh\n\
             case \"$6\" in\n\
               microvm@web-1.service) printf 'inactive\\n' ;;\n\
               microvm@web-2.service) printf 'failed\\n' ;;\n\
               *) printf 'inactive\\n' ;;\n\
             esac\n",
        );
        check(&agent, None).unwrap();
        drop(acquire(&agent, None).unwrap());

        // Subcase 5: exec error (missing systemctl on PATH) must fail closed.
        fs::remove_file(&systemctl).unwrap();
        let mut no_systemd = test_agent(&cfg, &meminfo);
        no_systemd.path = std::ffi::OsString::from(&bin);
        let err = check(&no_systemd, None).expect_err("exec error must fail check");
        assert!(err.contains("cannot query systemd state"), "{err}");
    }

    #[test]
    fn active_unit_counts_even_with_plugin_marker_or_missing_project() {
        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        burrow_test::executable(
            bin.join("systemctl"),
            "#!/bin/sh\n\
             [ \"$1\" = show ] && [ \"$2\" = -p ] && [ \"$3\" = ActiveState ] && [ \"$4\" = --value ] && [ \"$5\" = -- ] || exit 2\n\
             if [ \"$6\" = microvm@web-1.service ]; then\n  printf 'active\\n'\nelse\n  printf 'inactive\\n'\nfi\n",
        );
        let mut cfg = config(dir.path());
        cfg.path = bin.display().to_string();
        cfg.memory = 8192;
        cfg.max_memory = Some(8192);
        let sb_dir = cfg.root.join("web-1");
        fs::create_dir_all(&sb_dir).unwrap();
        fs::write(sb_dir.join(sandbox::PROJECT), "web\n").unwrap();
        fs::write(sb_dir.join(sandbox::PLUGIN), "spoofed\n").unwrap();
        let agent = test_agent(&cfg, &meminfo);

        let err = acquire(&agent, None)
            .err()
            .expect("active unit with plugin marker must still count");
        assert!(err.contains("1 active (8192 MiB)"), "{err}");

        // Removing `project` also cannot hide an active unit under cfg.root.
        fs::remove_file(sb_dir.join(sandbox::PROJECT)).unwrap();
        let err = acquire(&agent, None)
            .err()
            .expect("active unit without project file must still count");
        assert!(err.contains("1 active (8192 MiB)"), "{err}");

        // An inactive plugin clone directory is not double-counted when budget fits 2 VMs.
        let plugin_dir = cfg.root.join("plugin-1");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(plugin_dir.join(sandbox::PLUGIN), "real-plugin\n").unwrap();
        cfg.max_memory = Some(16_384);
        let agent = test_agent(&cfg, &meminfo);
        drop(acquire(&agent, None).expect("inactive plugin clone must not block 2nd slot"));
    }

    #[test]
    fn host_headroom_and_eval_commitments_block_vm_admission_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let low_mem = mock_meminfo(dir.path(), 63_000, 14_000);
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        let agent = test_agent(&cfg, &low_mem);
        assert!(check(&agent, None).unwrap_err().contains("host headroom"));
        assert!(
            acquire(&agent, None)
                .err()
                .unwrap()
                .contains("host headroom")
        );

        cfg.max_memory = Some(32_768);
        assert!(
            check(&test_agent(&cfg, &low_mem), None)
                .unwrap_err()
                .contains("host headroom")
        );
        cfg.max_memory = None;

        let room_mem = mock_meminfo(dir.path(), 63_000, 20_000);
        check(&test_agent(&cfg, &room_mem), None).unwrap();

        let sock = dir.path().join("run/reserve.sock");
        let srv = MockEvalSocket::start(sock.clone(), 10 << 30, 2);
        cfg.eval_reserve_socket = Some(sock.clone());
        let eval_agent = test_agent(&cfg, &room_mem);
        assert!(
            check(&eval_agent, None)
                .unwrap_err()
                .contains("evaluation commitments")
        );
        assert!(
            acquire(&eval_agent, None)
                .err()
                .unwrap()
                .contains("evaluation commitments")
        );
        assert_eq!(
            probe_default_eval_socket(&sock).unwrap(),
            EvalCommitments {
                unspent_bytes: 10 << 30,
                active_leases: 2,
            }
        );

        drop(srv);
        assert!(
            probe_default_eval_socket(&sock)
                .unwrap_err()
                .contains("exists without")
        );
        let absent = dir.path().join("absent/reserve.sock");
        assert_eq!(
            probe_default_eval_socket(&absent).unwrap(),
            EvalCommitments::default()
        );
        cfg.eval_reserve_socket = Some(absent);
        assert!(check(&test_agent(&cfg, &room_mem), None).is_err());

        cfg.eval_reserve_socket = None;
        cfg.max_memory = Some(16_384);
        let corrupt = dir.path().join("corrupt-meminfo");
        fs::write(&corrupt, "MemTotal: 67108864 kB\n").unwrap();
        assert!(check(&test_agent(&cfg, &corrupt), None).is_err());
        assert!(acquire(&test_agent(&cfg, &dir.path().join("missing-meminfo")), None).is_err());
    }

    #[test]
    fn concurrent_vm_leases_count_unfaulted_ram_and_6g_host_fits_two() {
        let dir = tempfile::tempdir().unwrap();
        let mem62 = mock_meminfo(dir.path(), 63_000, 20_000);
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        let agent = test_agent(&cfg, &mem62);
        let l1 = acquire(&agent, None).unwrap();
        let err = acquire(&agent, None)
            .err()
            .expect("2nd concurrent 8G VM must exceed host headroom");
        assert!(err.contains("active VM commitments"), "{err}");
        drop(l1);
        drop(acquire(&agent, None).expect("slot reopens after lease drop"));

        let mem6 = mock_meminfo(dir.path(), 5_850, 4_900);
        let mut cfg6 = config(dir.path());
        cfg6.memory = 1536;
        let agent6 = test_agent(&cfg6, &mem6);
        let s1 = acquire(&agent6, None).unwrap();
        let s2 = acquire(&agent6, None).unwrap();
        let err = acquire(&agent6, None)
            .err()
            .expect("3rd 1.5G VM must hit 6G budget");
        assert!(err.contains("VM memory budget"), "{err}");
        drop(s1);
        drop(s2);

        let sock = dir.path().join("reserve6.sock");
        let _srv = MockEvalSocket::start(sock.clone(), 4 << 30, 1);
        cfg6.eval_reserve_socket = Some(sock);
        let err = acquire(&test_agent(&cfg6, &mem6), None)
            .err()
            .expect("active evaluation commitments must block VM on 6G host");
        assert!(err.contains("evaluation commitments"), "{err}");
    }

    #[test]
    fn admission_dir_rejects_writable_parent_and_symlinks() {
        check_admission_dir_policy(0, 0o700, true, Some((0, 0o755, true)), 0).unwrap();
        check_admission_dir_policy(0, 0o700, true, Some((0, 0o1777, true)), 0).unwrap();
        assert!(check_admission_dir_policy(0, 0o700, true, Some((999, 0o775, true)), 0).is_err());
        assert!(check_admission_dir_policy(0, 0o775, true, Some((0, 0o755, true)), 0).is_err());
        assert!(check_admission_dir_policy(0, 0o770, true, Some((0, 0o755, true)), 0).is_err());
        assert!(check_admission_dir_policy(1000, 0o700, true, Some((0, 0o755, true)), 0).is_err());
        assert!(check_admission_dir_policy(0, 0o700, false, Some((0, 0o755, true)), 0).is_err());
        assert!(check_admission_dir_policy(0, 0o700, true, Some((0, 0o755, false)), 0).is_err());

        let dir = tempfile::tempdir().unwrap();
        let meminfo = mock_meminfo(dir.path(), 65_536, 57_344);
        let mut cfg = config(dir.path());
        let real_dir = dir.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        burrow_test::permissions(&real_dir, 0o700);
        let link_dir = dir.path().join("link-admission");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        cfg.admission_dir = Some(link_dir);
        assert!(check(&test_agent(&cfg, &meminfo), None).is_err());
        assert!(acquire(&test_agent(&cfg, &meminfo), None).is_err());

        let adm_lease = dir.path().join("adm-lease");
        fs::create_dir(&adm_lease).unwrap();
        burrow_test::permissions(&adm_lease, 0o700);
        std::os::unix::fs::symlink(
            dir.path().join("target-lease"),
            adm_lease.join(".vm-leases.json"),
        )
        .unwrap();
        cfg.admission_dir = Some(adm_lease);
        assert!(check(&test_agent(&cfg, &meminfo), None).is_err());
        assert!(acquire(&test_agent(&cfg, &meminfo), None).is_err());

        let adm_lock = dir.path().join("adm-lock");
        fs::create_dir(&adm_lock).unwrap();
        burrow_test::permissions(&adm_lock, 0o700);
        std::os::unix::fs::symlink(dir.path().join("target-lock"), adm_lock.join(".vm-lock"))
            .unwrap();
        cfg.admission_dir = Some(adm_lock);
        assert!(check(&test_agent(&cfg, &meminfo), None).is_err());
        assert!(acquire(&test_agent(&cfg, &meminfo), None).is_err());

        cfg.admission_dir = None;
        assert_eq!(admission_dir(&cfg), Path::new("/run/burrow-agent"));
        assert_ne!(admission_dir(&cfg), cfg.root.as_path());
    }
}
