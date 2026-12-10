//! A producer's work run as a unit of its own (`UNIT@ID.service`), as a
//! user systemd makes for it, which the module lets the producer's user
//! alone start and stop (polkit): the proof producer's runs and the judge
//! producer's looks. The unit keeps how its worker exited until it's
//! stopped, and the producer reads that, and whatever the worker left in
//! the folder only the producer and that worker can reach.
use crate::serve::Work;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How a unit ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    /// Its worker exited with this, as systemd kept it.
    Exited(u8),
    /// It ended some other way (killed, timed out, failed to start): no
    /// verdict, nothing ready.
    Broke(String),
}

/// Current systemd state of a worker unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitState {
    /// Still starting or running (`ActiveState=activating`/`reloading`, or a
    /// pending systemd job).
    Running,
    /// Finished: either exited with a kept code or failed/collected.
    Finished(Ended),
}

/// The worker's units.
pub trait Units: Send + Sync {
    /// Start `id`'s unit and wait for it to end: how it did. An error
    /// when the wait was abandoned or ran out first; the unit is then still
    /// the caller's to stop.
    fn run(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String>;
    /// Wait for an already-started (re-adopted) unit `id` to end without
    /// starting a duplicate. Returns an error when `work` is abandoned/draining
    /// or `until` elapses first.
    fn wait(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        let _ = (id, work, until);
        Err("waiting on a re-adopted unit is not supported".into())
    }
    /// Inspect the current state of `id`'s unit without starting or stopping it.
    fn inspect(&self, id: &str) -> Result<UnitState, String> {
        let _ = id;
        Ok(UnitState::Finished(Ended::Broke(
            "unit inspection is not supported".into(),
        )))
    }
    /// Stop `id`'s unit, which lets go of it.
    fn stop(&self, id: &str) -> Result<(), String>;
    /// The ids whose units are loaded now.
    fn loaded(&self) -> Result<Vec<String>, String>;
}

/// A new id for a unit, which names it and so the user systemd makes for
/// it (`proof-ID`, `judge-ID`, one a unit): 20 hex digits, as a user's
/// name is at most 31 characters, where a record's id is 32.
pub fn run_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!(
        "{now:016x}{:04x}",
        N.fetch_add(1, Ordering::SeqCst) & 0xffff
    )
}

/// The worker's units, through systemctl: `UNIT@ID.service`, which the
/// module lets the producer's user start and stop and nothing else. The
/// unit keeps its worker's exit until it's stopped: each exit the module
/// lists as its success leaves it active, and anything else fails it,
/// which collects it.
pub struct Systemd {
    pub systemctl: std::path::PathBuf,
    pub unit: String,
}

impl Systemd {
    fn name(&self, id: &str) -> String {
        format!("{}@{id}.service", self.unit)
    }

    fn systemctl(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(&self.systemctl)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{}: {e}", self.systemctl.display()))?;
        if !out.status.success() {
            return Err(format!(
                "systemctl {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
    fn show(&self, id: &str) -> Result<String, String> {
        self.systemctl(&[
            "show",
            "-p",
            "Job,LoadState,ActiveState,SubState,Result,ExecMainCode,ExecMainStatus",
            &self.name(id),
        ])
    }
}

impl Units for Systemd {
    fn run(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        // A oneshot's start returns once its worker has exited, whichever
        // way: how is read from systemd after.
        let mut start = Command::new(&self.systemctl);
        start.args(["start", &self.name(id)]);
        work.run(&mut start, None, until, 1 << 16)?;
        Ok(ended(&self.show(id)?))
    }

    fn wait(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        loop {
            if work.draining() {
                return Err("producer is draining for restart".into());
            }
            if work.abandoned() {
                return Err("its work was abandoned".into());
            }
            match self.inspect(id)? {
                UnitState::Finished(ended) => return Ok(ended),
                UnitState::Running => {
                    let now = Instant::now();
                    if now >= until {
                        return Err(format!("timed out waiting for {}", self.name(id)));
                    }
                    let nap = until
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(100));
                    thread::sleep(nap);
                }
            }
        }
    }

    fn inspect(&self, id: &str) -> Result<UnitState, String> {
        Ok(state(&self.show(id)?))
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        self.systemctl(&["stop", &self.name(id)]).map(drop)
    }

    fn loaded(&self) -> Result<Vec<String>, String> {
        let prefix = format!("{}@", self.unit);
        let listed = self.systemctl(&[
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            &format!("{prefix}*.service"),
        ])?;
        Ok(listed
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .filter_map(|u| u.strip_prefix(&prefix)?.strip_suffix(".service"))
            .map(str::to_owned)
            .collect())
    }
}

/// Current state of a oneshot worker unit from `systemctl show`.
pub fn state(shown: &str) -> UnitState {
    let get = |k: &str| {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .unwrap_or_default()
    };
    let job = get("Job");
    let has_job = !job.is_empty() && job != "0";
    if get("LoadState") == "loaded"
        && (matches!(get("ActiveState"), "activating" | "reloading") || has_job)
    {
        return UnitState::Running;
    }
    UnitState::Finished(ended(shown))
}

/// How a unit ended, from `systemctl show`: its worker's exit only when it
/// exited on its own and systemd took that as the unit's success. A unit
/// systemd has collected shows its defaults, which say nothing of it.
pub fn ended(shown: &str) -> Ended {
    let get = |k: &str| {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .unwrap_or_default()
    };
    if get("LoadState") != "loaded" {
        return Ended::Broke(
            "its unit failed and is gone, keeping no exit: killed, timed out, or an exit it isn't to keep".into(),
        );
    }
    // ExecMainCode 1 is CLD_EXITED: an exit, not a signal.
    if get("ActiveState") == "active"
        && get("SubState") == "exited"
        && get("Result") == "success"
        && get("ExecMainCode") == "1"
        && let Ok(code) = get("ExecMainStatus").parse::<u8>()
    {
        return Ended::Exited(code);
    }
    Ended::Broke(format!(
        "its unit ended {} ({}), with no exit of its worker's kept",
        get("ActiveState"),
        get("Result")
    ))
}
