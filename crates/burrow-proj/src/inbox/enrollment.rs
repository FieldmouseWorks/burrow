//! Issue labels govern both enrollment and every later turn.
use super::{Pass, dirs, key, raw, say};
use crate::inbox::record::files;
use crate::record::JobFile;
use crate::{Fail, config::Inbox, github::api, held::Held, io_fail, job::Job, read};
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    path::Path,
};

/// Missing labels are an unreadable response, never evidence of removal.
pub(super) fn parked(inbox: &Inbox, issue: &Value) -> Result<Option<&'static str>, String> {
    let labels = issue["labels"]
        .as_array()
        .ok_or("issue labels are unavailable")?;
    let names = labels
        .iter()
        .map(|l| l["name"].as_str().ok_or("issue label name is unavailable"))
        .collect::<Result<Vec<_>, _>>()?;
    if names.contains(&super::triage::LATER) {
        Ok(Some("its issue is labelled later"))
    } else if !names.iter().any(|name| inbox.labels.contains_key(*name)) {
        Ok(Some("its issue has no engine label"))
    } else {
        Ok(None)
    }
}

/// The key the inbox's `kind` of job on issue `n` is held under (`proj run
/// --key KEY --join`): its worker (`issue`), or the job that sorts or plans
/// it (its role). One job of each kind at work an issue: a pass retried
/// after an error past the start (its record unwritten, say) joins the job
/// it started, and one started after that job has ended takes the key.
pub(super) fn job_key(kind: &str, repo: &str, n: &str) -> String {
    format!("inbox/{kind}/{}/{n}", burrow_process::job_key::repo(repo))
}

/// Whether `key` is one [`job_key`] gives for a job, of any kind, on one of
/// `repo`'s issues.
pub(super) fn of_repo(key: &str, repo: &str) -> bool {
    key.strip_prefix("inbox/")
        .and_then(|k| k.split_once('/'))
        .and_then(|(_, k)| k.rsplit_once('/'))
        .is_some_and(|(of, n)| {
            of == burrow_process::job_key::repo(repo)
                && !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
        })
}

/// A stopped issue is excluded from automatic admission until an explicit
/// engine enrollment is observed. `ready` alone cannot undo the owner's park.
fn parking_path(inbox: &Inbox, repo: &str, n: &str) -> std::path::PathBuf {
    super::record::files::parked(&inbox.state, &key(repo), n)
}
pub(super) fn mark_parked(inbox: &Inbox, repo: &str, n: &str) -> Result<(), String> {
    let _held = lock(inbox, repo, n)?;
    mark_parked_locked(inbox, repo, n)
}

/// Job locks precede this lock. Admission of a fresh worker holds only this
/// issue's lock until its first turn starts; it never locks an older worker.
fn lock(inbox: &Inbox, repo: &str, n: &str) -> Result<Held, String> {
    let path = inbox
        .state
        .join(".enrollment-locks")
        .join(key(repo).to_lowercase())
        .join(n);
    fs::create_dir_all(path.parent().expect("issue enrollment directory"))
        .map_err(|e| e.to_string())?;
    let held = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    Held::lock(held).map_err(|e| e.to_string())
}

fn mark_parked_locked(inbox: &Inbox, repo: &str, n: &str) -> Result<(), String> {
    let path = parking_path(inbox, repo, n);
    fs::create_dir_all(path.parent().expect("issue parking directory"))
        .map_err(|e| e.to_string())?;
    fs::write(path, "").map_err(|e| e.to_string())
}
/// Whether the job's latest turn was stopped: no turn of it starts again.
pub(super) fn stopped(job: &Job) -> bool {
    job.turns().is_some_and(|n| crate::record::stopped(job, &n))
}

/// A stopped worker its issue's labels parked, which the issue's next
/// enrollment replaces with a fresh one. One stopped by hand (`proj stop`)
/// on an issue still enrolled isn't: its issue is told so once instead
/// (jobs.rs).
pub(super) fn replaceable(inbox: &Inbox, job: &Job, repo: &str, n: &str) -> bool {
    stopped(job)
        && (crate::ask::host_path(job, "inbox-parked").exists()
            || parking_path(inbox, repo, n).exists())
}

pub(super) fn automatic_parked(inbox: &Inbox, repo: &str, issue: &Value) -> bool {
    parking_path(inbox, repo, &raw(&issue["number"])).exists()
        || issue["labels"].as_array().is_none_or(|labels| {
            labels.iter().any(|l| {
                l["name"]
                    .as_str()
                    .is_none_or(|name| name == super::triage::LATER)
            })
        })
}

/// Only inbox workers are governed by engine labels. Sorting workers and
/// standalone jobs have their own admission. The record covers old workers
/// that predate the inbox-issue marker; modern ones keep their source after
/// retirement, so even an explicit reply cannot revive the stopped worker.
fn source(job: &Job) -> Result<Option<(String, String)>, String> {
    if let Some(source) = read(&crate::ask::host_path(job, "inbox-issue")) {
        return crate::github::target(&source)
            .map(Some)
            .ok_or_else(|| format!("proj: {}'s inbox issue is invalid", job.id));
    }
    if job.file(JobFile::InboxIssue).exists() {
        let source = read(&crate::ask::host_path(job, "source"))
            .or_else(|| crate::job::Schedule::peek(job).ok().and_then(|s| s.link));
        return source
            .as_deref()
            .and_then(crate::github::target)
            .map(Some)
            .ok_or_else(|| format!("proj: {}'s inbox issue is unavailable", job.id));
    }
    let Some(inbox) = &job.cfg.inbox else {
        return Ok(None);
    };
    let source = worker_records(&inbox.state)
        .into_iter()
        .find(|d| files::job(d).as_deref() == Some(job.id))
        .and_then(|d| files::issue(&d))
        .as_deref()
        .and_then(crate::github::target);
    if let Some((repo, n)) = &source {
        remember(job, repo, n)?;
    }
    Ok(source)
}

pub(super) fn worker_records(state: &Path) -> Vec<std::path::PathBuf> {
    dirs(state, "")
        .into_iter()
        .chain(super::retirement::records(state))
        .collect()
}

/// Preserve legacy association after the inbox record is retired.
pub(super) fn remember(job: &Job, repo: &str, n: &str) -> Result<(), String> {
    crate::ask::ensure(job)?;
    let source = format!("{repo}#{n}");
    if read(&crate::ask::host_path(job, "inbox-issue")).as_deref() == Some(source.as_str()) {
        return Ok(());
    }
    crate::swap(
        &crate::ask::host_path(job, "inbox-issue"),
        &format!("{source}\n"),
    )
    .map_err(|e| e.to_string())
}

pub(crate) enum Admission {
    Ready,
    Stopped(String),
}

/// Turn callers report terminal parking as a refusal; repository release
/// treats it as success. A failed read or failed stop stays an error to retry.
pub(crate) fn admit(job: &Job) -> Result<(), String> {
    match check(job)? {
        Admission::Ready => Ok(()),
        Admission::Stopped(message) => Err(message),
    }
}

/// Under the turn-start lock, before writing a prompt or consuming a question.
/// Stopping here closes the race with an inbox label event not yet processed.
pub(crate) fn check(job: &Job) -> Result<Admission, String> {
    // The inbox holds the issue enrollment lock and checks live labels while
    // admitting a first turn. Resumes take the same lock before reading labels.
    if job.turns().is_none() {
        return Ok(Admission::Ready);
    }
    let Some((repo, n)) = source(job)? else {
        return Ok(Admission::Ready);
    };
    if stopped(job) {
        return Ok(Admission::Stopped(format!(
            "proj: {} is stopped; relabelling starts a fresh job",
            job.id
        )));
    }
    let inbox = job
        .cfg
        .inbox
        .as_ref()
        .ok_or("proj: inbox configuration is unavailable")?;
    let _held = lock(inbox, &repo, &n)?;
    let issue = api(job.cfg, &format!("repos/{repo}/issues/{n}"))
        .ok_or_else(|| format!("proj: cannot check {repo}#{n}'s labels; no turn started"))?;
    if let Some(why) = parked(inbox, &issue)? {
        let message = format!(
            "proj: stopping {}: {why} ({repo}#{n}); no turn started",
            job.id
        );
        eprintln!("{message}");
        mark_parked_locked(inbox, &repo, &n)?;
        crate::ask::ensure(job)?;
        crate::swap(&crate::ask::host_path(job, "inbox-parked"), why).map_err(|e| e.to_string())?;
        crate::cmd::halt(job.cfg, job, false).map_err(|e| {
            e.say
                .unwrap_or_else(|| format!("proj stop failed (exit {})", e.code))
        })?;
        crate::job::kick(job.cfg, [format!("proj-inbox/{repo}")]);
        return Ok(Admission::Stopped(message));
    }
    Ok(Admission::Ready)
}

impl Pass<'_> {
    /// A list or a previous REST read cannot restore enrollment. Serialize a
    /// fresh label read and restoration with resume-side parking, retaining
    /// the verified task text. The caller holds the guard through first launch.
    pub(super) fn enroll(&self, repo: &str, issue: &Value) -> Result<(Held, Value), Fail> {
        let n = raw(&issue["number"]);
        let held = lock(self.inbox, repo, &n).map_err(|e| Fail::new(1, e))?;
        let current = api(self.cfg, &format!("repos/{repo}/issues/{n}"))
            .ok_or_else(|| Fail::new(1, format!("proj-inbox: cannot check {repo}#{n}'s labels")))?;
        if let Some(why) = parked(self.inbox, &current).map_err(|e| Fail::new(1, e))? {
            mark_parked_locked(self.inbox, repo, &n).map_err(|e| Fail::new(1, e))?;
            return Err(Fail::new(1, format!("proj-inbox: no worker: {why}")));
        }
        let mark = parking_path(self.inbox, repo, &n);
        match fs::remove_file(&mark) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(io_fail(&mark, e)),
        }
        let mut enrolled = issue.clone();
        enrolled["labels"] = current["labels"].clone();
        Ok((held, enrolled))
    }

    /// Reconcile parking before posting answers, recovering questions or
    /// skipping a running/repository-paused job. A missing list entry is
    /// checked directly: losing the last engine label removes it from the list.
    pub(super) fn stop_parked(
        &mut self,
        repo: &str,
        n: &str,
        id: &str,
        d: &Path,
        issue: &Value,
    ) -> Result<bool, Fail> {
        match parked(self.inbox, issue) {
            Ok(None) => Ok(false),
            Ok(Some(why)) => {
                eprintln!("proj-inbox: stopping {id}: {why} ({repo}#{n})");
                mark_parked(self.inbox, repo, n).map_err(|e| Fail::new(1, e))?;
                self.retire_record(repo, n, id, d)?;
                Ok(true)
            }
            Err(why) => {
                eprintln!("proj-inbox: cannot check {repo}#{n}: {why}");
                self.miss(repo);
                Ok(true)
            }
        }
    }

    pub(super) fn retire_record(
        &mut self,
        repo: &str,
        n: &str,
        id: &str,
        d: &Path,
    ) -> Result<(), Fail> {
        let job = Job::new(self.cfg, id);
        if job.dir.is_dir() {
            let _held = job
                .lock()
                .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
            remember(&job, repo, n).map_err(|e| Fail::new(1, e))?;
        }
        let root = super::record::files::retired(&self.inbox.state, &key(repo), n);
        fs::create_dir_all(&root).map_err(|e| io_fail(&root, e))?;
        let retired = root.join(id);
        fs::rename(d, &retired).map_err(|e| io_fail(&retired, e))?;
        self.retire(repo, n, id, &retired)
    }

    /// New issues become jobs.
    pub(super) fn new_issues(&mut self, repo: &str, open: &[Value]) -> Result<(), Fail> {
        for issue in open {
            let n = raw(&issue["number"]);
            let d = self.inbox.state.join(format!("{}-{n}", key(repo)));
            match parked(self.inbox, issue) {
                Ok(None) => (),
                Ok(Some(_)) => {
                    if files::drained(&d) && !files::has_job(&d) {
                        mark_parked(self.inbox, repo, &n).map_err(|e| Fail::new(1, e))?;
                        fs::remove_dir_all(&d).map_err(|e| io_fail(&d, e))?;
                    }
                    continue;
                }
                Err(_) => {
                    self.miss(repo);
                    continue;
                }
            }
            let retiring = super::record::files::retired(&self.inbox.state, &key(repo), &n);
            if dirs(&retiring, "").iter().any(|d| {
                files::job(d).is_some_and(|id| {
                    let job = Job::new(self.cfg, &id);
                    job.dir.is_dir() && !stopped(&job)
                })
            }) {
                self.retry(repo);
                continue;
            }
            if let Some(id) = files::job(&d) {
                if !replaceable(self.inbox, &Job::new(self.cfg, &id), repo, &n) {
                    continue;
                }
                self.retire_record(repo, &n, &id, &d)?;
            }
            let opener = raw(&issue["user"]["login"]);
            if !self.opened_by_ours(issue) && !self.generated_child(repo, issue) {
                let said = format!(
                    "No job for this issue: it was opened by `{opener}`, and only an issue opened by one of {}'s authors ({}) starts one. For a job to start, one of them has to open the issue.",
                    self.inbox.host,
                    burrow_github::author_names(&self.inbox.authors, ", "),
                );
                self.refuse(repo, &n, &said, &d)?;
                continue;
            }
            if self.outside(issue) {
                let said = format!(
                    "No job for this issue: it's labelled `{}`, so it carries text from outside {}'s authors, whoever opened it, and no agent reads it. To hand the work on, open an issue of your own that says what to do.",
                    self.inbox.outside_label, self.inbox.host,
                );
                self.refuse(repo, &n, &said, &d)?;
                continue;
            }
            // Comments already there are part of the task; replies after
            // this are turns.
            let Some(written) = self.written(repo, issue) else {
                self.miss(repo);
                continue;
            };
            let issue = &written.issue;
            let comments = &written.comments;
            if self.inbox.planning
                && (!self.approved_input(repo, &n, &self.issue_text(repo, issue, comments))
                    || !self.child_admissible(repo, &n))
            {
                continue;
            }
            match self.check_open_closing_pr(repo, &n) {
                super::closing_pr::OpenClosingPr::None => {}
                super::closing_pr::OpenClosingPr::Open(_) => {
                    if files::drained(&d) && !files::has_job(&d) {
                        let _ = fs::remove_dir_all(&d);
                    }
                    continue;
                }
                super::closing_pr::OpenClosingPr::Unknown => {
                    self.miss(repo);
                    continue;
                }
            }
            let id = match self.start(repo, issue, comments) {
                Ok(id) => id,
                Err(f) => {
                    say(f);
                    self.retry(repo);
                    continue;
                }
            };
            let seen = comments.iter().filter_map(|c| c["id"].as_i64()).max();
            fs::create_dir_all(&d).map_err(|e| io_fail(&d, e))?;
            files::mark(&d, files::File::Issue).put(format!("{repo}#{n}\n"))?;
            files::mark(&d, files::File::Job).put(format!("{id}\n"))?;
            files::mark(&d, files::File::Answered).put("0\n")?;
            files::mark(&d, files::File::Seen).put(format!("{}\n", seen.unwrap_or(0)))?;
            // What it was handed, so it's closed with the issue only as long
            // as the issue is still that (jobs.rs).
            Self::hand_written(&d, &self.issue_text(repo, issue, comments), &written)?;
            // Said on the issue, or tried again next pass.
            files::mark(&d, files::File::Unannounced).put("")?;
        }
        Ok(())
    }
}
