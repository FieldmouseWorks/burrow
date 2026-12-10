//! What a job waits on, and what ends it (docs/CANON.md, "proj's design",
//! 2). [`Wait`] is closed: one variant per thing that can end a wait, and
//! every path that parks, awaits or queues work names one. A park takes
//! one ([`crate::policy::mark`]), an await line is one written out
//! ([`Wait::await_line`]), and a job's record reads each back
//! ([`crate::record`]), so a wait that can't say what ends it can't be
//! made.
//!
//! Nothing fires a release. [`Wait::ended`] is a condition over [`Facts`]
//! the machine can read, so whichever look comes next (the policy's pass,
//! the watcher's) releases a wait whose condition holds, whatever woke it,
//! and a lost message never strands one. A fact a look didn't read is one
//! that doesn't hold: an unknown never ends a wait.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod covers_tests;
mod facts;
#[cfg(test)]
pub(crate) mod look_tests;
#[cfg(test)]
mod tests;

/// A kind of slot a turn waits for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    /// One of the line's turn slots (`maxJobs`).
    Turn,
    /// The one slot past them for a job run --unstick.
    Unstick,
    /// Its pool's slot, for a committed transfer to resume in.
    Transfer,
    /// The inbox's admission, counted under the lock an inbox pass holds.
    Inbox,
    /// One of the drain's `drainJobs`.
    Drain,
    /// One of the inbox's `atOnce` sorting slots.
    Sorting,
    /// What a running turn's command waits in line for (a machine-wide
    /// lock, heavy work), as it says it.
    Heavy(String),
}

/// What in the settings denies a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Rule {
    /// The pipeline's level is below the job's layer.
    Level,
    /// Its repository is paused.
    Paused,
    /// Its repository isn't allowed the job's automated work.
    Allowed,
    /// What would say (the job's admission, or the settings) can't be read:
    /// denied until it can.
    Unreadable,
}

/// A question a job asked: the answer that ends its wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// Its id, as the job's question-id says; empty for one from before ids.
    pub id: String,
    /// Only the owner's reply ends it: a one-way question past its deadline.
    pub owner: bool,
}

/// What a job waits on: one variant per thing that can end a wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Wait {
    /// A slot of this kind is free and the job is picked.
    Slot(Kind),
    /// That job's record is closed.
    Job(String),
    /// The engine's meter allows a turn: its hold, till then, is over.
    Usage(String, i64),
    /// GitHub's quota has reset, at this time or after.
    Quota(i64),
    /// The PR or issue no longer looks as it was seen.
    Changed(String, String),
    /// The question has an answer, the owner's or its default.
    Answer(Question),
    /// The plan step before it merged or was dropped.
    Plan(String),
    /// The settings no longer deny the job.
    Policy(Rule),
    /// The engine's login works again.
    Login(String),
    /// A record from before this type that names no wait: nothing ends it,
    /// and it's overdue at once, so the stall watchdog has it rather than
    /// it being kept quietly.
    Orphan,
}

/// What a look read of the machine, for [`Wait::ended`] and
/// [`Wait::overdue_at`]. Built by a look ([`Facts::local`], and the
/// watcher's GitHub reads), or by hand in a test: what isn't in it doesn't
/// hold.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// Now, in seconds.
    pub now: i64,
    /// The line's stall limit, in seconds (`stallAfterMinutes`).
    pub stall: i64,
    /// How long an await waits on a change, in seconds (`awaitHours`).
    pub await_for: i64,
    /// The kinds of slot with room for the job now.
    pub free: BTreeSet<Kind>,
    /// The jobs whose records are closed.
    pub closed: BTreeSet<String>,
    /// When jobs and plan steps are overdue, as their records say.
    pub overdue: BTreeMap<String, i64>,
    /// Each engine whose meter was read: when its hold ends (0 for none).
    /// An engine not here is read by its wait's own time.
    pub meters: BTreeMap<String, i64>,
    /// When the GitHub quota refusal standing for the job ends, if one does.
    pub quota: Option<i64>,
    /// What each PR or issue looks like now, as `proj await` fingerprints
    /// it.
    pub seen: BTreeMap<String, String>,
    /// The questions answered.
    pub answered: BTreeSet<String>,
    /// Each question's deadline: when its default answers it.
    pub deadlines: BTreeMap<String, i64>,
    /// The plan steps that merged or were dropped.
    pub landed: BTreeSet<String>,
    /// When proj-watch first found news on the job's await, GitHub's or
    /// another job's, that its next turn couldn't start with
    /// ([`crate::record::await_news`]): the job as a whole released then,
    /// since any one of its awaits ending resumes it.
    pub news: Option<i64>,
    /// What the settings say of the job now.
    pub settings: Settings,
    /// The engines whose login works.
    pub logged_in: BTreeSet<String>,
}

/// What the settings say of a job.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Settings {
    /// Not read: no policy wait ends on it.
    #[default]
    Unread,
    /// They let it run.
    Allow,
    /// They deny it, by this rule.
    Deny(Rule),
}

/// Whether two fingerprints, as `proj await` writes them, differ: both
/// read, and not the same. One that can't be read (a baseline GitHub
/// didn't give) says nothing changed.
fn differs(now: &str, was: &str) -> bool {
    let read = |s: &str| {
        serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .filter(serde_json::Value::is_object)
    };
    matches!((read(now), read(was)), (Some(a), Some(b)) if a != b)
}

impl Wait {
    /// Whether what ends it holds, as `facts` say.
    pub fn ended(&self, facts: &Facts) -> bool {
        let f = facts;
        match self {
            Wait::Slot(kind) => f.free.contains(kind),
            Wait::Job(id) => f.closed.contains(id),
            Wait::Usage(engine, until) => f.now >= f.meters.get(engine).copied().unwrap_or(*until),
            Wait::Quota(until) => f.now >= *until && f.quota.is_none_or(|t| f.now >= t),
            Wait::Changed(target, seen) => f.seen.get(target).is_some_and(|now| differs(now, seen)),
            Wait::Answer(q) => {
                f.answered.contains(&q.id)
                    || !q.owner && f.deadlines.get(&q.id).is_some_and(|due| f.now >= *due)
            }
            Wait::Plan(step) => f.landed.contains(step),
            Wait::Policy(_) => f.settings == Settings::Allow,
            Wait::Login(engine) => f.logged_in.contains(engine),
            Wait::Orphan => false,
        }
    }

    /// When it's a stall, waited on since `since`: none for a policy, a
    /// person's pause, which is shown as one. A job's or a plan step's is
    /// that one's own, when its record says.
    pub fn overdue_at(&self, since: i64, facts: &Facts) -> Option<i64> {
        let f = facts;
        match self {
            Wait::Slot(_) | Wait::Login(_) => Some(since + f.stall),
            Wait::Job(id) => f.overdue.get(id).copied(),
            Wait::Plan(step) => f.overdue.get(step).copied(),
            Wait::Usage(_, until) | Wait::Quota(until) => Some(*until),
            Wait::Changed(..) => Some(since + f.await_for),
            Wait::Answer(q) => f.deadlines.get(&q.id).copied(),
            Wait::Policy(_) => None,
            Wait::Orphan => Some(since),
        }
    }

    /// When a look should come back to it without an event: the time it
    /// waits for, for one that ends on the clock.
    pub fn wake_at(&self) -> Option<i64> {
        match self {
            Wait::Usage(_, until) | Wait::Quota(until) => Some(*until),
            _ => None,
        }
    }

    /// Whether a park may hold it: the policy's pass reads what ends it. A
    /// PR's change, or a plan step's landing, is GitHub's to say, and the
    /// watcher's, so it's awaited instead; the line's own slots (a turn's,
    /// an unstick's, a transfer's, a heavy command's) are let go by the one
    /// holding them, to the one waiting in line, never to a park.
    pub fn parks(&self) -> bool {
        !matches!(
            self,
            Wait::Changed(..)
                | Wait::Plan(_)
                | Wait::Slot(Kind::Turn | Kind::Unstick | Kind::Transfer | Kind::Heavy(_))
        )
    }

    /// The line `proj lifecycle` prints for it, if it prints one.
    pub fn line(&self) -> Option<String> {
        Some(match self {
            Wait::Slot(Kind::Transfer) => "retry".into(),
            Wait::Answer(q) if q.owner => "owner".into(),
            Wait::Answer(_) => "ask".into(),
            Wait::Changed(target, _) => format!("await {target}"),
            Wait::Quota(until) => format!("quota GitHub {until}"),
            Wait::Usage(engine, until) => format!("usage {engine} {until}"),
            Wait::Job(id) => format!("job {id}"),
            Wait::Plan(step) => format!("plan {step}"),
            Wait::Login(engine) => format!("login {engine}"),
            Wait::Slot(_) | Wait::Policy(_) | Wait::Orphan => return None,
        })
    }

    /// Whether a turn holds it open, as against a park or a place in line:
    /// a transfer, a question, an await or a limit it waits out. proj stop
    /// clears all of them.
    pub fn held(&self) -> bool {
        !matches!(
            self,
            Wait::Policy(_)
                | Wait::Orphan
                | Wait::Slot(
                    Kind::Turn
                        | Kind::Unstick
                        | Kind::Inbox
                        | Kind::Drain
                        | Kind::Sorting
                        | Kind::Heavy(_)
                )
        )
    }

    /// What it is, in a word or two: its lifecycle line, or a name for one
    /// that prints none.
    pub fn label(&self) -> String {
        self.line().unwrap_or_else(|| match self {
            Wait::Slot(Kind::Heavy(what)) => format!("line {what}"),
            Wait::Policy(_) => "policy".into(),
            Wait::Orphan => "orphan".into(),
            _ => "slot".into(),
        })
    }

    /// What it waits for, as a park says it (`proj status`, the snapshot's
    /// `parkedFor`): the words an older proj kept, for the waits it had.
    pub fn says(&self) -> String {
        match self {
            Wait::Slot(Kind::Turn) => "a turn slot".into(),
            Wait::Slot(Kind::Unstick) => "the --unstick slot".into(),
            Wait::Slot(Kind::Transfer) => "its transfer's slot".into(),
            Wait::Slot(Kind::Inbox) => "the inbox pass".into(),
            Wait::Slot(Kind::Drain) => "a drain slot".into(),
            Wait::Slot(Kind::Sorting) => "a sorting slot".into(),
            Wait::Slot(Kind::Heavy(what)) => what.clone(),
            Wait::Job(id) => format!("job {id} to end"),
            Wait::Usage(engine, _) => format!("{engine}'s usage to come back"),
            Wait::Quota(_) => "GitHub's quota to reset".into(),
            Wait::Changed(target, _) => format!("a change to {target}"),
            Wait::Answer(q) if q.owner => "the owner's answer to its question".into(),
            Wait::Answer(_) => "an answer to its question".into(),
            Wait::Plan(step) => format!("{step} to land"),
            Wait::Policy(Rule::Allowed) => DENIED.into(),
            Wait::Policy(Rule::Paused) => "its repository's pause to lift".into(),
            Wait::Policy(Rule::Level) => "the pipeline's level to reach its layer".into(),
            Wait::Policy(Rule::Unreadable) => "the settings to be read".into(),
            Wait::Login(engine) => format!("{engine}'s login to work"),
            Wait::Orphan => "nothing it names".into(),
        }
    }

    /// What ends it, in words.
    pub fn ends(&self) -> String {
        let when = crate::usage::when;
        match self {
            Wait::Slot(Kind::Heavy(what)) => format!("its command's turn at {what}"),
            Wait::Slot(Kind::Transfer) => "the transfer resuming it, or being cancelled".into(),
            Wait::Slot(Kind::Inbox) => "the inbox's lock coming free with room for it".into(),
            Wait::Slot(Kind::Turn) => "a slot coming free and its turn being picked for it".into(),
            Wait::Slot(_) => format!(
                "{} coming free and its turn being picked for it",
                self.says()
            ),
            Wait::Job(id) => format!("job {id}'s record closing"),
            Wait::Usage(engine, until) => format!("{engine}'s usage resetting at {}", when(*until)),
            Wait::Quota(until) => format!("GitHub's quota resetting at {}", when(*until)),
            Wait::Changed(target, _) => format!("a change to {target} (proj-watch resumes it)"),
            Wait::Answer(q) if q.owner => "the owner's reply to its one-way question".into(),
            Wait::Answer(_) => "a reply to its question, or the question's deadline".into(),
            Wait::Plan(step) => format!("{step} landing, or being dropped from its list"),
            Wait::Policy(_) => {
                format!("the settings letting it run (it waits for {})", self.says())
            }
            Wait::Login(engine) => format!("{engine}'s login working again"),
            Wait::Orphan => "nothing: it names no wait, so the stall watchdog has it".into(),
        }
    }

    /// A park's words from before waits were typed, read back: what an
    /// older proj said for the wait it had, and an orphan for anything else.
    pub(crate) fn said(words: Option<&str>) -> Wait {
        match words {
            Some(DENIED) => Wait::Policy(Rule::Allowed),
            Some("the inbox pass") => Wait::Slot(Kind::Inbox),
            Some("a drain slot") => Wait::Slot(Kind::Drain),
            Some("a sorting slot") => Wait::Slot(Kind::Sorting),
            _ => Wait::Orphan,
        }
    }

    /// The await line that holds it, since `since`, for the waits a turn
    /// awaits: a change, GitHub's quota, a usage limit, a job or a plan
    /// step. None for one an await can't hold.
    pub fn await_line(&self, since: i64) -> Option<String> {
        let (target, was) = match self {
            Wait::Changed(target, seen) => (target.clone(), seen.clone()),
            Wait::Quota(until) => (crate::github_quota::LIMIT.into(), until.to_string()),
            Wait::Usage(_, until) => (crate::job::USAGE_LIMIT.into(), until.to_string()),
            Wait::Job(id) => (format!("{JOB}{id}"), String::new()),
            Wait::Plan(step) => (format!("{PLAN}{step}"), String::new()),
            _ => return None,
        };
        Some(format!("{target}\t{since}\t{was}\n"))
    }

    /// The wait an await line holds, for a turn on `engine`.
    pub fn awaited(a: &crate::job::Await, engine: &str) -> Wait {
        let at = || a.was.parse::<i64>().unwrap_or(0);
        if a.target == crate::github_quota::LIMIT {
            Wait::Quota(at())
        } else if a.target == crate::job::USAGE_LIMIT {
            Wait::Usage(engine.to_owned(), at())
        } else if let Some(id) = a.target.strip_prefix(JOB) {
            Wait::Job(id.to_owned())
        } else if let Some(step) = a.target.strip_prefix(PLAN) {
            Wait::Plan(step.to_owned())
        } else {
            Wait::Changed(a.target.clone(), a.was.clone())
        }
    }
}

/// The words a policy park said before waits were typed, which an older
/// proj still reads.
pub(crate) const DENIED: &str = "its repository to be allowed";
/// The await targets of a wait on a job, and on a plan step.
const JOB: &str = "job:";
const PLAN: &str = "plan:";
