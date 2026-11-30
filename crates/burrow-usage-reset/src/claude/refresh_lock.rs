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

#[cfg(target_os = "linux")]
fn extend_stop_timeout() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let Some(path) = std::env::var_os("NOTIFY_SOCKET").filter(|p| !p.is_empty()) else {
        return;
    };
    let bytes = path.as_bytes();
    let address = if let Some(name) = bytes.strip_prefix(b"@") {
        SocketAddr::from_abstract_name(name)
    } else {
        SocketAddr::from_pathname(std::ffi::OsStr::from_bytes(bytes))
    };
    let Ok(address) = address else {
        return;
    };
    let Ok(socket) = UnixDatagram::unbound() else {
        return;
    };
    let msg = format!("EXTEND_TIMEOUT_USEC={}", EXTEND_TIMEOUT.as_micros());
    let _ = socket.send_to_addr(msg.as_bytes(), &address);
}

#[cfg(not(target_os = "linux"))]
fn extend_stop_timeout() {}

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
    stop_limit(process, held, elapsed, Some(LONGEST), sleep, &mut extender)
}

fn stop_limit(
    process: &mut dyn Process,
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    limit: Option<Duration>,
    sleep: &mut dyn FnMut(Duration),
    extender: &mut Extender<'_>,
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
        if limit.is_some_and(|bound| now >= bound) {
            return Stopped::Left;
        }
        extender.beat(now);
        sleep(POLL);
    }
}

/// Stop `process` without returning while it is still running inside the unit:
/// try up to `LONGEST`, report once via `on_bound` if the lock outlasts that
/// bound, extend systemd's stop timeout periodically while waiting, and wait
/// until the lock clears or `process` exits.
fn stop_until_safe(
    process: &mut dyn Process,
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
    on_bound: &mut dyn FnMut(),
    extend: &mut dyn FnMut(),
) -> Stopped {
    let mut extender = Extender {
        last: None,
        notify: extend,
    };
    match stop_limit(process, held, elapsed, Some(LONGEST), sleep, &mut extender) {
        Stopped::Left => {
            on_bound();
            stop_limit(process, held, elapsed, None, sleep, &mut extender)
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
) -> bool {
    while held() {
        let now = elapsed();
        if limit.is_some_and(|bound| now >= bound) {
            return false;
        }
        extender.beat(now);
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
    settle_limit(held, elapsed, Some(LONGEST), sleep, &mut extender)
}

/// Wait until the lock clears, reporting once via `on_bound` if it outlasts
/// `LONGEST` and extending systemd's stop timeout while waiting, so the unit
/// never finishes or is SIGKILLed while the refresh is still running.
fn settle_until_free(
    held: &mut dyn FnMut() -> bool,
    elapsed: &mut dyn FnMut() -> Duration,
    sleep: &mut dyn FnMut(Duration),
    on_bound: &mut dyn FnMut(),
    extend: &mut dyn FnMut(),
) {
    let mut extender = Extender {
        last: None,
        notify: extend,
    };
    if !settle_limit(held, elapsed, Some(LONGEST), sleep, &mut extender) {
        on_bound();
        let _ = settle_limit(held, elapsed, None, sleep, &mut extender);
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
        &mut extend_stop_timeout,
    );
    match stopped {
        Stopped::Exited | Stopped::Killed => {
            let _ = child.wait();
        }
        Stopped::Left => unreachable!("stop_until_safe only returns exited or killed"),
    }
    stopped
}

/// [`settle_until_free`] on the lock in `folder`, on the clock: after our tmux
/// session's Claude Code is told to go, so the pass, and with it its unit,
/// whose stop kills what's left, doesn't end while it's still refreshing.
pub fn settle_on(folder: Option<&Path>) {
    let start = Instant::now();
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
        &mut extend_stop_timeout,
    );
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
        );
        assert_eq!(bound_calls.get(), 1);
        assert!(clock.get() >= hold_for);
        assert_eq!(
            extend_times,
            (0..8).map(|i| EXTEND_INTERVAL * i).collect::<Vec<_>>()
        );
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
}
