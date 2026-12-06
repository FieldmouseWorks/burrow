//! A problem: handed to a Claude job, told to the owner when they must know
//! (HOST-notify), and settled once a later run finds it fixed.
//!
//! It goes to a Claude job in the machine's own project, one per problem
//! and what it's about (the inputs that don't build) while that job is at
//! work, however long it waits for a slot: the job a run handed it to
//! keeps it while it's at work (jobs/KEY, as `proj lifecycle` says) or
//! proj can't say it has ended, and proj keeps it under a key made from
//! the problem and all it was started with, its prompt too (`proj run
//! --key KEY --join`), so a run that starts it the same again (its record
//! of it lost, say) joins it, and none is joined told it otherwise. A
//! problem whose job has ended, or is none, gets another, 6 hours after the
//! last run handed it on at the soonest.
//! Fixing what deploys everything is work on the pipeline itself (proj run
//! --pipeline): it goes ahead of everyone's jobs, in the slot kept for it,
//! never behind a project's long ones. proj counts the machine's flake as
//! the pipeline's own (proj's pick), with or without autoland's
//! pipelineRepos. The job acts on GitHub as the machine's App, when it has
//! one.

use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use burrow_process::lifecycle::{Lifecycle, NONE};

use crate::Config;
use crate::status::epoch;

/// How long after a run last handed a problem on before one whose job has
/// ended gets another: a job that gave up isn't started again each run.
const RECENT: Duration = Duration::from_secs(6 * 3600);

/// `key`'s problem about `of` (none for the problem as a whole), said in
/// `prompt`, handed to a job: its id, the one at work on it already when
/// there is one, or nothing when a run handed it on recently, proj can't
/// say whether the job it was handed to has ended, or proj didn't take it
/// (each said in the journal). jobs/KEY keeps the id.
pub fn dispatch(cfg: &Config, key: &str, of: &[String], prompt: &str) -> Option<String> {
    if let Some(id) = handed(cfg, key)? {
        match job(cfg, &id) {
            Job::AtWork => return Some(id),
            Job::Unknown => return None,
            Job::EndedOrMissing => {}
        }
    }
    let mut start = vec!["--pipeline", "--role", "update"];
    if let Some(app) = &cfg.app {
        start.extend(["--app", app]);
    }
    start.extend([cfg.project.as_str(), prompt]);
    let (flags, job) = start.split_at(start.len() - 2);
    let out = cfg
        .run_as_user("proj")
        .arg("run")
        .args(flags)
        .args(["--key", &job_key(cfg, key, of, &start), "--join"])
        .args(job)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let id = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches('\n')
        .to_string();
    let f = cfg.state.join("jobs").join(key);
    if let Err(e) = fs::write(&f, format!("{id}\n")) {
        eprintln!("{}: jobs/{key}: {e}", cfg.update);
    }
    Some(id)
}

/// The job a run last handed `key`'s problem to, as jobs/KEY keeps it
/// (none when no run has, or its record is empty): nothing at all when a
/// run handed it on recently.
fn handed(cfg: &Config, key: &str) -> Option<Option<String>> {
    let f = cfg.state.join("jobs").join(key);
    if let Ok(meta) = fs::metadata(&f) {
        // A time still to come, as a clock set back leaves one, is recent.
        let recent = match meta.modified().map(|m| SystemTime::now().duration_since(m)) {
            Ok(Ok(age)) => age < RECENT,
            Ok(Err(_)) => true,
            Err(_) => false,
        };
        if meta.len() > 0 && recent {
            return None;
        }
    }
    let id = fs::read_to_string(&f).unwrap_or_default();
    Some(Some(id.trim().to_owned()).filter(|id| !id.is_empty()))
}

/// What proj says of the job a run handed a problem to.
#[derive(Debug, PartialEq)]
enum Job {
    /// Still at work ([`Lifecycle::at_work`]): the problem is its.
    AtWork,
    /// Ended, or none ([`NONE`]: removed by hand, say): the problem may go
    /// to another.
    EndedOrMissing,
    /// Nothing proj could say (it failed, or said nothing): it may be at
    /// work, so the problem stays its, and no other starts beside it.
    Unknown,
}

/// What `proj lifecycle` says of job `id` ([`Job`]); what it couldn't, in
/// the journal.
fn job(cfg: &Config, id: &str) -> Job {
    let out = match cfg
        .run_as_user("proj")
        .args(["lifecycle", id])
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) => {
            eprintln!(
                "{}: proj lifecycle {id}: {e}; its problem stays its",
                cfg.update
            );
            return Job::Unknown;
        }
    };
    let said = Lifecycle::parse(&String::from_utf8_lossy(&out.stdout));
    match out.status.code() {
        Some(0) if said.state.is_some() && said.at_work(None) => Job::AtWork,
        Some(0) if said.state.is_some() => Job::EndedOrMissing,
        Some(code) if code == i32::from(NONE) => Job::EndedOrMissing,
        _ => {
            eprintln!(
                "{}: proj lifecycle {id}: {}, saying {:?}; its problem stays its",
                cfg.update,
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Job::Unknown
        }
    }
}

/// What proj keeps `key`'s problem about `of` under, started as `start`
/// (all it passes `proj run` but its key and join: its flags, the project
/// and the prompt): the [`problem`], then a digest of all of `start`, so
/// the same failure said the same is the same job whichever run sees it,
/// and one said otherwise (main has moved since, say) another.
pub fn job_key<S: AsRef<str>>(cfg: &Config, key: &str, of: &[String], start: &[S]) -> String {
    burrow_process::job_key::of_start(&problem(cfg, key, of), start)
}

/// The problem a key names: UPDATE/KEY, then the inputs, sorted, so the
/// same failure is the same problem whichever run sees it. Inputs too many
/// for a key, or named past what one takes, are their hash.
pub fn problem(cfg: &Config, key: &str, of: &[String]) -> String {
    let problem = format!("{}/{key}", cfg.update);
    if of.is_empty() {
        return problem;
    }
    let mut of = of.to_vec();
    of.sort();
    of.dedup();
    let of = of.join(":");
    let whole = format!("{problem}/{of}");
    let named = of
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b));
    if named && whole.len() + burrow_process::job_key::START <= burrow_process::job_key::MAX {
        return whole;
    }
    // FNV-1a: the same on every run, unlike std's hasher.
    let hash = of.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{problem}/{hash:016x}")
}

/// The owner hears of `key`'s problem: `title`, and `body` for what it is
/// and who's on it. HOST-notify keeps one notice a problem, and says
/// whatever GitHub does, in the journal. The notice is `--handled`: this
/// settles it ([`settled`]), with its job, where it has one, under jobs/KEY,
/// so the inbox never hands it to another.
pub fn open(cfg: &Config, key: &str, title: &str, body: &str) {
    notify(cfg, &["open", "--handled", key, title, body]);
}

/// `key`'s problem, settled: its job and how long it's been seen forgotten,
/// and its notice, if it had one, closed with `why`.
pub fn settled(cfg: &Config, key: &str, why: &str) {
    let _ = fs::remove_file(cfg.state.join("jobs").join(key));
    let _ = fs::remove_file(cfg.state.join(format!("since-{key}")));
    notify(cfg, &["close", key, why]);
}

/// How long, in seconds, `key`'s problem has been seen, unsettled, from the
/// run that first saw it (since-KEY).
pub fn age(cfg: &Config, key: &str) -> i64 {
    let since = cfg.state.join(format!("since-{key}"));
    if !since.exists() {
        let _ = fs::write(&since, format!("{}\n", epoch()));
    }
    epoch()
        - cfg
            .recorded(&format!("since-{key}"))
            .parse::<i64>()
            .unwrap_or(epoch())
}

fn notify(cfg: &Config, words: &[&str]) {
    match Command::new(&cfg.tools.notify).args(words).status() {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!(
            "{}: {} {}: {s}",
            cfg.update,
            cfg.tools.notify.display(),
            words[0]
        ),
        Err(e) => eprintln!("{}: {}: {e}", cfg.update, cfg.tools.notify.display()),
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
