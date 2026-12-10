//! The switch's root half (`burrow-settings APPLY pipeline-watch`, the
//! essential `burrow-pipeline` unit): bring systemd and the flow to the
//! level the switch holds, as it starts and at each change of it. A level
//! that can't be read is `off` here too.
//!
//! Lowering: the flags of the layers going off go first, so no timer, path
//! or socket can start their units again; below `train` the flow's machine
//! pause is written and the flow given a bounded drain; then the lowest
//! target going off is stopped, which stops every target above it and every
//! unit that is part of one. Raising: the flags first, then the level's
//! target, which starts the targets below it.
use super::{Level, Reading, read};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use rustix::io::Errno;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// The switch: the settings document's `pipeline`.
    pub pipeline: PathBuf,
    /// Where `layer-LAYER` exists while LAYER is on: what every layer unit's
    /// `ConditionPathExists` asks.
    pub run: PathBuf,
    pub systemctl: PathBuf,
    /// The flow, on a machine that runs one.
    #[serde(default)]
    pub flow: Option<Flow>,
}

/// How the switch reaches the flow: by `cn flow pause --all`, as the flow's
/// user with its environment, never by Conary's files directly.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Flow {
    pub runuser: PathBuf,
    pub cn: PathBuf,
    pub user: String,
    /// The flow's environment (`CONARY_EVENTS_CONFIG` and the rest), so `cn`
    /// reads and writes the data directory the flow does.
    pub env: BTreeMap<String, String>,
    /// The flow service's `cgroup.procs`: while it lists more than conaryd,
    /// workers are still leaving.
    pub procs: PathBuf,
    /// Kept while the machine pause is the switch's own, so raising the level
    /// lifts that one and never a pause someone wrote by hand.
    pub marker: PathBuf,
    /// The pause/resume command's bound.
    #[serde(default = "default_pause_seconds")]
    pub pause_seconds: u64,
    /// The drain's bound.
    pub drain_seconds: u64,
}

/// What a machine pause this switch wrote says, first.
const REASON: &str = "burrow pipeline";
const OUTPUT_CAP: usize = 64 * 1024;
const DEFAULT_PAUSE_SECONDS: u64 = 15;
const SYSTEMCTL_STOP_TIMEOUT: Duration = Duration::from_secs(60);
const SYSTEMCTL_START_TIMEOUT: Duration = Duration::from_secs(15);

fn default_pause_seconds() -> u64 {
    DEFAULT_PAUSE_SECONDS
}

fn target(layer: Level) -> String {
    format!("pipeline-{layer}.target")
}

fn flag(run: &Path, layer: Level) -> PathBuf {
    run.join(format!("layer-{layer}"))
}

fn run_output(command: &mut Command, timeout: Duration) -> Result<String, String> {
    let out = burrow_process::output(command, None, Instant::now() + timeout, OUTPUT_CAP)
        .map_err(|e| format!("{:?}: {e}", command.get_program()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{:?} {}: {}",
            command.get_program(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn run_bounded(command: &mut Command, timeout: Duration) -> Result<(), String> {
    run_output(command, timeout).map(|_| ())
}

fn is_trigger_unit(unit: &str) -> bool {
    unit.ends_with(".path") || unit.ends_with(".timer") || unit.ends_with(".socket")
}

fn is_pipeline_target(unit: &str) -> bool {
    unit.starts_with("pipeline-") && unit.ends_with(".target")
}

/// Split a `systemctl show --value` unit list on ASCII whitespace while
/// unquoting double-quoted C-escaped entries (such as systemd template
/// instances containing `\x2d`).
fn parse_systemd_unit_list(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_whitespace() {
            chars.next();
            continue;
        }
        let mut token = String::new();
        if c == '"' {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '"' {
                    break;
                }
                if ch == '\\' {
                    if let Some(esc) = chars.next() {
                        match esc {
                            '\\' => token.push('\\'),
                            '"' => token.push('"'),
                            'n' => token.push('\n'),
                            't' => token.push('\t'),
                            'r' => token.push('\r'),
                            other => {
                                token.push('\\');
                                token.push(other);
                            }
                        }
                    } else {
                        token.push('\\');
                    }
                } else {
                    token.push(ch);
                }
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_ascii_whitespace() {
                    break;
                }
                token.push(ch);
                chars.next();
            }
        }
        if !token.is_empty() {
            out.push(token);
        }
    }
    out
}

/// Members of the inactive-bound pipeline targets (`ConsistsOf`), split into
/// activation triggers (`.path`, `.timer`, `.socket`) and remaining units.
/// Stopping triggers before removing `/run/burrow/layer-*` avoids
/// `PathExists=` + `ConditionPathExists=` trigger-limit loops, and passing
/// remaining members explicitly stops active units even if their target was
/// already inactive.
fn layer_members(cfg: &Config, layers: &[Level]) -> Result<(Vec<String>, Vec<String>), String> {
    if layers.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut cmd = Command::new(&cfg.systemctl);
    cmd.args(["show", "-p", "ConsistsOf", "--value"]);
    for layer in layers {
        cmd.arg(target(*layer));
    }
    let out = run_output(&mut cmd, SYSTEMCTL_START_TIMEOUT)?;
    let mut seen = BTreeSet::new();
    let mut triggers = Vec::new();
    let mut rest = Vec::new();
    for unit in parse_systemd_unit_list(&out) {
        if is_pipeline_target(&unit) || !seen.insert(unit.clone()) {
            continue;
        }
        if is_trigger_unit(&unit) {
            triggers.push(unit);
        } else {
            rest.push(unit);
        }
    }
    Ok((triggers, rest))
}

fn prepare_lower(cfg: &Config, off: &[Level], failed: &mut Vec<String>) -> Vec<String> {
    if off.is_empty() {
        return Vec::new();
    }
    let (triggers, rest) = match layer_members(cfg, off) {
        Ok(members) => members,
        Err(e) => {
            failed.push(e);
            (Vec::new(), Vec::new())
        }
    };
    if !triggers.is_empty() {
        let mut cmd = Command::new(&cfg.systemctl);
        cmd.args(["stop", "--"]).args(&triggers);
        if let Err(e) = run_bounded(&mut cmd, SYSTEMCTL_STOP_TIMEOUT) {
            failed.push(e);
        }
    }
    for layer in off {
        match std::fs::remove_file(flag(&cfg.run, *layer)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                failed.push(format!("{}: {e}", flag(&cfg.run, *layer).display()));
            }
            _ => {}
        }
    }
    rest
}

fn cn(flow: &Flow, args: &[&str]) -> Command {
    let as_user = burrow_process::as_user(&flow.runuser, &flow.user, &[]);
    let mut command = burrow_process::prefixed(&as_user, &flow.cn);
    command.args(args).envs(&flow.env);
    command
}

/// Workers the flow's unit still has besides conaryd: none when it isn't
/// running.
fn workers(procs: &Path) -> usize {
    std::fs::read_to_string(procs)
        .map(|s| s.lines().count().saturating_sub(1))
        .unwrap_or(0)
}

/// Below `train`: record durable pause intent first so an ambiguous timeout or
/// post-pause failure still lets a later raise lift any committed pause, then
/// invoke `cn flow pause --all` and drain up to the bound. A failed pause is
/// said and the stop goes on: lowering never waits on the flow past its bound.
fn pause(flow: &Flow, why: &str, drain: bool, said: &mut Vec<String>) -> Result<(), String> {
    let reason = format!("{REASON}: {why}");
    let already_marked = flow.marker.exists();
    burrow_process::durable::write_public(&flow.marker, &reason)
        .map_err(|e| format!("{}: {e}", flow.marker.display()))?;
    let mut cmd = cn(flow, &["flow", "pause", "--all", "--reason", &reason]);
    let out = match burrow_process::output(
        &mut cmd,
        None,
        Instant::now() + Duration::from_secs(flow.pause_seconds),
        OUTPUT_CAP,
    ) {
        Ok(out) => out,
        // Timed out or otherwise ambiguous: keep flow.marker so a raise lifts
        // any pause `cn` may have already committed.
        Err(e) => return Err(format!("{:?}: {e}", cmd.get_program())),
    };
    if !out.status.success() {
        if !already_marked {
            let _ = remove_durable(&flow.marker);
        }
        return Err(format!(
            "{:?} {}: {}",
            cmd.get_program(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    said.push("the flow's machine pause written".into());
    if drain {
        let until = Instant::now() + Duration::from_secs(flow.drain_seconds);
        while workers(&flow.procs) > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(500));
        }
        let left = workers(&flow.procs);
        said.push(if left == 0 {
            "the flow drained".into()
        } else {
            format!("the flow still had {left} worker(s) at its bound; its stop ends them")
        });
    }
    Ok(())
}

fn remove_durable(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// At `train` or above: lift the machine pause if this switch wrote it.
fn resume(flow: &Flow, said: &mut Vec<String>) -> Result<(), String> {
    if !flow.marker.exists() {
        return Ok(());
    }
    run_bounded(
        &mut cn(flow, &["flow", "resume", "--all"]),
        Duration::from_secs(flow.pause_seconds),
    )?;
    remove_durable(&flow.marker).map_err(|e| format!("{}: {e}", flow.marker.display()))?;
    said.push("the flow's machine pause lifted".into());
    Ok(())
}

fn notify_ready() {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) else {
        return;
    };
    if path.to_string_lossy().starts_with('@') {
        return;
    }
    if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
        let _ = sock.send_to(b"READY=1", path);
    }
}

/// How long the watcher waits before retrying a failed level transition.
const RETRY_WAIT: Duration = Duration::from_secs(5);

/// Bring systemd and the flow to the level the switch holds now, once.
pub fn apply(cfg: &Config) -> Result<String, String> {
    once(cfg, &read(&cfg.pipeline))
}

/// The switch's unit, for as long as it runs: the level applied as it
/// starts, then again at each change of it. The watch is set before the
/// first read, so a change while one is applied is never missed (a path
/// unit's is, while the unit it started still runs). What each apply did, or
/// what it couldn't, is said; failed applies retry rather than caching the
/// level, and only the watch failing ends it.
pub fn watch(cfg: &Config) -> Result<String, String> {
    watch_with(cfg, RETRY_WAIT, |_| false)
}

fn watch_with(
    cfg: &Config,
    retry_wait: Duration,
    mut stop: impl FnMut(&Reading) -> bool,
) -> Result<String, String> {
    let dir = cfg
        .pipeline
        .parent()
        .ok_or_else(|| format!("{}: no directory to watch", cfg.pipeline.display()))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = cfg.pipeline.file_name().unwrap_or_default();
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
        .map_err(|e| format!("inotify: {e}"))?;
    let flags = WatchFlags::CLOSE_WRITE
        | WatchFlags::MOVED_TO
        | WatchFlags::MOVED_FROM
        | WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::ATTRIB;
    inotify::add_watch(&fd, dir, flags).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(&fd, &mut buf);
    let mut applied = None;
    let mut notified = false;
    loop {
        let reading = read(&cfg.pipeline);
        if applied.as_ref() != Some(&reading) {
            let result = once(cfg, &reading);
            if !notified {
                notify_ready();
                notified = true;
            }
            match result {
                Ok(said) => {
                    print!("{said}");
                    if stop(&reading) {
                        return Ok(said);
                    }
                    applied = Some(reading);
                    // Read again: it may have changed while it was applied.
                    continue;
                }
                Err(why) => {
                    eprintln!("{why}");
                    applied = None;
                    wait_watch(&fd, &mut events, name, Some(retry_wait))?;
                    continue;
                }
            }
        }
        wait_watch(&fd, &mut events, name, None)?;
    }
}

fn wait_watch(
    fd: impl AsFd,
    events: &mut inotify::Reader<'_, impl AsFd>,
    name: &OsStr,
    timeout: Option<Duration>,
) -> Result<(), String> {
    let deadline = timeout.map(|d| Instant::now() + d);
    loop {
        loop {
            match events.next() {
                Ok(event) => {
                    if event
                        .file_name()
                        .is_none_or(|n| n.to_bytes() == name.as_encoded_bytes())
                    {
                        return Ok(());
                    }
                }
                Err(e) if e == Errno::AGAIN || e == Errno::WOULDBLOCK => break,
                Err(Errno::INTR) => continue,
                Err(e) => return Err(format!("inotify: {e}")),
            }
        }
        let wait = match deadline {
            Some(at) => {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(());
                }
                Some(Timespec {
                    tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
                    tv_nsec: i64::from(left.subsec_nanos()),
                })
            }
            None => None,
        };
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, wait.as_ref()) {
            Ok(0) => return Ok(()),
            Ok(_) | Err(Errno::INTR) => {}
            Err(e) => return Err(format!("inotify poll: {e}")),
        }
    }
}

fn once(cfg: &Config, reading: &Reading) -> Result<String, String> {
    let level = reading.level();
    let mut said = vec![super::describe(reading)];
    let mut failed = Vec::new();
    let off: Vec<Level> = Level::ALL[1..]
        .iter()
        .copied()
        .filter(|l| !level.admits(*l))
        .collect();
    let rest = prepare_lower(cfg, &off, &mut failed);
    if let Some(flow) = &cfg.flow {
        let done = if level.admits(Level::Train) {
            resume(flow, &mut said)
        } else {
            let (why, drain) = match reading {
                Reading::Set(s) => (
                    if s.reason.is_empty() {
                        format!("off, set by {}", s.actor)
                    } else {
                        format!("off, set by {}: {}", s.actor, s.reason)
                    },
                    s.drain,
                ),
                Reading::Missing => ("off, never set".into(), true),
                Reading::Unreadable(_) => ("off, its level unreadable".into(), true),
            };
            pause(flow, &why, drain, &mut said)
        };
        if let Err(e) = done {
            failed.push(format!("the flow's machine pause: {e}"));
        }
    }
    if let Some(lowest) = off.first() {
        let mut cmd = Command::new(&cfg.systemctl);
        cmd.args(["stop", &target(*lowest)]).args(&rest);
        match run_bounded(&mut cmd, SYSTEMCTL_STOP_TIMEOUT) {
            Ok(()) => said.push(format!("{} and above stopped", target(*lowest))),
            Err(e) => failed.push(e),
        }
    }
    if level != Level::Off {
        if let Err(e) = std::fs::create_dir_all(&cfg.run) {
            failed.push(format!("{}: {e}", cfg.run.display()));
        }
        for layer in level.layers() {
            if let Err(e) = std::fs::write(flag(&cfg.run, layer), "") {
                failed.push(format!("{}: {e}", flag(&cfg.run, layer).display()));
            }
        }
        match run_bounded(
            Command::new(&cfg.systemctl).args(["start", "--no-block", &target(level)]),
            SYSTEMCTL_START_TIMEOUT,
        ) {
            Ok(()) => said.push(format!("{} started", target(level))),
            Err(e) => failed.push(e),
        }
    }
    if failed.is_empty() {
        Ok(said.join("\n") + "\n")
    } else {
        Err(format!("{}\n{}", said.join("\n"), failed.join("\n")))
    }
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
