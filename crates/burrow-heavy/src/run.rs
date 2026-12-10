//! A command in a slot: started in a session of its own, so cancelling
//! heavy (TERM, INT, HUP) cancels all of it, shells' workers too, and never
//! the caller's group. The slot stays held until every process in the
//! session's group has stopped, and whatever is left `grace` seconds after
//! the signal gets KILL. A run still going at its ceiling (`--timeout`, or
//! the config's) is stopped the same way, and exits [`TIMED_OUT`] once all
//! of it has. Its stdin, stdout and stderr are the caller's.

use std::ffi::OsString;
use std::io;
use std::iter;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getpgid, kill_process_group, test_kill_process_group};
use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::{Handle, Signals};

use crate::{Config, Run, TIMED_OUT, ceiling, not_run, note};

/// How often a stopped run looks for what's left of it.
const LOOK: Duration = Duration::from_millis(100);

/// Runs `asked`'s command in slot `slot` (its number, or `all`) with
/// `share` threads, and returns its exit status once the whole of it has
/// stopped.
pub(crate) fn run(config: &Config, slot: &str, share: u64, asked: &Run) -> u8 {
    // Listening before the start: a signal that comes in between is the
    // command's to answer as soon as it has a pid. SIGCHLD wakes the wait
    // when the command exits.
    let signals = match Listener::new() {
        Ok(s) => s,
        Err(e) => {
            note!("heavy: can't listen for signals: {e}");
            return 1;
        }
    };
    let child = match spawn(config, slot, share, asked) {
        Ok(child) => child,
        Err(code) => return code,
    };
    let limit = ceiling(asked.timeout, config.timeout);
    supervise(child, &signals, config.grace, limit, None)
}

/// Starts the command through setsid, with the slot's share of the threads.
fn spawn(config: &Config, slot: &str, share: u64, asked: &Run) -> Result<Child, u8> {
    let mut cmd = Command::new(&config.setsid);
    cmd.args(&asked.command)
        .env(crate::SLOT, slot)
        .env(crate::GRACE, config.grace.to_string())
        .env("HEAVY_JOBS", share.to_string());
    for var in ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS"] {
        if std::env::var_os(var).is_none_or(|v| v.is_empty()) {
            cmd.env(var, share.to_string());
        }
    }
    // One derivation per Nix client gives parallel builders the whole share
    // without concurrent VM tests in that client, unless the caller asked
    // for more (`--nix-jobs`): max-jobs * cores = share either way. Later
    // assignments win in Nix, so keep the caller's overrides last.
    let mut nix_config = OsString::from(crate::nix_config(share, asked.nix_jobs));
    if let Some(caller) = std::env::var_os("NIX_CONFIG") {
        nix_config.push(caller);
    }
    cmd.env("NIX_CONFIG", nix_config);
    cmd.spawn().map_err(|e| {
        note!("heavy: can't run {}: {e}", config.setsid.display());
        not_run(&e)
    })
}

/// Why a run is being stopped, which decides the status it ends with.
#[derive(Clone, Copy)]
enum Stop {
    /// heavy was signalled: the command's own status, as it ends.
    Cancelled,
    /// It held its slot to the ceiling: [`TIMED_OUT`].
    TimedOut,
}

/// Waits for `child` to end, and for all of its process group once it's
/// stopped: when cancelled by a signal, at `limit` seconds, or when
/// `extra_stop` returns a reason while the command is still running.
/// Returns the command's exit status (when it finished normally, cancelled,
/// or finished right as the stop arrived), or [`TIMED_OUT`] when stopped for
/// its time or `extra_stop`.
pub fn supervise(
    child: Child,
    signals: &Listener,
    grace: u64,
    limit: Option<u64>,
    mut extra_stop: Option<&mut dyn FnMut() -> Option<&'static str>>,
) -> u8 {
    let mut run = Running::new(child);
    let deadline = limit.and_then(|secs| Instant::now().checked_add(Duration::from_secs(secs)));
    let grace = Duration::from_secs(grace);
    let mut stopped: Option<(Stop, Instant)> = None;
    let mut killed = false;
    loop {
        // Without an extra stop condition, wait directly for the next signal
        // or the deadline; with one, or once stopped, wake on LOOK as well so
        // the condition is checked and KILL fires on time even with no signals.
        let until = match (stopped, extra_stop.as_ref()) {
            (None, None) => deadline,
            (Some(_), _) | (None, Some(_)) => {
                let look = Instant::now().checked_add(LOOK);
                match (deadline.filter(|_| stopped.is_none()), look) {
                    (Some(d), Some(l)) => Some(d.min(l)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                }
            }
        };
        let got = signals.next(until);
        // Reaped first: a command that ends as the stop comes keeps its own
        // status, and its group's id stays its own while any of it is left.
        run.reap();
        let extra = if stopped.is_none() && run.exit.is_none() {
            extra_stop.as_deref_mut().and_then(|f| f())
        } else {
            None
        };
        if stopped.is_none()
            && let Some((why, said)) = stop_for(&got, run.exit.is_none(), deadline, extra)
        {
            if let Some(said) = said {
                note!("heavy: {said}, stopping command");
            } else if let (Stop::TimedOut, Some(secs)) = (why, limit) {
                note!("heavy: timed out after {secs}s, stopping command");
            }
            stopped = Some((why, Instant::now() + grace));
            run.stop(Signal::TERM);
        }
        match (stopped, run.exit) {
            (None, Some(status)) => return code(status),
            (None, None) => {}
            (Some((why, kill_at)), exit) => {
                if let Some(status) = exit
                    && !run.group_left()
                {
                    return match why {
                        Stop::Cancelled => code(status),
                        Stop::TimedOut => TIMED_OUT,
                    };
                }
                if !killed && Instant::now() >= kill_at {
                    run.stop(Signal::KILL);
                    killed = true;
                }
            }
        }
    }
}

/// Whether a run that isn't stopped yet is to be, and why to print if `extra`
/// caused it: cancelled by a signal in `got`, or still `going` when `extra`
/// triggered or `deadline` arrived.
fn stop_for(
    got: &[i32],
    going: bool,
    deadline: Option<Instant>,
    extra: Option<&'static str>,
) -> Option<(Stop, Option<&'static str>)> {
    if got.iter().any(|&s| s != SIGCHLD) {
        Some((Stop::Cancelled, None))
    } else if !going {
        None
    } else if extra.is_some() {
        Some((Stop::TimedOut, extra))
    } else if deadline.is_some_and(|d| Instant::now() >= d) {
        Some((Stop::TimedOut, None))
    } else {
        None
    }
}

/// heavy's signals, handed on from a thread of their own, so a wait for the
/// next one can end at a deadline as well. The thread ends when this is
/// dropped.
pub struct Listener {
    got: Receiver<i32>,
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Starts listening for cancel and child-exit signals before spawning a
    /// command under [`supervise`].
    pub fn new() -> io::Result<Listener> {
        let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP, SIGCHLD])?;
        let handle = signals.handle();
        let (send, got) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("signals".to_owned())
            .spawn(move || {
                for sig in signals.forever() {
                    if send.send(sig).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Listener {
            got,
            handle,
            thread: Some(thread),
        })
    }

    /// The signals that have come, once one has or `until` has passed
    /// (none: no deadline); none if it passed first.
    fn next(&self, until: Option<Instant>) -> Vec<i32> {
        let wait = until.map(|at| at.saturating_duration_since(Instant::now()));
        let first = match wait {
            None => self.got.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(wait) => self.got.recv_timeout(wait),
        };
        match first {
            Ok(sig) => iter::once(sig).chain(self.got.try_iter()).collect(),
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            // The thread only ends once this is dropped; were it gone, the
            // wait would spin, so it naps instead.
            Err(RecvTimeoutError::Disconnected) => {
                thread::sleep(wait.map_or(LOOK, |w| w.min(LOOK)));
                Vec::new()
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The command's process: setsid's, which becomes the command itself.
struct Running {
    child: Child,
    pid: Pid,
    /// Its status, once reaped.
    exit: Option<ExitStatus>,
}

impl Running {
    fn new(child: Child) -> Running {
        let pid = Pid::from_child(&child);
        Running {
            child,
            pid,
            exit: None,
        }
    }

    /// Reaps the command if it has exited. Its pid, and so its group's id,
    /// stays its own while it's a zombie; once reaped, the group keeps the id
    /// from being reused for as long as it has a member.
    fn reap(&mut self) {
        if self.exit.is_none()
            && let Ok(Some(status)) = self.child.try_wait()
        {
            self.exit = Some(status);
        }
    }

    /// Signals the command's group. Until setsid has made it one, the
    /// process is still heavy's fork and in heavy's group: wait for the
    /// group, or for the process to have exited, so the signal neither
    /// misses the command nor reaches heavy's caller.
    fn stop(&mut self, sig: Signal) {
        loop {
            self.reap();
            if self.exit.is_some() {
                break;
            }
            match getpgid(Some(self.pid)) {
                Ok(group) if group == self.pid => break,
                Err(_) => break,
                Ok(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
        let _ = kill_process_group(self.pid, sig);
    }

    /// Whether anything of the command's group is still running.
    fn group_left(&self) -> bool {
        test_kill_process_group(self.pid).is_ok()
    }
}

/// An exit status as a shell reports it: a signal is 128 plus its number.
fn code(status: ExitStatus) -> u8 {
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    u8::try_from(code).unwrap_or(u8::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_ends_at_its_deadline_or_at_a_signal() {
        let signals = Listener::new().unwrap();
        // A deadline passed: back at once.
        let start = Instant::now();
        assert!(signals.next(Some(start)).is_empty());
        assert!(start.elapsed() < Duration::from_millis(500));
        // One ahead: back by then, without a signal to wake it. (Another
        // test's child may end meanwhile, a SIGCHLD that wakes it early.)
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            let got = signals.next(Some(deadline));
            assert!(got.iter().all(|&s| s == SIGCHLD), "{got:?}");
        }
        assert!(deadline.elapsed() < Duration::from_millis(500));
        // A signal ends a wait with no deadline.
        signal_hook::low_level::raise(SIGCHLD).unwrap();
        assert!(signals.next(None).contains(&SIGCHLD));
    }

    #[test]
    fn a_run_is_stopped_for_a_signal_or_at_its_deadline() {
        let past = Some(Instant::now());
        let ahead = Instant::now().checked_add(Duration::from_secs(60));
        assert!(matches!(
            stop_for(&[SIGTERM], true, None, None),
            Some((Stop::Cancelled, None))
        ));
        assert!(matches!(
            stop_for(
                &[SIGCHLD, SIGHUP],
                true,
                ahead,
                Some("the host let go of its slot")
            ),
            Some((Stop::Cancelled, None))
        ));
        assert!(matches!(
            stop_for(&[], true, past, None),
            Some((Stop::TimedOut, None))
        ));
        assert!(matches!(
            stop_for(&[SIGCHLD], true, past, None),
            Some((Stop::TimedOut, None))
        ));
        assert!(matches!(
            stop_for(&[], true, ahead, Some("the host let go of its slot")),
            Some((Stop::TimedOut, Some("the host let go of its slot")))
        ));
        // A command that has ended by then isn't stopped: its own status.
        assert!(stop_for(&[SIGCHLD], false, past, Some("the host let go of its slot")).is_none());
        assert!(stop_for(&[SIGCHLD], true, ahead, None).is_none());
        assert!(stop_for(&[], true, None, None).is_none());
    }
}
