//! Outstanding questions belong to the job, across every source of resumes.
//! Prepare a host-owned intent before launching, and retire question state
//! only after a durable acceptance receipt. A new engine must never see yesterday's question as open
//! after a human answered, or lose one because a machinery start failed.

use std::fs;
use std::path::{Path, PathBuf};

use crate::record::{JobFile, TurnFile, TurnMarker};
use crate::{job::Job, read, swap};

/// What a job's question notice is keyed by: the notifier titles its issue
/// `[proj-question-JOB-TURN] …`.
const NOTICE: &str = "proj-question-";

/// The notifier's key for the question job `id` asked at `turn`.
fn notice_key(id: &str, turn: &str) -> String {
    format!("{NOTICE}{id}-{turn}")
}

/// Whether an issue is one of these questions' notices. Only a person
/// answers one (`proj reply` from a job is an update, not an answer), so
/// nothing hands one to a job: the inbox neither sorts it nor drains it.
pub(crate) fn is_notice(issue: &serde_json::Value) -> bool {
    issue["title"]
        .as_str()
        .is_some_and(|t| t.strip_prefix('[').is_some_and(|t| t.starts_with(NOTICE)))
}

const OPEN_UPDATE: &str = "Your open question is still posted. This update is not a person's reply. Do not repeat the question or ping the owner again. Handle the update, then run `proj ask --default \"TEXT\" [--one-way]` again with the same recommendation without restating the question if it still needs an answer.";

const LEGACY_OPEN_UPDATE: &str = "Your open question is still posted. This update is not a person's reply. Do not repeat the question or ping the owner again. Handle the update, then run `proj ask` again without restating the question if it still needs an answer.";

fn read_state(path: &Path) -> Result<Option<String>, String> {
    match crate::state_reads::bytes(path)
        .and_then(|b| String::from_utf8(b).map_err(std::io::Error::other))
    {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

// The host owns the resume receipt. A prompt and a published turn number are
// preparations, not evidence that systemd accepted the reply. The launcher or
// _exec accepts the receipt; either can finish its idempotent cleanup later.
#[derive(serde::Serialize, serde::Deserialize)]
struct Receipt {
    through: u64,
    answered: bool,
    clear: bool,
    /// The answer is the deadline's reversible default, not a person's.
    #[serde(default)]
    deadline: bool,
    /// What the job awaited closed and settled the question, as said: "o/r#5
    /// was merged".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    awaited: Option<String>,
    accepted: bool,
    // Reconciled: accepted cleanup applied, or unaccepted intent abandoned.
    applied: bool,
    /// The question this resume answers: once accepted it is retired, even
    /// before its cleanup is applied. Receipts from before this name none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    question: Option<String>,
}

const METADATA: &[&str] = &[
    "question",
    "question-needs-owner",
    "question-released",
    "question-text",
    "question-since",
    "question-id",
];

fn receipt_path(job: &Job, n: &str) -> PathBuf {
    crate::ask::host_path(job, &format!("resume-{n}"))
}

fn save_receipt(path: &Path, receipt: &Receipt) -> Result<(), String> {
    swap(
        path,
        &serde_json::to_string(receipt).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

fn apply_receipt(path: &Path, job_dir: &Path) -> Result<(), String> {
    let Some(text) = read_state(path)? else {
        return Ok(());
    };
    let mut r: Receipt = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if !r.accepted || r.applied {
        return Ok(());
    }
    if r.answered {
        crate::state_reads::write(
            job_dir.join("question-answered-through"),
            r.through.to_string(),
        )
        .map_err(|e| e.to_string())?;
    }
    if r.clear {
        for path in METADATA
            .iter()
            .map(|name| path.parent().unwrap().join(name))
            .chain(std::iter::once(job_dir.join("open-question")))
        {
            match crate::state_reads::remove(path) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    r.applied = true;
    save_receipt(path, &r)
}

/// Whether an accepted answer, a person's or the deadline's default, has
/// retired `question` though its cleanup hasn't been applied yet. A receipt
/// that can't be read retires nothing: the question stays held.
pub(crate) fn retiring(job: &Job, question: &str) -> bool {
    let Ok(entries) = fs::read_dir(crate::ask::host_path(job, "")) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name().to_string_lossy().starts_with("resume-")
            && read_state(&e.path())
                .ok()
                .flatten()
                .and_then(|text| serde_json::from_str::<Receipt>(&text).ok())
                .is_some_and(|r| {
                    r.accepted
                        && r.clear
                        && !r.applied
                        && r.question.as_deref().is_none_or(|q| q == question)
                })
    })
}

/// Caller holds the job lock. Only accepted receipts can retire a question.
pub(crate) fn recover(job: &Job) -> Result<(), String> {
    let dir = crate::ask::host_path(job, "");
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let mut receipts = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(n) = name
            .strip_prefix("resume-")
            .and_then(|n| n.parse::<u64>().ok())
        {
            receipts.push((n, entry.path()));
        }
    }
    receipts.sort_by_key(|(n, _)| *n);
    for (n, path) in receipts {
        let Some(text) = read_state(&path)? else {
            continue;
        };
        let mut r: Receipt = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if r.accepted {
            apply_receipt(&path, &job.dir)?;
        } else if job.turns().as_deref() == Some(n.to_string().as_str()) {
            // The caller owns the launcher lock. A live unit or unknown
            // lifecycle can still accept a preparation; a vanished unit cannot.
            if !r.applied {
                // Read the queued job before the unit state: a queued start
                // may become active between observations. The launcher lock
                // prevents a new launch from racing a known empty queue.
                let pending = crate::systemd::pending(job.cfg, &job.unit());
                let load = crate::systemd::show(job.cfg, &job.unit(), "LoadState");
                let active = crate::systemd::show(job.cfg, &job.unit(), "ActiveState");
                if pending == Some(false)
                    && (load == "not-found" || matches!(active.as_str(), "inactive" | "failed"))
                    && !job.end_pending()
                {
                    // Reconcile as abandoned, never as answered. Keep the
                    // failed turn's identity and prompt without touching any
                    // question authority, its original deadline or its outbox.
                    r.applied = true;
                    save_receipt(&path, &r)?;
                }
            }
            let outcome = crate::record::mark_turn(job, &n.to_string(), TurnMarker::Outcome);
            if r.applied
                && !crate::record::stopped(job, &n.to_string())
                && crate::record::outcome_checked(job, &n.to_string())
                    .map_err(|e| e.to_string())?
                    .map(|b| String::from_utf8(b).map_err(|e| format!("{outcome}: {e}")))
                    .transpose()?
                    .is_none()
            {
                outcome.write("failed\n").map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

/// Also called at _exec entry: a killed launcher may never return from
/// systemd-run to commit, even though the reply's unit was accepted.
pub(crate) fn accept(job: &Job, n: &str) -> Result<(), String> {
    let path = receipt_path(job, n);
    let Some(text) = read_state(&path)? else {
        return Ok(());
    };
    let mut receipt: Receipt = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if !receipt.accepted && receipt.applied {
        return Err(format!("prepared turn {n} was abandoned before acceptance"));
    }
    receipt.accepted = true;
    save_receipt(&path, &receipt)?;
    apply_receipt(&path, &job.dir)
}

/// A published prompt whose unit has not recorded acceptance must not let
/// an expired older question execute its default while _exec reconciles.
pub(crate) fn acceptance_pending(job: &Job) -> Result<bool, String> {
    let Some(n) = job.turns() else {
        return Ok(false);
    };
    let Some(text) = read_state(&receipt_path(job, &n))? else {
        return Ok(false);
    };
    let r: Receipt = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(!r.accepted && !r.applied)
}

/// What a resume says of the job's open question.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Answer {
    /// Nothing: an automatic update, which keeps the question open.
    Update,
    /// A person answered it.
    Person,
    /// The deadline's reversible default answered it.
    Deadline,
    /// What the job awaited closed ("o/r#5 was merged"). That settles a
    /// reversible question: the job hears why and asks again if it still
    /// needs to. A one-way question stays open for a person, so for it this
    /// is an [`Answer::Update`].
    Closed(String),
}

pub(crate) struct Resume {
    path: PathBuf,
    before: Option<String>,
    receipt: PathBuf,
    job_dir: PathBuf,
    asking: bool,
    awaited: Option<String>,
    committed: bool,
}

impl Resume {
    #[cfg(test)]
    pub(crate) fn prepare(job: &Job, answered: bool) -> Result<Self, String> {
        Self::prepare_as(
            job,
            if answered {
                Answer::Person
            } else {
                Answer::Update
            },
        )
    }

    pub(crate) fn prepare_as(job: &Job, answer: Answer) -> Result<Self, String> {
        recover(job)?;
        // An unreadable question is an error, not a one-way one: the resume
        // is retried rather than kept as an update that leaves it open.
        let answer = match answer {
            Answer::Closed(_)
                if !crate::ask::load(job)?.is_some_and(|q| !q.recommendation.one_way) =>
            {
                Answer::Update
            }
            answer => answer,
        };
        let answered = answer != Answer::Update;
        if !answered && crate::ask::host_path(job, "question-needs-owner").exists() {
            return Err("the one-way question is still waiting for a person's answer; machine news cannot resume this completed job".into());
        }
        let path = job.file(JobFile::OpenQuestion);
        let before = read_state(&path)?;
        let end = job.turns().and_then(|n| crate::record::end(job, &n));
        let asking = !answered
            && (crate::ask::load(job)?.is_some()
                || (end.as_deref() != Some("done")
                    && (before.is_some() || end.as_deref() == Some("ask"))));
        // Validate existing authority before publishing any intent. Leave it
        // untouched until acceptance, so abrupt process death needs no undo.
        read_state(&job.file(JobFile::QuestionAnsweredThrough))?;
        for name in METADATA {
            read_state(&crate::ask::host_path(job, name))?;
        }
        crate::ask::ensure(job)?;
        let through = job
            .turns()
            .map(|n| n.parse::<u64>())
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or(0);
        let receipt = receipt_path(job, &(through + 1).to_string());
        save_receipt(
            &receipt,
            &Receipt {
                through,
                answered,
                clear: !asking,
                deadline: answer == Answer::Deadline,
                awaited: match &answer {
                    Answer::Closed(what) => Some(what.clone()),
                    _ => None,
                },
                accepted: false,
                applied: false,
                question: if asking {
                    None
                } else {
                    crate::ask::identity(job)?
                },
            },
        )?;
        let state = Self {
            path,
            before,
            receipt,
            job_dir: job.dir.clone(),
            asking,
            awaited: match answer {
                Answer::Closed(what) => Some(what),
                _ => None,
            },
            committed: false,
        };
        if asking {
            state.write(state.before.as_deref().or(Some("ask\n")))?;
        }
        Ok(state)
    }

    pub(crate) fn prompt(&self, msg: &str) -> String {
        if self.asking {
            format!("{msg}\n\n{OPEN_UPDATE}")
        } else if let Some(what) = &self.awaited {
            format!(
                "{msg}\n\nYour open question is closed: what you awaited closed ({what}), so it no longer waits for an answer. If it still needs one, ask it again in full and run `proj ask --default \"TEXT\" [--one-way]`."
            )
        } else {
            msg.to_owned()
        }
    }

    pub(crate) fn commit(mut self) -> Result<(), String> {
        let text = read_state(&self.receipt)?.ok_or("missing resume receipt")?;
        let mut r: Receipt = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        r.accepted = true;
        save_receipt(&self.receipt, &r)?;
        // An accepted receipt must survive even when its cleanup fails.
        self.committed = true;
        apply_receipt(&self.receipt, &self.job_dir)
    }

    fn write(&self, value: Option<&str>) -> Result<(), String> {
        let result = if let Some(value) = value {
            crate::state_reads::write(&self.path, value)
        } else {
            match fs::remove_file(&self.path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                result => result,
            }
        };
        result.map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

impl Drop for Resume {
    fn drop(&mut self) {
        if !self.committed
            && self.asking
            && let Err(e) = self.write(self.before.as_deref())
        {
            eprintln!("proj: couldn't restore outstanding question: {e}");
        }
    }
}

fn committed_entries(job: &Job, latest: u64) -> Result<Vec<fs::DirEntry>, String> {
    let entries: Vec<_> = fs::read_dir(&job.dir)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?
        .into_iter()
        // A failed start can leave future prompts or turn artifacts behind.
        // Only the published turn count commits history, for every recovery
        // boundary, source and outbox operation below.
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            crate::job::turn_number(&name).is_some_and(|t| t > 0 && t <= latest)
        })
        .collect();
    Ok(entries)
}

/// Only question work needs the full watcher pass. Ordinary jobs retain
/// their existing configured and repository-specific completion kicks.
pub(crate) fn needs_watch(job: &Job) -> bool {
    if job.cfg.notify.is_none() {
        return false;
    }
    let Some(n) = job.turns() else { return false };
    if job.file(JobFile::OpenQuestion).exists()
        || (!crate::record::stopped(job, &n)
            && !crate::budget::stopped_by_cap(job)
            && crate::record::end(job, &n).as_deref() == Some("ask"))
    {
        return true;
    }
    let Ok(latest) = n.parse() else { return true };
    committed_entries(job, latest).map_or(true, |entries| {
        entries.iter().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".question")
                .is_some_and(|t| !job.turn_file(t, TurnFile::QuestionClosed).exists())
        })
    })
}

/// A question with no host record (asked before records existed) has no
/// deadline and no default, so nothing would ever settle it: once its turn is
/// older than the ask timeout, the job is over and its question with it.
/// Recorded on the turn, so the notice closes and stays closed instead of
/// being filed again for a question nobody can answer.
fn lapse(
    cfg: &crate::config::Config,
    job: &Job,
    n: &str,
    stopped: bool,
    end: Option<&str>,
    pending_owner: bool,
) -> Result<bool, String> {
    let marker = job.turn_file(n, TurnFile::QuestionLapsed);
    if marker.exists() {
        return Ok(true);
    }
    // An unreadable shared registry does not turn a recorded question into a
    // legacy one. Keep its notice until its authority can be recovered.
    if stopped
        || pending_owner
        || end != Some("ask")
        || crate::ask::host_path(job, "question").exists()
    {
        return Ok(false);
    }
    let old = crate::record::end_said_at(job, n)
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age.as_secs() >= cfg.ask_timeout);
    if !old {
        return Ok(false);
    }
    crate::state_reads::write(&marker, "lapsed\n").map_err(|e| e.to_string())?;
    Ok(true)
}

/// The one line a closed notice carries: why this question no longer
/// waits. The accepted launch that first answered it (a receipt is written per
/// launch attempt and only counts once accepted) says whether that was the
/// deadline's default or a person; with no such launch, the job's stop or end.
fn close_reason(job: &Job, turn: &str, latest: u64) -> String {
    let asked = turn.parse::<u64>().unwrap_or(0);
    // The question's lifetime ends at the first turn that stopped or
    // completed the job. A one-way timeout's synthetic completion carries
    // its own `timeout` mark, so it is no end however the owner state has
    // moved since. Everything here is recorded history, never the job's
    // current flags, so a deferred notice names the same cause as a prompt
    // one. Later replies belong to a new conversation.
    let turn_capped = |t: &str| {
        matches!(
            crate::record::outcome_checked(job, t),
            Ok(Some(bytes)) if bytes.starts_with(b"budget cap exceeded")
        )
    };
    let ended = (asked..=latest).find(|t| {
        let ts = t.to_string();
        crate::record::stopped(job, &ts)
            || turn_capped(&ts)
            || (*t == latest && crate::budget::stopped_by_cap(job))
            || job.turn_file(&ts, TurnFile::QuestionLapsed).exists()
            || (crate::record::end(job, &ts).as_deref() == Some("done")
                && !job.turn_file(&ts, TurnFile::Timeout).exists())
    });
    let last = ended.unwrap_or(u64::MAX);
    let answer = crate::ask::host_path(job, "")
        .read_dir()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e
                .file_name()
                .to_string_lossy()
                .strip_prefix("resume-")?
                .parse::<u64>()
                .ok()?;
            let r: Receipt = serde_json::from_str(&read_state(&e.path()).ok()??).ok()?;
            (r.accepted && r.answered && r.through >= asked && n <= last).then_some((n, r))
        })
        .min_by_key(|(n, _)| *n);
    match answer {
        Some((
            _,
            Receipt {
                awaited: Some(what),
                ..
            },
        )) => {
            format!(
                "Closed: what the job awaited closed ({what}), so the question no longer waits."
            )
        }
        Some((_, r)) if r.deadline => {
            "Closed: no answer came by the deadline, so the job took its reversible default.".into()
        }
        Some(_) => "Closed: the question was answered.".into(),
        None => match ended {
            Some(t) if crate::record::stopped(job, &t.to_string()) => {
                "Closed: the job was stopped.".into()
            }
            Some(t)
                if turn_capped(&t.to_string())
                    || (t == latest && crate::budget::stopped_by_cap(job)) =>
            {
                "Closed: the job hit its budget cap.".into()
            }
            Some(t)
                if job
                    .turn_file(&t.to_string(), TurnFile::QuestionLapsed)
                    .exists() =>
            {
                "Closed: the question went unanswered past its timeout and the job is over.".into()
            }
            Some(_) => "Closed: the job ended.".into(),
            None => "Closed: the question was answered.".into(),
        },
    }
}

/// New outbox records keep text structurally separate from rendered policy.
/// A question can itself quote a policy paragraph without losing its words.
#[derive(serde::Serialize, serde::Deserialize)]
struct NoticeBody {
    text: String,
}

impl NoticeBody {
    fn original(job: &Job, turn: &str) -> Self {
        let mut body = crate::engine::answer(&job.turn_file(turn, TurnFile::Jsonl));
        // Keep argv below Linux's per-argument limit, on a UTF-8 boundary.
        if body.len() > 32_000 {
            let mut at = 32_000;
            while !body.is_char_boundary(at) {
                at -= 1;
            }
            body.truncate(at);
            body.push_str("\n[Full answer: proj log]");
        }
        Self {
            text: format!(
                "Job {} needs your answer. Reply with proj reply {}.\n\n{}",
                job.id, job.id, body
            ),
        }
    }

    fn write(&self, path: &Path) -> Result<(), String> {
        crate::state_reads::write(
            path,
            serde_json::to_string(self).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    }
}

/// Durable per-question outbox. An open is replayed idempotently, and asks
/// for another pass, while it stays open: `ensure` exits 0 whatever GitHub
/// does, and `pending` answers 0 for as long as the notice is kept, delivered
/// or not, so neither says the current notice reached its issue. A close is
/// forgotten, and stops asking, only when `pending` explicitly returns 1.
/// Keys belong to turns, never reused for a later question, even while an
/// older close is still pending.
/// Caller holds the job lock, including during resume rollback.
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
pub(crate) fn notify(cfg: &crate::config::Config, job: &Job) -> Result<bool, String> {
    use std::process::Command;
    recover(job)?;
    let Some(notifier) = &cfg.notify else {
        return Ok(false);
    };
    let Some(n) = job.turns() else {
        return Ok(false);
    };
    let latest = n
        .parse::<u64>()
        .map_err(|e| format!("invalid committed turn {n}: {e}"))?;
    let stopped = crate::record::stopped(job, &n);
    let capped = crate::budget::stopped_by_cap(job);
    let end = crate::record::end(job, &n);
    let pending_owner = crate::ask::host_path(job, "question-needs-owner").exists();
    // A one-way timeout publishes a synthetic done turn to release the job,
    // while its original question still needs the owner's decision.
    let lapsed = lapse(
        cfg,
        job,
        &n,
        stopped || capped,
        end.as_deref(),
        pending_owner,
    )?;
    let finished =
        stopped || capped || lapsed || (end.as_deref() == Some("done") && !pending_owner);
    // A question another job's notice already carries is hidden here, never
    // posted: the leader's names this job and its answer resumes it too. Hiding
    // is not closing, so the notice comes back if this job takes the lead.
    let leader = crate::ask::follows(job)?;
    let marker = read(&job.file(JobFile::OpenQuestion));
    let answered = read_state(&job.file(JobFile::QuestionAnsweredThrough))?
        .and_then(|s| s.trim_end_matches('\n').parse::<u64>().ok())
        .unwrap_or(0);
    let entries = committed_entries(job, latest)?;
    let last_ask = entries
        .iter()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".end")?;
            let t = stem.parse::<u64>().ok()?;
            (crate::record::end(job, stem).as_deref() == Some("ask")).then_some(t)
        })
        .max()
        .unwrap_or(0);
    let last_done = entries
        .iter()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".end")?;
            let t = stem.parse::<u64>().ok()?;
            // Ignore the timeout's synthetic completion, even after an
            // abandoned human resume publishes a newer failed turn. Earlier
            // completed conversations still bound the outstanding question.
            (crate::record::end(job, stem).as_deref() == Some("done")
                && (!pending_owner || t < last_ask))
                .then_some(t)
        })
        .max()
        .unwrap_or(0);
    // Legacy jobs have no answered-through file. Their saved prompts still
    // distinguish a new conversation turn from our automated continuation.
    let legacy_boundary = entries
        .iter()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let t = name.strip_prefix("prompt.")?.parse::<u64>().ok()?;
            // New resumes have host-owned intent records. Preparatory prompts
            // must not acknowledge a reply before the unit accepts it.
            if let Some(text) = read_state(&receipt_path(job, &t.to_string())).ok()? {
                let r: Receipt = serde_json::from_str(&text).ok()?;
                return (r.accepted && r.answered).then_some(r.through);
            }
            let prompt = read(&e.path())?;
            (!prompt.ends_with(OPEN_UPDATE) && !prompt.ends_with(LEGACY_OPEN_UPDATE))
                .then_some(t.saturating_sub(1))
        })
        .max()
        .unwrap_or(0);
    let closed_through = entries
        .iter()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".question-close")
                .or_else(|| name.strip_suffix(".question-closed"))?
                .parse::<u64>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    let boundary = answered
        .max(last_done)
        .max(legacy_boundary)
        .max(closed_through);
    // Recover the FIRST outstanding ask, including when no outbox could be
    // written before automated continuations. Older closes are independent.
    let source = if finished {
        None
    } else {
        marker
            .as_ref()
            .filter(|t| t.parse::<u64>().is_ok_and(|t| t > boundary && t <= latest))
            .cloned()
            .or_else(|| {
                entries
                    .iter()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let stem = name.strip_suffix(".end")?;
                        let t = stem.parse::<u64>().ok()?;
                        (t > boundary && crate::record::end(job, stem).as_deref() == Some("ask"))
                            .then_some(t)
                    })
                    .min()
                    .map(|t| t.to_string())
            })
    };
    let active = source.clone();
    if let Some(source) = source.filter(|t| crate::record::ended_down(job, t)) {
        // Keep the body before the marker: either write can fail and the next
        // pass reconstructs the same operation, with the same idempotency key.
        let path = job.turn_file(&source, TurnFile::Question);
        if !path.exists() {
            // The policy paragraph is not kept: each send renders the
            // effective one (below), which joins, merges and shifts change.
            NoticeBody::original(job, &source).write(&path)?;
        }
        crate::state_reads::write(job.file(JobFile::OpenQuestion), format!("{source}\n"))
            .map_err(|e| e.to_string())?;
    }
    // The open question's current policy (a released one's included) and
    // who else waits on it, rendered fresh for every send of its notice.
    let policy = crate::ask::open(job)?
        .map(|q| q.notice())
        .unwrap_or_default();
    let footer = crate::ask::footer(job)?;
    let mut retry = false;
    let mut errors = Vec::new();
    for entry in committed_entries(job, latest)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(turn) = name.strip_suffix(".question") else {
            continue;
        };
        let closing = job.turn_file(turn, TurnFile::QuestionClose);
        let closed = job.turn_file(turn, TurnFile::QuestionClosed);
        if closed.exists() {
            continue;
        }
        let key = notice_key(job.id, turn);
        let hidden = job.turn_file(turn, TurnFile::QuestionHidden);
        let outstanding = !finished && active.as_deref() == Some(turn);
        if outstanding && let Some(leader) = &leader {
            if read(&hidden).as_deref() == Some("closed") {
                continue;
            }
            let note = format!(
                "The same question is asked in job {leader}'s notice, which one reply answers for all."
            );
            let sent = Command::new(notifier).args(["close", &key, &note]).status();
            if !sent.as_ref().is_ok_and(|s| s.success()) {
                retry = true;
                errors.push(format!("question notification: {sent:?}"));
                continue;
            }
            if pending_confirmed_clear(notifier, &key) {
                if let Err(e) = crate::state_reads::write(&hidden, "closed\n") {
                    retry = true;
                    errors.push(e.to_string());
                }
            } else {
                retry = true;
            }
            continue;
        }
        if hidden.exists()
            && let Err(e) = crate::state_reads::remove(&hidden)
        {
            errors.push(e.to_string());
            continue;
        }
        // Only an accepted human resume clears the marker. Preparatory
        // writes preserve the question even when the starter dies. VM done doesn't
        // clear the marker, so completion is also checked independently.
        if finished || active.as_deref() != Some(turn) {
            // The cause is recorded once, with the intent, and replayed as is.
            if !closing.exists()
                && let Err(e) = crate::state_reads::write(
                    &closing,
                    format!("{}\n", close_reason(job, turn, latest)),
                )
            {
                errors.push(e.to_string());
                continue;
            }
        }
        let close = closing.exists();
        if !close {
            // An open is replayed until it closes: nothing confirms delivery.
            retry = true;
        }
        let result = if close {
            let said = match read_state(&closing) {
                Ok(Some(s)) if s.starts_with("Closed: ") => s.trim_end().to_owned(),
                // An intent from before the cause was recorded.
                Ok(_) => "The job no longer needs this answer.".to_owned(),
                Err(e) => {
                    errors.push(e.to_string());
                    continue;
                }
            };
            Command::new(notifier).args(["close", &key, &said]).status()
        } else {
            let body = match read_state(&entry.path()) {
                Ok(Some(body)) => body,
                Ok(None) => continue,
                Err(e) => {
                    errors.push(e.to_string());
                    continue;
                }
            };
            let body = match serde_json::from_str::<NoticeBody>(&body) {
                Ok(body) => body,
                Err(e) if body.starts_with('{') => {
                    errors.push(format!("unreadable question notice: {e}"));
                    continue;
                }
                Err(_) => {
                    // Upgrade a plain legacy entry once. The immediately
                    // preceding writer also cached policy-free text: when
                    // it matches the original, none of it is generated policy.
                    let original = NoticeBody::original(job, turn);
                    let known_original = body.strip_prefix(&original.text).is_some_and(|tail| {
                        tail.is_empty() || crate::ask::without_policy(tail) != tail
                    });
                    let body = NoticeBody {
                        text: if known_original {
                            original.text
                        } else {
                            crate::ask::without_policy(&body).to_owned()
                        },
                    };
                    if let Err(e) = body.write(&entry.path()) {
                        errors.push(e);
                        continue;
                    }
                    body
                }
            };
            let body = if active.as_deref() == Some(turn) {
                format!("{}{policy}{footer}", body.text)
            } else {
                body.text
            };
            Command::new(notifier)
                .args(["ensure", &key, "A project job needs an answer", &body])
                .status()
        };
        match result {
            Ok(s) if s.success() => (),
            other => {
                retry = true;
                errors.push(format!("question notification: {other:?}"));
                continue;
            }
        }
        if !close {
            continue;
        }
        if !pending_confirmed_clear(notifier, &key) {
            retry = true;
        } else if let Err(e) = crate::state_reads::write(&closed, "closed\n") {
            retry = true;
            errors.push(e.to_string());
        }
    }
    if errors.is_empty() {
        Ok(retry)
    } else {
        Err(errors.join("; "))
    }
}

/// Whether `notifier pending KEY` said explicitly (exit 1) that it keeps no
/// notice under KEY: closed, or never opened. Anything else (0 while one is
/// kept, an error, no answer) leaves a close to be asked again.
fn pending_confirmed_clear(notifier: &Path, key: &str) -> bool {
    std::process::Command::new(notifier)
        .args(["pending", key])
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.code() == Some(1))
}

#[cfg(test)]
mod tests;
