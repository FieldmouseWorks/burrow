//! The user's systemd manager, which runs each job's turns as units.

use std::env;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::Config;

/// A command to the user's manager. systemctl --user needs the user's
/// runtime dir, which `su` and cron don't set.
fn user(prog: &Path) -> Command {
    let mut c = Command::new(prog);
    c.arg("--user").stdin(Stdio::null());
    if env::var_os("XDG_RUNTIME_DIR").is_none() {
        c.env(
            "XDG_RUNTIME_DIR",
            format!("/run/user/{}", rustix::process::getuid().as_raw()),
        );
    }
    c
}

/// A systemctl --user command, its own output passed on.
pub fn systemctl(cfg: &Config) -> Command {
    user(&cfg.tools.systemctl)
}

/// A systemd-run --user command.
pub fn systemd_run(cfg: &Config) -> Command {
    user(&cfg.tools.systemd_run)
}

/// What `systemctl --user` reports of a unit's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnitState {
    /// Active or transitioning (`active`, `activating`, `deactivating`,
    /// `reloading`, `refreshing`, `maintenance`).
    Up,
    /// Positively observed `inactive` or `failed`.
    Gone,
    /// Systemd could not be queried (e.g., user bus unavailable).
    Unknown(String),
}

/// Observe `unit`'s state via `systemctl --user is-active`, retrying briefly
/// on transient user-bus disconnects (e.g., while `user@UID.service` re-execs).
/// Treating transitional states (`activating`, `deactivating`, etc.) as `Up`
/// and bus errors as `Unknown` ensures callers don't mistake a starting unit
/// or re-execing manager for a failed job.
pub(crate) fn observe_unit(cfg: &Config, unit: &str) -> UnitState {
    let mut last_err = String::new();
    for attempt in 0..20 {
        let out = match systemctl(cfg).args(["is-active", unit]).output() {
            Ok(out) => out,
            Err(e) => return UnitState::Unknown(format!("systemctl is-active {unit}: {e}")),
        };
        let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        match state.as_str() {
            "active" | "activating" | "deactivating" | "reloading" | "refreshing"
            | "maintenance" => return UnitState::Up,
            "inactive" | "failed" => return UnitState::Gone,
            "" => {
                if out.status.success() {
                    return UnitState::Up;
                }
                if out.status.code() == Some(3) {
                    return UnitState::Gone;
                }
            }
            other => {
                return UnitState::Unknown(format!(
                    "unexpected is-active state {other:?} for {unit}"
                ));
            }
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if attempt + 1 < 20 && transient_bus_error(&out.stderr) {
            last_err = stderr;
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        return UnitState::Unknown(if stderr.is_empty() {
            format!("systemctl is-active {unit} failed ({})", out.status)
        } else {
            stderr
        });
    }
    UnitState::Unknown(last_err)
}

/// Whether the unit is up (including `activating` and `deactivating`).
pub fn active(cfg: &Config, unit: &str) -> bool {
    matches!(observe_unit(cfg, unit), UnitState::Up)
}

/// Whether `systemctl --user` failed because the user manager's private socket
/// was momentarily unavailable (for example, while `switch-to-configuration`
/// re-executes `user@UID.service`).
fn transient_bus_error(stderr: &[u8]) -> bool {
    let msg = String::from_utf8_lossy(stderr);
    msg.contains("Failed to connect to user scope bus")
        || msg.contains("Failed to get D-Bus connection")
        || msg.contains("Connection refused")
        || msg.contains("Connection reset by peer")
        || msg.contains("Transport endpoint is not connected")
        || msg.contains("Broken pipe")
}

/// The units matching `pattern` that are up, by name as systemd spells
/// them, in one look: every state but inactive and failed, so a unit not
/// listed is one [`gone`] would say is. None when it can't be told.
pub fn up(cfg: &Config, pattern: &str) -> Option<std::collections::HashSet<String>> {
    // A user manager closes its private socket briefly while re-executing
    // during a system switch; retry only on bus disconnect errors.
    for attempt in 0..20 {
        let out = systemctl(cfg)
            .args([
                "list-units",
                "--plain",
                "--no-legend",
                "--no-pager",
                "--state=active,activating,deactivating,reloading,refreshing,maintenance",
                pattern,
            ])
            .output()
            .ok()?;
        if out.status.success() {
            return Some(
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().next().map(str::to_owned))
                    .collect(),
            );
        }
        if attempt + 1 < 20 && transient_bus_error(&out.stderr) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            continue;
        }
        return None;
    }
    None
}

/// One of the unit's properties, "" when it can't be told.
pub fn show(cfg: &Config, unit: &str, property: &str) -> String {
    systemctl(cfg)
        .args(["show", "-P", property, unit])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_owned())
        .unwrap_or_default()
}

/// Whether a start or stop job is queued. Failure to observe is distinct
/// from a successfully observed empty Job property.
pub fn pending(cfg: &Config, unit: &str) -> Option<bool> {
    let output = systemctl(cfg)
        .args(["show", "-P", "Job", unit])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    Some(!matches!(value.trim(), "" | "0"))
}

/// Known not to be running: not "can't say".
pub fn gone(cfg: &Config, unit: &str) -> bool {
    matches!(
        show(cfg, unit, "ActiveState").as_str(),
        "inactive" | "failed"
    )
}

/// Positively observed termination, with no start or stop queued. Read the
/// queue first: a queued start can become active between observations, while
/// callers holding the launcher lock prevent a new start after an empty queue.
/// Failed queries and transitional states are never proof of completion.
pub(crate) fn terminated(cfg: &Config, unit: &str) -> bool {
    pending(cfg, unit) == Some(false) && gone(cfg, unit)
}

/// A unit that failed is forgotten, so its name can be used again.
pub fn reset_failed(cfg: &Config, unit: &str) {
    let _ = systemctl(cfg)
        .args(["reset-failed", unit])
        .stderr(Stdio::null())
        .status();
}

/// Stop the unit; its exit status, 1 when systemctl couldn't be run.
pub fn stop(cfg: &Config, unit: &str) -> i32 {
    systemctl(cfg)
        .args(["stop", unit])
        .status()
        .map_or(1, |s| s.code().unwrap_or(1))
}
