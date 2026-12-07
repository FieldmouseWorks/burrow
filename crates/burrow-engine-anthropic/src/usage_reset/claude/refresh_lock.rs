//! Claude Code's login refresh lock (#1699). While Claude Code refreshes
//! the login it rotates its tokens, the old refresh token spent the moment
//! the new one is issued, under a lock in its own folder: `.oauth_refresh.lock`,
//! proper-lockfile's, a folder it makes there and touches every 5s while
//! it holds it, and takes as abandoned once 60s untouched (Claude Code
//! 2.1.330). Killed in that window, it can lose the new tokens with the old
//! already spent, and the machine's login with them. So a Claude Code of
//! ours is never sent SIGKILL while that lock is held.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use rustix::io::Errno;
#[cfg(target_os = "linux")]
use rustix::process::getpid;
use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};

/// The lock, in Claude Code's own folder.
pub const LOCK: &str = ".oauth_refresh.lock";
/// Untouched this long, Claude Code takes the lock as abandoned, and so
/// does this.
const STALE: Duration = Duration::from_secs(60);
/// Report threshold when waiting on the lock: past its stale time, one still
/// being touched is held by something alive, so `stop_until_safe` and
/// `settle_until_free` report once here and keep waiting until the lock clears
/// (aligned with `TimeoutStartSec = "infinity"` in `modules/usage-reset.nix`).
pub const LONGEST: Duration = Duration::from_secs(75);
/// How often the lock is looked at while it's held.
const POLL: Duration = Duration::from_millis(100);
/// Poll slice when waiting on Claude Code or tmux so `SIGTERM` is noticed quickly.
pub const STOP_POLL: Duration = POLL;
/// Stop-timeout extension asked of systemd while waiting for a live refresh lock.
const EXTEND_TIMEOUT: Duration = Duration::from_secs(120);
/// How often `EXTEND_TIMEOUT_USEC` is resent while waiting out `.oauth_refresh.lock`.
const EXTEND_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum lock wait when `SIGTERM` arrives under a pipeline stop (`< jobs`),
/// keeping shutdown inside the unit's 30s `TimeoutStopSec` budget.
const PIPELINE_STOP_BUDGET: Duration = Duration::from_secs(20);

static PIPELINE: OnceLock<PathBuf> = OnceLock::new();

/// Record the pipeline switch path so shutdown can tell a `jobs` stop apart
/// from a pipeline stop (`< jobs`).
pub fn set_pipeline(path: PathBuf) {
    let _ = PIPELINE.set(path);
}

fn pipeline_stop_budget() -> Option<Duration> {
    stopping()
        .then(|| PIPELINE.get())
        .flatten()
        .filter(|p| {
            burrow_settings::pipeline::admit(p, burrow_settings::pipeline::Layer::Jobs).is_err()
        })
        .map(|_| PIPELINE_STOP_BUDGET)
}

struct Extender<'a> {
    last: Option<Duration>,
    notify: &'a mut dyn FnMut(),
}

impl Extender<'_> {
    fn beat(&mut self, elapsed: Duration) {
        let due = match self.last {
            None => true,
            Some(prev) => elapsed.saturating_sub(prev) >= EXTEND_INTERVAL,
        };
        if due {
            (self.notify)();
            self.last = Some(elapsed);
        }
    }
}

static STOPPING: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Install the `SIGTERM` handler once so a unit stop sets `stopping()` instead
/// of letting the default signal disposition terminate `burrow-usage-reset`
/// while `.oauth_refresh.lock` may still be held.
pub fn install_stop_handler() -> Result<(), String> {
    if STOPPING.get().is_some() {
        return Ok(());
    }
    let flag = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&flag))
        .map_err(|e| format!("SIGTERM: {e}"))?;
    let _ = STOPPING.set(flag);
    Ok(())
}

/// Whether the process has received `SIGTERM`.
pub fn stopping() -> bool {
    STOPPING.get().is_some_and(|f| f.load(Ordering::SeqCst))
}

/// Sleep up to `duration` in `STOP_POLL` slices, returning early if `SIGTERM`
/// arrived.
pub fn sleep_until_stopped(duration: Duration) {
    let deadline = Instant::now() + duration;
    while !stopping() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(remaining.min(STOP_POLL));
    }
}

/// Claude Code's own folder, where it keeps the lock: `CLAUDE_CONFIG_DIR`,
/// else `~/.claude`. None when neither is set.
pub fn folder() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
}

/// Whether the lock in FOLDER is held at NOW: there, and touched within
/// STALE. One that can't be looked at, or with no folder to look in, counts
/// as held: what can't be shown free isn't.
pub fn held(folder: Option<&Path>, now: SystemTime) -> bool {
    let Some(folder) = folder else {
        return true;
    };
    match std::fs::symlink_metadata(folder.join(LOCK)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(meta) => meta
            .modified()
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_none_or(|age| age < STALE),
    }
}

/// How a stop ended.
#[derive(Debug, PartialEq)]
pub enum Stopped {
    /// It exited on its own.
    Exited,
    /// Killed, with the lock free.
    Killed,
    /// Still holding the lock at LONGEST: left running, never killed.
    Left,
}

/// Outcome of pausing the child with `SIGSTOP` before checking the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// Kernel confirmed the child is stopped (`waitpid(..., UNTRACED)`).
    Stopped,
    /// Child already exited (or was reaped).
    Exited,
    /// Could not confirm the child stopped; do not kill.
    Failed,
}

/// What a stop does to the process it stops.
pub trait Process {
    fn exited(&mut self) -> bool;
    /// `SIGSTOP` and confirm stopped: frozen, it can't take the lock between
    /// a look and a kill.
    fn pause(&mut self) -> Pause;
    /// `SIGCONT`.
    fn resume(&mut self);
    /// `SIGKILL`.
    fn kill(&mut self);
}

/// Kill `process`, never while the lock is held. It's frozen first, so it
/// can't take the lock after it's looked at, and killed only if the lock is
/// free. Held, it's let go on until the lock goes or it exits, up to
/// `LONGEST`, past which it's left running (`Stopped::Left`).
#[cfg(test)]
pub fn stop(
    process: &mut dyn Process,
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
) -> Stopped {
    let mut noop = || {};
    let mut extender = Extender {
        last: None,
        notify: &mut noop,
    };
    stop_limit(
        process,
        held,
        elapsed,
        Some(LONGEST),
        sleep,
        &mut extender,
        &mut || None,
    )
}

fn stop_limit(
    process: &mut dyn Process,
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    limit: Option<Duration>,
    sleep: &mut dyn FnMut(Duration),
    extender: &mut Extender<'_>,
    stop_budget: &mut dyn FnMut() -> Option<Duration>,
) -> Stopped {
    loop {
        if process.exited() {
            return Stopped::Exited;
        }
        match process.pause() {
            Pause::Exited => return Stopped::Exited,
            Pause::Stopped => {
                if !held() {
                    process.kill();
                    return Stopped::Killed;
                }
                process.resume();
            }
            Pause::Failed => {}
        }
        let now = elapsed();
        let budget = stop_budget();
        if budget.is_some_and(|b| now >= b) || limit.is_some_and(|b| now >= b) {
            return Stopped::Left;
        }
        if budget.is_none() {
            extender.beat(now);
        }
        sleep(POLL);
    }
}

/// Stop `process` without returning while it is still running inside the unit:
/// try up to `LONGEST`, report once via `on_bound` if the lock outlasts that
/// bound, extend systemd's stop timeout periodically while waiting, and wait
/// until the lock clears or `process` exits (unless a pipeline stop budget
/// expires first).
fn stop_until_safe(
    process: &mut dyn Process,
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
    on_bound: &mut dyn FnMut(),
    extend: &mut dyn FnMut(),
    stop_budget: &mut dyn FnMut() -> Option<Duration>,
) -> Stopped {
    let mut extender = Extender {
        last: None,
        notify: extend,
    };
    match stop_limit(
        process,
        held,
        elapsed,
        Some(LONGEST),
        sleep,
        &mut extender,
        stop_budget,
    ) {
        Stopped::Left if stop_budget().is_some() => Stopped::Left,
        Stopped::Left => {
            on_bound();
            stop_limit(
                process,
                held,
                elapsed,
                None,
                sleep,
                &mut extender,
                stop_budget,
            )
        }
        done => done,
    }
}

fn settle_limit(
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    limit: Option<Duration>,
    sleep: &mut dyn FnMut(Duration),
    extender: &mut Extender<'_>,
    stop_budget: &mut dyn FnMut() -> Option<Duration>,
) -> bool {
    while held() {
        let now = elapsed();
        let budget = stop_budget();
        if budget.is_some_and(|b| now >= b) || limit.is_some_and(|b| now >= b) {
            return false;
        }
        if budget.is_none() {
            extender.beat(now);
        }
        sleep(POLL);
    }
    true
}

/// Wait up to `LONGEST` for the lock to go: whether it did.
#[cfg(test)]
pub fn settle(
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
) -> bool {
    let mut noop = || {};
    let mut extender = Extender {
        last: None,
        notify: &mut noop,
    };
    settle_limit(
        held,
        elapsed,
        Some(LONGEST),
        sleep,
        &mut extender,
        &mut || None,
    )
}

/// Wait until the lock clears, reporting once via `on_bound` if it outlasts
/// `LONGEST` and extending systemd's stop timeout while waiting, unless a
/// pipeline stop budget is in force.
fn settle_until_free(
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
    on_bound: &mut dyn FnMut(),
    extend: &mut dyn FnMut(),
    stop_budget: &mut dyn FnMut() -> Option<Duration>,
) {
    let mut extender = Extender {
        last: None,
        notify: extend,
    };
    if !settle_limit(
        held,
        elapsed,
        Some(LONGEST),
        sleep,
        &mut extender,
        stop_budget,
    ) {
        if stop_budget().is_some() {
            return;
        }
        on_bound();
        let _ = settle_limit(held, elapsed, None, sleep, &mut extender, stop_budget);
    }
}

impl Process for Child {
    fn exited(&mut self) -> bool {
        matches!(self.try_wait(), Ok(Some(_)))
    }
    fn pause(&mut self) -> Pause {
        let pid = Pid::from_child(self);
        match kill_process(pid, Signal::STOP) {
            Ok(()) => {}
            Err(Errno::SRCH) => return Pause::Exited,
            Err(_) => return Pause::Failed,
        }
        loop {
            match waitpid(Some(pid), WaitOptions::UNTRACED) {
                Ok(Some((_, status))) if status.stopped() => return Pause::Stopped,
                Ok(Some((_, _))) => return Pause::Exited,
                Ok(None) => return Pause::Failed,
                Err(Errno::INTR) => continue,
                Err(Errno::CHILD) => return Pause::Exited,
                Err(_) => return Pause::Failed,
            }
        }
    }
    fn resume(&mut self) {
        let _ = kill_process(Pid::from_child(self), Signal::CONT);
    }
    fn kill(&mut self) {
        let _ = Child::kill(self);
    }
}

/// [`stop_until_safe`] `child`, a Claude Code using the lock in `folder`, on
/// the clock, and reap it before returning.
pub fn stop_child(child: &mut Child, folder: Option<&Path>) -> Stopped {
    let start = Instant::now();
    let mut extend = || crate::usage_reset::notify::extend_timeout(EXTEND_TIMEOUT);
    let mut budget = pipeline_stop_budget;
    let stopped = stop_until_safe(
        child,
        &mut || held(folder, SystemTime::now()),
        &mut || start.elapsed(),
        &mut std::thread::sleep,
        &mut || {
            eprintln!(
                "Claude Code still holds its login's refresh lock after {}s: waiting for it to clear before finishing",
                LONGEST.as_secs()
            )
        },
        &mut extend,
        &mut budget,
    );
    match stopped {
        Stopped::Exited | Stopped::Killed => {
            let _ = child.wait();
            stopped
        }
        Stopped::Left => {
            eprintln!(
                "Pipeline stop budget ({}s) reached while waiting on refresh lock: terminating child",
                PIPELINE_STOP_BUDGET.as_secs()
            );
            let _ = child.kill();
            let _ = child.wait();
            Stopped::Killed
        }
    }
}

/// [`settle_until_free`] on the lock in `folder`, on the clock: after our tmux
/// session's Claude Code is told to go, so the pass, and with it its unit,
/// whose stop kills what's left, doesn't end while it's still refreshing.
pub fn settle_on(folder: Option<&Path>) {
    let start = Instant::now();
    let mut extend = || crate::usage_reset::notify::extend_timeout(EXTEND_TIMEOUT);
    let mut budget = pipeline_stop_budget;
    settle_until_free(
        &mut || held(folder, SystemTime::now()),
        &mut || start.elapsed(),
        &mut std::thread::sleep,
        &mut || {
            eprintln!(
                "Claude Code's login refresh lock is still held after {}s: waiting for it to clear",
                LONGEST.as_secs()
            )
        },
        &mut extend,
        &mut budget,
    );
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat(text: &str) -> Option<(char, i32)> {
    let rparen = text.rfind(')')?;
    let after = text.get(rparen + 1..)?.trim_start();
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    Some((state, pgrp))
}

#[cfg(target_os = "linux")]
mod linux_proc {
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant, SystemTime};

    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, kill_process, kill_process_group};

    use super::{
        EXTEND_TIMEOUT, LONGEST, PIPELINE_STOP_BUDGET, Pause, Process, Stopped, held,
        parse_proc_stat, pipeline_stop_budget, stop_until_safe,
    };

    fn proc_stat_raw(who: &str) -> Option<(char, i32)> {
        let text = fs::read_to_string(format!("/proc/{who}/stat")).ok()?;
        parse_proc_stat(&text)
    }

    fn proc_stat(pid: Pid) -> Option<(char, i32)> {
        proc_stat_raw(&pid.as_raw_nonzero().to_string())
    }

    fn is_live_state(state: char) -> bool {
        !matches!(state, 'Z' | 'X' | 'x')
    }

    fn group_pids(pgrp: i32) -> Vec<Pid> {
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut pids = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(raw) = name.parse::<i32>() else {
                continue;
            };
            let Some(pid) = Pid::from_raw(raw) else {
                continue;
            };
            if proc_stat(pid).is_some_and(|(s, pg)| is_live_state(s) && pg == pgrp) {
                pids.push(pid);
            }
        }
        pids.sort_unstable_by_key(|p| p.as_raw_nonzero().get());
        pids
    }

    fn threads_all_stopped(pid: Pid) -> bool {
        let Ok(tasks) = fs::read_dir(format!("/proc/{}/task", pid.as_raw_nonzero())) else {
            return true;
        };
        for task in tasks.flatten() {
            let Ok(text) = fs::read_to_string(task.path().join("stat")) else {
                continue;
            };
            if let Some((state, _)) = parse_proc_stat(&text)
                && !matches!(state, 'T' | 't' | 'Z' | 'X' | 'x')
            {
                return false;
            }
        }
        true
    }

    struct ExternalProcess {
        pid: Pid,
        group: Option<Pid>,
    }

    impl ExternalProcess {
        fn new(pid: Pid) -> Self {
            let self_pgrp = proc_stat_raw("self").map(|(_, pg)| pg);
            let group = proc_stat(pid).and_then(|(_, pg)| {
                (pg == pid.as_raw_nonzero().get() && Some(pg) != self_pgrp).then_some(pid)
            });
            Self { pid, group }
        }

        fn signal(&self, sig: Signal) -> Result<(), Errno> {
            if let Some(group) = self.group {
                kill_process_group(group, sig)
            } else {
                kill_process(self.pid, sig)
            }
        }

        fn live_pids(&self) -> Vec<Pid> {
            if let Some(group) = self.group {
                group_pids(group.as_raw_nonzero().get())
            } else if proc_stat(self.pid).is_some_and(|(s, _)| is_live_state(s)) {
                vec![self.pid]
            } else {
                Vec::new()
            }
        }
    }

    impl Process for ExternalProcess {
        fn exited(&mut self) -> bool {
            self.live_pids().is_empty()
        }

        fn pause(&mut self) -> Pause {
            match self.signal(Signal::STOP) {
                Ok(()) => {}
                Err(Errno::SRCH) => return Pause::Exited,
                Err(_) => return Pause::Failed,
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut verified: Vec<Pid> = Vec::new();
            loop {
                let pids = self.live_pids();
                if pids.is_empty() {
                    return Pause::Exited;
                }
                if self.group.is_some() && pids != verified {
                    let _ = self.signal(Signal::STOP);
                }
                if pids.iter().all(|&p| threads_all_stopped(p)) {
                    if self.group.is_none() || (pids == verified && !pids.is_empty()) {
                        return Pause::Stopped;
                    }
                    verified = pids;
                } else {
                    verified.clear();
                }
                if Instant::now() >= deadline {
                    self.resume();
                    return Pause::Failed;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn resume(&mut self) {
            let _ = self.signal(Signal::CONT);
        }

        fn kill(&mut self) {
            let _ = self.signal(Signal::KILL);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !self.exited() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    pub(super) fn stop_external(pid: Pid, folder: Option<&Path>) {
        let start = Instant::now();
        let mut proc = ExternalProcess::new(pid);
        let mut extend = || crate::usage_reset::notify::extend_timeout(EXTEND_TIMEOUT);
        let mut budget = pipeline_stop_budget;
        if stop_until_safe(
            &mut proc,
            &mut || held(folder, SystemTime::now()),
            &mut || start.elapsed(),
            &mut std::thread::sleep,
            &mut || {
                eprintln!(
                    "Claude Code still holds its login's refresh lock after {}s: waiting for it to clear before killing tmux",
                    LONGEST.as_secs()
                )
            },
            &mut extend,
            &mut budget,
        ) == Stopped::Left
        {
            eprintln!(
                "Pipeline stop budget ({}s) reached while waiting on refresh lock: terminating tmux pane",
                PIPELINE_STOP_BUDGET.as_secs()
            );
            proc.kill();
        }
    }
}

/// Freeze each tmux pane process (or its own process group) and confirm
/// `.oauth_refresh.lock` is free before sending `SIGKILL`, so `tmux kill-server`
/// never cuts off a live login refresh (#1699).
pub fn stop_pane_pids(pane_pids_output: &str, folder: Option<&Path>) {
    #[cfg(target_os = "linux")]
    {
        let self_pid = getpid();
        let mut seen = Vec::new();
        for line in pane_pids_output.lines() {
            let Ok(raw) = line.trim().parse::<i32>() else {
                continue;
            };
            let Some(pid) = Pid::from_raw(raw) else {
                continue;
            };
            if pid == self_pid || seen.contains(&pid) {
                continue;
            }
            seen.push(pid);
        }
        if seen.is_empty() {
            settle_on(folder);
            return;
        }
        for pid in seen {
            linux_proc::stop_external(pid, folder);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pane_pids_output;
        settle_on(folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// A process that writes down what's done to it, exiting when told,
    /// and that fails the test if it's killed while the lock is held.
    #[derive(Default)]
    struct Fake {
        done: Vec<&'static str>,
        exits_after: Option<usize>,
        pause_fails: bool,
        looks: usize,
        lock: Rc<Cell<bool>>,
    }

    impl Process for Fake {
        fn exited(&mut self) -> bool {
            self.looks += 1;
            self.exits_after.is_some_and(|n| self.looks > n)
        }
        fn pause(&mut self) -> Pause {
            if self.pause_fails {
                self.done.push("stop-failed");
                return Pause::Failed;
            }
            self.done.push("stop");
            Pause::Stopped
        }
        fn resume(&mut self) {
            self.done.push("cont");
        }
        fn kill(&mut self) {
            assert!(!self.lock.get(), "killed while the lock is held");
            self.done.push("kill");
        }
    }

    /// Stop FAKE with the lock held for its first HELD_FOR looks, on a
    /// clock that moves by each sleep.
    fn stopped(fake: &mut Fake, held_for: usize) -> Stopped {
        let (looks, clock, lock) = (Cell::new(0), Cell::new(Duration::ZERO), fake.lock.clone());
        stop(
            fake,
            &mut || {
                looks.set(looks.get() + 1);
                lock.set(looks.get() <= held_for);
                lock.get()
            },
            &mut || clock.get(),
            &mut |d| clock.set(clock.get() + d),
        )
    }

    #[test]
    fn free_it_is_frozen_then_killed() {
        let mut fake = Fake::default();
        assert_eq!(stopped(&mut fake, 0), Stopped::Killed);
        assert_eq!(fake.done, ["stop", "kill"]);
    }

    // The bug: SIGKILL the moment the answer came, 106ms after it took the
    // lock (remi, 2026-11-26). Held, it's let go on until the lock goes.
    #[test]
    fn held_it_is_never_killed_until_the_lock_goes() {
        let mut fake = Fake::default();
        assert_eq!(stopped(&mut fake, 3), Stopped::Killed);
        assert_eq!(
            fake.done,
            [
                "stop", "cont", "stop", "cont", "stop", "cont", "stop", "kill"
            ]
        );
    }

    #[test]
    fn held_past_the_longest_wait_it_is_left_running() {
        let mut fake = Fake::default();
        assert_eq!(stopped(&mut fake, usize::MAX), Stopped::Left);
        assert!(!fake.done.contains(&"kill"));
        assert_eq!(fake.done.last(), Some(&"cont"));
    }

    #[test]
    fn one_that_exits_while_held_is_never_killed() {
        let mut fake = Fake {
            exits_after: Some(2),
            ..Fake::default()
        };
        assert_eq!(stopped(&mut fake, usize::MAX), Stopped::Exited);
        assert_eq!(fake.done, ["stop", "cont", "stop", "cont"]);
    }

    #[test]
    fn settling_waits_for_the_lock_within_the_longest_wait() {
        let clock = Cell::new(Duration::ZERO);
        let looks = Cell::new(0);
        let mut held = || {
            looks.set(looks.get() + 1);
            looks.get() <= 2
        };
        assert!(settle(&mut held, &mut || clock.get(), &mut |d| clock
            .set(clock.get() + d)));
        assert_eq!(clock.get(), 2 * POLL);
        clock.set(Duration::ZERO);
        assert!(!settle(&mut || true, &mut || clock.get(), &mut |d| clock
            .set(clock.get() + d)));
        assert!(clock.get() >= LONGEST);
    }

    #[test]
    fn the_lock_is_held_while_it_is_there_and_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        assert!(!held(Some(dir.path()), now));
        std::fs::create_dir(dir.path().join(LOCK)).unwrap();
        assert!(held(Some(dir.path()), now));
        // Untouched past its stale time, it's abandoned.
        assert!(!held(
            Some(dir.path()),
            now + STALE + Duration::from_secs(1)
        ));
        // From the future, or nowhere to look: held.
        assert!(held(Some(dir.path()), now - Duration::from_secs(3600)));
        assert!(held(None, now));
    }

    #[test]
    fn pause_failure_never_kills_child() {
        let mut fake = Fake {
            pause_fails: true,
            ..Fake::default()
        };
        let clock = Cell::new(Duration::ZERO);
        let got = stop(&mut fake, &mut || false, &mut || clock.get(), &mut |d| {
            clock.set(clock.get() + d)
        });
        assert_eq!(got, Stopped::Left);
        assert!(!fake.done.contains(&"kill"));
        assert!(!fake.done.contains(&"stop"));
    }

    #[test]
    fn stop_until_safe_waits_past_longest_until_lock_clears() {
        let mut fake = Fake::default();
        let clock = Cell::new(Duration::ZERO);
        let lock = fake.lock.clone();
        let bound_calls = Cell::new(0);
        let mut extend_times = Vec::new();
        let hold_for = Duration::from_secs(240);
        let got = stop_until_safe(
            &mut fake,
            &mut || {
                // Stay held past TimeoutStopSec = 3min, then clear.
                lock.set(clock.get() < hold_for);
                lock.get()
            },
            &mut || clock.get(),
            &mut |d| clock.set(clock.get() + d),
            &mut || bound_calls.set(bound_calls.get() + 1),
            &mut || extend_times.push(clock.get()),
            &mut || None,
        );
        assert_eq!(got, Stopped::Killed);
        assert_eq!(bound_calls.get(), 1);
        assert!(clock.get() >= hold_for);
        assert_eq!(
            extend_times,
            (0..8).map(|i| EXTEND_INTERVAL * i).collect::<Vec<_>>()
        );
        assert_eq!(fake.done.last(), Some(&"kill"));
    }

    #[test]
    fn settle_until_free_extends_stop_timeout_past_three_minutes() {
        let clock = Cell::new(Duration::ZERO);
        let bound_calls = Cell::new(0);
        let mut extend_times = Vec::new();
        let hold_for = Duration::from_secs(240);
        settle_until_free(
            &mut || clock.get() < hold_for,
            &mut || clock.get(),
            &mut |d| clock.set(clock.get() + d),
            &mut || bound_calls.set(bound_calls.get() + 1),
            &mut || extend_times.push(clock.get()),
            &mut || None,
        );
        assert_eq!(bound_calls.get(), 1);
        assert!(clock.get() >= hold_for);
        assert_eq!(
            extend_times,
            (0..8).map(|i| EXTEND_INTERVAL * i).collect::<Vec<_>>()
        );
    }

    #[test]
    fn pipeline_stop_budget_bounds_lock_wait_and_skips_timeout_extension() {
        let mut fake = Fake::default();
        fake.lock.set(true);
        let clock = Cell::new(Duration::ZERO);
        let bound_calls = Cell::new(0);
        let mut extend_times = Vec::new();
        let got = stop_until_safe(
            &mut fake,
            &mut || true,
            &mut || clock.get(),
            &mut |d| clock.set(clock.get() + d),
            &mut || bound_calls.set(bound_calls.get() + 1),
            &mut || extend_times.push(clock.get()),
            &mut || Some(PIPELINE_STOP_BUDGET),
        );
        assert_eq!(got, Stopped::Left);
        assert_eq!(bound_calls.get(), 0);
        assert!(extend_times.is_empty());
        assert_eq!(clock.get(), PIPELINE_STOP_BUDGET);

        let settle_clock = Cell::new(Duration::ZERO);
        let settle_bounds = Cell::new(0);
        let mut settle_extends = Vec::new();
        settle_until_free(
            &mut || true,
            &mut || settle_clock.get(),
            &mut |d| settle_clock.set(settle_clock.get() + d),
            &mut || settle_bounds.set(settle_bounds.get() + 1),
            &mut || settle_extends.push(settle_clock.get()),
            &mut || Some(PIPELINE_STOP_BUDGET),
        );
        assert_eq!(settle_bounds.get(), 0);
        assert!(settle_extends.is_empty());
        assert_eq!(settle_clock.get(), PIPELINE_STOP_BUDGET);
    }

    #[test]
    fn stop_child_confirms_real_process_stopped_and_kills_when_lock_free() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(stop_child(&mut child, Some(dir.path())), Stopped::Killed);
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn parse_proc_stat_handles_spaces_and_parentheses_in_comm() {
        assert_eq!(
            parse_proc_stat("42 (claude (code) v2) T 10 42 42 0 -1 0"),
            Some(('T', 42))
        );
        assert_eq!(
            parse_proc_stat("99 (worker thread) S 1 88 88 0 -1 0"),
            Some(('S', 88))
        );
        assert_eq!(parse_proc_stat("bad"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stop_pane_pids_waits_for_held_lock_then_freezes_and_kills() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let lock = d.join(LOCK);
        let ready = d.join("ready");
        let release = d.join("release");
        let refreshed = d.join("refreshed");

        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                &format!(
                    "mkdir -p '{}' && touch '{}' && while [ ! -e '{}' ]; do sleep 0.05; done && touch '{}' && rmdir '{}' && exec sleep 30",
                    lock.display(),
                    ready.display(),
                    release.display(),
                    refreshed.display(),
                    lock.display(),
                ),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }

        let pid_line = format!("{}\n", child.id());
        let folder = d.to_path_buf();
        let stopper = std::thread::spawn(move || {
            stop_pane_pids(&pid_line, Some(&folder));
        });

        std::thread::sleep(Duration::from_millis(400));
        assert!(
            child.try_wait().unwrap().is_none(),
            "pane process was killed while .oauth_refresh.lock was held"
        );
        assert!(lock.exists());
        assert!(!refreshed.exists());

        std::fs::write(&release, b"go\n").unwrap();
        stopper.join().unwrap();

        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(refreshed.exists());
        assert!(!lock.exists());
    }
}
