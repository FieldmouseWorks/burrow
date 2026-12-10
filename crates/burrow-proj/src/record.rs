//! A job's record: where it stands, what it waits on and what ends that,
//! since when, when it's overdue, what happens next, and how it got there
//! (docs/CANON.md, "proj's design"). [`derive`] is the one
//! reading of the markers in a job's folder, its unit and its holds that
//! says so, and every view is the record printed: `proj state`
//! ([`Job::state`]), `proj lifecycle` and what a turn's end keeps
//! ([`Job::lifecycle`]), the stall watchdog's facts ([`Job::facts`]), the
//! snapshot's job rows and the slot view (snapshot.rs), and `proj why`.
//! It only reads: nothing in it settles, recovers or writes. [`note`],
//! which proj's commands and a turn's start and end call, keeps the
//! record's history on the host's side of the job, where its sandbox can't
//! write; the history is printed, and never read to answer where a job
//! stands.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::job::{Await, Job, Request, Schedule, awaits};
use crate::wait::{Kind, Question};
use crate::waits::{Facts, job_wait};
use crate::{filled, mtime, now, read, systemd, usage};

mod files;
mod marks;
#[cfg(test)]
mod tests;

pub use files::{JobFile, TurnFile};
pub(crate) use files::{Marker, TurnMarker};
pub(crate) use marks::{
    Unread, await_checked, await_news, await_text, await_written, awaiting, checkpoint, deadline,
    end, end_checked, end_said_at, ended_down, ended_marked, has_await, has_outcome, has_slot,
    left_open, mark, mark_turn, note_await_news, outcome_checked, outcome_said, published_unstick,
    slot, slot_taken, stopped, sync_unstick, transferring, unstuck, unstuck_checked,
};

/// Where a job stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    /// The policy keeps it from running.
    Parked,
    /// Its turn waits for a slot, or for a transfer to resume it.
    Queued,
    /// Its turn holds a slot.
    Running,
    /// Its latest turn ended, as it wrote it, or failed when it wrote
    /// nothing.
    Ended(String),
}

impl fmt::Display for Stage {
    /// The word `proj state` says.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Stage::Parked => "parked",
            Stage::Queued => "queued",
            Stage::Running => "running",
            Stage::Ended(how) => how,
        })
    }
}

/// What a job waits on: the closed type every path that parks, awaits or
/// queues work names ([`crate::wait`]).
pub use crate::wait::Wait;

/// A change the history noted: the stage and waits before and after, as
/// [`Record::summary`] says them, when, and why.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub at: i64,
    pub from: String,
    pub to: String,
    pub why: String,
}

/// A job's record, as [`derive`] reads it.
#[derive(Clone, Debug)]
pub struct Record {
    pub stage: Stage,
    /// What it waits on: its stage's wait (what its park names, a slot, a
    /// place in line), what its turn holds open, the limits it waits out,
    /// and the policy, for an ended turn left open that the settings deny.
    pub wait: Vec<Wait>,
    /// Why what its turn holds open couldn't be read, if it couldn't (and
    /// `wait` leaves it out): only a record that isn't there holds nothing.
    pub unread: Option<String>,
    /// When its engine's usage came back, for a queued or running turn the
    /// line held for it: no wait, since nothing more ends, but `proj
    /// lifecycle` says it.
    pub released: Option<i64>,
    /// When it entered this stage or wait, in seconds; 0 when nothing says.
    pub since: i64,
    /// When to look again without an event: the soonest reset it waits for.
    pub wake_at: Option<i64>,
    /// Past this, it's a stall: the watchdog's due.
    pub overdue_at: Option<i64>,
    /// What happens to it next, and what brings it about.
    pub next: String,
    /// The changes noted, oldest first. Printed, never read to say where
    /// it stands.
    pub history: Vec<Change>,
    /// Each PR or issue it awaits, as its await says.
    pub awaits: Vec<Await>,
    /// How its latest turn said it ends, a line each.
    pub ends: Vec<String>,
    /// What the watchdog reads of its latest turn; None before the first.
    pub facts: Option<Facts>,
    /// Its latest turn, as recorded; None before the first.
    pub turn: Option<Turn>,
}

/// A turn as proj recorded it: what it ran on and the session its engine
/// named. What a starter that reports a job's work (burrow-fix) says ran.
#[derive(Clone, Debug, PartialEq)]
pub struct Turn {
    pub n: String,
    /// Its N.engine, N.model and N.effort: no model or effort for the
    /// engine's own.
    pub engine: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The session its stream names, once the engine has named one.
    pub session: Option<String>,
}

/// Turn `n` of `job`, as recorded.
fn turn(job: &Job, n: &str) -> Turn {
    Turn {
        n: n.to_owned(),
        engine: read(&job.turn_file(n, TurnFile::Engine)),
        model: read(&job.turn_file(n, TurnFile::Model)),
        effort: read(&job.turn_file(n, TurnFile::Effort)),
        session: crate::engine::stream_session(&job.turn_file(n, TurnFile::Jsonl)),
    }
}

impl Record {
    /// What `proj lifecycle` prints of it: its stage, then a line for each
    /// wait that prints one. An error when what it waits on couldn't be
    /// read.
    pub fn lifecycle(&self) -> Result<(String, Vec<String>), String> {
        if let Some(e) = &self.unread {
            return Err(e.clone());
        }
        let released = self.released.map(|at| format!("released Claude {at}"));
        Ok((
            self.stage.to_string(),
            self.wait
                .iter()
                .filter_map(Wait::line)
                .chain(released)
                .collect(),
        ))
    }

    /// Whether it's still at work: parked, queued or running, or its turn
    /// over but holding something open that resumes it ([`Wait::held`]: a
    /// transfer, a question, an await, a limit it waits out), as the
    /// steward reads one. An error when what it waits on couldn't be read.
    pub fn at_work(&self) -> Result<bool, String> {
        if let Some(e) = &self.unread {
            return Err(e.clone());
        }
        Ok(!matches!(self.stage, Stage::Ended(_)) || self.wait.iter().any(Wait::held))
    }

    /// Its stage and waits in one line, as the history notes them.
    pub fn summary(&self) -> String {
        let mut labels: Vec<String> = self.wait.iter().map(Wait::label).collect();
        if self.unread.is_some() {
            labels.push("unreadable".into());
        }
        if labels.is_empty() {
            self.stage.to_string()
        } else {
            format!("{} ({})", self.stage, labels.join(", "))
        }
    }

    /// `proj why`: the record in words.
    pub fn why(&self, id: &str) -> String {
        let at = |t: i64| {
            if t > 0 {
                usage::when(t)
            } else {
                "an unknown time".into()
            }
        };
        let mut out = format!("{id} is {}, since {}.\n", self.stage, at(self.since));
        if self.wait.is_empty() && self.unread.is_none() {
            out.push_str("It waits on nothing.\n");
        }
        for wait in &self.wait {
            out.push_str(&format!(
                "It waits on {}, which ends with {}.\n",
                wait.label(),
                wait.ends()
            ));
        }
        if let Some(e) = &self.unread {
            out.push_str(&format!("What its turn holds open can't be read: {e}\n"));
        }
        if let Some(t) = self.wake_at {
            out.push_str(&format!("It's looked at again at {}.\n", at(t)));
        }
        if let Some(t) = self.overdue_at {
            out.push_str(&format!("It's overdue at {}.\n", at(t)));
        }
        out.push_str(&format!("Next: {}.\n", self.next));
        if !self.history.is_empty() {
            out.push_str("History:\n");
            for c in &self.history {
                out.push_str(&format!(
                    "  {}  {} -> {}  ({})\n",
                    at(c.at),
                    c.from,
                    c.to,
                    c.why
                ));
            }
        }
        out
    }

    /// `proj why --json`: the record whole.
    pub fn json(&self, id: &str) -> serde_json::Value {
        let wait =
            |w: &Wait| serde_json::json!({"wait": w.label(), "line": w.line(), "ends": w.ends()});
        serde_json::json!({
            "id": id,
            "stage": self.stage.to_string(),
            "wait": self.wait.iter().map(wait).collect::<Vec<_>>(),
            "unread": self.unread,
            "since": self.since,
            "wake_at": self.wake_at,
            "overdue_at": self.overdue_at,
            "next": self.next,
            "history": self.history.iter().map(|c| serde_json::json!({
                "at": c.at, "from": c.from, "to": c.to, "why": c.why,
            })).collect::<Vec<_>>(),
            "ends": self.ends,
            "turn": self.turn.as_ref().map(|t| serde_json::json!({
                "n": t.n, "engine": t.engine, "model": t.model, "effort": t.effort,
                "session": t.session,
            })),
        })
    }
}

/// The job's record, from what is on disk and in systemd now. It only
/// reads.
pub fn derive(job: &Job) -> Record {
    let stage = stage(job);
    derive_with_stage(job, stage)
}

/// Like [`derive`], but fails when the job has no recorded outcome and its
/// systemd unit cannot be queried (so callers such as `proj why` never report a
/// live job whose user bus was unreachable as `failed`).
pub(crate) fn derive_checked(job: &Job) -> Result<Record, String> {
    let stage = stage_checked(job)?;
    Ok(derive_with_stage(job, stage))
}

fn derive_with_stage(job: &Job, stage: Stage) -> Record {
    let state = stage.to_string();
    let awaited = awaited(job);
    let facts = facts(job, &state, &awaited);
    let n = job.turns().unwrap_or_default();
    let mut wait = stage_waits(job, &stage, &n);
    let unread = match holds(job) {
        Ok(held) => {
            wait.extend(held);
            None
        }
        Err(e) => Some(e),
    };
    for w in limits(job, &state, facts.as_ref()) {
        if !wait.contains(&w) {
            wait.push(w);
        }
    }
    if matches!(stage, Stage::Ended(_))
        && let Some(policy) = policy_wait(job)
    {
        wait.push(policy);
    }
    let item = facts.as_ref().and_then(|f| job_wait(job.cfg, f));
    let since = match (&item, &facts) {
        _ if stage == Stage::Parked => crate::policy::parked_at(job)
            .or(facts.as_ref().map(|f| f.ended))
            .unwrap_or(0),
        (Some(i), _) => i.since as i64,
        (None, Some(f)) => match stage {
            Stage::Queued => f.queued,
            Stage::Running => f.slot,
            _ => f.ended,
        },
        (None, None) => 0,
    };
    let wake_at = wait.iter().filter_map(Wait::wake_at).min();
    // A park is a stall by what it waits on, and one the settings hold
    // (a person's pause) never is; anything else by the watchdog's own
    // reading of its turn.
    let held = wait.iter().any(|w| matches!(w, Wait::Policy(_)));
    let overdue_at = match (&stage, wait.first()) {
        (Stage::Parked, Some(w)) => w.overdue_at(since, &crate::wait::Facts::of(job.cfg)),
        _ if held => None,
        _ => item.as_ref().map(|i| i.due as i64),
    };
    let next = match &item {
        Some(i) if !held => i.phase.clone(),
        _ => next(&stage, &wait, facts.as_ref()),
    };
    let released = facts
        .as_ref()
        .filter(|_| matches!(stage, Stage::Queued | Stage::Running))
        .and_then(|f| usage::last_release_for(job.cfg, &engine_of(job, &f.turn)));
    Record {
        stage,
        wait,
        unread,
        released,
        since,
        wake_at,
        overdue_at,
        next,
        history: history(job),
        awaits: awaited,
        ends: ends(job, &n),
        facts,
        turn: (!n.is_empty()).then(|| turn(job, &n)),
    }
}

/// Each PR or issue it awaits, as its await says.
pub(crate) fn awaited(job: &Job) -> Vec<Await> {
    match read(&job.marker(Marker::Await)) {
        Some(text) if filled(&job.marker(Marker::Await)) => awaits(&text),
        _ => Vec::new(),
    }
}

/// How turn N said it ends, a line each.
pub(crate) fn ends(job: &Job, n: &str) -> Vec<String> {
    crate::turn::lines(&job.turn_marker(n, TurnMarker::End))
}

/// What its stage waits on: what its park names for a parked job (an
/// orphan, for a park that names none), a slot for a queued turn (one a
/// transfer holds waits on that instead), and for a running turn, each
/// thing its commands wait in line for.
pub(crate) fn stage_waits(job: &Job, stage: &Stage, n: &str) -> Vec<Wait> {
    match stage {
        Stage::Parked => vec![crate::policy::waits_for(job).unwrap_or(Wait::Orphan)],
        Stage::Queued if !job.retry_pending(n) => vec![Wait::Slot(if unstuck(job) {
            Kind::Unstick
        } else {
            Kind::Turn
        })],
        Stage::Running => crate::turn::lines(&job.turn_marker(n, TurnMarker::Wait))
            .into_iter()
            .filter_map(|l| {
                let what = l.split('\t').nth(1).unwrap_or(&l).to_owned();
                (!what.is_empty()).then_some(Wait::Slot(Kind::Heavy(what)))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The policy, for a job whose latest turn ended with something left open
/// (its wait the watchdog would have) and that the settings deny, unparked:
/// it waits on the settings as a park does, and its record says so (the
/// watchdog's hold of it, [`crate::waits`], only mirrors that). None for
/// one whose admission isn't bound yet, which the policy's pass binds and
/// judges.
pub(crate) fn policy_wait(job: &Job) -> Option<Wait> {
    if crate::policy::parked(job)
        || !left_open(job).unwrap_or(false)
        || job.file(JobFile::Owned).exists()
    {
        return None;
    }
    crate::policy::denial_read(job).map(Wait::Policy)
}

/// What happens next to a job the watchdog has no wait for.
fn next(stage: &Stage, wait: &[Wait], facts: Option<&Facts>) -> String {
    if let Some(w) = wait.iter().find(|w| {
        w.line().is_some() || matches!(stage, Stage::Parked) || matches!(w, Wait::Policy(_))
    }) {
        return format!("it goes on once {}", w.ends());
    }
    match (stage, facts) {
        (Stage::Queued, _) => "its turn takes a slot once one is free and it's picked".into(),
        (Stage::Running, _) => "its turn runs to its end".into(),
        (_, Some(f)) if f.stopped => "nothing: proj stop ended it".into(),
        (_, Some(f)) if f.owned => "its starter acts on how its turn ended".into(),
        (Stage::Ended(how), _) if how == "done" => "nothing: it's done".into(),
        (_, None) => "nothing until its first turn is started".into(),
        _ => "nothing, until something resumes it".into(),
    }
}

/// A turn's file that jobs from before each turn kept its own have
/// unnumbered ([`Job::adopt`] moves it into place).
#[derive(Clone, Copy, PartialEq)]
enum Kept {
    Slot,
    Outcome,
    Result,
}

impl Kept {
    const ALL: [Kept; 3] = [Kept::Slot, Kept::Outcome, Kept::Result];

    /// Turn N's own.
    fn numbered(self, job: &Job, n: &str) -> PathBuf {
        match self {
            Kept::Slot => job.turn_marker(n, TurnMarker::Slot),
            Kept::Outcome => job.turn_marker(n, TurnMarker::Outcome),
            Kept::Result => job.turn_file(n, TurnFile::Result),
        }
    }

    /// The unnumbered one.
    fn unnumbered(self, job: &Job) -> PathBuf {
        job.unnumbered(match self {
            Kept::Slot => "slot",
            Kept::Outcome => "outcome",
            Kept::Result => "result",
        })
    }
}

/// Turn N's `kept` file, or, for a job from before each turn kept its
/// own, the unnumbered one where [`Job::adopt`] would move it into place:
/// when the job has a turn, the file is no older than that turn's prompt,
/// and, for an outcome, the unit that may still read it back is gone.
fn kept(job: &Job, n: &str, kept: Kept) -> PathBuf {
    let numbered = kept.numbered(job, n);
    if numbered.exists() || !crate::job::valid_turn(n) {
        return numbered;
    }
    let old = kept.unnumbered(job);
    let mtime = |p: &Path| fs::metadata(p).ok()?.modified().ok();
    match (mtime(&old), mtime(&job.prompt(n))) {
        (Some(t), prompt)
            if prompt.is_none_or(|p| p <= t)
                && (kept != Kept::Outcome || systemd::gone(job.cfg, &job.unit())) =>
        {
            old
        }
        _ => numbered,
    }
}

/// Turn N's answer: its N.result, or a job's from before each turn kept its
/// own, where [`Job::adopt`] would move it from.
pub(crate) fn result_file(job: &Job, n: &str) -> PathBuf {
    kept(job, n, Kept::Result)
}

/// Where it stands: parked while the policy keeps it; queued while a
/// transfer or policy restoration is pending, otherwise queued or running while
/// its unit is up (as its latest turn has a slot or not); then how that turn
/// ended, as it wrote it, or failed when it wrote nothing.
pub(crate) fn stage(job: &Job) -> Stage {
    stage_checked(job).unwrap_or_else(|_| {
        let n = job.turns().unwrap_or_default();
        let outcome = kept(job, &n, Kept::Outcome);
        if filled(&outcome) {
            Stage::Ended(read(&outcome).unwrap_or_default())
        } else {
            Stage::Ended("failed".into())
        }
    })
}

/// Like [`stage`], but returns an error when systemd cannot be queried and no
/// outcome file exists.
pub(crate) fn stage_checked(job: &Job) -> Result<Stage, String> {
    let restoring = crate::policy::path(job, "restoring").exists();
    if crate::policy::parked(job) {
        return Ok(Stage::Parked);
    }
    let n = job.turns().unwrap_or_default();
    if job.retry_pending(&n) {
        return Ok(Stage::Queued);
    }
    if restoring {
        return Ok(if kept(job, &n, Kept::Slot).exists() {
            Stage::Running
        } else {
            Stage::Queued
        });
    }
    let outcome = kept(job, &n, Kept::Outcome);
    match systemd::observe_unit(job.cfg, &job.unit()) {
        systemd::UnitState::Up => Ok(if kept(job, &n, Kept::Slot).exists() {
            Stage::Running
        } else {
            Stage::Queued
        }),
        systemd::UnitState::Gone => Ok(if filled(&outcome) {
            Stage::Ended(read(&outcome).unwrap_or_default())
        } else {
            Stage::Ended("failed".into())
        }),
        systemd::UnitState::Unknown(why) => {
            if filled(&outcome) {
                Ok(Stage::Ended(read(&outcome).unwrap_or_default()))
            } else {
                Err(format!(
                    "can't tell whether {} is still running: {why}",
                    job.id
                ))
            }
        }
    }
}

/// What it holds open, whatever its latest turn's outcome (a failed resume
/// leaves its question, and its deadline resumes it): a transfer
/// ([`Kind::Transfer`]'s slot), its question while it waits for a person
/// (their reply resumes it, and so does a reversible one's deadline, with
/// its default: ask::expire), the owner once a one-way one's deadline has
/// passed and it's left for the owner (only their reply resumes it), and
/// each wait its await holds (proj-watch resumes it once one ends). A job
/// that holds anything is still at work. proj stop clears all of it.
/// An error when a record that would say can't be read: only one that
/// isn't there holds nothing.
pub(crate) fn holds(job: &Job) -> Result<Vec<Wait>, String> {
    let text = |path: &Path| match crate::state_reads::bytes(path) {
        Ok(b) => Ok(Some(
            String::from_utf8_lossy(&b)
                .trim_end_matches('\n')
                .to_owned(),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    };
    let there = |path: &Path| {
        path.try_exists()
            .map_err(|e| format!("{}: {e}", path.display()))
    };
    let mut held = Vec::new();
    if job.turns().is_some_and(|n| job.retry_pending(&n)) {
        held.push(Wait::Slot(Kind::Transfer));
    }
    let asked = match text(&job.marker(Marker::Turns))?.filter(|n| crate::job::valid_turn(n)) {
        Some(n) => {
            !there(&job.turn_marker(&n, TurnMarker::Stopped))?
                && text(&job.turn_marker(&n, TurnMarker::End))?.as_deref() == Some("ask")
        }
        None => false,
    };
    // A question an accepted answer has retired is answered, though the
    // cleanup that removes its files ([`crate::question::recover`]) may not
    // have run yet: every reader sees it answered, recovered or not.
    let id = text(&crate::ask::host_path(job, "question-id"))?.unwrap_or_default();
    let retired = crate::question::retiring(job, &id);
    let question = !retired && text(&crate::ask::host_path(job, "question"))?.is_some();
    let owner = !retired && text(&crate::ask::host_path(job, "question-needs-owner"))?.is_some();
    if owner || asked || question {
        held.push(Wait::Answer(Question { id, owner }));
    }
    let engine = engine_of(job, &job.turns().unwrap_or_default());
    for mut a in awaits(&text(&job.marker(Marker::Await))?.unwrap_or_default()) {
        a.target = a.target.trim().to_owned();
        if !a.target.is_empty() {
            held.push(Wait::awaited(&a, &engine));
        }
    }
    Ok(held)
}

/// The engine turn N runs on, by its key: the default for one that names
/// none.
fn engine_of(job: &Job, n: &str) -> String {
    read(&job.turn_file(n, TurnFile::Engine))
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| usage::DEFAULT_ENGINE.to_owned())
}

/// What a quota, usage or login limit holds a turn for: GitHub's quota,
/// and for a queued turn its engine's hold, a login that doesn't work
/// ([`Wait::Login`]) or a usage limit ([`Wait::Usage`]).
fn limits(job: &Job, state: &str, facts: Option<&Facts>) -> Vec<Wait> {
    let mut held = Vec::new();
    if let Some(facts) = facts {
        if let Some((_, reset)) = facts.quota_reset {
            held.push(Wait::Quota(reset));
        }
        if state == "queued"
            && let Some(spent) = &facts.spent
        {
            let engine = engine_of(job, &facts.turn);
            held.push(if spent.is_login() {
                Wait::Login(engine)
            } else {
                Wait::Usage(engine, spent.release())
            });
        }
    }
    held
}

/// When turn N ended, in seconds; 0 while it's going. When it wrote its
/// outcome, or when [`Job::mark_ended`] saw it had. A look that finds neither
/// is one in the moment before its `_ended` (now, which that then fixes), or
/// at a turn being started, or one whose `_ended` never ran (the machine went
/// down): its last write is all that's known, and looking again doesn't move
/// it.
pub(crate) fn ended_at(job: &Job, n: &str, state: &str, pending: impl FnOnce() -> bool) -> i64 {
    if matches!(state, "queued" | "running") {
        return 0;
    }
    let first = |files: &[PathBuf]| files.iter().find_map(|p| mtime(p));
    first(&[
        kept(job, n, Kept::Outcome),
        job.turn_marker(n, TurnMarker::Ended),
    ])
    .or_else(|| pending().then(now))
    .or_else(|| first(&[job.turn_file(n, TurnFile::Jsonl), job.prompt(n)]))
    .unwrap_or(0)
}

/// What the stall watchdog's look reads of the latest turn; None before
/// the first.
fn facts(job: &Job, state: &str, awaited: &[Await]) -> Option<Facts> {
    let n = job.turns()?;
    let prompt = job.prompt(&n);
    let opt = |p: PathBuf| filled(&p).then(|| read(&p).unwrap_or_default());
    Some(Facts {
        id: job.id.to_owned(),
        owned: Request::peek(job).is_ok_and(|r| r.owned),
        unstick: unstuck(job),
        stopped: job.turn_marker(&n, TurnMarker::Stopped).exists(),
        end: opt(job.turn_marker(&n, TurnMarker::End)),
        link: Schedule::peek(job)
            .ok()
            .and_then(|s| s.link)
            .filter(|l| !l.is_empty()),
        // A release by the policy starts a queued turn's clock again.
        queued: mtime(&prompt).unwrap_or(0).max(
            read(&crate::policy::path(job, "released"))
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0),
        ),
        slot: if job.retry_pending(&n) {
            0
        } else {
            mtime(&kept(job, &n, Kept::Slot)).unwrap_or(0)
        },
        ended: ended_at(job, &n, state, || job.end_pending()),
        // Its deadline as it stands, to the second (none without a
        // timeout): when it took its slot and its timeout, moved on by
        // any time it waited in line. And what it waits in line for now,
        // if anything.
        deadline: read(&job.turn_marker(&n, TurnMarker::Deadline))
            .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|t| t.parse::<i64>().ok())
            .map_or(0, |t| t / 1_000_000_000),
        wait: opt(job.turn_marker(&n, TurnMarker::Wait)).map(|w| {
            let line = w.lines().next().unwrap_or_default();
            let (since, what) = line.split_once('\t').unwrap_or((line, ""));
            (since.to_owned(), what.to_owned())
        }),
        awaits: awaited
            .iter()
            .map(|a| (a.target.clone(), a.since.clone()))
            .collect(),
        quota_reset: if state == "queued" {
            let since = mtime(&prompt).unwrap_or(0);
            crate::github_quota::admission_reset(job.cfg, job)
                .filter(|reset| *reset > since)
                .map(|reset| (since, reset))
        } else if state == "running" {
            None
        } else {
            crate::github_quota::reset(job, &n)
        },
        // The hold applying to this job's engine (or a global owner pause).
        spent: {
            let run = usage::login::run_of(job.cfg, job.id);
            usage::kept_for(
                job.cfg,
                &usage::login::Run {
                    sandboxed: false,
                    ..run
                },
            )
        },
        turn: n,
        state: state.to_owned(),
    })
}

/// When it ended, as its own record says: whichever is latest between the
/// last terminal change noted in history (a stage other than parked, queued
/// or running) and when its latest turn's end was written down (its outcome,
/// `_ended`'s mark or a stop). None when nothing says.
pub(crate) fn end_recorded(job: &Job) -> Option<i64> {
    let history_end = history(job).last().and_then(|last| {
        let stage = last.to.split(" (").next().unwrap_or_default();
        (!stage.is_empty() && !matches!(stage, "parked" | "queued" | "running")).then_some(last.at)
    });
    let marker_end = job.turns().and_then(|n| {
        [
            kept(job, &n, Kept::Outcome),
            job.turn_marker(&n, TurnMarker::Ended),
            job.turn_marker(&n, TurnMarker::Stopped),
        ]
        .iter()
        .filter_map(|p| crate::mtime_nanos(p))
        .max()
        .map(|t| t.div_euclid(1_000_000_000))
    });
    [history_end, marker_end].into_iter().flatten().max()
}

/// The history's file, on the host's side of the job.
fn history_path(job: &Job) -> PathBuf {
    crate::ask::host_path(job, "history")
}

/// The changes noted, oldest first. A line that isn't one is left out:
/// the history is a log, and says nothing of where the job stands.
fn history(job: &Job) -> Vec<Change> {
    read(&history_path(job))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.splitn(4, '\t');
            Some(Change {
                at: f.next()?.parse().ok()?,
                from: f.next()?.to_owned(),
                to: f.next()?.to_owned(),
                why: f.next()?.to_owned(),
            })
        })
        .collect()
}

/// Notes the job's record in its history when its stage or waits differ
/// from the last change noted, with why (the command or step that ran).
/// Called at the end of each proj command that changes a job, and in a
/// turn's start and end paths. A job with no folder has nothing to note.
pub fn note(job: &Job, why: &str) -> Result<(), String> {
    if !job.dir.is_dir() {
        return Ok(());
    }
    let path = history_path(job);
    let failed = |e: io::Error| format!("{}: {e}", path.display());
    crate::ask::ensure(job)?;
    let mut f = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)
        .map_err(failed)?;
    // Two notes at once append one change, not two.
    f.lock().map_err(failed)?;
    // Derived under the lock, so a note that waited for another's can't
    // append a state from before it.
    // A job's own files say part of it (its outcome): one line, tabs out.
    let to = derive(job).summary().replace(['\t', '\n', '\r'], " ");
    let from = fs::read_to_string(&path)
        .map_err(failed)?
        .lines()
        .last()
        .and_then(|l| l.split('\t').nth(2))
        .unwrap_or("")
        .to_owned();
    if from == to {
        return Ok(());
    }
    let why = why.replace(['\t', '\n'], " ");
    writeln!(f, "{}\t{from}\t{to}\t{why}", now()).map_err(failed)
}

/// [`note`], told on stderr when it fails: the history is a log, and a
/// command that changed a job has done so whether it's noted or not.
pub fn noted(job: &Job, why: &str) {
    if let Err(e) = note(job, why) {
        eprintln!("proj: {}'s history: {e}", job.id);
    }
}
