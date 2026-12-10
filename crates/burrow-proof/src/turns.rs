//! One turn at a time a key, taken in the order they're asked for: the
//! proof producer's prepares, one a repository (#1598's bound), first
//! come, first served. A waiter that gives up leaves the line, and the
//! next one's turn comes.
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How often a waiter looks again whether it has given up.
const LOOK: Duration = Duration::from_millis(50);

#[derive(Default)]
struct Line {
    /// Whether a turn is taken now.
    busy: bool,
    /// The tickets waiting, oldest first.
    waiting: VecDeque<u64>,
}

/// Every key's line.
#[derive(Default)]
pub struct Turns {
    lines: Mutex<(u64, HashMap<String, Line>)>,
    changed: Condvar,
}

/// A key's turn, given back when dropped.
pub struct Turn<'a> {
    turns: &'a Turns,
    key: String,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut lines = self.turns.lines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(line) = lines.1.get_mut(&self.key) {
            line.busy = false;
        }
        self.turns.changed.notify_all();
    }
}

impl Turns {
    /// `key`'s turn, once every waiter asked before has had theirs, or
    /// none once `gave_up` says so. `queued` is called once, before it
    /// first waits, and not at all when the turn is free at once.
    pub fn take(
        &self,
        key: &str,
        gave_up: impl Fn() -> bool,
        queued: impl FnOnce(),
    ) -> Option<Turn<'_>> {
        let mut queued = Some(queued);
        let mut lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        let ticket = lines.0;
        lines.0 += 1;
        lines
            .1
            .entry(key.into())
            .or_default()
            .waiting
            .push_back(ticket);
        loop {
            let line = lines.1.get_mut(key)?;
            if gave_up() {
                line.waiting.retain(|t| *t != ticket);
                self.changed.notify_all();
                return None;
            }
            if !line.busy && line.waiting.front() == Some(&ticket) {
                line.waiting.pop_front();
                line.busy = true;
                return Some(Turn {
                    turns: self,
                    key: key.into(),
                });
            }
            if let Some(queued) = queued.take() {
                queued();
            }
            lines = self
                .changed
                .wait_timeout(lines, LOOK)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// How many wait for `key`'s turn.
    pub fn waiting(&self, key: &str) -> usize {
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        lines.1.get(key).map_or(0, |l| l.waiting.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Instant;

    fn until(what: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < end, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn turns_come_in_the_order_they_were_asked_for() {
        let turns = Arc::new(Turns::default());
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = turns.take("r", || false, || ()).unwrap();
        let mut waiters = Vec::new();
        // Each asks only once the one before is in line, so the order they
        // asked in is known.
        for n in 0..5 {
            let (mine, order) = (turns.clone(), order.clone());
            waiters.push(thread::spawn(move || {
                let _turn = mine.take("r", || false, || ()).unwrap();
                order.lock().unwrap().push(n);
                thread::sleep(Duration::from_millis(5));
            }));
            until(|| turns.waiting("r") == n + 1);
        }
        drop(first);
        for w in waiters {
            w.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_waiter_that_gives_up_leaves_the_line_and_the_next_goes() {
        let turns = Arc::new(Turns::default());
        let first = turns
            .take("r", || false, || panic!("the turn was free"))
            .unwrap();
        let gave_up = Arc::new(AtomicBool::new(false));
        let quitter = {
            let (mine, gave_up) = (turns.clone(), gave_up.clone());
            thread::spawn(move || {
                mine.take("r", || gave_up.load(Ordering::SeqCst), || ())
                    .is_none()
            })
        };
        until(|| turns.waiting("r") == 1);
        let next = {
            let mine = turns.clone();
            thread::spawn(move || mine.take("r", || false, || ()).is_some())
        };
        until(|| turns.waiting("r") == 2);
        gave_up.store(true, Ordering::SeqCst);
        assert!(quitter.join().unwrap());
        assert_eq!(turns.waiting("r"), 1);
        drop(first);
        assert!(next.join().unwrap());
        // Another key's line is its own.
        assert!(turns.take("s", || false, || ()).is_some());
    }
}
