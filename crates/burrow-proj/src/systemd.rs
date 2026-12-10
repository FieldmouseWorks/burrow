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

/// Whether the unit is up.
pub fn active(cfg: &Config, unit: &str) -> bool {
    systemctl(cfg)
        .args(["-q", "is-active", unit])
        .status()
        .is_ok_and(|s| s.success())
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
