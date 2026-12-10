//! Starting a turn: prompt capture, admission/parking, and launching the
//! job's systemd unit.

use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use crate::config::Config;
use crate::job::{Job, kick};
use crate::question::Answer;
use crate::record::{JobFile, Marker, TurnFile, TurnMarker};
use crate::waits::rewatch;
use crate::{now_nanos, systemd};

/// Start the job's next turn with this prompt, ahead of the line or not.
/// Fails, saying why, when it can't: the job is then as it was.
pub fn start(cfg: &Config, id: &str, msg: &str, first: bool) -> Result<(), String> {
    start_with(cfg, id, msg, first, Answer::Update, None, true).map_err(NotStarted::said)
}

/// Why [`start_if_admitted`] started no turn.
#[derive(Debug)]
pub(crate) enum NotStarted {
    /// Policy or capacity refused admission before anything was launched:
    /// the turn is taken back and its unit was never asked of systemd.
    Refused(String),
    /// Anything else, a launch systemd refused included.
    Failed(String),
}

impl NotStarted {
    pub(crate) fn said(self) -> String {
        match self {
            Self::Refused(e) | Self::Failed(e) => e,
        }
    }
}

impl From<String> for NotStarted {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

/// [`start`], refusing to park when policy or capacity denies admission.
pub(crate) fn start_if_admitted(
    cfg: &Config,
    id: &str,
    msg: &str,
    first: bool,
) -> Result<(), NotStarted> {
    start_with(cfg, id, msg, first, Answer::Update, None, false)
}

/// News that what the job awaited closed: that settles a reversible open
/// question ([`Answer::Closed`]), whose receipt carries `what` as its cause.
pub(crate) fn start_closed(cfg: &Config, id: &str, msg: &str, what: String) -> Result<(), String> {
    start_with(cfg, id, msg, false, Answer::Closed(what), None, true).map_err(NotStarted::said)
}

/// An explicit operator or authorized human issue reply answers the question.
pub(crate) fn start_answer(cfg: &Config, id: &str, msg: &str, first: bool) -> Result<(), String> {
    start_with(cfg, id, msg, first, Answer::Person, None, true).map_err(NotStarted::said)
}

/// The deadline's reversible default answers the question: the launch's
/// receipt carries that as the question's cause.
pub(crate) fn start_default(
    cfg: &Config,
    id: &str,
    msg: &str,
    capacity: &crate::inbox::resumption::Resume,
) -> Result<(), String> {
    start_with(cfg, id, msg, false, Answer::Deadline, Some(capacity), true)
        .map_err(NotStarted::said)
}

/// Restoration already owns the serialized inbox admission permit.
pub(crate) fn start_admitted(
    cfg: &Config,
    id: &str,
    msg: &str,
    first: bool,
    permit: &crate::inbox::resumption::Resume,
) -> Result<(), String> {
    start_with(cfg, id, msg, first, Answer::Update, Some(permit), true).map_err(NotStarted::said)
}

/// A failed write may leave a truncated file. Never leave that prompt in
/// the live history, even when the caller cannot publish the new turn.
pub(crate) fn write_prompt(path: &Path, message: &str) -> std::io::Result<()> {
    if let Err(e) = crate::state_reads::write(path, format!("{message}\n")) {
        let _ = crate::state_reads::remove(path);
        return Err(e);
    }
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
fn start_with(
    cfg: &Config,
    id: &str,
    msg: &str,
    first: bool,
    answer: Answer,
    permit: Option<&crate::inbox::resumption::Resume>,
    allow_park: bool,
) -> Result<(), NotStarted> {
    let job = Job::new(cfg, id);
    crate::inbox::enrollment::admit(&job)?;
    crate::planning::admit(&job)?;
    crate::budget::admit(&job)?;
    let unit = job.unit();
    if job
        .turns()
        .is_some_and(|n| crate::record::transferring(&job, &n))
    {
        return Err(format!("proj: {id}'s retained retry is being transferred; try again").into());
    }
    // The last turn reads as ended once it has written its outcome, but its
    // unit is there until it's over, and no unit starts under that name
    // until it's gone; its _ended (telling the watchdog, kicking proj-watch,
    // which can start this turn) is queued as it goes, and runs after. Both
    // waited out, for a minute at most, before this turn is written, so
    // _ended only ever reads the turn it ends as the latest.
    for i in 1..=120 {
        systemd::reset_failed(cfg, &unit);
        if systemd::show(cfg, &unit, "LoadState") != "loaded" && !job.end_pending() {
            break;
        }
        if i == 120 {
            return Err(format!(
                "proj: {id}'s last turn is still ending, so its next can't start yet"
            )
            .into());
        }
        sleep(Duration::from_millis(500));
    }
    // The last turn's answers are kept before the next rewrites them (its
    // end may not have run, or failed): no turn starts on a capture that
    // failed.
    // A job from before each turn kept its own files has its last turn's
    // moved into place before the next turn's prompt makes them look older.
    job.adopt();
    job.capture()
        .map_err(|e| format!("proj: {id}'s last turn's answers aren't kept yet: {e}"))?;
    let last: u64 = match job.turns() {
        None => 0,
        Some(t) => t
            .parse()
            .map_err(|_| format!("proj: {id}'s turns isn't a number: {t}"))?,
    };
    job.quarantine_unstarted(last)
        .map_err(|e| format!("proj: quarantine unstarted turns: {e}"))?;
    let question = crate::question::Resume::prepare_as(&job, answer)?;
    let msg = question.prompt(msg);
    let n = last + 1;
    // The last turn's waits are the new turn's to clear (exec), so a turn
    // that can't start, or a start killed partway, leaves the job as it was.
    let prompt = job.prompt(&n.to_string());
    let couldnt = || format!("proj: turn {n} of {id} couldn't start");
    let undo = || {
        if n == 1 {
            let _ = crate::record::mark(&job, Marker::Turns).remove();
        } else {
            let _ = job.set_turns(n - 1);
        }
        let _ = crate::state_reads::remove(&prompt);
    };
    if let Err(e) = write_prompt(&prompt, &msg) {
        // write can leave a truncated or partial prompt even on failure.
        undo();
        return Err(format!("proj: {}: {e}", prompt.display()).into());
    }
    let acquired;
    let capacity = if let Some(permit) = permit {
        permit
    } else {
        match crate::inbox::resumption::admission(cfg, &job) {
            Ok(gate) => {
                acquired = gate;
                &acquired
            }
            Err(error) => {
                undo();
                return Err(error.into());
            }
        }
    };
    if job.set_turns(n).is_err() {
        undo();
        return Err(couldnt().into());
    }
    // Claude is what goes first when memory runs out, not whatever it's
    // next to. Past its own cap the kernel kills the job's biggest process
    // (a build or an evaluation it ran, as a rule) and the turn carries on,
    // told the command was killed: systemd's default OOMPolicy would stop
    // the whole turn. Its end is a unit of its own, however the turn ends:
    // what kills the turn's whole cgroup (systemd-oomd does) would take an
    // ExecStopPost with it. The name is doubled up on its backslashes, which
    // systemd-run reads as escapes.
    let _ = crate::state_reads::write(
        job.turn_file(&n.to_string(), TurnFile::Priority),
        if first { "first" } else { "normal" },
    );
    // What it parks waiting on, if it parks: the policy, a slot, or what an
    // earlier park of the job waits on.
    let wait = if let Some(rule) = crate::policy::denial(&job) {
        Some(crate::wait::Wait::Policy(rule))
    } else if let crate::inbox::resumption::Resume::Waiting(wait) = capacity {
        Some(wait.clone())
    } else {
        crate::policy::parked(&job)
            .then(|| crate::policy::waits_for(&job).unwrap_or(crate::wait::Wait::Orphan))
    };
    let started = if let Some(wait) = wait {
        if !allow_park {
            undo();
            return Err(NotStarted::Refused(format!(
                "proj: admission denied ({})",
                wait.says()
            )));
        }
        crate::policy::mark(&job, "queued", first, wait)?;
        true
    } else {
        launch(cfg, &job, first)
    };
    if !started {
        undo();
        return Err(couldnt().into());
    }
    // Accepted resumption owns the previous intent, including an error
    // recovery. A failed launch above leaves it durable for another attempt.
    let _ = crate::state_reads::remove(job.file(JobFile::GithubPending));
    // systemd has accepted this turn. Reconciliation errors cannot turn it
    // into a failed start: callers must consume its input exactly once.
    let reconcile_pending = if let Err(e) = question.commit() {
        eprintln!("proj: accepted turn {n} of {id}; question reconciliation pending: {e}");
        true
    } else {
        false
    };
    if crate::ask::host_path(&job, "label").exists() {
        crate::job::kick(cfg, ["proj-watch".into(), "autoland".into()]);
    }
    if reconcile_pending || crate::question::needs_watch(&job) {
        kick(cfg, ["proj-watch".to_owned()]);
    }
    rewatch(cfg, &[id]);
    crate::record::noted(&job, &format!("turn {n} started"));
    Ok(())
}

pub(crate) fn launch(cfg: &Config, job: &Job, first: bool) -> bool {
    let Ok(request) = crate::job::Request::load(job) else {
        return false;
    };
    let end = job.end_unit();
    let unit = job.unit();
    let id = job.id;
    let hook = end.replace('\\', "\\\\");
    systemd::systemd_run(cfg)
        .args(["--quiet", "--collect"])
        .arg(format!("--unit={unit}"))
        .arg(format!("--slice={}", cfg.slice))
        .arg(format!("--property=MemoryMax={}", cfg.job_memory_max))
        .arg("--property=OOMPolicy=continue")
        .arg("--property=OOMScoreAdjust=500")
        .arg(format!("--property=WorkingDirectory={}", request.project))
        .arg(format!("--property=OnSuccess={hook}"))
        .arg(format!("--property=OnFailure={hook}"))
        .arg(&cfg.me)
        .args(["_exec", id, if first { "first" } else { "normal" }])
        .status()
        .is_ok_and(|s| s.success())
}

pub(crate) fn initialize_deadline(
    job: &Job,
    n: &str,
    retry: Option<&crate::retry::Checkpoint>,
    total: i64,
) -> std::io::Result<()> {
    if retry.is_none_or(|s| s.initial()) {
        let gone = |removed: std::io::Result<()>| match removed {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        gone(crate::record::mark_turn(job, n, TurnMarker::Deadline).remove())?;
        gone(crate::record::mark_turn(job, n, TurnMarker::Wait).remove())?;
        gone(crate::state_reads::remove(job.turn_file(n, TurnFile::Late)))?;
        if total > 0 {
            let taken = crate::record::slot_taken(job, n).unwrap_or_else(now_nanos);
            crate::record::mark_turn(job, n, TurnMarker::Deadline)
                .write(format!("{}\n", taken + total))?;
        }
    }
    Ok(())
}
