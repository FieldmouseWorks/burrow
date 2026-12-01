//! Host-wide microVM memory and concurrency admission for `burrow-agent`.
//!
//! Both interactive sandboxes (`microvm@ID.service`) and plugin microVMs
//! (`plugin/vm.rs`) draw from one host memory budget under `<root>/.vm-lock`,
//! so concurrent starts (such as up to 16 plugin socket connections at 8 GiB
//! each) can never overshoot configured host RAM.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{Agent, Config, durable_write};

/// Env var overriding `/proc/meminfo` in unit tests.
const MEMINFO_ENV: &str = "BURROW_AGENT_MEMINFO";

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
    root: PathBuf,
    id: Option<String>,
}

impl Drop for VmLease {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let _ = remove_lease(&self.root, &id);
    }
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

fn host_mem_total_mib() -> Option<u64> {
    let path = std::env::var_os(MEMINFO_ENV)
        .filter(|v| !v.is_empty())
        .map_or_else(|| PathBuf::from("/proc/meminfo"), PathBuf::from);
    read_mem_total_mib(&path)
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

fn open_vm_lock_timeout(root: &Path, timeout: Duration) -> Result<File, String> {
    fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let lock = root.join(".vm-lock");
    burrow_process::lock::open_exclusive(&lock, timeout)
        .map_err(|e| format!("{}: {e}", lock.display()))
}

fn open_vm_lock(root: &Path) -> Result<File, String> {
    open_vm_lock_timeout(root, LOCK_TIMEOUT)
}

fn load_leases(root: &Path) -> Result<LeaseFile, String> {
    let path = root.join(".vm-leases.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(LeaseFile::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn save_leases(root: &Path, file: &LeaseFile) -> Result<(), String> {
    let path = root.join(".vm-leases.json");
    let bytes = serde_json::to_vec(file).map_err(|e| format!("{}: {e}", path.display()))?;
    durable_write(&path, &bytes)
}

fn remove_lease(root: &Path, id: &str) -> Result<(), String> {
    let _lock = open_vm_lock(root)?;
    let mut file = load_leases(root)?;
    let before = file.leases.len();
    file.leases.retain(|l| l.id != id && lease_alive(l));
    if file.leases.len() != before {
        save_leases(root, &file)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitState {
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
fn unit_state(agent: &Agent, unit: &str) -> Result<UnitState, String> {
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

/// Counts active microVMs and their reserved MiB (both live leases and active
/// `microvm@` systemd units, deduplicated by unit name and excluding `skip_unit`).
fn count_active(
    agent: &Agent,
    leases: &LeaseFile,
    skip_unit: Option<&str>,
) -> Result<(usize, u64), String> {
    let cfg = agent.cfg;
    let mut count = 0usize;
    let mut reserved_mib = 0u64;
    let mut seen_units = BTreeSet::new();
    for l in &leases.leases {
        if let Some(u) = &l.unit {
            if skip_unit == Some(u.as_str()) {
                continue;
            }
            seen_units.insert(u.clone());
        }
        count += 1;
        reserved_mib = reserved_mib.saturating_add(l.memory_mib);
    }
    for unit in list_sandbox_units(cfg)? {
        if skip_unit == Some(unit.as_str()) || seen_units.contains(&unit) {
            continue;
        }
        if unit_state(agent, &unit)?.occupies_memory() {
            count += 1;
            reserved_mib = reserved_mib.saturating_add(cfg.memory);
        }
    }
    Ok((count, reserved_mib))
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
    let _lock = open_vm_lock_timeout(&cfg.root, timeout)?;
    let mut leases = load_leases(&cfg.root)?;
    let before = leases.leases.len();
    leases.leases.retain(lease_alive);
    if leases.leases.len() != before {
        save_leases(&cfg.root, &leases)?;
    }
    let budget = budget_mib(cfg, host_mem_total_mib())?;
    let (active_vms, active_mib) = count_active(agent, &leases, unit)?;
    check_fits(cfg, active_vms, active_mib, budget)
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
    if let Some(u) = unit
        && unit_state(agent, u)? == UnitState::Active
    {
        return Ok(VmLease {
            root: cfg.root.clone(),
            id: None,
        });
    }
    let _lock = open_vm_lock_timeout(&cfg.root, timeout)?;
    let mut leases = load_leases(&cfg.root)?;
    leases.leases.retain(lease_alive);
    let budget = budget_mib(cfg, host_mem_total_mib())?;
    let (active_vms, active_mib) = count_active(agent, &leases, unit)?;
    check_fits(cfg, active_vms, active_mib, budget)?;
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
    save_leases(&cfg.root, &leases)?;
    Ok(VmLease {
        root: cfg.root.clone(),
        id: Some(id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::new::tests::config;
    use crate::sandbox;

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
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384); // room for 2 VMs
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();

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
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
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
        save_leases(&cfg.root, &dead).unwrap();
        let fresh = acquire(&agent, None).unwrap();
        drop(fresh);
    }

    #[test]
    fn running_systemd_sandboxes_count_toward_vm_memory_budget() {
        let dir = tempfile::tempdir().unwrap();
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
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();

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
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384);
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();

        fs::create_dir_all(&cfg.root).unwrap();
        let lease_path = cfg.root.join(".vm-leases.json");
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
        let mut cfg = config(dir.path());
        cfg.memory = 8192;
        cfg.max_memory = Some(16_384);
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();

        fs::create_dir_all(&cfg.root).unwrap();
        let lock_path = cfg.root.join(".vm-lock");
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
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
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
        let mut no_systemd = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        no_systemd.path = std::ffi::OsString::from(&bin);
        let err = check(&no_systemd, None).expect_err("exec error must fail check");
        assert!(err.contains("cannot query systemd state"), "{err}");
    }

    #[test]
    fn active_unit_counts_even_with_plugin_marker_or_missing_project() {
        let dir = tempfile::tempdir().unwrap();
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
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();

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
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        drop(acquire(&agent, None).expect("inactive plugin clone must not block 2nd slot"));
    }
}
