//! What each job waits on, for the stall watchdog: [`job_wait`] says what one
//! job's turn waits on and by when (the record's own reading of a turn,
//! [`crate::record::derive`]), [`project`] makes the watchdog's entry from
//! the record and what ends each of its waits, [`rewatch`] tells the
//! watchdog, and [`waiting`] reads what a running turn waits in line for.
//!
//! Watched: a turn waiting in line, for a slot or inside its run (its clock
//! stands still meanwhile), for stallAfterMinutes, and while the machine is
//! out of usage, for that long after it resets; one running, until its
//! deadline and GRACE (proj stops it before then); one that ended without
//! saying what comes next even when asked again, at once, since nothing resumes
//! it; one that ended in a failure, for RESUME_GRACE from its end, since
//! proj-inbox resumes an issue's job seconds later when a reply waits; one
//! awaiting GitHub, for awaitHours and GRACE (proj-watch resumes it by then,
//! told nothing changed). Not watched:
//! a turn that asks a person (their reply resumes it) or is done, one proj
//! stop ended, and any ended turn of an --owned job.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use burrow_watchdog::watch::{Entry, Item, Waiting, entry};
use serde_json::{Value, json};

use crate::config::Config;
use crate::job::Job;
use crate::record::Stage;
use crate::slot::successor;
use crate::wait::{Kind, Wait};
use crate::{GRACE, RESUME_GRACE, mtime, now, swap, usage};

/// What [`job_wait`] reads of a job's latest turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub id: String,
    pub turn: String,
    /// What `proj state` says of it.
    pub state: String,
    /// Its starter acts on each turn's end itself (proj run --owned).
    pub owned: bool,
    /// It's the job that takes the stuck issue (proj run --unstick).
    pub unstick: bool,
    /// proj stop ended it.
    pub stopped: bool,
    /// A budget cap stopped it (`budget-cap` persisted/unreadable or capped outcome).
    pub capped: bool,
    /// How it said it ends: await, ask, done, or undeclared when it wouldn't.
    pub end: Option<String>,
    /// What the job is about.
    pub link: Option<String>,
    /// When it was started, took its slot and ended ([`Job::facts`]; 0 while
    /// it's queued or running), in seconds.
    pub queued: i64,
    pub slot: i64,
    pub ended: i64,
    /// When a running turn's timeout is up as it stands, in seconds; 0 for
    /// none.
    pub deadline: i64,
    /// What a running turn's command waits in line for, and since when, as
    /// its N.wait has them ([`waiting`]'s).
    pub wait: Option<(String, String)>,
    /// Each PR or issue it awaits, and since when, as its await has them.
    pub awaits: Vec<(String, String)>,
    /// The machine out of Claude usage, if it is (usage.rs).
    pub spent: Option<usage::Spent>,
    /// A GitHub API refusal waits independently of either engine.
    pub quota_reset: Option<(i64, i64)>,
}

/// One job's wait in the watchdog's form, or None when there's nothing to
/// watch.
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
pub fn job_wait(cfg: &Config, f: &Facts) -> Option<Item> {
    if f.state == "parked" {
        return None;
    }
    let stall = cfg.stall_queued();
    let turn = &f.turn;
    let capped = f.capped || crate::budget::is_capped_outcome(&f.state);
    let mut kick = None;
    let (since, due, phase) = match f.state.as_str() {
        _ if !matches!(f.state.as_str(), "queued" | "running")
            && !f.stopped
            && !capped
            && let Some((since, reset)) = f.quota_reset =>
        {
            kick = Some(crate::watch::kick_for(crate::github_quota::LIMIT));
            (since, reset + GRACE, "waiting for GitHub quota reset; proj-watch registers saved waits and resumes work then".to_owned())
        }
        "queued" if let Some((since, reset)) = f.quota_reset => (
            since,
            (reset + stall)
                .max(f.queued + stall)
                .max(f.spent.as_ref().map_or(0, |s| s.release() + stall)),
            if reset > now() {
                format!(
                    "turn {turn} is waiting for GitHub quota reset at {}",
                    crate::usage::when(reset)
                )
            } else {
                format!(
                    "turn {turn} is waiting for a slot after GitHub quota reset at {}",
                    crate::usage::when(reset)
                )
            },
        ),
        // Out of usage, no turn takes a slot till it's back (usage.rs): each
        // has stallAfterMinutes from then, its reset or the sooner end the
        // record has, which stays a while after.
        "queued" if let Some(spent) = &f.spent => (
            f.queued,
            (f.queued + stall).max(spent.release() + stall),
            if spent.back.is_none() {
                format!("turn {turn} is waiting in line: {}", usage::line(spent))
            } else {
                format!(
                    "turn {turn} is waiting in line for a slot, which usage was out for till {}",
                    usage::when(spent.release())
                )
            },
        ),
        "queued" => (
            f.queued,
            f.queued + stall,
            if f.unstick {
                format!(
                    "turn {turn} is waiting for the --unstick slot, which another --unstick turn holds"
                )
            } else {
                format!("turn {turn} is waiting in line for a slot")
            },
        ),
        "running" => match &f.wait {
            Some((waited, what)) => {
                let since = seconds(waited)?;
                (
                    since,
                    since + stall,
                    format!("turn {turn} is running, and waiting in line: {what}"),
                )
            }
            None if f.deadline > 0 => (
                f.slot,
                f.deadline + GRACE,
                format!("turn {turn} is running"),
            ),
            None => return None,
        },
        state => {
            if f.stopped || f.owned || capped {
                return None;
            }
            if state != "done" {
                (
                    f.ended,
                    f.ended + RESUME_GRACE,
                    format!("turn {turn} ended ({state}), and nothing resumed it"),
                )
            } else {
                match f.end.as_deref() {
                    Some("undeclared") => (
                        f.ended,
                        f.ended,
                        format!(
                            "turn {turn} ended without saying what comes next (proj await, ask or done), even when asked again, so nothing resumes it"
                        ),
                    ),
                    Some("await") => {
                        // The longest wait sets the deadline, and its repo's
                        // proj-watch is what's kicked first.
                        let awaits: Vec<(&str, i64)> = f
                            .awaits
                            .iter()
                            .filter_map(|(t, at)| Some((t.as_str(), seconds(at)?)))
                            .collect();
                        let (first, at) = awaits
                            .iter()
                            .copied()
                            .reduce(|a, b| if b.1 < a.1 { b } else { a })?;
                        let targets: Vec<&str> = awaits.iter().map(|(t, _)| *t).collect();
                        kick = Some(crate::watch::kick_for(first));
                        let hours = cfg.await_hours;
                        (
                            at,
                            at + hours as i64 * 3600 + GRACE,
                            format!(
                                "waiting on GitHub (proj await) for {}; proj-watch resumes it once one changes, or after {hours}h",
                                targets.join(", ")
                            ),
                        )
                    }
                    _ => return None,
                }
            }
        }
    };
    if since < 0 || due < 0 {
        return None;
    }
    Some(Item {
        repo: None,
        what: format!("proj job {}", f.id),
        phase,
        since: since as f64,
        due: due as f64,
        link: f.link.clone().filter(|l| !l.is_empty()),
        kick,
        // Waiting for a slot: another job would only join the line.
        line: f.state == "queued",
        // The stuck issue's own: its stall goes to the owner, since that
        // issue would only hand it to itself.
        unstick: f.unstick,
        // A turn in line is `line`'s: none waits on a job of its own.
        claude: false,
        refresh: false,
    })
}

/// Whole seconds, written as digits alone.
fn seconds(s: &str) -> Option<i64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// A running turn's wait in line, from its wait dir (each turn's
/// PROJ_WAIT_DIR): a command that waits in line for something shared, a
/// machine-wide lock, creates a file there, writes one line saying what it
/// waits for, and holds an exclusive flock(2) on the file while it waits,
/// removing it once it has its turn. The oldest one still held: when it was
/// written, and its line, at most 200 characters; None for none. A file
/// nobody holds is a waiter's that died mid-wait (or left it behind), so it
/// never stands for one: removed, once it's past the ten seconds a waiter
/// has to lock the file it just made. One that holds its file and never gets
/// its turn is the stall watchdog's ([`job_wait`]).
pub fn waiting(dir: &Path) -> Option<(i64, String)> {
    let now = now();
    let mut names: Vec<_> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    names.sort();
    let mut best: Option<(i64, &Path)> = None;
    for f in &names {
        if !f.is_file() {
            continue;
        }
        let Some(t) = mtime(f) else { continue };
        let held = match File::open(f).map(|file| file.try_lock()) {
            Ok(Ok(())) => false,
            Ok(Err(TryLockError::WouldBlock)) | Ok(Err(TryLockError::Error(_))) | Err(_) => true,
        };
        if !held {
            if now - t >= 10 {
                let _ = fs::remove_file(f);
            }
        } else if best.is_none_or(|(since, _)| t < since) {
            best = Some((t, f));
        }
    }
    let (since, f) = best?;
    let text = fs::read(f).unwrap_or_default();
    let line = text.split(|&b| b == b'\n').next().unwrap_or_default();
    let what: String = String::from_utf8_lossy(line)
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    Some((
        since,
        if what.is_empty() {
            "something".into()
        } else {
            what
        },
    ))
}

/// The waits of the jobs named, brought up to date for the stall watchdog:
/// the watch file has each job's entry ([`project`]) while it waits on
/// anything the watchdog watches, and the watchdog reads it. Called after each
/// change to a job (a turn starting, taking its slot, ending, a stop), under
/// one lock, so the last look at a job is the one that stands, and the
/// watchdog is kicked when what it reads changed. A job whose last change
/// never got here (the machine went down mid-turn) keeps the wait it had,
/// whose deadline then catches it; one whose dir is gone has none. Without
/// the watchdog there's no watch file: nothing to do. Never the caller's
/// failure: a turn goes on whether or not the watchdog hears. By the deployed
/// proj's waits, when a turn outlives a switch ([`crate::slot`]). Whether
/// they got there.
pub fn rewatch(cfg: &Config, ids: &[&str]) -> bool {
    if let Some(result) = forward(cfg, "_rewatch", ids) {
        return result;
    }
    // Resetting migration belongs to the deployed configuration too. Never
    // hold this lock across a handoff, including after waiting for the lock.
    let guard = if cfg.waits.is_none() {
        match adoption::lock(cfg) {
            Ok(guard) => Some(guard),
            Err(_) => return false,
        }
    } else {
        None
    };
    if successor(cfg).is_some() {
        drop(guard);
        return rewatch(cfg, ids);
    }
    if publish(cfg, ids).is_err() {
        eprintln!(
            "proj: couldn't update the stall watchdog's waits for {}",
            ids.join(" ")
        );
        return false;
    }
    drop(guard);
    forward(cfg, "_rewatch", ids).unwrap_or(true)
}

// A failed deployed owner is retryable; a retained caller must never fall
// back to changing the current deployment's state with its old config.
fn forward(cfg: &Config, command: &str, ids: &[&str]) -> Option<bool> {
    successor(cfg).map(|d| {
        Command::new(d)
            .arg(command)
            .args(ids)
            .status()
            .is_ok_and(|s| s.success())
    })
}

mod adoption;

/// Refresh every watched, held or live job, including the one-time recovery
/// of legacy denied waits. The deployed proj owns the entire transaction.
pub fn rewatch_all(cfg: &Config) -> bool {
    adoption::rewatch_all(cfg)
}

/// A job with a turn queued or running, or outstanding awaits: work the
/// watchdog must see whether or not it ever heard of the job. Only a job
/// whose unit is up (`up`, the units that are; asked of systemd itself when
/// that couldn't be told), whose turn waits on a retry or which awaits
/// something, including a reset whose await publication was interrupted,
/// has its facts looked at. The existing watchdog contract decides which
/// of those facts describe watchable work, including owned active turns.
/// A parked job is always one: what its park waits on is watched, or held
/// while that's a person's pause, and an orphan's is overdue at once.
fn live(cfg: &Config, id: &str, up: Option<&std::collections::HashSet<String>>) -> bool {
    let job = Job::new(cfg, id);
    if crate::policy::parked(&job) {
        return true;
    }
    let unit = job.unit();
    let maybe = up.map_or_else(
        || crate::systemd::active(cfg, &unit),
        |up| up.contains(&unit),
    ) || may_wait(&job);
    maybe
        && job
            .facts()
            .is_some_and(|f| !f.stopped && job_wait(cfg, &f).is_some())
}

/// Whether a job may have a wait with no unit up: it awaits something, or
/// its turn waits on a retry or a GitHub quota reset. The live jobs' index
/// keeps every such job (crate::live), and [`rewatch_all`] looks for it there.
pub(crate) fn may_wait(job: &Job) -> bool {
    !crate::budget::is_capped_record(job)
        && (crate::record::awaiting(job)
            || job.turns().is_some_and(|n| {
                job.retry_pending(&n) || crate::github_quota::reset(job, &n).is_some()
            }))
}

/// [`rewatch`] in the background, never waited for: the watchdog's lock, or
/// a slow kick, holds up nothing.
pub fn rewatch_later(cfg: &Config, id: &str) {
    let (cfg, id) = (cfg.clone(), id.to_owned());
    std::thread::spawn(move || rewatch(&cfg, &[&id]));
}

/// Adoption's state (`.adopted`, `.adopting`: [`adoption`]) and
/// [`PUBLISHED`], in the folder that also kept a mark for each job the
/// policy held from the watchdog before a paused job was an entry of the
/// watch file. Such a mark, and a `.waits/ID` a proj from before the one
/// projection kept for each job, is folded into the watch file by the next
/// publication and removed.
const HELD: &str = ".waits-held";
const LEGACY: &str = ".waits";
/// In [`HELD`]: written once the first publication since the watchdog was
/// enabled ([`publish`]) has put the watch file in place, and taken away
/// when it's disabled ([`adoption::reset`]). A watch file that isn't there
/// with it is lost; without it, none was written yet.
const PUBLISHED: &str = ".published";

/// The jobs the watch file names, paused or not, and any a proj from
/// before kept a file of its own for that no publication has folded in
/// yet: what prune counts as the watchdog's, keeping every job when this
/// can't say. An error when one that would say can't be read, or the one
/// configured isn't there.
pub(crate) fn watched(cfg: &Config) -> io::Result<BTreeSet<String>> {
    let mut ids = legacy(cfg)?;
    if let Some(file) = &cfg.waits {
        ids.extend(written(file)?.into_keys());
    }
    Ok(ids)
}

/// The jobs a pass looks at again for what the watchdog has (the live
/// index, a full rewatch): [`watched`], or every job there is when the
/// watch file is to be rebuilt ([`rebuilt`]), so the pass goes on to
/// [`publish`], which rebuilds it, rather than stopping at it. When none
/// was written yet, what a proj from before kept. Any other error stops it.
pub(crate) fn to_look_at(cfg: &Config) -> io::Result<BTreeSet<String>> {
    match watched(cfg) {
        Err(e) if rebuilt(cfg, &e)? => {
            eprintln!("proj: {e}; every job is looked at until it's rebuilt");
            let mut ids = legacy(cfg)?;
            ids.extend(crate::watch::job_ids(cfg)?);
            Ok(ids)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => legacy(cfg),
        read => read,
    }
}

/// Whether the watch file, reading it having failed with `e`, is to be
/// rebuilt from every job: it isn't one, or it isn't there though one was
/// written ([`PUBLISHED`]), so the jobs folded into it are in no other
/// file. One none has written yet has nothing to lose: the full rewatch
/// that comes with the watchdog finds what's live.
fn rebuilt(cfg: &Config, e: &io::Error) -> io::Result<bool> {
    match e.kind() {
        io::ErrorKind::InvalidData => Ok(true),
        io::ErrorKind::NotFound => cfg.jobs.join(HELD).join(PUBLISHED).try_exists(),
        _ => Ok(false),
    }
}

/// The watch file's items by job, as written. An error when it can't be
/// read, isn't there, or isn't what proj writes (an object whose `items`
/// is one): such a file is never taken for one that watches nothing, as a
/// job folded into it is in no other.
fn written(file: &Path) -> io::Result<BTreeMap<String, Value>> {
    let bytes =
        fs::read(file).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", file.display())))?;
    let bad = |why: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {why}", file.display()),
        )
    };
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))?;
    match v.get("items") {
        Some(Value::Object(items)) => Ok(items.clone().into_iter().collect()),
        _ => Err(bad("not a watch file: no items object".into())),
    }
}

/// Job `id`'s entry in the watch file, as the watchdog reads it.
#[cfg(test)]
pub(crate) fn entry_of(cfg: &Config, id: &str) -> Option<Entry> {
    let (_, mut all) = burrow_watchdog::watch::entries(cfg.waits.as_ref()?)?;
    all.remove(id)
}

/// Whether the watchdog watches job `id`: an entry, not paused.
#[cfg(test)]
pub(crate) fn is_watched(cfg: &Config, id: &str) -> bool {
    entry_of(cfg, id).is_some_and(|e| e.waiting.paused.is_none())
}

/// Whether the watch file shows job `id` paused: the policy keeps it.
#[cfg(test)]
pub(crate) fn is_paused(cfg: &Config, id: &str) -> bool {
    entry_of(cfg, id).is_some_and(|e| e.waiting.paused.is_some())
}

/// The jobs a proj from before the one projection kept a file of its own
/// for: `.waits/ID`, or a hold mark in `.waits-held/`.
fn legacy(cfg: &Config) -> io::Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for d in [LEGACY, HELD] {
        match fs::read_dir(cfg.jobs.join(d)) {
            Ok(entries) => {
                for e in entries {
                    let name = e?.file_name().to_string_lossy().into_owned();
                    if !name.starts_with('.') && !name.ends_with(".new") {
                        ids.insert(name);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(ids)
}

/// The jobs of `ids` brought up to date in the watch file, under one lock,
/// and with them each job whose wait names one of them (what happened to
/// a job is what releases a wait on it) and any a proj from before kept a
/// file of its own for; one whose folder is gone dropped. A watch file that
/// isn't one, or was written and isn't there, is rebuilt from every job.
/// The watchdog is kicked when what it reads changed.
fn publish(cfg: &Config, ids: &[&str]) -> io::Result<()> {
    let Some(file) = &cfg.waits else {
        // Nothing is held for a watchdog that isn't there, so the stretch
        // that follows has its jobs found again.
        return adoption::reset(cfg);
    };
    let _lock = crate::held::Held::lock(
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(cfg.jobs.join(".waits.lock"))?,
    )?;
    // One lost or that isn't a watch file is rebuilt from every job, never
    // taken for one that watches nothing: what it had would be lost.
    let (was, rebuild) = match written(file) {
        Ok(was) => (was, false),
        Err(e) if rebuilt(cfg, &e)? => (BTreeMap::new(), true),
        // None written yet: nothing in it to lose.
        Err(e) if e.kind() == io::ErrorKind::NotFound => (BTreeMap::new(), false),
        Err(e) => return Err(e),
    };
    let legacy = legacy(cfg)?;
    let mut todo: BTreeSet<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    todo.extend(legacy.iter().cloned());
    if rebuild {
        todo.extend(crate::watch::job_ids(cfg)?);
    }
    let named: BTreeSet<String> = todo.iter().map(|id| format!("job:{id}")).collect();
    todo.extend(
        was.iter()
            .filter(|(_, v)| {
                v.get("wait_on")
                    .and_then(Value::as_array)
                    .is_some_and(|on| {
                        on.iter()
                            .any(|r| r.as_str().is_some_and(|r| named.contains(r)))
                    })
            })
            .map(|(id, _)| id.clone()),
    );
    let mut items = was.clone();
    for id in &todo {
        let job = Job::new(cfg, id);
        let last = was.get(id).and_then(entry);
        match project(cfg, &job, last.as_ref()) {
            Some(e) => items.insert(id.clone(), e.json()),
            None => items.remove(id),
        };
    }
    items.retain(|id, _| cfg.jobs.join(id).is_dir());
    let text = serde_json::to_string_pretty(&json!({"at": now(), "items": items}))?;
    swap(file, &format!("{text}\n"))?;
    // Once it's in place: one lost from here on is rebuilt rather than read
    // as none written yet. One never swapped in had nothing in it to lose,
    // as what a proj from before kept goes only after.
    let published = cfg.jobs.join(HELD).join(PUBLISHED);
    if !published.try_exists()? {
        fs::create_dir_all(cfg.jobs.join(HELD))?;
        fs::write(&published, "")?;
    }
    // Folded in now: what a proj from before kept for each job goes.
    match fs::remove_dir_all(cfg.jobs.join(LEGACY)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => (),
    }
    for id in &legacy {
        match fs::remove_file(cfg.jobs.join(HELD).join(id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => (),
        }
    }
    if items != was && !cfg.kick.is_empty() {
        let url = format!("{}/watchdog", cfg.kick);
        if burrow_events::kick::kick(&url, Duration::from_secs(5)).is_err() {
            eprintln!("proj: couldn't kick watchdog");
        }
    }
    Ok(())
}

/// One job's entry for the stall watchdog, from its record
/// ([`crate::record::derive`]: what it waits on, since when, when that's
/// overdue and what comes next) and what ends each of its waits, as the
/// machine says now ([`Wait::ended`]). None when it waits on nothing the
/// watchdog watches. A wait on the owner's pause (the policy denying it)
/// is an entry that says so, shown and never a stall. `was` is its last
/// entry, whose release time stands for a release the record can't date.
pub(crate) fn project(cfg: &Config, job: &Job, was: Option<&Entry>) -> Option<Entry> {
    if !job.dir.is_dir() {
        return None;
    }
    let record = crate::record::derive(job);
    let parked = record.stage == Stage::Parked;
    let local = crate::wait::Facts::local(cfg, job, &record.wait.iter().collect::<Vec<_>>());
    // The turn's own wait, as the record reads it: its kick, and whether a
    // denied job has anything the watchdog would watch.
    let turn = record
        .facts
        .as_ref()
        .filter(|_| !parked)
        .and_then(|f| job_wait(cfg, f));
    let pause = if parked {
        record
            .wait
            .first()
            .filter(|w| matches!(w, Wait::Policy(_)) && !w.ended(&local))
            .cloned()
    } else {
        turn.as_ref()
            .and_then(|_| crate::policy::denial(job))
            .map(Wait::Policy)
    };
    let phase = match record.wait.first() {
        Some(w) if parked => format!("parked, waiting for {}: {}", w.says(), record.next),
        _ => record.next.clone(),
    };
    let item = |due: f64| Item {
        repo: crate::policy::repository(job),
        what: format!("proj job {}", job.id),
        phase: phase.clone(),
        since: record.since as f64,
        due,
        link: crate::job::Schedule::peek(job)
            .ok()
            .and_then(|s| s.link)
            .filter(|l| !l.is_empty()),
        kick: if parked {
            Some(crate::watch::kick_for(""))
        } else {
            turn.as_ref().and_then(|t| t.kick.clone())
        },
        // Waiting for a slot: another job would only join the line.
        line: record.stage == Stage::Queued
            || parked && matches!(record.wait.first(), Some(Wait::Slot(_))),
        // The stuck issue's own: its stall goes to the owner, since that
        // issue would only hand it to itself.
        unstick: crate::record::unstuck(job),
        claude: false,
        refresh: false,
    };
    let label = || {
        let labels: Vec<String> = record.wait.iter().map(Wait::label).collect();
        (!labels.is_empty()).then(|| labels.join(", "))
    };
    if let Some(pause) = pause {
        return Some(Entry {
            item: item(f64::INFINITY),
            waiting: Waiting {
                wait: Some(pause.label()),
                paused: Some(pause.says()),
                ..Waiting::default()
            },
        });
    }
    // A park is overdue by what it waits on, as the machine says now (a job
    // it waits on, by that job's own deadline); a turn, by the record.
    let due = if parked {
        record
            .wait
            .first()
            .and_then(|w| w.overdue_at(record.since, &local))
    } else {
        record.overdue_at
    };
    // What can end it, any one of them: a park's own wait alone, since
    // what it holds under the park moves it only once the park lets it go.
    let ends = if parked {
        record.wait.get(..1).unwrap_or_default()
    } else {
        &record.wait[..]
    };
    let released = released(cfg, &record, &local, was);
    // Nothing can end it only when nothing of what could can.
    let never = ends
        .iter()
        .map(|w| never(cfg, w))
        .collect::<Option<Vec<_>>>()
        .and_then(|why| why.into_iter().next());
    // With no deadline, what came about or can't is still the rule's to
    // read: a park on a job that ended has its release and nothing else.
    let due = match due {
        Some(t) => t as f64,
        None if released.is_some() || never.is_some() => f64::INFINITY,
        None => return None,
    };
    Some(Entry {
        item: item(due),
        waiting: Waiting {
            wait: label(),
            // Each by what another entry may be, or by its label, which no
            // entry is, so the rule reads it as a way out of any cycle.
            wait_on: ends
                .iter()
                .map(|w| reference(w).unwrap_or_else(|| w.label()))
                .collect(),
            released,
            never,
            paused: None,
        },
    })
}

/// What a wait names that another entry may be, for a cycle: a job, a PR or
/// issue, or a plan step's.
fn reference(w: &Wait) -> Option<String> {
    match w {
        Wait::Job(id) => Some(format!("job:{id}")),
        Wait::Changed(target, _) | Wait::Plan(target) => Some(target.clone()),
        _ => None,
    }
}

/// Why nothing can end a wait, when that's so: one that names nothing, or
/// names a job or a kind of slot this machine doesn't have.
fn never(cfg: &Config, w: &Wait) -> Option<String> {
    let triage = cfg.inbox.as_ref().and_then(|i| i.triage.as_ref());
    match w {
        Wait::Orphan => Some(w.ends()),
        Wait::Job(id) if !Job::new(cfg, id).dir.is_dir() => {
            Some(format!("it waits on job {id}, which doesn't exist"))
        }
        Wait::Slot(Kind::Drain) if triage.is_none_or(|t| t.drain.is_none()) => Some(format!(
            "it waits for {}, and this machine hands nothing on",
            w.says()
        )),
        Wait::Slot(Kind::Sorting | Kind::Inbox) if triage.is_none() => Some(format!(
            "it waits for {}, and this machine's inbox sorts nothing",
            w.says()
        )),
        _ => None,
    }
}

/// When the job was released: when what ends every one of the record's
/// waits came about, or comes about by the clock (a quota's or a usage
/// hold's reset), or, sooner, when proj-watch first found news on an await
/// and couldn't start the next turn with it, since any one of them ending
/// resumes the job. None for a running turn, whose deadline judges it. A
/// park's is its park's wait alone: its release is what moves it, and what
/// it holds under the park (an await) is watched once it's let go.
fn released(
    cfg: &Config,
    record: &crate::record::Record,
    f: &crate::wait::Facts,
    was: Option<&Entry>,
) -> Option<f64> {
    let (waits, news) = match record.stage {
        Stage::Parked => (record.wait.get(..1)?, None),
        // A running turn is moving: its deadline is the stall.
        Stage::Running => return None,
        _ if record.wait.is_empty()
            || record
                .facts
                .as_ref()
                .is_some_and(|f| f.capped || crate::budget::is_capped_outcome(&f.state)) =>
        {
            return None;
        }
        _ => (&record.wait[..], f.news.map(|at| at as f64)),
    };
    match (all_ended(cfg, record, waits, f, was), news) {
        (Some(at), Some(news)) => Some(at.min(news)),
        (at, news) => at.or(news),
    }
}

/// When what ends every one of `waits` came about: None while one holds
/// with nothing to date its end, and for a turn in the line's own slots,
/// whose freeing is the line working, not a release. One the record can't
/// date is dated when a look first saw it, kept from `was` for the same
/// wait.
fn all_ended(
    cfg: &Config,
    record: &crate::record::Record,
    waits: &[Wait],
    f: &crate::wait::Facts,
    was: Option<&Entry>,
) -> Option<f64> {
    if waits.is_empty() {
        return None;
    }
    let (mut at, mut undated) = (0, false);
    for w in waits {
        let dated = match w {
            Wait::Slot(Kind::Turn | Kind::Unstick | Kind::Transfer | Kind::Heavy(_)) => {
                return None;
            }
            Wait::Quota(until) => Some((*until).max(f.quota.unwrap_or(0))),
            Wait::Usage(engine, until) => match f.meters.get(engine) {
                Some(&hold) if hold > 0 => Some(hold),
                _ if *until <= f.now => Some(*until),
                _ if w.ended(f) => None,
                _ => return None,
            },
            Wait::Job(id) if w.ended(f) => crate::record::end_recorded(&Job::new(cfg, id)),
            _ if w.ended(f) => None,
            _ => return None,
        };
        match dated {
            Some(t) => at = at.max(t),
            None => undated = true,
        }
    }
    let mut at = at as f64;
    if undated {
        let seen = was
            .filter(|e| e.item.since == record.since as f64)
            .and_then(|e| e.waiting.released)
            .unwrap_or(f.now as f64);
        at = at.max(seen);
    }
    Some(at)
}

#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod tests;
