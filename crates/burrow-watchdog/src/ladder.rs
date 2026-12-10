//! A pass: each stall the one rule finds a step further up the ladder
//! (kick, job, stuck issue, owner), and no further while that step has time
//! left, or while its job's hold on a condition stands. And status, which
//! reads what it keeps.

use std::collections::BTreeSet;

use burrow_process::lifecycle::Lifecycle;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::hold::{Standing, standing};
use crate::preflight::{Shown, gather, settle};
use crate::state::{Stall, State, load, published, save};
use crate::watch::{overdue, settings_pause, watched};
use crate::words::{clock, day, entry, kind, line, notice as notice_words, task, with_preflight};
use crate::world::World;
use crate::{GRACE, HOLD_LOOK, PROJ, RENOTIFY, RETRY, START, STEWARD};

/// A job's states in proj that mean it's at work ("": proj can't say),
/// rather than queued or over.
const LIVE: [&str; 2] = ["running", ""];

#[expect(clippy::too_many_lines, reason = "subcommand dispatch")]
pub fn run(cfg: &Config, world: &dyn World, now: f64) -> Result<(), String> {
    let dir = &cfg.state_dir;
    let State {
        mut stalls,
        mut missing,
        mut closing,
        mut resting,
        withdraw,
        limit,
        owner_notices,
        closing_owner_notices,
    } = load(dir, "state.json")?;
    // A hold #428's watchdog kept for itself: proj's, machine-wide, now.
    // Kept to hand over again if proj didn't take it.
    let limit = limit.filter(|&t| t > now).filter(|t| {
        let (ok, _) = world.proj(&["usage", "adopt", &format!("{}", t.ceil() as i64)]);
        !ok
    });
    // A state from before it kept these has every job its stalls on the stuck
    // issue were handed still to go.
    let mut withdraw = withdraw.unwrap_or_else(|| {
        stalls
            .values()
            .filter(|st| st.entry.is_some())
            .filter_map(|st| st.job.clone())
            .collect()
    });
    let before = published(&stalls);
    let watch = overdue(cfg, now, &mut missing);
    let mut wakes: Vec<f64> = watch.due.into_iter().collect();

    // One a run has taken up isn't over: it stays as it was, no step taken,
    // till that run ends (or moves on to a later deployed commit). Forgotten,
    // it would be a new stall when the run failed, kicked again for another
    // run, without end.
    let gone: Vec<String> = stalls
        .iter()
        .filter(|(s, st)| {
            !watch.found.contains_key(*s)
                && !watch.still_under_way(&st.source, &st.key, st.item.link.as_deref())
        })
        .map(|(s, _)| s.clone())
        .collect();
    let found = watch.found;
    for s in gone {
        let st = stalls.remove(&s).expect("a stall it has");
        crate::say!("moving again: {}", line(&st.item));
        withdraw.extend(st.job.clone());
        // A failed unit a switch resets clears for a while with nothing
        // fixed, and fails again from a new `since`; a deploy wait is a run's
        // while the run looks, and back from its old `since` once it has,
        // its phase saying that run's word: its job's hold still stands if
        // it's back before the hold's deadline, in the same phase or as the
        // very same stall (its sid: the wait never started over).
        if st.hold.as_ref().is_some_and(|h| h.until > now) {
            resting.insert(s.clone(), st.clone());
        }
        if st.told.is_some() && !cfg.notify.is_empty() {
            closing.insert(s, st);
        }
    }
    let back: Vec<String> = closing
        .keys()
        .filter(|s| found.contains_key(*s))
        .cloned()
        .collect();
    for s in back {
        let st = closing.remove(&s).expect("a stall it has");
        crate::say!("stalled again, its notice still open: {}", line(&st.item));
        stalls.insert(s, st);
    }
    // Only a hold whose deadline is still to come is matched: a rest whose
    // deadline passed before its stall came back is gone first, or the stall
    // would take back its old job and steps.
    resting.retain(|_, st| st.hold.as_ref().is_some_and(|h| h.until > now));
    let back: Vec<(String, String)> = found
        .iter()
        .filter(|(s, _)| !stalls.contains_key(*s))
        .filter_map(|(s, cur)| {
            resting
                .iter()
                .find(|(was, st)| {
                    *was == s
                        || (st.source == cur.source
                            && st.key == cur.key
                            && st.item.phase == cur.item.phase)
                })
                .map(|(was, _)| (was.clone(), s.clone()))
        })
        .collect();
    for (was, s) in back {
        let st = resting.remove(&was).expect("a stall it has");
        crate::say!(
            "stalled again, its job's hold still standing: {}",
            line(&st.item)
        );
        stalls.insert(s, st);
    }
    closing.retain(|s, _| {
        close(cfg, world, s, MOVING);
        held(cfg, world, s)
    });

    // The watchdog's own jobs in proj's line are its own steps' to time:
    // another job for one would queue behind it.
    let mine: BTreeSet<String> = stalls.values().filter_map(|st| st.job.clone()).collect();
    // One proj didn't take holds here till it does.
    let spent = out_of_usage(world, now).or_else(|| {
        limit.map(|t| {
            (
                t,
                format!(
                    "a usage limit an earlier watchdog recorded, until {}",
                    day(t)
                ),
            )
        })
    });
    let mut waiting = 0;
    let mut ready = Vec::new();
    // One kick a handler, however many stalls share it: a second would come
    // after the first's pass had started, and book another straight after.
    let mut kicked = BTreeSet::new();
    for (s, cur) in found {
        if cur.source == PROJ && mine.contains(&cur.key) {
            continue;
        }
        // Out of usage, every Claude job waits for it (proj's usage.rs), so
        // what only a Claude can move can't move, and a job of the
        // watchdog's own would only wait too. Held, not a stall, until it
        // resets: proj tells the owner of it, once. One already on the stuck
        // issue, or the owner's, stays there. After, it starts the ladder
        // again from its kick. Anything else stalled meanwhile is a failure
        // of its own: it has its kick, and goes to the owner by the deadline
        // a job's would have had, since no Claude can take it (`out`).
        let out = spent.as_ref().map(|(until, _)| *until);
        if let Some(until) = out
            && cur.item.needs_claude()
            && !stalls
                .get(&s)
                .is_some_and(|st| st.entry.is_some() || st.told.is_some())
        {
            if let Some(st) = stalls.remove(&s) {
                withdraw.extend(st.job);
            }
            waiting += 1;
            wakes.push(until);
            continue;
        }
        // Looked at again once usage is back: its next step may be a
        // Claude's again.
        wakes.extend(out);
        let st = stalls.entry(s.clone()).or_insert_with(|| Stall {
            first: now,
            ..Stall::default()
        });
        st.source = cur.source;
        st.key = cur.key;
        st.kind = Some(cur.kind);
        st.said = Some(cur.said);
        st.wait = cur.wait;
        // A new kick hasn't been tried yet, whatever the old one did: a
        // deploy wait kicked through dispatch while a run was in its way is
        // HOST-update's again, the same stall, once that run has ended.
        if st.item.kick != cur.item.kick {
            st.kicked = None;
        }
        st.item = cur.item;
        st.seen = cur.at;
        let kick = st.item.kick.clone().filter(|k| !k.is_empty());
        // On the stuck issue, but one it can't take now (no steward to
        // publish it, or it has turned out to be that issue's own job): off
        // it, whatever else stands, and on through the steps below to the
        // owner, or on with their notice if they've had one.
        if st.entry.is_some() && !issue_takes(cfg, st) {
            st.entry = None;
        }
        // Held on a condition its job named, read first: while it holds and
        // its deadline is to come, nothing more, and a pass looks again
        // soon, since nothing else wakes one when it changes. Changed, at
        // its deadline or before, a job is started for it again, from that
        // step; still holding (or unread) at its deadline, the stuck issue
        // hears.
        if let Some(hold) = st.hold.clone() {
            match standing(world, &hold, now) {
                Standing::Holds => {
                    wakes.push(hold.until.min(now + HOLD_LOOK));
                    continue;
                }
                Standing::Expired => {
                    st.hold = None;
                    crate::say!(
                        "its hold on {} reached its deadline: {}",
                        hold.on.says(),
                        line(&st.item)
                    );
                    escalate(cfg, world, &s, st, now, out);
                    withdraw.extend(st.job.clone());
                    continue;
                }
                Standing::Changed => {
                    st.hold = None;
                    crate::say!(
                        "{} no longer holds, so its job's hold is over: {}",
                        hold.on.says(),
                        line(&st.item)
                    );
                    withdraw.extend(st.job.take());
                    (st.handed, st.ended, st.tried) = (None, None, None);
                }
            }
        }
        if let Some(until) = out.filter(|_| st.entry.is_some() && !st.item.needs_claude()) {
            // On the stuck issue, but its job is a Claude too, which can't
            // take it while usage is out: the owner hears meanwhile, and once
            // it's back their notice closes and that job takes it on (below).
            if st.told.is_none_or(|told| now >= told + RENOTIFY) {
                tell(cfg, world, &s, st, now, Some(until));
            }
        } else if st.entry.is_some() {
            // On the stuck issue, whose own job takes it from there: none of
            // it is the owner's. One they were told of before that job took
            // it on has its notice closed, again each pass until it is.
            if st.told.is_some() {
                close(cfg, world, &s, ON_ISSUE);
                if !held(cfg, world, &s) {
                    st.told = None;
                }
            }
        } else if let Some(told) = st.told {
            if now >= told + RENOTIFY {
                tell(cfg, world, &s, st, now, out);
            }
        } else if let Some(job) = st.job.clone() {
            let state = world.proj(&["state", &job]).1;
            let handed = st.handed.unwrap_or(st.first);
            let at = if state == "queued" {
                // What it's about may be the very slot it waits for.
                handed + START.min(cfg.escalate_after)
            } else if LIVE.contains(&state.as_str()) {
                handed + cfg.escalate_after
            } else {
                // Its fix gets time to show.
                *st.ended.get_or_insert(now) + GRACE
            };
            if now < at {
                wakes.push(at);
            } else {
                escalate(cfg, world, &s, st, now, out);
                withdraw.insert(job);
            }
        } else if st.item.line {
            // Waiting for a slot: a job would join the same line, ahead of
            // it. The stuck issue's one job looks at the line as a whole.
            escalate(cfg, world, &s, st, now, out);
        } else if let (Some(kick), None) = (&kick, st.kicked) {
            crate::say!("stalled, kicked {kick}: {}", line(&st.item));
            if kicked.insert(kick.clone()) {
                world.kick(kick);
            }
            st.kicked = Some(now);
            wakes.push(now + GRACE);
        } else if let Some(at) = st.kicked.filter(|&k| now < k + GRACE) {
            wakes.push(at + GRACE);
        } else if st.item.refresh && st.kicked.is_some_and(|k| st.seen <= k) {
            // Its source hasn't looked since the kick, and its deadline may be
            // stale: no stall until it has. It kicks this pass when it writes
            // again, and being stuck itself is the source's own stall.
            crate::say!("waiting for a refresh: {}", line(&st.item));
        } else if (st.tried.is_some() || out.is_some()) && now >= st.first + cfg.escalate_after {
            // No job could take it all that time.
            escalate(cfg, world, &s, st, now, out);
        } else if out.is_some() {
            // Out of usage, a job would only wait in line: none is started,
            // as when none could be.
            wakes.push(st.first + cfg.escalate_after);
        } else if let Some(tried) = st.tried.filter(|&t| now < t + RETRY) {
            wakes.push((tried + RETRY).min(st.first + cfg.escalate_after));
        } else {
            ready.push(s);
        }
    }

    if let Some((_, said)) = spent.filter(|_| waiting > 0) {
        crate::say!("{waiting} held, not stalls: {said}");
    }

    // A failed unit systemd shows recovered is its source's kick, not a job.
    let shown = settle(
        cfg,
        world,
        &mut stalls,
        &mut ready,
        &mut kicked,
        &mut wakes,
        now,
    );
    if !ready.is_empty() {
        let jid = start_job(
            cfg,
            world,
            &ready.iter().map(|s| &stalls[s]).collect::<Vec<_>>(),
            &shown,
            now,
        );
        for s in &ready {
            let st = stalls.get_mut(s).expect("a stall it has");
            match &jid {
                Some(jid) => {
                    crate::say!("stalled, handed to proj job {jid}: {}", line(&st.item));
                    st.job = Some(jid.clone());
                    st.handed = Some(now);
                    st.tried = None;
                }
                None => {
                    crate::say!("stalled, and no job could start: {}", line(&st.item));
                    st.tried = Some(now);
                }
            }
        }
        // Its next look comes by the time its next step could: a queued
        // job's escalation, or a retry's (escalateAfter may be the shorter).
        wakes.push(match jid {
            Some(_) => now + START.min(cfg.escalate_after),
            None => (now + RETRY).min(
                ready
                    .iter()
                    .map(|s| stalls[s].first)
                    .fold(f64::INFINITY, f64::min)
                    + cfg.escalate_after,
            ),
        });
    }

    // Its own jobs whose stalls have all moved on, moving again or on to the
    // stuck issue's job: one still waiting for a slot has done nothing yet,
    // and would only take one from the line for what's no longer its to fix.
    // One the owner was told of keeps its job, the only Claude still on it.
    let needed: BTreeSet<&String> = stalls
        .values()
        .filter(|st| st.entry.is_none())
        .filter_map(|st| st.job.as_ref())
        .collect();
    withdraw.retain(|job| needed.contains(job) || !withdrawn(world, job));

    // The stuck issue: the steward publishes this with the rest of it, on
    // the pass this kicks when it changed.
    let after = published(&stalls);
    save(dir, "escalated.json", &after)?;
    if after != before
        && let Some(steward) = &cfg.steward_kick
    {
        world.kick(steward);
    }
    let mut next_state = State {
        stalls,
        missing,
        closing,
        resting,
        withdraw: Some(withdraw),
        limit,
        owner_notices,
        closing_owner_notices,
    };
    let (owner_digest, owner_wakes) = crate::owner::sync(cfg, world, &mut next_state, now);
    wakes.extend(owner_wakes);
    if !cfg.owner_notices.is_empty() || !owner_digest.is_empty() {
        save(dir, "owner-notices.json", &owner_digest)?;
    }
    save(dir, "state.json", &next_state)?;
    let wake = match wakes.into_iter().reduce(f64::min) {
        Some(at) => json!({"": at}),
        None => json!({}),
    };
    save(dir, "wake.json", &wake)
}

/// When proj says the machine is out of Claude usage (`proj usage`): when it
/// resets, and proj's line on it. Accepts both the per-engine map
/// (`{"engines": {"claude": ..., "*": ...}}`) and the legacy flat record.
fn out_of_usage(world: &dyn World, now: f64) -> Option<(f64, String)> {
    let (ok, out) = world.proj(&["usage"]);
    if !ok {
        return None;
    }
    for line in out.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let hold = v
            .get("engines")
            .and_then(|e| e.get("*").or_else(|| e.get("claude")))
            .or_else(|| v.get("until").map(|_| &v));
        if let Some(h) = hold
            && let Some(until) = h["until"].as_f64().filter(|&t| t > now)
        {
            let said = h["said"].as_str().unwrap_or_default();
            return Some((
                until,
                format!("Claude is out of usage until {} (\"{said}\")", day(until)),
            ));
        }
    }
    None
}

/// How the job handed `stalls` starts, as `proj run` is given it but for
/// its key and join: its flags, then the project and its task, which says
/// each stall, its wait and why.
fn start(cfg: &Config, stalls: &[&Stall]) -> Vec<String> {
    let mut start = vec!["--pipeline".to_owned()];
    // It's the machine's own work, so it acts on GitHub as the machinery's
    // App, where there is one.
    if let Some(app) = &cfg.app {
        start.extend(["--app".to_owned(), app.clone()]);
    }
    start.extend([
        "--timeout".to_owned(),
        format!("{}m", cfg.job_timeout),
        "--idle".to_owned(),
        format!("{}m", cfg.job_idle),
        "--kick".to_owned(),
        "watchdog".to_owned(),
        // The kind of work it is, which the machine may give a model of its own.
        "--role".to_owned(),
        "watchdog".to_owned(),
        "--owned".to_owned(),
        cfg.project.clone(),
        task(cfg, stalls),
    ]);
    start
}

/// What the job handed `stalls` is held under (`proj run --key KEY
/// --join`): its whole start ([`start`]: every flag, the project, and the
/// task, which names each stall by source and key), whichever pass hands
/// them, but not the preflight its task ends with, which is read anew each
/// time. A pass that started it and lost it (its state unsaved) takes it
/// back while it's at work ([`at_work`]), whatever it read; one that tells
/// it otherwise is another job, and once it has ended, they go to a fresh
/// one.
pub fn job_key(cfg: &Config, stalls: &[&Stall]) -> String {
    key_of(&start(cfg, stalls))
}

/// The key a job started as `start` ([`start`]) is held under.
fn key_of(start: &[String]) -> String {
    burrow_process::job_key::of_start("watchdog", start)
}

/// The job's id, when one could start or was already at work under its key.
/// Its end kicks the next pass, which acts on what the job did (--owned).
/// Its task ends with what the machine says of its stalls now ([`gather`],
/// SHOWN what the pass already read), which is no part of its key
/// ([`job_key`]).
fn start_job(
    cfg: &Config,
    world: &dyn World,
    stalls: &[&Stall],
    shown: &Shown,
    now: f64,
) -> Option<String> {
    // A job is the `jobs` layer's (docs/CANON.md, The pipeline switch):
    // below it none starts, and the owner hears in its place once
    // escalateAfter has passed, as when none could.
    let level = cfg.settings.as_ref().map_or(
        burrow_settings::pipeline::Level::Off,
        burrow_settings::Config::level,
    );
    if !level.admits(burrow_settings::pipeline::Level::Jobs) {
        crate::say!("no job: the pipeline is at {level}, below the jobs layer");
        return None;
    }
    let start = start(cfg, stalls);
    let key = key_of(&start);
    if let Some(job) = at_work(world, &key) {
        crate::say!("proj job {job} is still at work under {key}: taken back");
        return Some(job);
    }
    let (flags, job) = start.split_at(start.len() - 2);
    let [project, task] = job else {
        unreachable!("a start ends with its project and task")
    };
    let told = with_preflight(task, &gather(world, stalls, shown, now));
    let mut args = vec!["run"];
    args.extend(flags.iter().map(String::as_str));
    args.extend(["--key", &key, "--join", project, &told]);
    let (ok, out) = world.proj(&args);
    (ok && !out.is_empty()).then_some(out)
}

/// The job at work under KEY (`proj find`, then `proj lifecycle`, read as
/// every door that hands work to a job reads it): one a pass started and
/// lost, its state unsaved. Taken back as it is: proj would refuse a start
/// told otherwise while it's at work, and the preflight a start is told is
/// read anew each time. None when no job has the key, it has ended, or proj
/// can't say, which `proj run --join` then settles itself.
fn at_work(world: &dyn World, key: &str) -> Option<String> {
    let (ok, job) = world.proj(&["find", key]);
    if !ok || job.is_empty() {
        return None;
    }
    let (ok, said) = world.proj(&["lifecycle", &job]);
    let life = Lifecycle::parse(&said);
    (ok && life.state.is_some() && life.at_work(None)).then_some(job)
}

/// Its own job ended if its turn still waits for a slot (proj withdraw, which
/// looks and stops under the lock a turn takes its slot under, so one that
/// has started is never stopped): whether that's settled, the job withdrawn,
/// at work or over. One proj can't settle is asked about again next pass.
fn withdrawn(world: &dyn World, job: &str) -> bool {
    let (ok, out) = world.proj(&["withdraw", job]);
    if !ok {
        crate::say!("couldn't withdraw proj job {job}, none of whose stalls need it now");
    } else if out == "withdrawn" {
        crate::say!("withdrew proj job {job}: none of its stalls need it now");
    }
    ok
}

/// The step after a job: the steward's stuck issue, whose own job (proj
/// run --unstick) takes it from there, so it's never the owner's; or the
/// owner, when there's no steward to publish that issue, when it's the
/// steward that's stuck, when it's that very job (the issue would only
/// hand it to itself), or while Claude is out of usage (`out`, until when),
/// which that job would only wait out.
fn escalate(cfg: &Config, world: &dyn World, s: &str, st: &mut Stall, now: f64, out: Option<f64>) {
    st.escalated = Some(now);
    if issue_takes(cfg, st) && out.is_none() {
        crate::say!("still stalled, on the stuck issue: {}", line(&st.item));
        st.entry = Some(entry(st));
    } else {
        crate::say!("still stalled, telling {}: {}", cfg.owner, line(&st.item));
        tell(cfg, world, s, st, now, out);
    }
}

/// Whether the stuck issue can take a stall: there's a steward to publish
/// it, and it isn't the steward's own stall, nor that of the job that takes
/// the issue.
fn issue_takes(cfg: &Config, st: &Stall) -> bool {
    cfg.steward_kick.is_some() && !(st.source == STEWARD && st.key.is_empty()) && !st.item.unstick
}

/// The owner's notice, sent (again: notify can't say it went through),
/// saying so when it's theirs because Claude is out of usage (`out`).
fn tell(cfg: &Config, world: &dyn World, s: &str, st: &mut Stall, now: f64, out: Option<f64>) {
    st.told = Some(now);
    if cfg.notify.is_empty() {
        crate::say!("no notify to tell {} with: {}", cfg.owner, line(&st.item));
        return;
    }
    let (title, body) = notice_words(cfg, st, out);
    // --handled: the watchdog closes it once the stall clears, so the inbox
    // never sorts it into a job of its own.
    world.notify(&["open", "--handled", &notice_key(s), &title, &body]);
}

/// The notice's key in notify: the same for a stall from pass to pass.
pub fn notice_key(s: &str) -> String {
    let hex: String = Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("stalled-{}", &hex[..12])
}

/// What a notice closes with: its stall cleared.
const MOVING: &str = "It's moving again.";
/// What a notice closes with: the stuck issue's job has its stall now.
const ON_ISSUE: &str =
    "It's on the pipeline's stuck issue now, whose own Claude job takes it from there.";

/// The owner's notice of one stall (notify) closed, saying why.
fn close(cfg: &Config, world: &dyn World, s: &str, why: &str) {
    if !cfg.notify.is_empty() {
        world.notify(&["close", &notice_key(s), why]);
    }
}

/// Whether the stall's notice is still open: notify says so (pending), or
/// can't say.
fn held(cfg: &Config, world: &dyn World, s: &str) -> bool {
    !cfg.notify.is_empty() && world.notify(&["pending", &notice_key(s)]) != Some(1)
}

/// What each source waits on and how far each stall has gone, changing
/// nothing.
pub fn status(cfg: &Config, now: f64) -> String {
    let mut out = Vec::new();
    // Status changes nothing, so a state it can't read is said, and the
    // watch files are still shown; a pass stops on it until it's fixed.
    let saved: State = load(&cfg.state_dir, "state.json").unwrap_or_else(|e| {
        out.push(format!("its state can't be read, so no pass runs: {e}"));
        State::default()
    });
    for (name, src) in &cfg.sources {
        let Some((at, items)) = watched(src) else {
            out.push(format!("{name}: no watch file yet"));
            continue;
        };
        out.push(format!(
            "{name}: written {}, {} waiting",
            clock(at),
            items.len()
        ));
        let mut items: Vec<_> = items.into_iter().collect();
        items.sort_by(|a, b| a.1.item.due.total_cmp(&b.1.item.due));
        for (key, mut e) in items {
            settings_pause(cfg, &key, &mut e);
            let it = &e.item;
            if let Some(paused) = &e.waiting.paused {
                out.push(format!(
                    "  PAUSED {key}: {} (since {}), until {paused}",
                    it.phase,
                    clock(it.since)
                ));
                continue;
            }
            let released = e
                .waiting
                .released
                .map(|at| format!(", released {}", clock(at)))
                .unwrap_or_default();
            let never = e
                .waiting
                .never
                .as_ref()
                .map(|why| format!(", can't end: {why}"))
                .unwrap_or_default();
            let due = if it.due.is_finite() {
                format!("due {}", clock(it.due))
            } else {
                "no deadline".to_owned()
            };
            out.push(format!(
                "  {}{key}: {} (since {}, {due}{released}{never})",
                if it.due <= now { "OVERDUE " } else { "" },
                it.phase,
                clock(it.since),
            ));
        }
    }
    for st in saved.closing.values() {
        out.push(format!(
            "moving again, its notice still to close: {}",
            line(&st.item)
        ));
    }
    for st in saved.resting.values() {
        out.push(format!(
            "moving again, its job's hold still standing: {}",
            line(&st.item)
        ));
    }
    for st in saved.stalls.values() {
        let step = if st.told.is_some() {
            "told the owner".to_owned()
        } else if st.escalated.is_some() {
            "on the stuck issue".to_owned()
        } else if let Some(hold) = st.hold.as_ref().filter(|h| h.until > now) {
            format!(
                "waiting on {} until {}: {}",
                hold.on.says(),
                clock(hold.until),
                hold.why
            )
        } else if let Some(job) = &st.job {
            format!("proj job {job}")
        } else if st.kicked.is_some() {
            "kicked".to_owned()
        } else {
            "new".to_owned()
        };
        out.push(format!(
            "stalled, {} ({step}): {}: {}",
            kind(st),
            line(&st.item),
            st.item.phase
        ));
    }
    out.extend(crate::owner::status_lines(&saved));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::config::{Config, Source};
    use crate::world::World;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    struct CountingWorld(Cell<usize>);

    impl World for CountingWorld {
        fn proj(&self, _args: &[&str]) -> (bool, String) {
            self.0.set(self.0.get() + 1);
            (true, String::new())
        }

        fn kick(&self, _path: &str) {
            self.0.set(self.0.get() + 1);
        }

        fn notify(&self, _args: &[&str]) -> Option<i32> {
            self.0.set(self.0.get() + 1);
            Some(0)
        }

        fn reading(&self, _on: &crate::hold::Condition) -> Option<String> {
            self.0.set(self.0.get() + 1);
            None
        }
    }

    #[test]
    fn run_fails_closed_when_state_dir_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let watch = dir.path().join("steward.json");
        let now = 1_800_000_000.0;
        fs::write(
            &watch,
            serde_json::json!({
                "at": now,
                "items": {
                    "sam/r#7": {
                        "what": "PR #7",
                        "link": null,
                        "phase": "waiting for CI",
                        "since": now - 7200.0,
                        "due": now - 60.0,
                        "kick": null
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let cfg = Config {
            settings: None,
            state_dir: dir.path().join("missing-state"),
            sources: BTreeMap::from([(
                "autoland".into(),
                Source {
                    file: watch,
                    about: "the PR steward".into(),
                    look: "journalctl -u autoland.".into(),
                    kick: Some("autoland".into()),
                    stale: None,
                },
            )]),
            owner_notices: BTreeMap::new(),
            proj: PathBuf::from("/nonexistent/proj"),
            project: "homelab".into(),
            job_timeout: 60,
            job_idle: 20,
            app: None,
            kick: "http://127.0.0.1:0/kick".into(),
            escalate_after: 7200.0,
            released_grace: 300.0,
            steward_kick: Some("autoland".into()),
            labels: None,
            notify: String::new(),
            owner: "Sam".into(),
            host: "box".into(),
        };
        let world = CountingWorld(Cell::new(0));
        let err = run(&cfg, &world, now).unwrap_err();
        assert!(err.contains("missing-state"), "{err}");
        assert_eq!(world.0.get(), 0, "no side effects should occur");
    }
}
