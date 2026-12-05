//! What each job waits on, for the stall watchdog: [`job_wait`] says what one
//! job's is, [`rewatch`] tells the watchdog, and [`waiting`] reads what a
//! running turn waits in line for.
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

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use burrow_watchdog::watch::Item;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::job::Job;
use crate::slot::successor;
use crate::wait::Wait;
use crate::{GRACE, RESUME_GRACE, mtime, now, read, swap, usage};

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
    let mut kick = None;
    let (since, due, phase) = match f.state.as_str() {
        _ if !matches!(f.state.as_str(), "queued" | "running")
            && !f.stopped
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
            if f.stopped || f.owned {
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
/// jobs/.waits/ID has a job's ([`job_wait`]'s) while it has one, and the
/// watch file all of them, which the watchdog reads. Called after each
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
    crate::record::awaiting(job)
        || job
            .turns()
            .is_some_and(|n| job.retry_pending(&n) || crate::github_quota::reset(job, &n).is_some())
}

/// [`rewatch`] in the background, never waited for: the watchdog's lock, or
/// a slow kick, holds up nothing.
pub fn rewatch_later(cfg: &Config, id: &str) {
    let (cfg, id) = (cfg.clone(), id.to_owned());
    std::thread::spawn(move || rewatch(&cfg, &[&id]));
}

/// The jobs (an empty file each) with a wait the policy keeps from the
/// watchdog while it denies or parks them: a pause, a scope that leaves
/// their repo out, an admission it can't read. They're watched again once
/// it lets them be ([`rewatch_all`]), however their turn ended; a job that
/// has no wait to keep (settled, stopped, done) has none here.
const HELD: &str = ".waits-held";

fn publish(cfg: &Config, ids: &[&str]) -> io::Result<()> {
    let Some(file) = &cfg.waits else {
        // Nothing is held for a watchdog that isn't there, so the stretch
        // that follows has its jobs found again.
        return adoption::reset(cfg);
    };
    let dir = cfg.jobs.join(".waits");
    fs::create_dir_all(&dir)?;
    let held = cfg.jobs.join(HELD);
    fs::create_dir_all(&held)?;
    let _lock = crate::held::Held::lock(
        OpenOptions::new()
            .append(true)
            .create(true)
            .open(cfg.jobs.join(".waits.lock"))?,
    )?;
    for id in ids {
        let f = dir.join(id);
        let job = Job::new(cfg, id);
        let parked = crate::policy::parked(&job);
        let kept = parked || crate::policy::denied(&job);
        let wait = Some(&job)
            .filter(|job| job.dir.is_dir())
            .and_then(|job| {
                if parked {
                    park_wait(cfg, job)
                } else {
                    job_wait_of(cfg, job)
                }
            })
            .map(|mut item| {
                item.repo = crate::policy::repository(&job);
                item
            });

        // Held while the policy keeps it, watched once it doesn't. A parked
        // job is watched by what its park waits on, overdue as that says,
        // and held while that's the policy, a person's pause: its park
        // record keeps it held. The replacement is committed before the
        // hold is dropped, so a failed write leaves the job discoverable.
        let mark = held.join(id);
        let drop_file = |p: PathBuf| match fs::remove_file(p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        if parked && wait.is_none() || !parked && kept && wait.is_some() {
            fs::write(&mark, "")?;
            drop_file(f.clone())?;
            drop_file(f.with_file_name(format!("{id}.new")))?;
        } else if let Some(item) = wait {
            swap(&f, &format!("{}\n", json!(item)))?;
            drop_file(mark)?;
        } else {
            drop_file(f.clone())?;
            drop_file(f.with_file_name(format!("{id}.new")))?;
            drop_file(mark)?;
        }
    }
    gather(cfg, file, &dir)
}

/// A job's own wait, from its facts: [`job_wait`]'s, its stall clock
/// started again by a release.
fn job_wait_of(cfg: &Config, job: &Job) -> Option<Item> {
    job.facts().and_then(|mut facts| {
        if let Some(released) =
            read(&crate::policy::path(job, "released")).and_then(|s| s.parse::<i64>().ok())
        {
            facts.queued = facts.queued.max(released);
        }
        job_wait(cfg, &facts)
    })
}

/// A parked job's wait in the watchdog's form: what its park names,
/// overdue as that says ([`Wait::overdue_at`]), and its look kicked, which
/// releases it once that's ended. None for a park on the policy, a person's
/// pause, which is shown as one and never a stall, and for one that can't
/// be read.
fn park_wait(cfg: &Config, job: &Job) -> Option<Item> {
    let wait = crate::policy::waits_for(job)?;
    let since = crate::policy::parked_at(job)?;
    let facts = match &wait {
        Wait::Job(_) => crate::wait::Facts::local(cfg, job, &[&wait]),
        _ => crate::wait::Facts::of(cfg),
    };
    let due = wait.overdue_at(since, &facts)?;
    Some(Item {
        repo: None,
        what: format!("proj job {}", job.id),
        phase: format!(
            "parked, waiting for {}: it goes on once {}",
            wait.says(),
            wait.ends()
        ),
        since: since as f64,
        due: due as f64,
        link: crate::job::Schedule::peek(job)
            .ok()
            .and_then(|s| s.link)
            .filter(|l| !l.is_empty()),
        kick: Some(crate::watch::kick_for("")),
        line: matches!(wait, Wait::Slot(_)),
        unstick: crate::record::unstuck(job),
        claude: false,
        refresh: false,
    })
}

/// The watch file, from every job's wait as jobs/.waits keeps it, and the
/// watchdog kicked when what it reads changed.
fn gather(cfg: &Config, file: &Path, dir: &Path) -> io::Result<()> {
    let mut names: Vec<String> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut items = Map::new();
    for name in names {
        if !cfg.jobs.join(&name).is_dir() {
            let _ = fs::remove_file(dir.join(&name));
            continue;
        }
        if let Some(v) = fs::read(dir.join(&name))
            .ok()
            .and_then(|t| serde_json::from_slice::<Value>(&t).ok())
        {
            items.insert(name, v);
        }
    }
    let items = Value::Object(items);
    let was = fs::read(file)
        .ok()
        .and_then(|t| serde_json::from_slice::<Value>(&t).ok())
        .and_then(|v| v.get("items").filter(|i| !i.is_null()).cloned())
        .unwrap_or_else(|| json!({}));
    let text = serde_json::to_string_pretty(&json!({"at": now(), "items": items}))?;
    swap(file, &format!("{text}\n"))?;
    if items != was && !cfg.kick.is_empty() {
        let url = format!("{}/watchdog", cfg.kick);
        if burrow_events::kick::kick(&url, Duration::from_secs(5)).is_err() {
            eprintln!("proj: couldn't kick watchdog");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
