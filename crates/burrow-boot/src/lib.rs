//! HOST-boot: GRUB only ever defaults to a kernel that has already booted on
//! the machine. A new kernel, initrd or kernel command line gets tried once,
//! when the machine goes idle, and becomes the default only after it comes up healthy.
//! If it panics or hangs, the panic timer or the hardware watchdog resets the
//! board and GRUB boots the last good one.
//!
//! - boot.rs: its words, `default`, `trial`, `check` and `status`, on what
//!   it keeps in its state dir
//! - menu.rs: which GRUB menu entry boots a system
//!
//! It runs as root; what it runs, it runs by path (`Config::tools`).

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::Deserialize;

pub mod boot;
pub mod menu;
pub mod watch;

/// What modules/switch.nix tells HOST-boot about the machine.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// HOST-boot, as the machine names it: how it says itself, and its tag
    /// in the journal.
    pub boot: String,
    /// The machine's host name, for its notices.
    pub host: String,
    /// What it keeps between boots: the kernels that booted here, the ones
    /// that failed, the default it made and the trial it queued.
    pub state: PathBuf,
    /// What it keeps for this boot only (/run/HOST-boot): cleared on reboot,
    /// holds the sentinel while a reboot is already underway.
    pub run_state: PathBuf,
    /// Where HOST-switch keeps its state: a switch is pending while it has
    /// a `pending` file, and a trial boot waits for it.
    pub switch_state: PathBuf,
    /// The machine's user, whose Claude jobs (proj-*.service) a trial boot
    /// waits for.
    pub user: String,
    /// The system that booted (/run/booted-system) and the one that runs
    /// (/run/current-system).
    pub booted: PathBuf,
    pub current: PathBuf,
    /// GRUB's generated menu, and the dirs holding a grub dir whose grubenv
    /// says what boots next (/boot, and a mirrored /boot-fallback).
    pub grub_cfg: PathBuf,
    pub grub_dirs: Vec<PathBuf>,
    /// Runner unit globs: listeners alone are idle; Runner.Worker means busy.
    #[serde(default)]
    pub runners: Vec<String>,
    /// Other work a reboot must not interrupt (including activating oneshots).
    #[serde(default)]
    pub busy_units: Vec<String>,
    /// Where `heavy` keeps its slot lock files (burrow.cpu.heavy.dir): any
    /// held slot means a heavy run is underway and a trial boot waits.
    #[serde(default)]
    pub heavy_dir: Option<PathBuf>,
    pub tools: Tools,
}

/// What it runs, by path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Tools {
    /// What HOST-boot started by anyone but root starts again through.
    pub sudo: PathBuf,
    pub grub_editenv: PathBuf,
    pub systemctl: PathBuf,
    #[serde(default)]
    pub journalctl: PathBuf,
    /// HOST-notify, which tells the owner.
    pub notify: PathBuf,
    /// systemd-cat, for what it says in the journal.
    pub logger: PathBuf,
}

impl Config {
    /// The user's units a reboot would cut off: Claude jobs and proof runs.
    pub fn user_work(&self) -> Vec<String> {
        vec!["proj-*.service".into(), "autoland-proof-*.service".into()]
    }

    /// The system's units a reboot would cut off: sandboxes and
    /// `busy_units`. Runners are apart: one is busy only while it has a
    /// Runner.Worker in it.
    pub fn system_work(&self) -> Vec<String> {
        let mut units = self.busy_units.clone();
        units.push("microvm@*.service".into());
        units
    }

    /// Whether any `heavy` slot lock file (`slotN` or `all`) in `heavy_dir`
    /// is held by an active heavy run. Unset or absent `heavy_dir` is idle;
    /// failed inspection fails closed (busy).
    pub fn heavy_busy(&self) -> bool {
        let Some(dir) = &self.heavy_dir else {
            return false;
        };
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_heavy_lock(name) {
                continue;
            }
            let file = match File::open(entry.path()) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return true,
            };
            match flock(&file, FlockOperation::NonBlockingLockShared) {
                Ok(()) => {}
                Err(Errno::WOULDBLOCK) | Err(_) => return true,
            }
        }
        false
    }

    pub fn read(path: &Path) -> Result<Config, String> {
        let text = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Whether `name` is one of `heavy`'s lock files (`all` or `slot<digits>`).
fn is_heavy_lock(name: &str) -> bool {
    name == "all"
        || name
            .strip_prefix("slot")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Something a word needed broke: it stops there, says why and exits 1.
#[derive(Debug, PartialEq, Eq)]
pub struct Broke(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_config_is_every_setting_and_only_those() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boot.json");
        let config = serde_json::json!({
            "boot": "box-boot", "host": "box", "state": "/var/lib/burrow",
            "runState": "/run/box-boot", "switchState": "/run/box-switch", "user": "sam",
            "booted": "/run/booted-system", "current": "/run/current-system",
            "grubCfg": "/boot/grub/grub.cfg", "grubDirs": ["/boot", "/boot-fallback"],
            "tools": {"sudo": "/s", "grubEditenv": "/g", "systemctl": "/c", "notify": "/n", "logger": "/l"},
        });
        fs::write(&path, config.to_string()).unwrap();
        let cfg = Config::read(&path).unwrap();
        assert_eq!(
            cfg.grub_dirs,
            [PathBuf::from("/boot"), "/boot-fallback".into()]
        );
        assert_eq!(cfg.tools.grub_editenv, PathBuf::from("/g"));
        let mut more = config.clone();
        more["stray"] = true.into();
        fs::write(&path, more.to_string()).unwrap();
        assert!(
            Config::read(&path)
                .unwrap_err()
                .contains("unknown field `stray`")
        );
        let mut less = config;
        less["tools"].as_object_mut().unwrap().remove("notify");
        fs::write(&path, less.to_string()).unwrap();
        assert!(
            Config::read(&path)
                .unwrap_err()
                .contains("missing field `notify`")
        );
        assert!(Config::read(&dir.path().join("none.json")).is_err());
    }

    #[test]
    fn heavy_busy_detects_any_held_slot_or_all_lock() {
        let dir = tempfile::tempdir().unwrap();
        let heavy = dir.path().join("heavy");
        let path = dir.path().join("boot.json");
        let config = serde_json::json!({
            "boot": "box-boot", "host": "box", "state": "/var/lib/burrow",
            "runState": "/run/box-boot", "switchState": "/run/box-switch", "user": "sam",
            "booted": "/run/booted-system", "current": "/run/current-system",
            "grubCfg": "/boot/grub/grub.cfg", "grubDirs": ["/boot"],
            "heavyDir": heavy,
            "tools": {"sudo": "/s", "grubEditenv": "/g", "systemctl": "/c", "notify": "/n", "logger": "/l"},
        });
        fs::write(&path, config.to_string()).unwrap();
        let mut cfg = Config::read(&path).unwrap();
        // Missing dir is idle.
        assert!(!cfg.heavy_busy());
        fs::create_dir_all(&heavy).unwrap();
        for name in ["slot1", "slot2", "all", "unrelated"] {
            fs::write(heavy.join(name), "").unwrap();
        }
        assert!(!cfg.heavy_busy());

        // Holding an unrelated file does not make it busy.
        let other = File::open(heavy.join("unrelated")).unwrap();
        flock(&other, FlockOperation::LockExclusive).unwrap();
        assert!(!cfg.heavy_busy());
        drop(other);

        // Holding any slot or the `all` turn makes it busy until released.
        for name in ["slot1", "slot2", "all"] {
            let held = File::open(heavy.join(name)).unwrap();
            flock(&held, FlockOperation::LockExclusive).unwrap();
            assert!(cfg.heavy_busy(), "{name} held");
            drop(held);
            assert!(!cfg.heavy_busy(), "{name} released");
        }

        // Unset heavyDir is always idle.
        cfg.heavy_dir = None;
        assert!(!cfg.heavy_busy());
    }
}
