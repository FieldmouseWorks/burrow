//! A pass's look at the jobs it already has for a repo's issues: each turn's
//! answer posted, a cut-off turn carried on, the job ended with its issue,
//! and replies handed on.

use crate::inbox::record::files::{self, File};
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::{CUT_OFF, Pass, dirs, key, raw, say, seconds, trimmed};
use crate::cmd::{halt, reply, reply_answer, unstick};
use crate::github::api;
use crate::job::Job;
use crate::record::{JobFile, TurnFile};
use crate::{Fail, filled, io_fail, now, read};

impl Pass<'_> {
    /// Jobs already running for this repo's issues.
    #[expect(clippy::too_many_lines, reason = "legacy; split by job")]
    pub(super) fn jobs(&mut self, repo: &str, p: &str, open: &[Value]) -> Result<(), Fail> {
        // A job carries on only while an agent may still read its issue: one
        // since labelled outside text, or whose opener is no longer one of
        // the authors, is stopped at once, queued or running, and its record
        // goes, the next look at the issue (new_issues) saying why.
        self.retired(repo)?;
        let listed = open;
        let open: Vec<Value> = open
            .iter()
            .filter(|i| self.eligible(repo, i))
            .cloned()
            .collect();
        let open = open.as_slice();
        'jobs: for d in dirs(&self.inbox.state, &format!("{}-", key(repo))) {
            let Some(id) = files::job(&d).filter(|j| !j.is_empty()) else {
                continue;
            };
            let issue = files::issue(&d).unwrap_or_default();
            let Some((of, n)) = issue.rsplit_once('#') else {
                continue;
            };
            // Missing from a pass's issues because it didn't ask for it, not
            // because it closed.
            if of != repo || !self.in_scope(n) {
                continue;
            }
            // A job dir removed by hand: that job is over. The issue's record
            // goes with it, and one still open is taken up afresh next pass.
            let job = Job::new(self.cfg, &id);
            if !job.dir.is_dir() {
                let _ = fs::remove_dir_all(&d);
                continue;
            }
            let fetched;
            let observed = match listed.iter().find(|i| raw(&i["number"]) == n) {
                Some(issue) => issue,
                None => {
                    fetched = api(self.cfg, &format!("repos/{repo}/issues/{n}"));
                    let Some(issue) = fetched.as_ref() else {
                        self.miss(repo);
                        continue;
                    };
                    issue
                }
            };
            if self.stop_parked(repo, n, &id, &d, observed)? {
                continue;
            }
            if self.cfg.paused(repo) || crate::policy::parked(&job) {
                continue;
            }
            if files::unannounced(&d) {
                if self.post(repo, n, &format!("On it: `proj` job `{id}` in {p}.")) {
                    let _ = files::mark(&d, File::Unannounced).remove();
                } else {
                    self.miss(repo);
                }
            }
            {
                let _held = job
                    .lock()
                    .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                if let Err(e) = crate::question::recover(&job) {
                    eprintln!("proj question recovery: {e}");
                    self.retry(repo);
                    continue;
                }
            }
            // Keep existing open inbox jobs aligned with current routing:
            // enabling ownerRole clears legacy label pins, and removing
            // ownerRole restores label routing.
            if let Some((role, engine)) = open
                .iter()
                .find(|i| raw(&i["number"]) == n)
                .map(|i| self.routing(i))
                .filter(|(role, engine)| role.is_some() || engine.is_some())
            {
                let _held = job
                    .lock()
                    .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                crate::job::Request::set_routing(&job, role, engine)
                    .map_err(|e| Fail::new(1, e))?;
            }
            // The state and the turn count, read together: a turn starts
            // (proj reply, proj _watch) holding the job's lock, and halfway
            // through it the count names the new turn while the state is
            // still the last one's.
            let (st, turns) = {
                let _held = job
                    .read_lock()
                    .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                let turns: i64 = job.turns().and_then(|t| t.parse().ok()).unwrap_or(0);
                (job.state(), turns)
            };
            let busy = matches!(st.as_str(), "queued" | "running");
            // Barred, as the list has it; or, for a turn still to finish whose
            // issue the list hasn't (closed, or its label taken off), as
            // GitHub says now: closing it lets the turn finish only while
            // its issue may still be read.
            let split_pending = crate::planning::admit(&job).is_err();
            let budget_capped = crate::budget::is_capped(&job);
            if !self.eligible(repo, observed) {
                let _held = job
                    .lock()
                    .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                super::enrollment::remember(&job, repo, n).map_err(|e| Fail::new(1, e))?;
                if let Err(f) = halt(self.cfg, &job, false) {
                    say(f);
                    self.retry(repo);
                    continue;
                }
                let _ = fs::remove_dir_all(&d);
                continue;
            }

            // Every turn that has finished gets its answer on the issue, in
            // order: all but the one queued or running now. A job that proj
            // _watch resumed before this pass still has the answer it gave
            // before posted.
            let last = if busy { turns - 1 } else { turns };
            let mut k: i64 = files::answered(&d)
                .and_then(|a| a.parse().ok())
                .unwrap_or(0);
            // The latest turn, cut off, carries on in its own conversation
            // while the issue is open, twice in a row at most (proj says
            // whether it was, under the lock it starts the next turn under),
            // and the issue hears so. In a row: the turn the last carrying on
            // started (revived has it, and how many in a row led to it) is
            // the one cut off now.
            let now_open = open.iter().find(|i| raw(&i["number"]) == n);
            let mut rv = revived(&d);
            let streak = if rv.0 == Some(turns) { rv.1 } else { 0 };
            let mut revive = false;
            // A failed turn with no session never started a conversation to
            // reply to: restart it even if an earlier pass already posted its
            // failure comment (k >= turns), bounded by streak < 2 unless an
            // owner question is waiting.
            let sessionless = !filled(&job.file(JobFile::Session));
            if !split_pending
                && !budget_capped
                && st == "failed"
                && streak < 2
                && let Some(listed_now) = now_open
            {
                if sessionless {
                    if !crate::ask::host_path(&job, "question-needs-owner").exists() {
                        let Some(written) = self.written(repo, listed_now) else {
                            self.miss(repo);
                            continue;
                        };
                        if self.stop_parked(repo, n, &id, &d, &written.issue)? {
                            continue;
                        }
                        if written.issue["state"] != "open" || !self.eligible(repo, &written.issue)
                        {
                            continue;
                        }
                        let Some(new_id) = self.restart_without_session(
                            repo,
                            n,
                            &job,
                            &d,
                            &written.issue,
                            &written.comments,
                        )?
                        else {
                            continue;
                        };
                        files::mark(&d, File::Revived).put(format!("1 {}\n", streak + 1))?;
                        let newest = written
                            .comments
                            .iter()
                            .filter_map(|c| c["id"].as_i64())
                            .max()
                            .unwrap_or(0);
                        files::mark(&d, File::Seen).put(format!("{newest}\n"))?;
                        Self::hand_written(
                            &d,
                            &self.issue_text(repo, &written.issue, &written.comments),
                            &written,
                        )?;
                        let _ = new_id;
                        continue 'jobs;
                    }
                } else if k < turns {
                    match reply(self.cfg, &id, CUT_OFF, true, Some(&turns.to_string())) {
                        Ok(()) => {
                            revive = true;
                            rv = (Some(turns + 1), streak + 1);
                            files::mark(&d, File::Revived).put(format!(
                                "{} {}\n",
                                turns + 1,
                                streak + 1
                            ))?;
                        }
                        // Not cut off: its answer, or what it ended on, is posted.
                        Err(f) if f.code == 3 => say(f),
                        // Cut off, but its next turn couldn't start (proj said
                        // why): neither posted nor counted, it's tried again in
                        // five minutes.
                        Err(f) => {
                            say(f);
                            self.retry(repo);
                            continue;
                        }
                    }
                }
            }
            if !self.answers(repo, n, &job, &d, last, Some(&st))? {
                continue 'jobs;
            }
            k = k.max(last);
            self.deliver_budget_reports(repo, n, &job);
            if budget_capped {
                continue 'jobs;
            }
            if let Err(error) = crate::ask::visibility(self.cfg, &job) {
                eprintln!("proj question: {error}");
                self.retry(repo);
            }
            let needs_owner = crate::ask::host_path(&job, "question-needs-owner").exists();
            // Labelled to wait in no line: the job is made one that doesn't
            // (proj unstick), whatever it's doing, and again every pass. That
            // tells the watchdog afresh, since a turn begun before the switch
            // that brought proj unstick writes the job's waits without it, and
            // its own stall would go back on the issue it's the job of. A turn
            // of it still in line leaves it at its next look, every later turn
            // takes that slot, and one running carries on.
            if now_open.is_some_and(|i| self.lane(i))
                && let Err(f) = unstick(self.cfg, &id)
            {
                say(f);
                self.retry(repo);
                continue;
            }
            if busy {
                continue;
            }
            if self.inbox.planning
                && let Some(split_turn) = crate::planning::pending_split(&job)
                && let Some(parent) = now_open
            {
                {
                    let _held = job
                        .lock()
                        .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                    if job.turns().as_deref() != Some(&turns.to_string())
                        || matches!(job.state().as_str(), "queued" | "running")
                    {
                        self.retry(repo);
                        continue;
                    }
                    crate::state_reads::write(
                        job.file(JobFile::PlanningHold),
                        "finishing the task split\n",
                    )
                    .map_err(|e| io_fail(&job.file(JobFile::PlanningHold), e))?;
                }
                let Some(written) = self.written(repo, parent) else {
                    self.miss(repo);
                    continue;
                };
                let input = self.issue_text(repo, &written.issue, &written.comments);
                if !Self::handed(&d, &input) {
                    // Explicitly invalidate the proposal, preserving its data and
                    // all partial creation receipts. Normal reply delivery below
                    // will hand the updated verified task to the worker next pass.
                    let _held = job
                        .lock()
                        .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                    if job.turns().as_deref() != Some(&turns.to_string())
                        || matches!(job.state().as_str(), "queued" | "running")
                    {
                        self.retry(repo);
                        continue;
                    }
                    // Intent still bars admission if we crash before the rename.
                    match crate::state_reads::remove(job.file(JobFile::PlanningHold)) {
                        Ok(()) => (),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                        Err(e) => return Err(io_fail(&job.file(JobFile::PlanningHold), e)),
                    }
                    let split = job.turn_file(&split_turn, TurnFile::Split);
                    let invalid_split = job.turn_file(&split_turn, TurnFile::SplitInvalid);
                    crate::state_reads::rename_in_dir(
                        &job.dir,
                        split
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                        invalid_split
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                    )
                    .map_err(|e| io_fail(&split, e))?;
                    self.retry(repo);
                    continue;
                }
                let Some(text) = read(&job.turn_file(&split_turn, TurnFile::Split)) else {
                    self.retry(repo);
                    continue;
                };
                let parsed = crate::planning::parse(&text);
                let invalid = match &parsed {
                    Err(reason) => Some(reason.clone()),
                    Ok(tasks) => match self.validate_split_issues(repo, n, tasks) {
                        Ok(()) => None,
                        Err(super::plans::SplitFail::Retry) => {
                            self.miss(repo);
                            continue;
                        }
                        Err(super::plans::SplitFail::Invalid(reason)) => Some(reason),
                    },
                };
                if let Some(reason) = invalid {
                    eprintln!("proj-inbox: {repo}#{n}: invalid split: {reason}");
                    let partial = parsed
                        .as_ref()
                        .map(|tasks| self.incomplete_split_partial(repo, n, &input, tasks))
                        .unwrap_or_default();
                    let body = super::plans::invalid_split_message(&reason, &partial);
                    let marker =
                        super::plans::invalid_split_marker(repo, n, &id, Some(&split_turn));
                    if !self.post_marked_once(repo, n, &marker, &body) {
                        self.miss(repo);
                        continue;
                    }
                    if let Ok(tasks) = &parsed
                        && !self.abort_incomplete_split(repo, n, &input, tasks)
                    {
                        self.retry(repo);
                        continue;
                    }
                    if !self.add_label(repo, n, super::triage::LATER) {
                        self.miss(repo);
                        continue;
                    }
                    self.clear_worker_split(repo, n);
                    super::enrollment::mark_parked(self.inbox, repo, n)
                        .map_err(|e| Fail::new(1, e))?;
                    {
                        let _held = job
                            .lock()
                            .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                        match crate::state_reads::remove(job.file(JobFile::PlanningHold)) {
                            Ok(()) => (),
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                            Err(e) => return Err(io_fail(&job.file(JobFile::PlanningHold), e)),
                        }
                        let split = job.turn_file(&split_turn, TurnFile::Split);
                        let invalid_split = job.turn_file(&split_turn, TurnFile::SplitInvalid);
                        crate::state_reads::rename_in_dir(
                            &job.dir,
                            split
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or_default(),
                            invalid_split
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or_default(),
                        )
                        .map_err(|e| io_fail(&split, e))?;
                    }
                    self.retire_record(repo, n, &id, &d)?;
                    continue;
                }
                let tasks = parsed.expect("validated split tasks");
                if !self.begin_worker_split(repo, &written.issue)
                    || !self.prepare_plan(repo, n, &input, &tasks)
                    || !self.split_children(repo, n, &tasks)
                {
                    self.miss(repo);
                    continue;
                }
                // Children no longer need their parent's worker or drain slot.
                // Keep the plan/receipts independently of the retired record.
                self.retire_record(repo, n, &id, &d)?;
                continue;
            }
            if split_pending && now_open.is_some() {
                continue;
            }

            // Closed, or the label taken off: done with it, and so is its
            // job, which nothing it awaits brings back. A job that couldn't
            // be stopped (proj stop says why) is tried again in five minutes;
            // the rest are still seen to.
            let Some(listed_now) = now_open else {
                // A child closed before its finished job's close keeps the
                // PR that job awaited: the record goes, the evidence stays.
                if !self.keep_landing(repo, n, &job, &d, observed) {
                    self.miss(repo);
                    continue;
                }
                self.retire_record(repo, n, &id, &d)?;
                continue;
            };

            // Carried on: replies wait for the next pass, which its turn's end
            // kicks.
            if revive {
                continue;
            }

            // Replies since the last turn continue the job. Only once they're
            // a minute old: closing with a comment posts the comment first,
            // and the issue list can show an issue open for a few seconds
            // after it closed. So the issue is asked for again too, before
            // the reply is handed on.
            let seen: i64 = files::seen(&d).and_then(|s| s.parse().ok()).unwrap_or(0);
            let Some(written) = self.written(repo, listed_now) else {
                self.miss(repo);
                continue;
            };
            let safe_issue = &written.issue;
            let all = &written.comments;
            let listed_now = safe_issue;
            let before = jiff::Timestamp::from_second(now() - 60)
                .map(|t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
                .unwrap_or_default();
            let made = |c: &Value| c["created_at"].as_str().unwrap_or_default().to_owned();
            let after = |c: &Value| c["id"].as_i64().is_some_and(|i| i > seen);
            // What the job has had (whatever their age: a job's first turn
            // is handed every comment there is), and the replies since that
            // are a minute old.
            let comments: Vec<Value> = all
                .iter()
                .filter(|c| !after(c) || made(c) < before)
                .cloned()
                .collect();
            // A newer reply is handed on once it's a minute old: one of the
            // authors', never the inbox's own answer.
            let young = all
                .iter()
                .filter(|c| after(c) && made(c) >= before && self.heard(c))
                .filter_map(|c| seconds(&made(c)))
                .min();
            if let Some(young) = young {
                self.book(repo, young + 61);
            }
            let msg: Vec<String> = comments
                .iter()
                .filter(|c| after(c) && self.heard(c))
                .map(|c| {
                    format!(
                        "{} replied on the issue:\n\n{}",
                        raw(&c["user"]["login"]),
                        raw(&c["body"])
                    )
                })
                .collect();
            let msg = trimmed(&msg.join("\n\n"));
            let newest = comments
                .iter()
                .filter_map(|c| c["id"].as_i64())
                .max()
                .unwrap_or(seen);
            // What the job has had of the issue: its title and text, and the
            // authors' comments up to the last it was handed.
            let had: Vec<Value> = all.iter().filter(|c| !after(c)).cloned().collect();
            // Finished (its last turn ran to its end and said so with `proj
            // done`, not `ask` or `await`), every answer posted and no reply
            // since: the issue may be closed with it, so what's open is what's
            // still to do. The stuck issue isn't the job's to close: the
            // steward closes it once nothing is stuck.
            // A task list's child closes once its landed PR is tied to it,
            // even in the repair lane: the list's sequencer would close it.
            let completed = !needs_owner
                && msg.is_empty()
                && young.is_none()
                && k >= turns
                && st == "done"
                && crate::record::end(&job, &turns.to_string()).as_deref() == Some("done");
            let closing = if completed
                && (!self.lane(listed_now)
                    || n.parse()
                        .is_ok_and(|c| self.inbox.planning && self.is_child(repo, c)))
            {
                self.child_can_close(repo, n, Some(&job))
            } else {
                super::plans::Closing::No
            };
            let closable = closing.closes();
            // Stopped, with a conversation no turn continues again: no reply
            // is handed on, the issue hears why once, and no pass retries it.
            // One with no session is started over below, as ever.
            let stopped = super::enrollment::stopped(&job) && filled(&job.file(JobFile::Session));
            if stopped && !closable {
                self.tell_stopped(repo, n, &job, &d)?;
                continue;
            }
            if written.machine_body_edits.is_some()
                && !files::has_body_edits(&d)
                && Self::handed(&d, &self.issue_text(repo, listed_now, &had))
            {
                Self::put_body_edits(&d, &written)?;
            }
            let listed_changed = !self.same_handed(&d, repo, listed_now, &had, &written);
            if closable
                || !msg.is_empty()
                || listed_changed
                || job
                    .turn_file(&turns.to_string(), TurnFile::SplitInvalid)
                    .exists()
            {
                // Decided on the issue as GitHub has it now, not as the list
                // read before this pass started jobs had it.
                let Some(now_issue) = api(self.cfg, &format!("repos/{repo}/issues/{n}")) else {
                    self.miss(repo);
                    continue;
                };
                if self.stop_parked(repo, n, &id, &d, &now_issue)? {
                    continue;
                }
                // A later REST read may have observed an edit after our verified
                // snapshot. Never overwrite that signal and close stale work.
                if !written.matches(&now_issue) {
                    self.retry(repo);
                    continue;
                }
                let mut now_issue = now_issue;
                now_issue["title"] = safe_issue["title"].clone();
                now_issue["body"] = safe_issue["body"].clone();
                if now_issue["state"] != "open" || !self.eligible(repo, &now_issue) {
                    continue;
                }
                // Not what the job's record says it was handed (the title or
                // text edited, a comment it had edited or deleted, or a
                // record from before what it was handed was kept): changed,
                // and the job is handed the issue as it stands, replies and
                // all, rather than the issue closed. A machine author's own
                // body edits to its own issue don't count as changed.
                let changed = !self.same_handed(&d, repo, &now_issue, &had, &written)
                    || job
                        .turn_file(&turns.to_string(), TurnFile::SplitInvalid)
                        .exists();
                // Closed with the job, and the job stopped, under the lock
                // turns start under: a reply (proj reply, proj _watch) that
                // started a turn since the look above leaves the issue open,
                // and none starts between the close and the stop. Reopening
                // it starts a job afresh from the issue as it stands.
                if closable && !changed {
                    let held = job
                        .lock()
                        .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
                    let still: i64 = job.turns().and_then(|t| t.parse().ok()).unwrap_or(0);
                    if still == turns
                        && job.state() == "done"
                        && crate::record::end(&job, &turns.to_string()).as_deref() == Some("done")
                    {
                        super::enrollment::remember(&job, repo, n).map_err(|e| Fail::new(1, e))?;
                        let awaited = matches!(closing, super::plans::Closing::Awaited(_));
                        if awaited && !super::plans::declared_done(&job) {
                            drop(held);
                            self.retry(repo);
                            continue;
                        }
                        let Some(closed_now) = self.closed_issue(repo, n, "completed") else {
                            drop(held);
                            self.miss(repo);
                            continue;
                        };
                        // What the job awaited becomes the child's now, before
                        // the job is let go and the list sequenced, bound to
                        // the closure GitHub answered with, if that's the text
                        // the completion was checked against; edited since,
                        // it isn't kept. When it can't be kept here (no
                        // closure in the answer, or not written), the record
                        // stays and the close's own pass keeps it under the
                        // closed child's checks (keep_landing).
                        if awaited
                            && closed_now["state"] == "closed"
                            && closed_now["closed_at"].is_string()
                            && written.matches(&closed_now)
                        {
                            if !n
                                .parse()
                                .is_ok_and(|c| self.keep_awaited(repo, c, &job, &closed_now))
                            {
                                drop(held);
                                self.retry(repo);
                                continue;
                            }
                        } else if awaited && !closed_now["closed_at"].is_string() {
                            drop(held);
                            self.book(repo, crate::now());
                            continue;
                        }
                        if let Err(f) = halt(self.cfg, &job, false) {
                            drop(held);
                            say(f);
                            self.retry(repo);
                            continue;
                        }
                        drop(held);
                        let _ = fs::remove_dir_all(&d);
                        continue;
                    }
                }
                let whole = self.issue_text(repo, &now_issue, &comments);
                let human_reply = comments
                    .iter()
                    .any(|c| after(c) && self.heard(c) && c["user"]["type"] != "Bot");
                let msg = if changed {
                    format!(
                        "The issue has changed since you were handed it: its title or text edited, or a comment on it added, edited or deleted. Any stale split proposal has been invalidated; its original tasks remain in your turn's split-invalid file and any existing children and creation receipts are retained by the host. Reassess the updated task before declaring a split again. As it stands now:\n\n{whole}"
                    )
                } else {
                    msg
                };
                if stopped {
                    self.tell_stopped(repo, n, &job, &d)?;
                    continue;
                }
                if needs_owner && !human_reply {
                    continue;
                }
                let resumed = if msg.is_empty() {
                    Ok(())
                } else if human_reply {
                    reply_answer(self.cfg, &id, &msg, true)
                } else {
                    reply(self.cfg, &id, &msg, true, None)
                };
                if resumed.is_err() {
                    // Woken by what it awaits (proj _watch) since it was
                    // looked at, or its turn couldn't start: the reply waits
                    // for the next pass, in five minutes (a turn that did
                    // start kicks one sooner when it ends).
                    if filled(&job.file(JobFile::Session)) {
                        self.retry(repo);
                        continue;
                    }
                    if self
                        .restart_without_session(repo, n, &job, &d, &now_issue, &comments)?
                        .is_none()
                    {
                        continue;
                    }
                }
                if !msg.is_empty() {
                    Self::hand_written(&d, &whole, &written)?;
                }
            }
            files::mark(&d, File::Seen).put(format!("{newest}\n"))?;
        }
        Ok(())
    }
}

impl Pass<'_> {
    /// Kept in the job's record (`d`): what it's been handed of its issue now,
    /// together with the body-edit watermark for machine-authored issues.
    pub(super) fn hand_written(
        d: &Path,
        input: &str,
        written: &super::written::Written,
    ) -> Result<(), Fail> {
        Self::hand(d, input)?;
        Self::put_body_edits(d, written)
    }

    fn put_body_edits(d: &Path, written: &super::written::Written) -> Result<(), Fail> {
        let mark = files::mark(d, File::BodyEdits);
        let Some(edits) = written.machine_body_edits else {
            match mark.remove() {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(mark.fail(e)),
            }
        };
        let text = serde_json::to_string(&files::BodyEdits {
            body: super::issue_body(&written.issue),
            total: edits.total,
            by_others: edits.by_others,
            deleted: edits.deleted,
        })
        .expect("body edits json");
        mark.swap(&format!("{text}\n")).map_err(|e| mark.fail(e))
    }

    /// Whether the issue still matches what its job was handed: exact match,
    /// or body-only edits by the opener itself when the opener is one of
    /// `inbox.authors`'s machine accounts and `written.rs` verified the full
    /// edit history.
    fn same_handed(
        &self,
        d: &Path,
        repo: &str,
        issue: &Value,
        had: &[Value],
        written: &super::written::Written,
    ) -> bool {
        let Ok(kept) = files::input(d) else {
            return false;
        };
        if kept == self.issue_text(repo, issue, had) {
            return true;
        }
        let Some(now_edits) = written.machine_body_edits else {
            return false;
        };
        let Some(had_edits) = files::body_edits(d) else {
            return false;
        };
        now_edits.total > had_edits.total
            && now_edits.by_others == had_edits.by_others
            && now_edits.deleted == had_edits.deleted
            && self.issue_text_with_body(repo, issue, &had_edits.body, had) == kept
    }

    /// Retire a job whose first turn never recorded a session and start over
    /// from the issue as it stands. Returns `None` when the old job couldn't
    /// be stopped or the new one couldn't start (and schedules a retry).
    fn restart_without_session(
        &mut self,
        repo: &str,
        n: &str,
        job: &Job,
        d: &Path,
        issue: &Value,
        comments: &[Value],
    ) -> Result<Option<String>, Fail> {
        {
            let _held = job
                .lock()
                .map_err(|e| io_fail(&job.file(JobFile::Lock), e))?;
            super::enrollment::remember(job, repo, n).map_err(|e| Fail::new(1, e))?;
            if let Err(f) = halt(self.cfg, job, false) {
                say(f);
                self.retry(repo);
                return Ok(None);
            }
        }
        let id = match self.start(repo, issue, comments) {
            Ok(id) => id,
            Err(f) => {
                say(f);
                self.retry(repo);
                return Ok(None);
            }
        };
        files::mark(d, File::Job).put(format!("{id}\n"))?;
        files::mark(d, File::Answered).put("0\n")?;
        Ok(Some(id))
    }

    /// A stopped worker on an issue still enrolled. One its labels parked
    /// is the next enrollment's to replace (enrollment.rs); one stopped by
    /// hand (`proj stop`) stays stopped, and its issue is told so once, with
    /// how to start a fresh job.
    fn tell_stopped(&mut self, repo: &str, n: &str, job: &Job, d: &Path) -> Result<(), Fail> {
        if super::enrollment::replaceable(self.inbox, job, repo, n) {
            return Ok(());
        }
        if files::stopped_told(d).as_deref() == Some(job.id) {
            return Ok(());
        }
        let said = format!(
            "`proj` job `{}` was stopped, so replies here aren't handed on to it. To start a fresh job from the issue as it stands, take its engine label off and put it back, or close the issue and reopen it.",
            job.id
        );
        if !self.post(repo, n, &said) {
            self.miss(repo);
            return Ok(());
        }
        files::mark(d, File::StoppedTold).put(format!("{}\n", job.id))
    }
}

/// The turn the last carrying on of an issue's job started, and how many in a
/// row led to it: its record's revived, "TURN STREAK".
pub(super) fn revived(d: &Path) -> (Option<i64>, i64) {
    let rv = files::revived(d).unwrap_or_default();
    let (turn, streak) = rv.split_once(' ').unwrap_or((&rv, ""));
    (turn.parse().ok(), streak.parse().unwrap_or(0))
}
