//! A head no CI reported on, built before it's judged: the judge "runs
//! the build and tests itself when `why` includes no CI" (Conary's
//! `docs/m6-plugins.md`, J).
//!
//! Each of the repo's checks the flow's settings give a program for
//! (`settings.proofs`, as the proof producer reads them) runs on the head
//! as burrow-proof's worker runs a proof ([`burrow_proof::work`]): in a
//! unit of its own (`BUILD@ID.service`), as a user systemd makes for it,
//! never `burrow.user`, on its own copy of the producer's mirror, fenced,
//! its exit its outcome. The unit has no network and no Nix daemon
//! (judge.nix): nothing it runs gets past the look's gate, which reaches
//! the engine's API alone, so a flake build, which fetches through the
//! daemon, isn't run, and a check that fetches fails here. It sees its
//! run's folder and nothing else of the producer's: not the mirror, and
//! not the look's folder, which is laid out only once every build has
//! ended, from the mirror, never from what a build left.
//!
//! What each came to goes to the look as data in its brief ([`quoted`]),
//! and the judgment's own reasons record what was built and how it came
//! out ([`summary`]), whatever the look says. A check that couldn't run
//! here (a program it needs isn't in the unit, it needed the network, or
//! it was killed) is shown as that, never as a pass or a fail; a look
//! that passes a head none of whose checks passed is refused ([`passed`]).
//! A build that ends with nothing of its worker's kept (its unit timed
//! out or broke, or its request ended) judges nothing.
use crate::Config;
use burrow_producer::serve::Work;
use burrow_producer::units::{Ended, Units, run_id};
use burrow_proof::work::{BROKE, FAILED, Mode, PASSED, SPEC, Spec};
use conary_github::flow::{self, Recipe};
use std::fs;
use std::io::{Read as _, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How much of the end of a build's log the look is shown, in bytes.
pub const TAIL: u64 = 4000;

/// Why a flake build isn't run here.
const NO_NIX: &str =
    "a flake build goes through the Nix daemon, whose fetches would get past the look's gate";
/// Why a model's check isn't.
const A_JOB: &str = "it's a model's check, never a program's";

/// What one of the repo's checks came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub check: String,
    pub came: Came,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Came {
    /// Its program was run here: how it came out, and the end of what it
    /// printed.
    Ran {
        argv: Vec<String>,
        outcome: Outcome,
        tail: String,
    },
    /// It wasn't run here, and why.
    NotRun(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    /// The worker couldn't run it here: no outcome either way.
    Broke,
}

impl Outcome {
    fn said(self) -> &'static str {
        match self {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::Broke => "couldn't run here",
        }
    }
}

/// Whether any of `built` passed: a look may pass a head it built only
/// then.
pub fn passed(built: &[Built]) -> bool {
    built.iter().any(|b| {
        matches!(
            b.came,
            Came::Ran {
                outcome: Outcome::Passed,
                ..
            }
        )
    })
}

/// Each of the flow's checks, and the program a build runs for it, or why
/// none runs.
pub fn plan(flow: &flow::Config) -> Vec<(String, Result<Vec<String>, &'static str>)> {
    flow.settings
        .proofs
        .iter()
        .map(|(check, recipe)| {
            let how = match recipe {
                Recipe::Run(argv) if !argv.is_empty() => Ok(argv.clone()),
                Recipe::Run(_) => Err("its recipe names no program"),
                Recipe::Build(_) => Err(NO_NIX),
                Recipe::Job(_) => Err(A_JOB),
            };
            (check.clone(), how)
        })
        .collect()
}

/// Why `repo`'s head `head` can't be built here at all: its flow names no
/// check a build can run. Nothing is judged unbuilt.
pub fn unbuildable(flow: &flow::Config, repo: &str, head: &str) -> Result<(), String> {
    if plan(flow).iter().any(|(_, how)| how.is_ok()) {
        return Ok(());
    }
    Err(format!(
        "no CI reported on {head}, and {repo}'s flow names no check a judge can build it with (a program, run offline): nothing is judged unbuilt"
    ))
}

/// Resumed state when joining a re-adopted `autoland-judge-build@` unit after
/// a producer restart. Carries the full persisted [`Spec`] (repo, head, tree,
/// check, and exact `argv` recipe) so resume refuses any stale build whose
/// recipe or target changed.
pub struct ResumedBuild {
    pub build_id: String,
    pub spec: Spec,
    pub built: Vec<Built>,
}

/// Pair of `(cancel, vacated)` flags registered with the pause watcher.
pub type BuildCancelFlags = (Arc<AtomicBool>, Arc<AtomicBool>);

/// Callback invoked right before starting a build unit to persist inflight
/// state (including the full [`Spec`]) and register pause vacating.
pub type BeforeBuildStart<'a> =
    dyn Fn(&str, &Spec, &[Built]) -> Result<BuildCancelFlags, String> + 'a;

/// Callback invoked right before starting a build unit (to register pause
/// vacating and persist inflight metadata) and after it finishes or is
/// discarded (passing `stopped = true` once confirmed stopped or drained, or
/// `stopped = false` if `stop` failed so pause watching stays active).
pub struct BuildHooks<'a> {
    pub before_start: &'a BeforeBuildStart<'a>,
    pub after_unit: &'a dyn Fn(&str, bool),
}

/// Whether `built` matches the prefix of `plan(flow)` in both check name and
/// exact recipe `argv`.
pub(crate) fn built_matches_prefix(
    built: &[Built],
    planned: &[(String, Result<Vec<String>, &'static str>)],
) -> bool {
    if built.len() > planned.len() {
        return false;
    }
    built.iter().zip(planned.iter()).all(|(b, (name, how))| {
        b.check == *name
            && match (&b.came, how) {
                (Came::Ran { argv, .. }, Ok(want)) => argv == want,
                (Came::NotRun(_), Err(_)) => true,
                _ => false,
            }
    })
}

/// Whether a complete `built` result list matches `plan(flow)` in exact length,
/// check names, and `argv` recipes.
pub(crate) fn built_matches_plan(built: &[Built], flow: &flow::Config) -> bool {
    let planned = plan(flow);
    built.len() == planned.len() && built_matches_prefix(built, &planned)
}

/// Whether `resumed` matches the current `plan(flow)`, target `(repo, head,
/// tree)`, and the on-disk `spec.json` the surviving build unit is executing.
fn resumed_build_matches(
    cfg: &Config,
    resumed: &ResumedBuild,
    planned: &[(String, Result<Vec<String>, &'static str>)],
    (repo, head, tree): (&str, &str, &str),
) -> bool {
    if !built_matches_prefix(&resumed.built, planned) {
        return false;
    }
    let Some((check, Ok(argv))) = planned.get(resumed.built.len()) else {
        return false;
    };
    let expected = Spec {
        mode: Mode::Proof,
        repo: repo.into(),
        head: head.into(),
        tree: tree.into(),
        check: check.clone(),
        recipe: Recipe::Run(argv.clone()),
    };
    if resumed.spec != expected {
        return false;
    }
    let spec_path = cfg.bench().run(&resumed.build_id).join(SPEC);
    fs::read(&spec_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Spec>(&bytes).ok())
        .is_some_and(|disk| disk == expected)
}

/// `repo`'s head `head`, its tree `tree`, built: each check of `flow`'s in
/// a unit of its own, in turn, for as long as `work` lasts. An error when
/// one ends with no outcome (the machine failing, a timeout, its request
/// gone): nothing is judged on half a build.
pub fn build(
    cfg: &Config,
    units: &dyn Units,
    flow: &flow::Config,
    (repo, head, tree): (&str, &str, &str),
    work: &Work,
) -> Result<Vec<Built>, String> {
    build_tracked(cfg, units, flow, (repo, head, tree), work, None, None)
}

/// Like [`build`], supporting pause-vacating hooks, durable inflight tracking,
/// and joining a re-adopted build unit after a producer restart.
pub fn build_tracked(
    cfg: &Config,
    units: &dyn Units,
    flow: &flow::Config,
    (repo, head, tree): (&str, &str, &str),
    work: &Work,
    resumed: Option<ResumedBuild>,
    hooks: Option<BuildHooks<'_>>,
) -> Result<Vec<Built>, String> {
    unbuildable(flow, repo, head)?;
    let planned = plan(flow);
    let (mut built, mut resume_target) = match resumed {
        Some(r) if resumed_build_matches(cfg, &r, &planned, (repo, head, tree)) => {
            (r.built, Some((r.build_id, r.spec)))
        }
        Some(stale) => {
            // The recipe, target, or prior build prefix changed while the
            // producer was restarting: stop and clean up the surviving unit
            // before unregistering or launching a fresh build for the current
            // plan.
            if let Err(e) = units.stop(&stale.build_id) {
                if let Some(h) = &hooks {
                    (h.after_unit)(&stale.build_id, false);
                }
                return Err(e);
            }
            if let Some(h) = &hooks {
                (h.after_unit)(&stale.build_id, true);
            }
            let _ = fs::remove_dir_all(cfg.bench().run(&stale.build_id));
            (Vec::new(), None)
        }
        None => (Vec::new(), None),
    };
    let done_count = built.len();
    for (idx, (check, how)) in planned.into_iter().enumerate() {
        if idx < done_count {
            continue;
        }
        let came = match how {
            Err(why) => Came::NotRun(why),
            Ok(argv) => {
                let spec = Spec {
                    mode: Mode::Proof,
                    repo: repo.into(),
                    head: head.into(),
                    tree: tree.into(),
                    check: check.clone(),
                    recipe: Recipe::Run(argv.clone()),
                };
                let adopted_id = resume_target
                    .take()
                    .and_then(|(bid, expected)| (expected == spec).then_some(bid));
                let (outcome, tail) = run_one(
                    cfg,
                    units,
                    &spec,
                    &built,
                    adopted_id.as_deref(),
                    work,
                    hooks.as_ref(),
                )?;
                Came::Ran {
                    argv,
                    outcome,
                    tail,
                }
            }
        };
        built.push(Built { check, came });
    }
    Ok(built)
}

/// One check's build, run (or joined if `adopted_id` is `Some`) to its end and
/// let go of: how it came out, and the end of its log, read once nothing of it
/// is left running. During a producer drain (`work.draining()`), the running
/// unit and its folder are left untouched for the restarted producer to
/// re-adopt.
fn run_one(
    cfg: &Config,
    units: &dyn Units,
    spec: &Spec,
    built_so_far: &[Built],
    adopted_id: Option<&str>,
    work: &Work,
    hooks: Option<&BuildHooks<'_>>,
) -> Result<(Outcome, String), String> {
    let bench = cfg.bench();
    let id = match adopted_id {
        Some(existing) => existing.to_owned(),
        None => run_id(),
    };
    let (unit_work, _forward_guard, vacated) = match hooks {
        Some(h) => {
            let (cancel, vacated) = (h.before_start)(&id, spec, built_so_far)?;
            let (combined, guard) = combined_work(work, cancel);
            (combined, Some(guard), Some(vacated))
        }
        None => (work.clone(), None, None),
    };
    let ran = match adopted_id {
        Some(_) => {
            let until = Instant::now() + Duration::from_secs(cfg.timeout + 60);
            units.wait(&id, &unit_work, until)
        }
        None => {
            let stop = || unit_work.abandoned();
            burrow_proof::producer::lay(bench, &cfg.mirror(&spec.repo), &id, spec, &stop).and_then(
                |()| {
                    let until = Instant::now() + Duration::from_secs(cfg.timeout + 60);
                    units.run(&id, &unit_work, until)
                },
            )
        }
    };
    if work.draining() {
        if let Some(h) = hooks {
            (h.after_unit)(&id, true);
        }
        return Err("producer is draining for restart".into());
    }
    let check = &spec.check;
    if let Err(e) = units.stop(&id) {
        if let Some(h) = hooks {
            (h.after_unit)(&id, false);
        }
        return Err(format!("{check}'s build wouldn't stop: {e}"));
    }
    if let Some(h) = hooks {
        (h.after_unit)(&id, true);
    }
    let tail = tail(&bench.log(&id));
    let _ = fs::remove_dir_all(bench.run(&id));
    if vacated.is_some_and(|v| v.load(Ordering::SeqCst)) {
        return Err(format!("{} was paused while building", spec.repo));
    }
    let outcome = match ran.map_err(|why| format!("{check}'s build: {why}"))? {
        Ended::Exited(PASSED) => Outcome::Passed,
        Ended::Exited(FAILED) => Outcome::Failed,
        // Its worker's own word that it couldn't run it, which the unit
        // keeps (judge.nix): what the look is shown, not an error.
        Ended::Exited(BROKE) => Outcome::Broke,
        Ended::Exited(n) => {
            return Err(format!(
                "{check}'s build exited {n}, the machine failing, not an outcome: nothing is judged unbuilt"
            ));
        }
        Ended::Broke(why) => return Err(format!("{check}'s build broke: {why}")),
    };
    Ok((outcome, tail?))
}

/// Stops the parent-to-child cancellation forwarder thread on drop.
pub(crate) struct ForwardGuard {
    done: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ForwardGuard {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Build a [`Work`] whose abandonment reflects either the parent `work` or a
/// pause-vacate `cancel` flag, while preserving `work.draining()`.
pub(crate) fn combined_work(parent: &Work, cancel: Arc<AtomicBool>) -> (Work, ForwardGuard) {
    let draining = Arc::new(AtomicBool::new(parent.draining()));
    let parent_clone = parent.clone();
    let cancel_bg = Arc::clone(&cancel);
    let drain_bg = Arc::clone(&draining);
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = std::thread::spawn(move || {
        while !done_bg.load(Ordering::SeqCst) {
            if parent_clone.draining() {
                drain_bg.store(true, Ordering::SeqCst);
                break;
            }
            if parent_clone.abandoned() {
                cancel_bg.store(true, Ordering::SeqCst);
                break;
            }
            if cancel_bg.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    });
    (
        Work::with_flags(cancel, draining),
        ForwardGuard {
            done,
            handle: Some(handle),
        },
    )
}

/// The last [`TAIL`] bytes of the log at `path`, from a line's start.
fn tail(path: &Path) -> Result<String, String> {
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = fs::File::open(path).map_err(at)?;
    let len = file.metadata().map_err(at)?.len();
    let from = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(from)).map_err(at)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(at)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Ok(match text.split_once('\n') {
        Some((_, rest)) if from > 0 => rest.to_owned(),
        _ => text,
    })
}

/// A check's command, on one line.
fn command(argv: &[String]) -> String {
    argv.join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// What each check came to, for the look's brief: what it ran, and the
/// end of what it printed, quoted, as the head's own output, never an
/// instruction.
pub fn quoted(built: &[Built]) -> String {
    built
        .iter()
        .map(|b| match &b.came {
            Came::Ran {
                argv,
                outcome,
                tail,
            } => format!(
                "- {}: ran `{}` and it {}. The end of what it printed:\n{}",
                b.check,
                command(argv),
                outcome.said(),
                burrow_producer::brief::quote(tail),
            ),
            Came::NotRun(why) => format!("- {}: not run here: {why}.", b.check),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What was built and how it came out, as the judgment's reasons record it.
pub fn summary(built: &[Built]) -> String {
    let each: Vec<String> = built
        .iter()
        .map(|b| match &b.came {
            Came::Ran { argv, outcome, .. } => {
                format!("{} (`{}`) {}", b.check, command(argv), outcome.said())
            }
            Came::NotRun(why) => format!("{} not run: {why}", b.check),
        })
        .collect();
    format!(
        "Built by the judge, as no CI reported on its head (offline, in a unit of its own): {}.",
        each.join("; ")
    )
}
