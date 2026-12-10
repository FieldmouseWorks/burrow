//! The connections a listener has taken and not yet answered. At most
//! MAX_CONNECTIONS at once: past that, the next waits on the socket, in the
//! kernel's queue, until one is answered, rather than each getting a thread
//! and a body of up to MAX_BODY of its own. A stop (SIGTERM: a switch, a
//! new secret) answers those taken and takes no more, so what comes
//! meanwhile waits on systemd's socket for the next process.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long a stop waits for them: GitHub gives up on an answer after ten
/// seconds, so one that takes longer is lost to it anyway.
pub const DRAIN: Duration = Duration::from_secs(10);

/// The most connections one listener serves at once, each on a thread of
/// its own with a body of up to MAX_BODY.
pub const MAX_CONNECTIONS: usize = 16;

struct State {
    stopping: bool,
    unanswered: usize,
    most: usize,
}

#[derive(Clone)]
pub struct Taken(Arc<(Mutex<State>, Condvar)>);

impl Default for Taken {
    fn default() -> Self {
        Taken::at_most(MAX_CONNECTIONS)
    }
}

/// One taken, until it's dropped: answered, or given up on.
pub struct Unanswered(Taken);

impl Taken {
    /// One that takes at most `most` at once.
    pub fn at_most(most: usize) -> Self {
        Taken(Arc::new((
            Mutex::new(State {
                stopping: false,
                unanswered: 0,
                most: most.max(1),
            }),
            Condvar::new(),
        )))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take what `accept` gets, which mustn't wait: a stop waits for it, so
    /// none is taken off the socket that a stop doesn't know of. With as
    /// many unanswered as it takes at once, it waits for one to be answered
    /// first (not holding the lock, so a stop goes on meanwhile). Once
    /// stopping it never returns, as the listener's thread mustn't end.
    pub fn take<T>(&self, accept: impl FnOnce() -> io::Result<T>) -> io::Result<(T, Unanswered)> {
        let state = self.state();
        let mut state = self
            .0
            .1
            .wait_while(state, |s| !s.stopping && s.unanswered >= s.most)
            .unwrap_or_else(PoisonError::into_inner);
        if state.stopping {
            drop(state);
            loop {
                thread::park();
            }
        }
        let got = accept()?;
        state.unanswered += 1;
        Ok((got, Unanswered(self.clone())))
    }

    /// Take no more from now on.
    pub fn halt(&self) {
        self.state().stopping = true;
        self.0.1.notify_all();
    }

    /// Wait until `by` for each taken to be answered: whether they all were.
    pub fn drained(&self, by: Instant) -> bool {
        let state = self.state();
        let (_state, waited) = self
            .0
            .1
            .wait_timeout_while(state, by.saturating_duration_since(Instant::now()), |s| {
                s.unanswered > 0
            })
            .unwrap_or_else(PoisonError::into_inner);
        !waited.timed_out()
    }
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        self.0.state().unanswered -= 1;
        self.0.0.1.notify_all();
    }
}
