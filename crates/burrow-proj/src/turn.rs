//! A turn of a job: [`start`]ed as the job's systemd unit, which runs it
//! ([`exec`]): its wait for a slot, then its engine, as many runs as it takes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::config::Config;
use crate::engine::{self, LONG, NEXT, RefusalKind, SpawnError, answer, is_error};
use crate::job::{Job, kick};
use crate::pick::{Class, demoted};
use crate::record::{JobFile, Marker, TurnFile, TurnMarker, deadline};
use crate::waits::{rewatch, rewatch_later};
use crate::{Fail, filled, nanos, now, now_nanos, read, scratch, slot, usage};
use watch::{Run, oom_kills, reap};

mod start;
pub use start::start;
#[cfg(test)]
pub(crate) use start::write_prompt;
pub(crate) use start::{
    NotStarted, initialize_deadline, launch, start_admitted, start_answer, start_closed,
    start_default, start_if_admitted,
};

/// What a run killed for memory before it answered is told in the next.
const KILLED: &str = "Your last run was killed for memory before you answered, and everything it had running went with it. Carry on from where you left off: see what had already finished before you run anything again.";

/// The answer a turn's runs already gave, if the last of them answered
/// without an error: what a retry a metered plugin won't admit leaves it.
fn answered(stream: &Path) -> Option<serde_json::Value> {
    engine::last_result(stream, 0).filter(|l| !is_error(l))
}

/// A turn refused for credit, budget, or key ends there, the refusal its
/// result and outcome: no hold on any other turn, and no run again.
fn turn_refused(job: &Job, n: &str, text: &str, outcome: &dyn Fn(&str)) -> Fail {
    eprintln!("proj: {text}");
    let _ = crate::state_reads::write(job.turn_file(n, TurnFile::Result), format!("{text}\n"));
    outcome(text);
    Fail::quiet(1)
}

/// What a run refused for usage is told in the next, once it's back, with
/// what it was refused saying and the turn's prompt.
pub(crate) const SPENT: &str = "Your last run was refused before it finished: Claude was out of usage, and every Claude job waited until it was back. It's back now. Carry on from where you left off: see what had already finished before you run anything again. What it said, and what you were asked this turn:";

/// One turn of a job, inside its own systemd unit: `first` or `normal`, as
/// it was started.
#[expect(clippy::too_many_lines, reason = "legacy; split by job")]
pub fn exec(cfg: &Config, id: &str, given: &str) -> Result<(), Fail> {
    let job = Job::new(cfg, id);
    let n = job
        .turns()
        .ok_or_else(|| Fail::new(1, format!("proj: {id} has no turn to run")))?;
    // Started under a policy that has since denied it, after the pass the
    // change woke had listed the units that were up: that pass missed it,
    // so the next one is this turn's to wake (burrow#1693). It's parked
    // (and stopped) before it can take a slot (slot::took_slot).
    crate::policy::wake_if_denied(&job);
    // Serialize receipt acceptance with the launcher and watcher. The launcher
    // holds this lock through systemd-run, but never waits for _exec to finish.
    {
        let _lock = job.lock().map_err(|e| Fail::new(1, e.to_string()))?;
        crate::question::accept(&job, &n).map_err(|e| Fail::new(1, e))?;
    }
    let outcome = |text: &str| {
        // Distinguish a failed checkpoint-aware startup from a completed old
        // turn whose leftover checkpoint must never replay its conversation.
        if crate::record::transferring(&job, &n)
            && crate::record::mark_turn(&job, &n, TurnMarker::RetryStartupFailed)
                .write("")
                .is_err()
        {
            return;
        }
        let _ = crate::record::mark_turn(&job, &n, TurnMarker::Outcome).write(format!("{text}\n"));
    };
    // The last turn's waits, now that this one has started: this turn
    // writes its own to await.next, and await only once it ends; how it says
    // it ends goes to end.next.
    if !crate::record::transferring(&job, &n) {
        crate::budget::snapshot_prior_awaits(&job);
        crate::ask::clear_declaration(&job).map_err(|e| Fail::new(1, e))?;
        let _ = crate::record::mark(&job, Marker::Await).remove();
        let _ = crate::record::mark(&job, Marker::AwaitNews).remove();
        let _ = crate::state_reads::remove(job.file(JobFile::AwaitNext));
    }
    if read(&job.file(JobFile::GithubPending)).is_some_and(|text| {
        serde_json::from_str::<crate::github_quota::Pending>(&text).map_or(true, |p| p.turn != n)
    }) {
        let _ = crate::state_reads::remove(job.file(JobFile::GithubPending));
    }
    match crate::budget::cap_checked(&job) {
        Ok(Some(cap)) => {
            outcome(&format!("budget cap exceeded: {}", cap.breach.summary));
            return Err(Fail::quiet(1));
        }
        Err(e) => {
            let msg = format!("budget cap exceeded (budget-cap state unreadable: {e})");
            outcome(&msg);
            return Err(Fail::new(1, msg));
        }
        Ok(None) => {}
    }
    let retry =
        crate::retry::Checkpoint::load(&job, &n).map_err(|e| Fail::new(1, e.to_string()))?;
    // What it was started as, never what the job wrote of itself since: its
    // published copy goes back to match before anything reads it.
    let request = match crate::job::Request::restore(&job) {
        Ok(r) => r,
        Err(e) => {
            outcome(&e);
            return Err(Fail::quiet(1));
        }
    };
    let schedule = match crate::job::Schedule::restore(&job) {
        Ok(s) => s,
        Err(e) => {
            outcome(&e);
            return Err(Fail::quiet(1));
        }
    };
    let agent = request.agent.clone();
    // Its scratch, made before it takes a slot: one that can't be made fails
    // the turn rather than leave its work nowhere to go. A sandbox's job works
    // in the VM's own clone.
    if agent.is_none() {
        let dir = scratch::dir(cfg, id);
        if fs::create_dir_all(&dir).is_err() {
            outcome(&format!("couldn't make its scratch dir {}", dir.display()));
            return Err(Fail::quiet(1));
        }
    }
    if let Err(e) = engine::refresh_queued(cfg, &job, &n) {
        outcome(&e);
        return Err(Fail::quiet(1));
    }
    let mut choice = match engine::choice(cfg, &job) {
        Ok(c) => c,
        Err(e) => {
            outcome(&e);
            return Err(Fail::quiet(1));
        }
    };
    crate::turn::identity::Identity::capture_choice(&job, &n, &choice)
        .map_err(|e| Fail::new(1, e))?;
    job.record_choice(&n, &choice)
        .map_err(|e| Fail::new(1, format!("couldn't record the turn's engine: {e}")))?;
    // As its App, or not at all ([`github_app`]). Its env, read now, is what
    // every run of the turn starts in, so none starts as the user if the App
    // goes while the turn waits for a slot: it acts as an App that's gone,
    // and reaches no GitHub at all. A switch while it waits brings it back
    // here (slot::take), to read it again: an App that switch took away
    // fails the turn.
    let mut app_env = String::new();
    if let Some(app) = github_app(request.app.clone()) {
        match cfg.app_environment(&app).filter(|e| !e.is_empty()) {
            Some(e) => app_env = e,
            None => {
                outcome(&format!("no GitHub App {app} on this machine to act as"));
                return Err(Fail::quiet(1));
            }
        }
    }
    // In the turn's journal too, where its wait would be looked into.
    if let Some(why) = demoted(&job) {
        eprintln!("proj: {why}");
    }
    let given = if given == "first" {
        Class::First
    } else {
        Class::Normal
    };
    // Both initial waits and retained retries follow the deployed scheduler.
    // A retry checkpoint makes that handover resume this turn in place.
    let take = |hand_over: bool, engine: &str| {
        slot::take_engine_with_unstick(cfg, id, &n, given, hand_over, engine, schedule.unstick)
            .map_err(|e| Fail::new(1, format!("proj: {e}")))
    };
    let mut held = Some(take(true, &choice.engine)?);
    // Keep the exact choice whose hold slot admission verified before granting
    // the slot rather than re-resolving to a newly held engine after admission.
    choice = engine::choice(cfg, &job).map_err(|e| Fail::new(1, e))?;
    // It's at work now, which is news to what it was started to kick: a turn
    // can wait in line for hours, and the steward says which it is.
    kick(cfg, schedule.kick.clone());
    let limit = schedule
        .timeout
        .clone()
        .unwrap_or_else(|| cfg.timeout.clone());
    // One budget for the whole turn from the moment it took its slot,
    // however many runs it takes and the clearing up between them, to the
    // nanosecond; 0 is none. Its deadline is kept in N.deadline, which the
    // time it waits in line moves on (Watch).
    let Some(total) = nanos(&limit) else {
        eprintln!("proj: the timeout {limit} isn't a duration");
        outcome("failed");
        return Err(Fail::quiet(2));
    };
    initialize_deadline(&job, &n, retry.as_ref(), total)
        .map_err(|e| Fail::new(1, e.to_string()))?;
    // Where its commands say they're waiting in line (waits::waiting).
    let waitdir = job.turn_file(&n, TurnFile::Waits);
    if retry.is_none() {
        let _ = fs::remove_dir_all(&waitdir);
    }
    crate::state_reads::directory(&waitdir)
        .map_err(|e| Fail::new(1, format!("proj: {}: {e}", waitdir.display())))?;
    // Whether its turns must say what comes next: an --owned job's starter
    // acts on each end itself.
    let must = !request.owned;
    let stream = job.turn_file(&n, TurnFile::Jsonl);
    if retry.is_none() {
        crate::state_reads::write(&stream, "").map_err(|e| Fail::new(1, e.to_string()))?;
    } else {
        crate::state_reads::append(&stream).map_err(|e| Fail::new(1, e.to_string()))?;
    }
    // What it's asked, after what its engine's conversation missed of the
    // job, if it moved here from another engine (engine/handoff.rs).
    let mut first = engine::first_prompt(&job, &n, &choice.engine).map_err(|e| {
        Fail::new(
            1,
            format!(
                "proj: {}: {e}",
                job.turn_file(&n, TurnFile::Handoff).display()
            ),
        )
    })?;
    let mut prompt = first.clone();
    if let Some(retry) = retry {
        prompt = retry
            .resume(&job, &n, &first)
            .map_err(|e| Fail::new(1, e.to_string()))?;
        crate::snapshot::stream::notify(cfg);
    }
    rewatch(cfg, &[id]);
    let quiet = schedule
        .idle
        .as_deref()
        .filter(|i| !i.is_empty())
        .and_then(nanos)
        .unwrap_or(0);
    let mut killed = 0;
    let mut session_reset = false;
    // A refused run's turn gives up its slot and waits in line again, where
    // none is handed out while a hold holds its run, and runs once more in
    // its own conversation, its clock stood still meanwhile: the prompt it
    // then runs on, or none when what the refused run left wouldn't stop.
    // All of the refused run gone first, as for any run after another: what
    // it left could hold the slot it gives up (slot.rs held), or run beside
    // the next. A sandbox's work is in its VM, past the unit's reach: the VM
    // is stopped, which ends all of it, and the next run's `agent sh` starts
    // it again, its clone and home as they were.
    let mut wait_again = |said: &str,
                          choice: &mut engine::Choice,
                          base_prompt: &mut PathBuf|
     -> Result<Option<PathBuf>, Fail> {
        if !(reap() && agent.as_deref().is_none_or(|a| stopped("agent", a))) {
            return Ok(None);
        }
        // Waiting, as `proj state` and the watchdog read it: under the job's
        // lock, as its slot was said (slot.rs took_slot).
        {
            let _lock = job.lock();
            let _ = crate::record::mark_turn(&job, &n, TurnMarker::Slot).remove();
        }
        drop(held.take());
        rewatch(cfg, &[id]);
        let waited = now_nanos();
        crate::retry::Checkpoint::retry(&job, &n, given == Class::First, waited, said)
            .map_err(|e| Fail::new(1, e.to_string()))?;
        crate::snapshot::stream::notify(cfg);
        let _ = held.insert(take(true, &choice.engine)?);
        let admitted = engine::choice(cfg, &job).map_err(|e| Fail::new(1, e))?;
        if admitted != *choice {
            let same_conv = engine::conversation_of(&admitted.engine)
                == engine::conversation_of(&choice.engine);
            *choice = admitted;
            if !same_conv {
                *base_prompt = engine::first_prompt(&job, &n, &choice.engine).map_err(|e| {
                    Fail::new(
                        1,
                        format!(
                            "proj: {}: {e}",
                            job.turn_file(&n, TurnFile::Handoff).display()
                        ),
                    )
                })?;
            }
        }
        kick(cfg, schedule.kick.clone());
        let state = crate::retry::Checkpoint::load(&job, &n)
            .map_err(|e| Fail::new(1, e.to_string()))?
            .ok_or_else(|| Fail::new(1, "retry checkpoint disappeared"))?;
        let prompt = state
            .resume(&job, &n, base_prompt)
            .map_err(|e| Fail::new(1, e.to_string()))?;
        crate::snapshot::stream::notify(cfg);
        rewatch_later(cfg, id);
        Ok(Some(prompt))
    };
    // Where the role's route runs the turn now, when a refusal moves it to
    // another engine with room (engine/route.rs): kept as the turn's identity,
    // which its next run and a retained retry start on.
    let moved = |from: &engine::Choice| -> Result<Option<(engine::Choice, bool)>, Fail> {
        let Some(next) = engine::reroute(cfg, &job, from).map_err(|e| Fail::new(1, e))? else {
            return Ok(None);
        };
        let same_conv =
            engine::conversation_of(&next.engine) == engine::conversation_of(&from.engine);
        crate::turn::identity::Identity::reroute(&job, &n, &next).map_err(|e| Fail::new(1, e))?;
        job.record_choice(&n, &next)
            .map_err(|e| Fail::new(1, format!("couldn't record the turn's engine: {e}")))?;
        eprintln!(
            "proj: the turn moves from {} to {}",
            from.engine, next.engine
        );
        Ok(Some((next, same_conv)))
    };
    let mut budget_trigger: Option<crate::budget::CapTrigger> = None;
    let (last, mut rc) = loop {
        // Where this run's stream starts: an earlier run's answer isn't its.
        let from = fs::metadata(&stream).map_or(0, |m| m.len());
        // Its deadline, looked at last thing before the run starts: past,
        // and no run starts, so the turn has timed out.
        if let Some(dl) = deadline(&job, &n)
            && dl <= now_nanos()
        {
            touch(&job.turn_file(&n, TurnFile::Late));
            break (None, 124);
        }
        let ooms = oom_kills();
        let started = now();
        let bridge = match crate::probe::Bridge::start(cfg, &job, &n, agent.as_deref()) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("proj probe: {e}");
                break (None, 1);
            }
        };
        let run_budget_micros = match crate::budget::check_before_run(
            cfg,
            &job,
            &n,
            &choice.engine,
            choice.model.clone(),
        ) {
            Ok(micros) => micros,
            Err(trigger) => {
                budget_trigger = Some(trigger);
                break (None, 1);
            }
        };
        let (run, cut, ran, live_trigger) = match engine::spawn_with_budget(
            cfg,
            &job,
            &n,
            &prompt,
            &waitdir,
            agent.as_deref(),
            must,
            &app_env,
            &choice,
            run_budget_micros,
        ) {
            Ok(mut running) => {
                let child = running.child.take().expect("plugin child spawned");
                let (status, cut, live_trigger) = Run {
                    cfg,
                    job: &job,
                    n: &n,
                    engine: &choice.engine,
                    waitdir: &waitdir,
                    quiet,
                }
                .watch(child, from, choice.model.as_deref());
                drop(bridge);
                (
                    running.finish(status, cut, cfg, &job, &n, from),
                    cut,
                    true,
                    live_trigger,
                )
            }
            // Refused before it started: nothing ran, and the route takes
            // the turn on as it does a run the plugin refused.
            Err(SpawnError::Refused(refusal)) => {
                drop(bridge);
                let run = engine::RunResult {
                    last: None,
                    refusal: Some(refusal),
                    rc: 1,
                };
                (run, false, false, None)
            }
            Err(SpawnError::Failed(e)) => {
                drop(bridge);
                eprintln!("proj: couldn't start {}: {e}", choice.engine);
                break (None, 1);
            }
        };
        let rc = run.rc;
        let last = run.last;
        let native_budget = run
            .refusal
            .as_ref()
            .is_some_and(|r| r.kind == RefusalKind::BudgetExhausted)
            && !cfg.uses_credit_meter(&choice.engine);
        let cap_trigger = live_trigger
            .or_else(|| crate::budget::evaluate_after_run(cfg, &job, &n, native_budget));
        if let Some(trigger) = cap_trigger {
            budget_trigger = Some(trigger);
            if let Some(a) = agent.as_deref() {
                let _ = stopped("agent", a);
            }
            break (None, 1);
        }
        let oomed = oom_kills() > ooms;
        let declaration_error = agent
            .as_deref()
            .filter(|_| ran)
            .and_then(|a| crate::guest::collect(cfg, &job, &n, a).err());
        // The turn's next run, in the same conversation and slot, is told
        // `text`, kept in its N.KIND.
        let again = |text: &str, kind: TurnFile| -> PathBuf {
            let told = job.turn_file(&n, kind);
            let _ = crate::state_reads::write(&told, format!("{text}\n"));
            // The next run's quiet counts from its start, and is its own.
            let _ = crate::state_reads::remove(job.turn_file(&n, TurnFile::Quiet));
            touch(&stream);
            // The last run's look telling the watchdog its wait was over may
            // not have got through before the rest of it went: told again.
            rewatch_later(cfg, id);
            told
        };
        // A GitHub refusal takes precedence over an engine's ask/done or
        // the missing-declaration correction. Running peers are left alone.
        if crate::github_quota::finish(&job, &n).map_err(|e| Fail::new(1, e))? {
            // The refusal (recorded by the gh door) now holds its
            // installation's queue: the watchdog's deadlines follow it.
            crate::waits::rewatch_all(cfg);
            return Ok(());
        }
        // Structured refusal reported by the engine plugin on stderr.
        match run.refusal {
            Some(refusal) if refusal.kind == RefusalKind::SessionLost => {
                if !session_reset
                    && engine::resume_for(&job, &choice.engine).is_some()
                    && (!ran || agent.as_deref().is_none_or(|a| stopped("agent", a)))
                {
                    session_reset = true;
                    engine::clear_session(&job, &choice.engine);
                    crate::ask::clear_declaration(&job).map_err(|e| Fail::new(1, e))?;
                    let _ = crate::state_reads::remove(job.file(JobFile::AwaitNext));
                    let handoff_path = job.turn_file(&n, TurnFile::Handoff);
                    first = engine::first_prompt(&job, &n, &choice.engine).map_err(|e| {
                        Fail::new(1, format!("proj: {}: {e}", handoff_path.display()))
                    })?;
                    prompt = first.clone();
                    eprintln!(
                        "proj: {} lost its session ({}); restarting turn with a handoff",
                        choice.engine, refusal.reason
                    );
                    continue;
                }
                crate::budget::record_turn_usage(&job, &n, &choice, started);
                return Err(turn_refused(&job, &n, &refusal.reason, &outcome));
            }
            Some(refusal) if !refusal.kind.holds_the_engine() => {
                if let Some((next, same_conv)) = moved(&choice)? {
                    choice = next;
                    if !same_conv {
                        first = engine::first_prompt(&job, &n, &choice.engine).map_err(|e| {
                            Fail::new(
                                1,
                                format!(
                                    "proj: {}: {e}",
                                    job.turn_file(&n, TurnFile::Handoff).display()
                                ),
                            )
                        })?;
                    }
                    if last.is_none() {
                        if !same_conv {
                            prompt = first.clone();
                        }
                        let run_id = usage::login::Run::new(&choice.engine, agent.is_some());
                        let Some(spent) = usage::login::out_for(cfg, &run_id) else {
                            continue;
                        };
                        match wait_again(&spent.said, &mut choice, &mut first)? {
                            Some(p) => {
                                prompt = p;
                                continue;
                            }
                            None => break (None, 1),
                        }
                    }
                    let said = usage::login::moved_to(&choice.engine, same_conv, &refusal.reason);
                    if let Some(p) = wait_again(&said, &mut choice, &mut first)? {
                        prompt = p;
                        continue;
                    }
                    eprintln!(
                        "proj: what the refused run left wouldn't stop, so the turn ends here"
                    );
                }
                if last.is_none()
                    && let Some(answered) = answered(&stream)
                {
                    eprintln!(
                        "proj: {}: the turn ends with its last answer",
                        refusal.reason
                    );
                    break (Some(answered), 0);
                }
                crate::budget::record_turn_usage(&job, &n, &choice, started);
                return Err(turn_refused(&job, &n, &refusal.reason, &outcome));
            }
            Some(refusal) => {
                if refusal.kind == RefusalKind::LoginExpired && agent.is_some() {
                    crate::budget::record_turn_usage(&job, &n, &choice, started);
                    let msg = usage::login::sandbox_message(&choice.engine);
                    let _ = crate::state_reads::write(
                        job.turn_file(&n, TurnFile::Result),
                        format!("{msg}\n"),
                    );
                    outcome(&msg);
                    return Err(Fail::quiet(1));
                }
                let recorded = if refusal.kind == RefusalKind::LoginExpired {
                    usage::record_login(cfg, &choice.engine, id, &refusal.reason, now())
                } else {
                    usage::record_for(
                        cfg,
                        &choice.engine,
                        id,
                        refusal.resets_at,
                        &refusal.reason,
                        now(),
                    )
                };
                let spent = match recorded {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("{e}: so the turn ends here, refused");
                        break (last, rc);
                    }
                };
                eprintln!("proj: {}", usage::line(&spent));
                let mut said = refusal.reason;
                if let Some((next, same_conv)) = moved(&choice)? {
                    choice = next;
                    if !same_conv {
                        first = engine::first_prompt(&job, &n, &choice.engine).map_err(|e| {
                            Fail::new(
                                1,
                                format!(
                                    "proj: {}: {e}",
                                    job.turn_file(&n, TurnFile::Handoff).display()
                                ),
                            )
                        })?;
                    }
                    said = usage::login::moved_to(&choice.engine, same_conv, &said);
                }
                if let Some(p) = wait_again(&said, &mut choice, &mut first)? {
                    prompt = p;
                    continue;
                }
                eprintln!("proj: what the refused run left wouldn't stop, so the turn ends here");
            }
            None if last.is_some() => {
                usage::answered_for(cfg, &choice.engine, started, agent.is_some())
            }
            None => {}
        }
        // Killed for memory before it answered, Claude itself as a rule (a
        // command it ran that's killed leaves it to answer), and not stopped
        // for going quiet: carried on in its own conversation, which its
        // stream named, twice a turn at most, once all of it is gone. Not a
        // sandbox's, whose work in the VM may outlive its unit's.
        if last.is_none()
            && killed < 2
            && !job.turn_file(&n, TurnFile::Quiet).exists()
            && agent.is_none()
            && oomed
            && engine::stream_names_session(&stream, from)
            && reap()
        {
            killed += 1;
            prompt = again(KILLED, TurnFile::Killed);
            continue;
        }
        // Still up after its answer, it was waiting on something it left in
        // the background (a build past one Bash call), which went with it.
        // Or it answered without saying what comes next, and nothing would
        // ever resume it. Either way, once a turn, it's told so in the same
        // conversation and slot, and answers again. Waiting on GitHub is
        // proj await's. Only once all of the last run is gone, so none of it
        // overlaps the next or writes to its stream (and the next starts only
        // if the turn has time left). A sandbox is stopped before retrying.
        let mut told = String::new();
        if let Some(error) = declaration_error {
            crate::ask::clear_declaration(&job).map_err(|e| Fail::new(1, e))?;
            let _ = crate::state_reads::remove(job.file(JobFile::AwaitNext));
            told.push_str(&format!("The host couldn't register your sandbox next step: {error}. Check what you await and declare the next step again. "));
        }
        if cut {
            told.push_str("Your answer ended the turn while something you left running in the background was still going, and it was stopped with it: nothing more from it reaches you, and the turn isn't over. If you were waiting on it, run it again and wait for it now.");
        }
        if must && !filled(&job.file(JobFile::EndNext)) {
            if !told.is_empty() {
                told.push(' ');
            }
            told.push_str(&format!("Your answer didn't say what comes next, and nothing resumes a job that doesn't. Say it now: run {NEXT}. If you were waiting on anything else (a background run, a notification), nothing will tell you it's over: run it again and wait for it now, in the foreground. {LONG}"));
        } else if cut {
            told.push_str(&format!(
                " {LONG} If you were waiting on GitHub, run `proj await URL` for it."
            ));
        }
        if !told.is_empty()
            && !job.turn_file(&n, TurnFile::Cut).exists()
            && last.as_ref().is_some_and(|l| !is_error(l))
            && reap()
            && agent.as_deref().is_none_or(|a| stopped("agent", a))
        {
            prompt = again(&format!("{told} Then answer again."), TurnFile::Cut);
            continue;
        }
        if let Some(a) = agent.as_deref()
            && !stopped("agent", a)
        {
            outcome("couldn't stop the sandbox at the end of its turn");
            return Err(Fail::quiet(1));
        }
        break (last, rc);
    };
    // Record normalized per-run usage/cost metadata at turn end so
    // `burrow-probe` and `burrow-dashboard` read one engine-agnostic format.
    crate::budget::record_turn_usage(&job, &n, &choice, now());
    // The turn ends as its last run did; its answer is every run's.
    let text = answer(&stream);
    if !text.is_empty() {
        let _ = crate::state_reads::write(job.turn_file(&n, TurnFile::Result), format!("{text}\n"));
    }
    match crate::budget::finalize_capped_turn(cfg, &job, &n, budget_trigger, &outcome) {
        Ok(true) => return Err(Fail::quiet(1)),
        Ok(false) => {}
        Err(e) => return Err(Fail::new(1, e)),
    }
    if let Some(last) = last {
        rc = 0;
        // How it said it ends (before its outcome, which the watchdog's look
        // reads it with), or that it wouldn't when it must.
        let mut end = read(&job.file(JobFile::EndNext)).unwrap_or_default();
        if end.is_empty() && must {
            end = "undeclared".into();
        }
        if !is_error(&last) && !end.is_empty() {
            let _ = crate::record::mark_turn(&job, &n, TurnMarker::End).write(format!("{end}\n"));
        }
        let done = !is_error(&last);
        if done {
            crate::ask::finish(cfg, &job, &end).map_err(|e| Fail::new(1, e))?;
        }
        outcome(if done { "done" } else { "error" });
        // What it awaits, from the baseline `proj await` took; one line per
        // target, the first await of it in the turn.
        if done && end == "await" && filled(&job.file(JobFile::AwaitNext)) {
            let mut seen = Vec::new();
            let mut kept = String::new();
            for line in read(&job.file(JobFile::AwaitNext))
                .unwrap_or_default()
                .lines()
            {
                let target = line.split('\t').next().unwrap_or_default();
                if !seen.contains(&target) {
                    seen.push(target);
                    kept.push_str(line);
                    kept.push('\n');
                }
            }
            // Swapped in whole, so _watch never reads half of it.
            let _ = crate::record::mark(&job, Marker::Await).write(&kept);
        }
        if done && end == "done" {
            crate::budget::clear_prior_awaits(&job);
        }
        for f in [JobFile::AwaitNext, JobFile::EndNext] {
            let _ = crate::state_reads::remove(job.file(f));
        }
    } else if job.turn_file(&n, TurnFile::Quiet).exists() {
        let idle = schedule.idle.as_deref().unwrap_or_default();
        outcome(&format!("went quiet for {idle}"));
    } else if job.turn_file(&n, TurnFile::Late).exists() {
        outcome(&format!("timed out after {limit}"));
        rc = 124;
    } else {
        outcome("failed");
    }
    match rc {
        0 => Ok(()),
        rc => Err(Fail::quiet(u8::try_from(rc).unwrap_or(1))),
    }
}

/// The GitHub App a turn acts as: the job's own (--app, its `app`), else
/// none, and the turn acts as the user.
pub fn github_app(own: Option<String>) -> Option<String> {
    own.filter(|a| !a.is_empty())
}

/// A file's lines, none when it can't be read.
pub fn lines(path: &Path) -> Vec<String> {
    read(path)
        .map(|t| t.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The file's mtime moved on to now, made if it isn't there.
fn touch(path: &Path) {
    if let Ok(f) = crate::state_reads::append(path) {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// Whether sandbox `id`'s VM, and so everything a run left in it, is
/// stopped: `agent stop` (as `agent`, the command) said so.
fn stopped(agent: &str, id: &str) -> bool {
    let ok = crate::guest::bounded(
        Command::new(agent).args(["stop", id]),
        Duration::from_secs(60),
    )
    .is_ok();
    if !ok {
        eprintln!("proj: agent stop {id} didn't say the sandbox stopped");
    }
    ok
}

pub(crate) mod identity;
mod watch;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod engine_tests;
