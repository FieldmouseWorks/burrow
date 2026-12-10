//! One handler's line: the passes due, and when.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

/// A repo's first event waits this long for the ones that follow it.
pub const DEBOUNCE: f64 = 5.0;
/// One repo's passes start at least this far apart, unless the handler
/// sets its own `gap`.
pub const GAP: f64 = 20.0;
/// A pass that failed runs again this long after, doubling each time it
/// fails again, up to RETRY_MAX.
pub const RETRY: f64 = 60.0;
pub const RETRY_MAX: f64 = 3600.0;

/// A pass: the handler's full one, or its pass over one repo. GitHub's
/// names are case-blind, so a repo is kept in lower case: two spellings are
/// one repo's pass.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Pass {
    Full,
    Repo(String),
}

impl Pass {
    pub fn repo(name: &str) -> Pass {
        Pass::Repo(name.to_lowercase())
    }

    /// A key of a wake file: "" is the full pass.
    pub fn key(key: &str) -> Pass {
        if key.is_empty() {
            Pass::Full
        } else {
            Pass::repo(key)
        }
    }
}

impl std::fmt::Display for Pass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Pass::Full => f.write_str("full pass"),
            Pass::Repo(repo) => f.write_str(repo),
        }
    }
}

/// What a pass looks at: everything it covers, or only the issues its events
/// were about (a handler told them, `issueDir`, whose pass had nothing but
/// issue events booked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    All,
    Issues(BTreeSet<u64>),
}

#[derive(Default)]
struct State {
    /// When each pass is due to look at everything (from webhooks, kicks, or retries).
    due: HashMap<Pass, f64>,
    /// Wake-file bookings replaced in full on each `wakes()` sync, kept apart
    /// from `due` so pushing/clearing a wake drops stale earlier bookings
    /// without touching incoming webhook/retry passes.
    wake: HashMap<Pass, f64>,
    /// Bumped on every `wakes()` replacement so `untake()` never resurrects a
    /// wake superseded or cancelled while the pass was taken.
    wake_gen: u64,
    /// When each pass is due to look at only some issues, and which: kept
    /// apart from `due`, so a look at everything booked for later (a
    /// wake-up) doesn't turn an issue's event into one now.
    issues: HashMap<Pass, (f64, BTreeSet<u64>)>,
    /// When each pass last started.
    last: HashMap<Pass, f64>,
    /// Passes in a row that failed, by pass.
    fails: HashMap<Pass, u32>,
    /// Something came in since the last take: the wait after it returns at
    /// once instead of sleeping through what it missed.
    news: bool,
    /// Passes taken and not yet done, each with what its take removed, so
    /// one that doesn't start goes back as it was.
    taken: HashMap<Pass, Took>,
    /// Passes actively starting or running their unit.
    active: BTreeSet<Pass>,
    /// The service is stopping: no pass starts from now on.
    closed: bool,
}

/// A pass actively starting or running its unit; dropping it marks the pass
/// no longer active and wakes any stop draining the line.
pub struct Active<'a> {
    line: &'a Line,
    pass: Pass,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut s = self.line.lock();
        s.active.remove(&self.pass);
        self.line.cond.notify_all();
    }
}

/// What a take removed for one pass, and when the pass fell due.
struct Took {
    due: Option<f64>,
    wake: Option<(u64, f64)>,
    issues: Option<(f64, BTreeSet<u64>)>,
    last: Option<f64>,
    since: f64,
}

impl State {
    /// When a pass booked for `at` can start: once its GAP since its last
    /// start is served too. That's when it falls due.
    fn ready_at(&self, gap: f64, pass: &Pass, at: f64) -> f64 {
        at.max(self.last.get(pass).copied().unwrap_or(0.0) + gap)
    }

    /// When each booking falls due.
    fn falls_due(&self, gap: f64) -> impl Iterator<Item = f64> + '_ {
        self.due
            .iter()
            .chain(self.wake.iter())
            .chain(self.issues.iter().map(|(p, (at, _))| (p, at)))
            .map(move |(p, &at)| self.ready_at(gap, p, at))
    }
}

pub struct Line {
    /// How far apart one pass's starts are, at least.
    gap: f64,
    state: Mutex<State>,
    /// Serializes wake-file read + replacement so an older reader never overwrites a newer snapshot.
    wake_lock: Mutex<()>,
    cond: Condvar,
}

impl Default for Line {
    fn default() -> Line {
        Line::new(GAP)
    }
}

impl Line {
    pub fn new(gap: f64) -> Line {
        Line {
            gap,
            state: Mutex::default(),
            wake_lock: Mutex::default(),
            cond: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A thread that panicked holding it left the maps whole: each change
        // is one insert or remove.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn book(s: &mut State, pass: Pass, at: f64) {
        let due = s.due.entry(pass).or_insert(at);
        *due = due.min(at);
    }

    /// An event for this pass came in: it looks at everything.
    pub fn event(&self, pass: Pass, now: f64) {
        let mut s = self.lock();
        Self::book(&mut s, pass, now + DEBOUNCE);
        s.news = true;
        self.cond.notify_all();
    }

    /// An event about issue `n` came in for this pass: unless a look at
    /// everything is due first, the pass looks at the burst's issues alone.
    pub fn issue(&self, pass: Pass, n: u64, now: f64) {
        let mut s = self.lock();
        let at = now + DEBOUNCE;
        let (due, ns) = s.issues.entry(pass).or_insert((at, BTreeSet::new()));
        *due = due.min(at);
        ns.insert(n);
        s.news = true;
        self.cond.notify_all();
    }

    /// The wake file: replace the line's wake-file bookings with `booked`,
    /// ignoring bookings at or before the pass's last start (those were
    /// written before it ran). Stale wakes removed or pushed later in the file
    /// stop firing without disturbing incoming webhook/retry passes.
    pub fn wakes(&self, booked: &Map<String, Value>) {
        let mut s = self.lock();
        s.wake_gen = s.wake_gen.wrapping_add(1);
        s.wake.clear();
        for (key, at) in booked {
            if !(key.is_empty() || burrow_github::repo_name(key)) {
                continue;
            }
            let pass = Pass::key(key);
            if let Some(at) = at.as_f64()
                && at > s.last.get(&pass).copied().unwrap_or(0.0)
            {
                let slot = s.wake.entry(pass).or_insert(at);
                *slot = slot.min(at);
            }
        }
        s.news = true;
        self.cond.notify_all();
    }

    /// Read the wake file and replace wake-file bookings under `wake_lock` so
    /// concurrent refreshes cannot apply an older snapshot after a newer one.
    pub fn refresh_wakes(&self, read: impl FnOnce() -> Map<String, Value>) {
        let _guard = self.wake_lock.lock().unwrap_or_else(|e| e.into_inner());
        let booked = read();
        self.wakes(&booked);
    }

    /// The passes that start now, each with what it looks at, and how long
    /// until the next one is due (None: nothing is). A pass due to look at
    /// everything sees to its issues' events as well. Each repo's pass comes
    /// before the full one: a full pass may stop short of a repo (the
    /// steward's yields after a slice and resumes), so it never stands in
    /// for one, and however often it's due, a repo's pass waits for no more
    /// than the passes this take starts.
    ///
    /// `until`: none that fell due after it starts (a pass of a line this
    /// one yields to, or that yields to it, waits from then, and goes
    /// first). Those don't count towards the next one due either: news
    /// ends the wait for them.
    pub fn take(&self, now: f64, until: Option<f64>) -> (Vec<(Pass, Scope)>, Option<f64>) {
        let mut s = self.lock();
        s.news = false;
        let gap = self.gap;
        let by = until.map_or(now, |u| u.min(now));
        let passes: BTreeSet<Pass> = s
            .due
            .keys()
            .chain(s.wake.keys())
            .chain(s.issues.keys())
            .cloned()
            .collect();
        let mut ready: Vec<(Pass, Scope)> = passes
            .into_iter()
            .filter_map(|p| {
                let all_at = [s.due.get(&p).copied(), s.wake.get(&p).copied()]
                    .into_iter()
                    .flatten()
                    .reduce(f64::min);
                if all_at.is_some_and(|at| s.ready_at(gap, &p, at) <= by) {
                    Some((p, Scope::All))
                } else {
                    let (at, ns) = s.issues.get(&p)?;
                    (s.ready_at(gap, &p, *at) <= by).then(|| (p, Scope::Issues(ns.clone())))
                }
            })
            .collect();
        ready.sort_by_key(|(p, _)| *p == Pass::Full);
        for (pass, scope) in &ready {
            let (due, wake) = if *scope == Scope::All {
                (
                    s.due.remove(pass),
                    s.wake.remove(pass).map(|at| (s.wake_gen, at)),
                )
            } else {
                (None, None)
            };
            let issues = s.issues.remove(pass);
            let since = due
                .iter()
                .chain(wake.iter().map(|(_, at)| at))
                .chain(issues.as_ref().map(|(at, _)| at))
                .map(|&at| s.ready_at(gap, pass, at))
                .fold(f64::INFINITY, f64::min);
            let last = s.last.insert(pass.clone(), now);
            s.taken.insert(
                pass.clone(),
                Took {
                    due,
                    wake,
                    issues,
                    last,
                    since,
                },
            );
        }
        let next = s
            .falls_due(gap)
            .filter(|&at| at > now)
            .fold(None, |m: Option<f64>, at| Some(m.map_or(at, |m| m.min(at))));
        (ready, next.map(|at| at - now))
    }

    /// A pass taken that didn't start (its handler yielded first) goes
    /// back as it was: due when it fell due, with what it was to look at,
    /// so it keeps its place in line.
    pub fn untake(&self, pass: &Pass) {
        let mut s = self.lock();
        let Some(took) = s.taken.remove(pass) else {
            return;
        };
        if let Some(at) = took.due {
            Self::book(&mut s, pass.clone(), at);
        }
        if let Some((epoch, at)) = took.wake
            && s.wake_gen == epoch
        {
            let slot = s.wake.entry(pass.clone()).or_insert(at);
            *slot = slot.min(at);
        }
        if let Some((at, ns)) = took.issues {
            let (due, all) = s
                .issues
                .entry(pass.clone())
                .or_insert((at, BTreeSet::new()));
            *due = due.min(at);
            all.extend(ns);
        }
        match took.last {
            Some(last) => s.last.insert(pass.clone(), last),
            None => s.last.remove(pass),
        };
    }

    /// When the first of this line's passes waiting by `now` fell due: a
    /// handler this one yields to (`yieldTo`) starts none that fell due
    /// after it meanwhile.
    pub fn since(&self, now: f64) -> Option<f64> {
        let s = self.lock();
        s.falls_due(self.gap)
            .filter(|&at| at <= now)
            .fold(None, |m: Option<f64>, at| Some(m.map_or(at, |m| m.min(at))))
    }

    /// When a pass taken fell due.
    pub fn taken_since(&self, pass: &Pass) -> Option<f64> {
        self.lock().taken.get(pass).map(|t| t.since)
    }

    /// Whether a pass of this line runs, or one fell due by `since` (a
    /// yielding handler's pass that fell due then waits for them, and for
    /// no pass due after it).
    pub fn ahead(&self, since: Option<f64>) -> bool {
        let s = self.lock();
        !s.taken.is_empty() || since.is_some_and(|t| s.falls_due(self.gap).any(|at| at <= t))
    }

    /// A pass ended. One that failed (or never started) runs again a minute
    /// later, then two, up to an hour, looking at everything: no other event
    /// may come for it, and once one goes through its unit isn't failed any
    /// more. Returns when it runs again.
    pub fn done(&self, pass: &Pass, ok: bool, now: f64) -> Option<f64> {
        let mut s = self.lock();
        s.taken.remove(pass);
        if ok {
            s.fails.remove(pass);
            return None;
        }
        let n = s.fails.entry(pass.clone()).or_insert(0);
        *n += 1;
        let after = (RETRY * 2f64.powi((*n - 1).min(31) as i32)).min(RETRY_MAX);
        let at = now + after;
        Self::book(&mut s, pass.clone(), at);
        Some(at)
    }

    /// Whether a pass is running: the handler a yielding one yields to
    /// (`yieldTo`) waits it out, since the two share a lock, and one started
    /// beside it would only find the lock held and come back every GAP.
    pub fn running(&self) -> bool {
        !self.lock().taken.is_empty()
    }

    /// Start no more passes: the service is stopping. Its wait ends now.
    pub fn close(&self) {
        let mut s = self.lock();
        s.closed = true;
        s.news = true;
        self.cond.notify_all();
    }

    pub fn closed(&self) -> bool {
        self.lock().closed
    }

    /// Record `pass` as actively starting/running its unit, unless closed.
    pub fn start(&self, pass: &Pass) -> Option<Active<'_>> {
        let mut s = self.lock();
        if s.closed {
            return None;
        }
        s.active.insert(pass.clone());
        Some(Active {
            line: self,
            pass: pass.clone(),
        })
    }

    /// Wait until `by` for all active passes on this line to end.
    pub fn drain(&self, by: Instant) -> bool {
        let s = self.lock();
        let s = self
            .cond
            .wait_timeout_while(s, by.saturating_duration_since(Instant::now()), |s| {
                !s.active.is_empty()
            })
            .unwrap_or_else(|e| e.into_inner())
            .0;
        s.active.is_empty()
    }

    /// Passes currently starting or running their units.
    pub fn active(&self) -> BTreeSet<Pass> {
        self.lock().active.clone()
    }

    /// Hear news: two lines where one yields to the other hear each of the
    /// other's passes end.
    pub fn nudge(&self) {
        self.lock().news = true;
        self.cond.notify_all();
    }

    /// Whether `held` says another line holds this one off now (the one it
    /// yields to, with a pass running or due first, or one yielding to it,
    /// running); if so, wait for news (one of that line's passes ending,
    /// say). The news is cleared before `held` is asked, so a pass ending
    /// after that is never slept through.
    pub fn hold(&self, held: impl FnOnce() -> bool) -> bool {
        self.lock().news = false;
        let held = held();
        if held {
            self.wait(None);
        }
        held
    }

    /// Wait for news, or this long (None: until news comes).
    pub fn wait(&self, timeout: Option<f64>) {
        let s = self.lock();
        if s.news {
            return;
        }
        // Poisoned only if a thread panicked holding the lock: nothing to
        // wait for then.
        match timeout {
            None => drop(self.cond.wait_while(s, |s| !s.news)),
            Some(t) => drop(self.cond.wait_timeout_while(
                s,
                Duration::from_secs_f64(t.max(0.0)),
                |s| !s.news,
            )),
        }
    }

    #[cfg(test)]
    pub fn due(&self) -> HashMap<Pass, f64> {
        let s = self.lock();
        let mut merged = s.due.clone();
        for (pass, &at) in &s.wake {
            let slot = merged.entry(pass.clone()).or_insert(at);
            *slot = slot.min(at);
        }
        merged
    }

    #[cfg(test)]
    pub fn clear(&self) {
        let mut s = self.lock();
        s.due.clear();
        s.wake.clear();
        s.issues.clear();
    }

    #[cfg(test)]
    pub fn issues(&self) -> HashMap<Pass, (f64, BTreeSet<u64>)> {
        self.lock().issues.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use serde_json::{Map, Value, json};

    use super::{DEBOUNCE, Line, Pass, Scope};

    /// The passes that start now, every one looking at everything.
    fn took(line: &Line, now: f64) -> (Vec<Pass>, Option<f64>) {
        let (ready, next) = line.take(now, None);
        let passes = ready
            .into_iter()
            .map(|(p, scope)| {
                assert_eq!(scope, Scope::All, "{p}");
                p
            })
            .collect();
        (passes, next)
    }

    fn booked(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn due(pairs: &[(Pass, f64)]) -> HashMap<Pass, f64> {
        pairs.iter().cloned().collect()
    }

    fn r(name: &str) -> Pass {
        Pass::repo(name)
    }

    // A burst of events is one pass, a few seconds on; one repo's passes are
    // GAP apart; only a wake-up booked since its last pass started counts.
    #[test]
    fn bursts_gaps_and_wakes() {
        let line = Line::default();
        line.event(r("sam/r"), 100.0);
        line.event(r("sam/r"), 102.0);
        assert_eq!(took(&line, 104.0), (vec![], Some(1.0)));
        assert_eq!(took(&line, 105.0), (vec![r("sam/r")], None));
        assert_eq!(took(&line, 106.0), (vec![], None));
        line.event(r("sam/r"), 110.0);
        assert_eq!(took(&line, 115.0), (vec![], Some(10.0)));
        assert_eq!(took(&line, 125.0).0, vec![r("sam/r")]);
        line.wakes(&booked(
            json!({"sam/r": 120, "sam/other": 200, "--bad": 130, "sam/q": "soon", "sam/t": true}),
        ));
        assert_eq!(line.due(), due(&[(r("sam/other"), 200.0)]));
        line.wakes(&booked(json!({"sam/r": 160})));
        assert_eq!(took(&line, 159.0), (vec![], Some(1.0)));
        assert_eq!(took(&line, 160.0).0, vec![r("sam/r")]);
    }

    // A handler's own gap holds its passes apart, wake-ups and all.
    #[test]
    fn own_gap() {
        let line = Line::new(120.0);
        line.event(Pass::Full, 1000.0);
        assert_eq!(took(&line, 1005.0).0, vec![Pass::Full]);
        line.event(Pass::Full, 1010.0);
        assert_eq!(took(&line, 1025.0), (vec![], Some(100.0)));
        line.wakes(&booked(json!({"": 1050})));
        assert_eq!(took(&line, 1124.0), (vec![], Some(1.0)));
        assert_eq!(took(&line, 1125.0).0, vec![Pass::Full]);
    }

    // A full pass may stop short of a repo (the steward's yields after a
    // slice and resumes), so it never stands in for one: a repo's pass due
    // runs beside it, first, and one held off by its GAP stays booked.
    #[test]
    fn full_pass_stands_in_for_none() {
        let line = Line::default();
        line.event(r("sam/r"), 100.0);
        took(&line, 105.0);
        line.event(r("sam/r"), 106.0);
        line.event(r("sam/q"), 106.0);
        line.event(Pass::Full, 106.0 - DEBOUNCE);
        line.wakes(&booked(json!({"sam/s": 500})));
        assert_eq!(
            took(&line, 111.0),
            (vec![r("sam/q"), Pass::Full], Some(14.0))
        );
        assert_eq!(
            line.due(),
            due(&[(r("sam/r"), 106.0 + DEBOUNCE), (r("sam/s"), 500.0)])
        );
        assert_eq!(took(&line, 125.0), (vec![r("sam/r")], Some(375.0)));
    }

    // The steward's full pass, kicked again during each of its slices (a
    // job's turn, a stall's notice), is due at every take. A repo kicked or
    // woken meanwhile still gets its pass in the next take, not once the
    // traversal is through: no swallowed kick leaves it unvisited for hours.
    #[test]
    fn full_pass_due_again_holds_off_no_repo() {
        let line = Line::default();
        line.event(Pass::Full, 100.0);
        let mut t = 100.0 + DEBOUNCE;
        assert_eq!(took(&line, t).0, vec![Pass::Full]);
        let slice = 480.0;
        for n in 0..6 {
            line.event(Pass::Full, t + 10.0);
            if n % 2 == 0 {
                // A review came back: its repo's kick.
                line.event(r("sam/c"), t + 20.0);
            } else {
                // A wake-up the last pass booked for just after it.
                line.wakes(&booked(json!({"sam/c": t + slice + 1.0})));
            }
            t += slice + 1.0;
            assert_eq!(took(&line, t).0, vec![r("sam/c"), Pass::Full], "slice {n}");
        }
    }

    // A pass of a handler that yields to this line, due since a time,
    // waits for one of this line's that runs, or fell due by then (its GAP
    // served too), and for none due after it.
    #[test]
    fn ahead_while_due_first_or_running() {
        let line = Line::default();
        assert!(!line.ahead(Some(100.0)));
        line.wakes(&booked(json!({"sam/r": 200})));
        assert!(!line.ahead(Some(199.0)), "due after it");
        assert!(line.ahead(Some(200.0)));
        assert!(!line.ahead(None), "nothing runs");
        assert!(!line.running(), "due isn't running");
        assert_eq!(took(&line, 200.0).0, vec![r("sam/r")]);
        assert!(line.ahead(None), "its pass is running");
        assert!(line.running());
        line.done(&r("sam/r"), true, 300.0);
        assert!(!line.ahead(Some(300.0)));
        assert!(!line.running());
        line.issue(r("sam/r"), 7, 210.0);
        assert!(!line.ahead(Some(219.0)), "its GAP isn't served yet");
        assert!(line.ahead(Some(220.0)));
        assert_eq!(line.since(300.0), Some(220.0));
        assert_eq!(line.since(219.0), None);
    }

    // A take that waits for a yielder's pass due at `until` starts none
    // that fell due after it, and doesn't wake for them either; one taken
    // that doesn't start goes back as it was, keeping its place.
    #[test]
    fn until_and_untake() {
        let line = Line::default();
        line.event(r("sam/a"), 100.0);
        line.event(r("sam/b"), 110.0);
        line.issue(r("sam/c"), 7, 110.0);
        line.wakes(&booked(json!({"sam/d": 200})));
        let (ready, next) = line.take(120.0, Some(105.0));
        assert_eq!(ready, vec![(r("sam/a"), Scope::All)]);
        assert_eq!(next, Some(80.0), "only sam/d's is ahead");
        assert_eq!(line.since(120.0), Some(115.0));
        assert_eq!(line.taken_since(&r("sam/a")), Some(105.0));
        line.untake(&r("sam/a"));
        assert!(!line.running());
        assert_eq!(line.since(120.0), Some(105.0), "it keeps its place");
        let (ready, _) = line.take(120.0, None);
        assert_eq!(
            ready,
            vec![
                (r("sam/a"), Scope::All),
                (r("sam/b"), Scope::All),
                (r("sam/c"), Scope::Issues([7].into()))
            ]
        );
        line.untake(&r("sam/c"));
        assert_eq!(line.issues()[&r("sam/c")], (115.0, [7].into()));
        assert_eq!(
            line.take(121.0, None).0,
            vec![(r("sam/c"), Scope::Issues([7].into()))]
        );
    }

    // A line held off by another sleeps until news comes, and isn't held
    // once that one is idle; news from before the hold isn't news.
    #[test]
    fn held() {
        let first = Arc::new(Line::default());
        let line = Arc::new(Line::default());
        line.event(r("sam/r"), 0.0);
        assert!(!line.hold(|| first.ahead(Some(100.0))));
        first.event(r("sam/q"), 0.0);
        line.event(r("sam/r"), 1.0);
        let waiting = {
            let (first, line) = (first.clone(), line.clone());
            thread::spawn(move || line.hold(|| first.ahead(Some(100.0))))
        };
        thread::sleep(Duration::from_millis(200));
        assert!(!waiting.is_finished(), "old news ended the hold");
        line.nudge();
        assert!(waiting.join().unwrap());
    }

    // GitHub's names are case-blind: two spellings are one repo's pass.
    #[test]
    fn case_blind() {
        let line = Line::default();
        line.event(r("Sam/R"), 100.0);
        line.event(r("sam/r"), 101.0);
        line.wakes(&booked(json!({"SAM/r": 103})));
        assert_eq!(took(&line, 106.0), (vec![r("sam/r")], None));
    }

    // A pass can book its handler's full pass too ("": the steward's, after
    // a rate limit turned it away).
    #[test]
    fn booked_full_pass() {
        let line = Line::default();
        line.wakes(&booked(json!({"": 300})));
        assert_eq!(line.due(), due(&[(Pass::Full, 300.0)]));
        assert_eq!(took(&line, 300.0).0, vec![Pass::Full]);
    }

    // An event between a take that found nothing and the wait after it isn't
    // slept through.
    #[test]
    fn no_lost_news() {
        let line = Arc::new(Line::default());
        assert_eq!(took(&line, 0.0), (vec![], None));
        line.event(r("sam/r"), 0.0);
        let waiting = {
            let line = line.clone();
            thread::spawn(move || line.wait(None))
        };
        thread::sleep(Duration::from_millis(200));
        assert!(
            waiting.is_finished(),
            "the wait slept through an event that came in before it"
        );
    }

    // A wait wakes for an event that comes in during it.
    #[test]
    fn woken() {
        let line = Arc::new(Line::default());
        took(&line, 0.0);
        let waiting = {
            let line = line.clone();
            thread::spawn(move || line.wait(Some(60.0)))
        };
        thread::sleep(Duration::from_millis(100));
        line.event(r("sam/r"), 0.0);
        thread::sleep(Duration::from_millis(200));
        assert!(waiting.is_finished(), "an event didn't end the wait");
    }

    // A pass that failed runs again a minute later, then two, up to an hour,
    // and from scratch once one goes through.
    #[test]
    fn retries() {
        let line = Line::default();
        let got: Vec<_> = (0..8).map(|_| line.done(&Pass::Full, false, 0.0)).collect();
        assert_eq!(
            got,
            [60.0, 120.0, 240.0, 480.0, 960.0, 1920.0, 3600.0, 3600.0].map(Some)
        );
        assert_eq!(
            line.due(),
            due(&[(Pass::Full, 60.0)]),
            "a retry never puts a due pass off"
        );
        assert_eq!(line.done(&Pass::Full, true, 0.0), None);
        assert_eq!(line.done(&Pass::Full, false, 0.0), Some(60.0));
        assert_eq!(line.done(&r("sam/r"), false, 0.0), Some(60.0));
    }

    // An issue's events are a look at those issues alone, a burst's
    // together; a look at everything booked for later (a wake-up) stays
    // booked, and the repo's own due now takes them in, which a full pass
    // doesn't stand in for. A pass that failed runs again looking at
    // everything.
    #[test]
    fn issues() {
        let line = Line::default();
        line.wakes(&booked(json!({"sam/r": 500})));
        line.issue(r("sam/r"), 7, 100.0);
        line.issue(r("Sam/R"), 9, 102.0);
        line.issue(r("sam/q"), 7, 102.0);
        assert_eq!(line.take(104.0, None), (vec![], Some(1.0)));
        assert_eq!(
            line.take(105.0, None),
            (vec![(r("sam/r"), Scope::Issues([7, 9].into()))], Some(2.0))
        );
        assert_eq!(line.due(), due(&[(r("sam/r"), 500.0)]));
        assert_eq!(
            line.take(107.0, None).0,
            vec![(r("sam/q"), Scope::Issues([7].into()))]
        );
        line.issue(r("sam/r"), 3, 200.0);
        line.event(r("sam/r"), 200.0);
        assert_eq!(
            line.take(205.0, None),
            (vec![(r("sam/r"), Scope::All)], None)
        );
        assert!(line.issues().is_empty());
        line.issue(r("sam/r"), 4, 300.0);
        line.event(Pass::Full, 300.0);
        assert_eq!(
            line.take(305.0, None),
            (
                vec![
                    (r("sam/r"), Scope::Issues([4].into())),
                    (Pass::Full, Scope::All)
                ],
                None
            )
        );
        assert!(line.issues().is_empty());
        line.issue(r("sam/r"), 5, 400.0);
        assert_eq!(
            line.take(405.0, None).0,
            vec![(r("sam/r"), Scope::Issues([5].into()))]
        );
        line.done(&r("sam/r"), false, 406.0);
        assert_eq!(line.due(), due(&[(r("sam/r"), 466.0)]));
        assert!(line.issues().is_empty());
    }

    #[test]
    fn stale_wake_is_replaced_and_cancelled_without_touching_events() {
        let line = Line::default();
        line.wakes(&booked(json!({"sam/r": 200, "sam/other": 300})));
        assert_eq!(
            line.due(),
            due(&[(r("sam/r"), 200.0), (r("sam/other"), 300.0)])
        );

        // Pushing a wake later replaces the stale earlier deadline, and omitting
        // sam/other cancels it instead of leaving both queued.
        line.wakes(&booked(json!({"sam/r": 500})));
        assert_eq!(line.due(), due(&[(r("sam/r"), 500.0)]));
        assert_eq!(took(&line, 250.0), (vec![], Some(250.0)));

        // An incoming webhook event still runs immediately without losing or
        // extending past its own debounce, and subsequent empty wakes never erase it.
        line.event(r("sam/r"), 260.0);
        line.wakes(&booked(json!({})));
        assert_eq!(line.due(), due(&[(r("sam/r"), 260.0 + DEBOUNCE)]));
        assert_eq!(took(&line, 260.0 + DEBOUNCE), (vec![r("sam/r")], None));
    }

    #[test]
    fn stale_wake_read_while_pass_runs_is_replaced_when_it_finishes() {
        let line = Line::default();
        line.wakes(&booked(json!({"": 102})));
        assert_eq!(took(&line, 102.0).0, vec![Pass::Full]);

        // Another handler refreshes the stale wake file while the pass runs.
        line.wakes(&booked(json!({"": 121})));
        assert_eq!(line.done(&Pass::Full, true, 110.0), None);
        line.wakes(&booked(json!({"": 1010})));

        assert_eq!(took(&line, 122.0), (vec![], Some(888.0)));
    }

    #[test]
    fn concurrent_wake_refreshes_never_replace_newer_with_older() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };

        let line = Arc::new(Line::default());
        let file = Arc::new(Mutex::new(booked(json!({"": 21}))));
        let (a_read_tx, a_read_rx) = mpsc::channel();
        let (release_a_tx, release_a_rx) = mpsc::channel();
        let b_entered = Arc::new(AtomicBool::new(false));

        let a = {
            let line = line.clone();
            let file = file.clone();
            thread::spawn(move || {
                line.refresh_wakes(|| {
                    let snap = file.lock().unwrap().clone();
                    a_read_tx.send(()).unwrap();
                    release_a_rx.recv().unwrap();
                    snap
                });
            })
        };

        a_read_rx.recv().unwrap();
        *file.lock().unwrap() = booked(json!({"": 910}));

        let b = {
            let line = line.clone();
            let file = file.clone();
            let b_entered = b_entered.clone();
            thread::spawn(move || {
                line.refresh_wakes(|| {
                    b_entered.store(true, Ordering::SeqCst);
                    file.lock().unwrap().clone()
                });
            })
        };

        thread::sleep(Duration::from_millis(50));
        assert!(
            !b_entered.load(Ordering::SeqCst),
            "second refresh must wait for the first refresh_wakes to finish"
        );
        release_a_tx.send(()).unwrap();
        a.join().unwrap();
        b.join().unwrap();

        assert_eq!(line.due(), due(&[(Pass::Full, 910.0)]));
    }

    #[test]
    fn untake_does_not_resurrect_superseded_or_cancelled_wake() {
        let line = Line::default();
        line.wakes(&booked(json!({"sam/r": 100})));
        assert_eq!(took(&line, 100.0).0, vec![r("sam/r")]);

        // Unchanged generation restores the taken wake on untake.
        line.untake(&r("sam/r"));
        assert_eq!(line.due(), due(&[(r("sam/r"), 100.0)]));

        // Once a newer wakes() call cancels it, untake must not bring it back.
        assert_eq!(took(&line, 100.0).0, vec![r("sam/r")]);
        line.wakes(&booked(json!({})));
        line.untake(&r("sam/r"));
        assert!(line.due().is_empty());
    }
}
