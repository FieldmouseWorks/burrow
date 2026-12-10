//! What a run of HOST-update's unit has to work in (`WORK_LIMIT`), which
//! waiting for a heavy slot doesn't use up. The kernel keeps the time, in a
//! timer of the run's own that kills it at the end, stopped or not, and
//! systemd then ends what it started, as for any main process killed. It
//! can't be the unit's TimeoutStartSec: systemd forgets what's added to
//! that (EXTEND_TIMEOUT_USEC) at each daemon-reload, the run's own switch's
//! included, and counts from the unit's start again. So while a run waits,
//! and as it gets its slot, it sets the timer to what it had left when the
//! wait began, and one that stops doing so is ended like any other.
//! Starting over from a main that moved (follow.rs) is the same run: its
//! waits come back, its work doesn't.
//!
//! The VM tests a run has going at once (vm_checks.rs) share its clock
//! ([`Clock`]), each on a lane of its own: the time is handed back only
//! while every lane waits for a slot, since while one works the run does.
//! The timer stays with the thread that keeps it ([`Limit::keeping`]).

use std::cell::RefCell;
use std::io::{BufRead as _, BufReader, Read};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigEvent, SigevNotify, Signal};
use nix::sys::time::{TimeSpec, TimeValLike as _};
use nix::sys::timer::{Expiration, Timer, TimerSetTimeFlags};
use nix::time::ClockId;

use crate::follow::IN_SLOT;
use crate::{Broke, Config};

/// The seconds a run has to work in, as its unit says them in the
/// environment. A run by hand hears none, and has no limit.
pub const WORK_LIMIT: &str = "BURROW_UPDATE_WORK_LIMIT";
/// The longest a waiting run goes without setting its timer again.
const BEAT: Duration = Duration::from_secs(60);
/// And the shortest, for one with next to nothing left.
const SHORTEST: Duration = Duration::from_millis(100);

pub(crate) struct Limit {
    clock: Clock,
    /// What ends it when its time is up: none by hand.
    timer: Option<RefCell<Timer>>,
}

/// What a run has worked, which its lanes all waiting for a slot at once
/// doesn't use up: shared by the threads its VM tests run on.
pub(crate) struct Clock {
    began: Instant,
    /// What it has to work in: none by hand.
    work: Option<Duration>,
    waits: Mutex<Waits>,
}

#[derive(Default)]
struct Waits {
    /// What it handed back, the wait going on now aside.
    waited: Duration,
    /// The lanes working, and how many of them wait for a slot.
    lanes: usize,
    waiting: usize,
    /// Since when all of them have waited, while they do.
    since: Option<Instant>,
}

impl Waits {
    /// Starts or ends the time handed back, as its lanes now are.
    fn settle(&mut self, now: Instant) {
        let all = self.waiting > 0 && self.waiting >= self.lanes;
        match (all, self.since) {
            (true, None) => self.since = Some(now),
            (false, Some(since)) => {
                self.waited += now.saturating_duration_since(since);
                self.since = None;
            }
            _ => {}
        }
    }

    fn waited(&self, now: Instant) -> Duration {
        self.waited
            + self
                .since
                .map_or(Duration::ZERO, |s| now.saturating_duration_since(s))
    }
}

/// One of a run's lanes, working while it's held ([`Clock::lane`]).
pub(crate) struct Lane<'a>(&'a Clock);

impl Drop for Lane<'_> {
    fn drop(&mut self) {
        let mut waits = self.0.waits();
        waits.lanes -= 1;
        waits.settle(Instant::now());
    }
}

/// A lane's wait for a slot, while it's held.
struct Waiting<'a>(&'a Clock);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut waits = self.0.waits();
        waits.waiting -= 1;
        waits.settle(Instant::now());
    }
}

impl Clock {
    fn waits(&self) -> MutexGuard<'_, Waits> {
        self.waits.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A lane more, till it's dropped.
    pub(crate) fn lane(&self) -> Lane<'_> {
        let mut waits = self.waits();
        waits.lanes += 1;
        waits.settle(Instant::now());
        Lane(self)
    }

    /// Waits until `said`, a VM test's stdout through heavy, says it's in
    /// its slot or ends without one: the rest of what it says, when it got
    /// its slot. A lane's wait, handed back while all of them wait.
    pub(crate) fn wait<R: Read>(&self, said: R) -> Option<BufReader<R>> {
        let _waiting = {
            let mut waits = self.waits();
            waits.waiting += 1;
            waits.settle(Instant::now());
            Waiting(self)
        };
        let mut said = BufReader::new(said);
        let mut line = String::new();
        loop {
            line.clear();
            match said.read_line(&mut line) {
                Ok(0) | Err(_) => return None,
                Ok(_) if line.trim_end_matches('\n') == IN_SLOT => return Some(said),
                Ok(_) => {}
            }
        }
    }

    /// What's left to work in at `now`.
    fn left(&self, now: Instant) -> Option<Duration> {
        let waited = self.waits().waited(now);
        Some((self.work? + waited).saturating_sub(now.saturating_duration_since(self.began)))
    }
}

impl Limit {
    /// The limit of a run that begins now, its time already running.
    pub(crate) fn begin(cfg: &Config) -> Result<Limit, Broke> {
        let timer = match cfg.work_limit {
            Some(work) => {
                let kill = SigevNotify::SigevSignal {
                    signal: Signal::SIGKILL,
                    si_value: 0,
                };
                let timer = Timer::new(ClockId::CLOCK_MONOTONIC, SigEvent::new(kill))
                    .and_then(|mut timer| set(&mut timer, work).map(|()| timer))
                    .map_err(|e| Broke(format!("its time limit's timer: {e}")))?;
                Some(RefCell::new(timer))
            }
            None => None,
        };
        Ok(Limit {
            clock: Clock {
                began: Instant::now(),
                work: cfg.work_limit,
                waits: Mutex::default(),
            },
            timer,
        })
    }

    /// `work`, on a thread of its own with the run's clock, while this one
    /// keeps the timer at what's left, setting it again before half of
    /// that is gone, so in time.
    pub(crate) fn keeping<T: Send>(&self, work: impl FnOnce(&Clock) -> T + Send) -> T {
        let clock = &self.clock;
        let got = thread::scope(|s| {
            let (done, ended) = mpsc::channel();
            let working = s.spawn(move || {
                let got = work(clock);
                let _ = done.send(());
                got
            });
            loop {
                let left = clock.left(Instant::now());
                self.end_in(left);
                let beat = left.map_or(BEAT, |left| (left / 2).clamp(SHORTEST, BEAT));
                if !matches!(ended.recv_timeout(beat), Err(RecvTimeoutError::Timeout)) {
                    break;
                }
            }
            working
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        });
        self.end_in(clock.left(Instant::now()));
        got
    }

    /// [`Clock::wait`], on a lane of its own, with this keeping the time.
    pub(crate) fn wait<R: Read + Send>(&self, said: R) -> Option<BufReader<R>> {
        self.keeping(|clock| {
            let _lane = clock.lane();
            clock.wait(said)
        })
    }

    /// Has the run end `left` from now.
    fn end_in(&self, left: Option<Duration>) {
        if let (Some(left), Some(timer)) = (left, &self.timer)
            && let Err(e) = set(&mut timer.borrow_mut(), left)
        {
            eprintln!("couldn't hand back a wait for a slot to the time limit: {e}");
        }
    }

    #[cfg(test)]
    pub(crate) fn waited(&self) -> Duration {
        self.clock.waits().waited(Instant::now())
    }
}

/// `timer` set to go off `left` from now. None left is at once: zero would
/// turn it off.
fn set(timer: &mut Timer, left: Duration) -> nix::Result<()> {
    let left = TimeSpec::from_duration(left).max(TimeSpec::nanoseconds(1));
    timer.set(Expiration::OneShot(left), TimerSetTimeFlags::empty())
}

#[cfg(test)]
#[path = "limit_tests.rs"]
mod tests;
