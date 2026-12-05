//! A run of a turn, watched until it's over: its answer cutting it short,
//! its deadline, its stream gone quiet, and its wait in line ([`Clock`]).

use crate::record::{TurnFile, TurnMarker};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Child, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};

use rustix::process::{
    Pid, Signal, getpgid, kill_process, kill_process_group, test_kill_process_group,
};

use super::touch;
use crate::config::Config;
use crate::engine::Said;
use crate::job::Job;
use crate::record::deadline;
use crate::waits::{rewatch_later, waiting};
use crate::{mtime_nanos, now_nanos};

/// How long to wait after `SIGTERM` for the child and its process group to
/// exit cleanly before escalating to `SIGKILL`.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How long an answered run gets to exit by itself before we cut it short.
const ANSWER_GRACE: Duration = Duration::from_secs(10);

/// A run being watched.
pub(super) struct Run<'a> {
    pub(super) cfg: &'a Config,
    pub(super) job: &'a Job<'a>,
    pub(super) n: &'a str,
    pub(super) engine: &'a str,
    pub(super) waitdir: &'a Path,
    /// Nanoseconds its stream may say nothing before it's stuck; 0 for no limit.
    pub(super) quiet: i64,
}

impl Run<'_> {
    /// Until the run is over: its exit status, and whether its answer cut
    /// it short. The answer ends the turn: a few seconds to exit by itself,
    /// then the engine and whatever it left in the background are stopped (the
    /// unit takes the rest when the turn ends), and the slot goes with them.
    /// Meanwhile its clock is read once a second, sooner when its deadline
    /// is closer ([`Clock`]).
    pub(super) fn watch(
        &self,
        child: Child,
        from: u64,
        model: Option<&str>,
    ) -> (ExitStatus, bool, Option<crate::budget::CapTrigger>) {
        self.watch_budgeted(child, from, model, ANSWER_GRACE, STOP_GRACE)
    }

    #[cfg(test)]
    pub(super) fn watch_with(
        &self,
        child: Child,
        from: u64,
        answer_grace: Duration,
        stop_grace: Duration,
    ) -> (ExitStatus, bool) {
        let (status, cut, _) = self.watch_budgeted(child, from, None, answer_grace, stop_grace);
        (status, cut)
    }

    pub(super) fn watch_budgeted(
        &self,
        mut child: Child,
        from: u64,
        model: Option<&str>,
        answer_grace: Duration,
        stop_grace: Duration,
    ) -> (ExitStatus, bool, Option<crate::budget::CapTrigger>) {
        let pid = Pid::from_child(&child);
        let mut stopper = Stopper::new(pid, stop_grace);
        let mut said = Said::new(self.job, self.n, from, self.engine);
        let mut budget = crate::budget::LiveMonitor::new(
            self.cfg,
            self.job,
            self.n,
            from,
            self.engine,
            model.map(str::to_owned),
        );
        let mut answered: Option<Instant> = None;
        let mut cut = false;
        let mut budget_trigger: Option<crate::budget::CapTrigger> = None;
        let mut clock = Clock {
            last: now_nanos(),
            was: None,
            done: false,
            next: Instant::now(),
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => (),
                Err(_) => match child.wait() {
                    Ok(status) => break status,
                    Err(_) => break ExitStatus::default(),
                },
            }
            if budget_trigger.is_none() && budget.poll() {
                budget_trigger = budget.take_trigger();
                stopper.stop(pid);
                clock.finish(self);
            }
            if answered.is_none() || !said.named {
                said.look(false);
            }
            if answered.is_none() && said.answered {
                answered = Some(Instant::now());
            }
            if !cut
                && budget_trigger.is_none()
                && answered.is_some_and(|t| t.elapsed() >= answer_grace)
            {
                cut = true;
                stopper.stop(pid);
            }
            if !clock.done && Instant::now() >= clock.next {
                clock.tick(self, pid, &mut stopper);
            }
            stopper.check(pid);
            let now = Instant::now();
            let mut until = now + Duration::from_millis(100);
            if !clock.done {
                until = until.min(clock.next);
            }
            if let Some(kill_at) = stopper.kill_at() {
                until = until.min(kill_at);
            }
            sleep(until.saturating_duration_since(now));
        };
        // If we stopped the run, ensure no surviving descendants in its
        // process group outlive the leader (e.g. a grandchild trapping SIGTERM).
        stopper.reap_group(pid);
        // Drain any final lines written just before exit for session & budget.
        let _ = budget.poll();
        if budget_trigger.is_none() {
            budget_trigger = budget.take_trigger();
        }
        if !said.named {
            said.look(true);
        }
        clock.finish(self);
        (status, cut, budget_trigger)
    }
}

/// Coordinates `SIGTERM` -> grace period -> `SIGKILL` escalation for a watched
/// child and its isolated process group (`pgid == pid`, set by `isolate_group`).
struct Stopper {
    /// True when the child is its own process-group leader (`getpgid(pid) == pid`),
    /// so signaling its process group never affects the caller's group.
    own_group: bool,
    grace: Duration,
    /// Deadline at which `SIGTERM` escalates to `SIGKILL`.
    kill_at: Option<Instant>,
    /// Whether `SIGKILL` has been sent at least once.
    escalated: bool,
    /// Extra descendant process groups observed before/during stopping
    /// (e.g. a plugin spawning its harness with `process_group(0)`).
    extra_groups: Vec<Pid>,
}

impl Stopper {
    fn new(pid: Pid, grace: Duration) -> Self {
        Self {
            own_group: getpgid(Some(pid)).ok() == Some(pid),
            grace,
            kill_at: None,
            escalated: false,
            extra_groups: Vec::new(),
        }
    }

    fn collect_extra_groups(&mut self, pid: Pid) -> Vec<Pid> {
        let my_pgid = getpgid(None).ok();
        let mut descs = Vec::new();
        for raw in descendant_pids(pid.as_raw_nonzero().get() as u32) {
            if let Some(desc) = Pid::from_raw(raw as i32) {
                descs.push(desc);
                if let Ok(pgid) = getpgid(Some(desc))
                    && pgid != pid
                    && Some(pgid) != my_pgid
                    && !self.extra_groups.contains(&pgid)
                {
                    self.extra_groups.push(pgid);
                }
            }
        }
        descs
    }

    fn signal(&mut self, pid: Pid, sig: Signal) {
        // Collect descendants in separate process groups (e.g. a plugin
        // spawning its harness with `process_group(0)`) before signaling `pid`.
        let descs = self.collect_extra_groups(pid);
        if self.own_group {
            let _ = kill_process_group(pid, sig);
        }
        let _ = kill_process(pid, sig);
        // Re-check pgids of discovered descendants in case one called setsid/setpgid
        // between our first scan and signaling `pid`.
        let my_pgid = getpgid(None).ok();
        for &desc in &descs {
            if let Ok(pgid) = getpgid(Some(desc))
                && pgid != pid
                && Some(pgid) != my_pgid
                && !self.extra_groups.contains(&pgid)
            {
                self.extra_groups.push(pgid);
            }
        }
        for &pgid in &self.extra_groups {
            let _ = kill_process_group(pgid, sig);
        }
        for desc in descs {
            let _ = kill_process(desc, sig);
        }
    }

    fn any_group_alive(&self, pid: Pid) -> bool {
        (self.own_group && test_kill_process_group(pid).is_ok())
            || self
                .extra_groups
                .iter()
                .any(|&g| test_kill_process_group(g).is_ok())
    }

    fn kill_all_groups(&self, pid: Pid) {
        if self.own_group {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        for &pgid in &self.extra_groups {
            let _ = kill_process_group(pgid, Signal::KILL);
        }
    }

    /// Initiate graceful termination: send `SIGTERM` to the process group and
    /// arm the `SIGKILL` escalation deadline (idempotent if already stopping).
    fn stop(&mut self, pid: Pid) {
        if self.kill_at.is_some() {
            return;
        }
        self.signal(pid, Signal::TERM);
        self.kill_at = Some(Instant::now() + self.grace);
    }

    /// Next escalation deadline while waiting for `SIGTERM` to take effect.
    fn kill_at(&self) -> Option<Instant> {
        (!self.escalated).then_some(self.kill_at).flatten()
    }

    /// Escalate to `SIGKILL` once the grace period has elapsed.
    fn check(&mut self, pid: Pid) {
        if let Some(deadline) = self.kill_at
            && Instant::now() >= deadline
        {
            self.signal(pid, Signal::KILL);
            self.escalated = true;
            // Re-arm a short follow-up in case a process forked mid-kill.
            self.kill_at = Some(Instant::now() + Duration::from_millis(200));
        }
    }

    /// After the direct child has been reaped, drain any lingering members of
    /// its process group (and any descendant groups) if we initiated a stop,
    /// escalating to `SIGKILL` after the remaining grace period.
    fn reap_group(&mut self, pid: Pid) {
        if (!self.own_group && self.extra_groups.is_empty()) || self.kill_at.is_none() {
            return;
        }
        if !self.any_group_alive(pid) {
            return;
        }
        if !self.escalated {
            let deadline = self.kill_at.unwrap_or_else(Instant::now);
            while Instant::now() < deadline {
                if !self.any_group_alive(pid) {
                    return;
                }
                sleep(
                    Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            self.kill_all_groups(pid);
            self.escalated = true;
        } else {
            self.kill_all_groups(pid);
        }
        let wait_until = Instant::now() + Duration::from_millis(500);
        while Instant::now() < wait_until && self.any_group_alive(pid) {
            sleep(Duration::from_millis(10));
        }
    }
}

/// Direct and indirect child PIDs of `root_pid` discovered via `/proc`.
fn descendant_pids(root_pid: u32) -> Vec<u32> {
    let mut seen = std::collections::HashSet::new();
    seen.insert(root_pid);
    let mut queue = vec![root_pid];
    let mut out = Vec::new();
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for entry in tasks.flatten() {
            let Ok(children) = fs::read_to_string(entry.path().join("children")) else {
                continue;
            };
            for word in children.split_whitespace() {
                if out.len() >= 256 {
                    return out;
                }
                if let Ok(child) = word.parse::<u32>()
                    && seen.insert(child)
                {
                    out.push(child);
                    queue.push(child);
                }
            }
        }
    }
    out
}

/// A run's clock: it stops the run once the turn's deadline in N.deadline
/// has passed (N.late), or once its stream has said nothing for the job's
/// --idle (N.quiet), and keeps the turn's wait in line (N.wait, from
/// [`waiting`]) for the watchdog, telling it as one starts or ends. While
/// one of its commands waits in line, the deadline moves on with the clock:
/// waiting its turn for something shared isn't being stuck, and the
/// watchdog holds a wait to stallAfterMinutes. Telling the watchdog goes on
/// in the background, never waited for: its lock or a slow kick holds up
/// neither the clock nor the end of the run.
struct Clock {
    /// When it was last read, in nanoseconds.
    last: i64,
    /// The wait in line it last saw.
    was: Option<String>,
    /// It stopped the run, or the run is over.
    done: bool,
    /// When it's read next.
    next: Instant,
}

impl Clock {
    fn tick(&mut self, run: &Run, pid: Pid, stopper: &mut Stopper) {
        let (job, n) = (run.job, run.n);
        let now = now_nanos();
        let w = waiting(run.waitdir).map(|(since, what)| format!("{since}\t{what}"));
        let mut dl = deadline(job, n);
        if w.is_some()
            && let Some(d) = dl
        {
            let moved = d + now - self.last;
            let _ =
                crate::record::mark_turn(job, n, TurnMarker::Deadline).write(format!("{moved}\n"));
            dl = Some(moved);
        }
        self.last = now;
        if w != self.was {
            match &w {
                Some(w) => {
                    let _ =
                        crate::record::mark_turn(job, n, TurnMarker::Wait).write(format!("{w}\n"));
                }
                None => {
                    let _ = crate::record::mark_turn(job, n, TurnMarker::Wait).remove();
                }
            }
            self.was = w.clone();
            rewatch_later(run.cfg, job.id);
        }
        if let Some(d) = dl
            && now >= d
        {
            touch(&job.turn_file(n, TurnFile::Late));
            stopper.stop(pid);
            self.finish(run);
            return;
        }
        let stream = mtime_nanos(&job.turn_file(n, TurnFile::Jsonl)).unwrap_or(0);
        if gone_quiet(now, stream, run.quiet) {
            touch(&job.turn_file(n, TurnFile::Quiet));
            stopper.stop(pid);
            self.finish(run);
            return;
        }
        let mut nap = Duration::from_secs(1);
        if let Some(d) = dl
            && w.is_none()
            && d - now < 1_000_000_000
        {
            nap = Duration::from_nanos((d - now).max(0) as u64);
        }
        self.next = Instant::now() + nap;
    }

    /// Done with: a wait it was keeping is over.
    fn finish(&mut self, run: &Run) {
        if self.done {
            return;
        }
        self.done = true;
        if self.was.take().is_some() {
            let _ = crate::record::mark_turn(run.job, run.n, TurnMarker::Wait).remove();
            rewatch_later(run.cfg, run.job.id);
        }
    }
}

/// Whether a stream last written at `stream` has said nothing for all of
/// `quiet` by `now`, all in nanoseconds; a `quiet` of 0 is no --idle.
pub(super) fn gone_quiet(now: i64, stream: i64, quiet: i64) -> bool {
    quiet > 0 && now - stream >= quiet
}

/// Everything in this process's unit but itself: what a run left behind, in
/// whatever process group, TERM first, then KILL. False if any of it is
/// still there after that.
pub(super) fn reap() -> bool {
    let me = process::id();
    let Some(cgroup) = cgroup() else {
        return true;
    };
    let procs = cgroup.join("cgroup.procs");
    let mut signals = vec![Some(Signal::TERM)];
    signals.extend([None; 9]);
    signals.push(Some(Signal::KILL));
    signals.extend([None; 9]);
    for sig in signals {
        let others: Vec<Pid> = fs::read_to_string(&procs)
            .unwrap_or_default()
            .lines()
            .filter_map(|p| p.trim().parse::<u32>().ok())
            .filter(|&p| p != me)
            .filter_map(|p| Pid::from_raw(p as i32))
            .collect();
        if others.is_empty() {
            return true;
        }
        if let Some(sig) = sig {
            for p in others {
                let _ = kill_process(p, sig);
            }
        }
        sleep(Duration::from_secs(1));
    }
    false
}

/// This process's unit's cgroup.
fn cgroup() -> Option<PathBuf> {
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = text.lines().find_map(|l| l.strip_prefix("0::"))?;
    Some(PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/')))
}

/// How many of the unit's processes the kernel has killed for memory, past
/// whichever cap: the job's own, its slice's or the machine's.
pub(super) fn oom_kills() -> u64 {
    cgroup()
        .and_then(|c| fs::read_to_string(c.join("memory.events")).ok())
        .and_then(|events| {
            events
                .lines()
                .find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse().ok())
        })
        .unwrap_or(0)
}
