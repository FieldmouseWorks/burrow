//! A judgment's look, the producer's side ([`Looks`]): the judging engine
//! run in a unit of its own (`UNIT@ID.service`, burrow-producer's
//! [`Units`]), as a user systemd makes for it, which only the producer's
//! user may start and stop. Nothing of it is `burrow.user`'s, the user
//! authoring sessions run as, so none of them can answer in the judge's
//! place: not the brief, not the checkout it reads, not the answer.
//!
//! - It reads the PR's discussion whole, once, and refuses unless that is
//!   what the request's `context` digests: what the engine is shown is
//!   what the judgment is sealed on.
//! - It fetches the head and its base into the producer's own mirror, as
//!   the producer's App, and lays out the look's folder under the
//!   producer's state ([`lay`]): the brief, the head and its base checked
//!   out, the diff between them, and an empty answer, which is the one file
//!   in it the look may write. The look sees that folder and nothing else
//!   of the producer's.
//! - The look's one way out is a [`Gate`] the producer opens in that folder
//!   for it, to its engine's API alone.
//! - It answers what the look decided ([`Looked`]), by the session and
//!   model the engine reported, at the effort it was run at.
//!
//! A head no CI reported on is built first, before the look's folder is
//! laid out ([`crate::build`]), and the look is shown what came of it; so
//! is one a judge was owed on with its reasons unrecorded, when the
//! producer finds no CI reported on it either. The answer's reasons
//! record what was built and how it came out. A head the repo's flow
//! names nothing to build it with is refused: nothing is judged unbuilt.
use crate::admission::{self, SlotGate, SlotLease, VacateWatcher};
use crate::brief::Ci;
use crate::build::{self, BuildHooks, Built, ResumedBuild, combined_work};
use crate::discussion::{Discussion, current};
use crate::egress::{Dial, Gate};
use crate::inflight::{BuiltRecord, Inflight, InflightPhase};
pub use crate::look_layout::{ANSWER, BASE, DIFF, GATE, HEAD, Looked, SPEC, Spec, lay};
use crate::look_layout::{git, reported};
use crate::producer::Judges;
use crate::{Config, Read, brief};
use burrow_producer::jobs;
use burrow_producer::serve::Work;
use burrow_producer::units::{Ended, UnitState, Units, run_id};
use conary_core::plugin::{
    Answer, Context, Executed, Identity, Judgment, Request, Response, Task, Trigger,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Resources kept alive for a re-adopted live look unit until a re-delivered
/// request joins it or pause vacating stops it.
struct AdoptedLook {
    _gate: Option<Gate>,
    _lease: SlotLease,
    vacated: Arc<AtomicBool>,
}

/// The producer's looks.
pub struct Looks {
    pub cfg: Config,
    pub read: Read,
    /// Per-engine look unit managers, keyed by engine name, so each engine's
    /// look runs in a systemd unit that loads only that engine's credential.
    pub units: BTreeMap<String, Arc<dyn Units>>,
    /// The builds' units, for a head no CI reported on.
    pub builds: Arc<dyn Units>,
    /// How the gates reach the engine's API.
    pub dial: Dial,
    /// Shared S3 concurrency limiter (`parallel` and `proj.maxJobs`).
    slots: Arc<SlotGate>,
    /// Background settings watcher vacating active/adopted looks and builds
    /// immediately on per-repo or global pause.
    watcher: VacateWatcher,
    /// Re-adopted live looks keyed by look id (holds their re-opened egress
    /// gate and slot lease until joined or vacated).
    adopted: Arc<Mutex<HashMap<String, AdoptedLook>>>,
}

impl Config {
    /// Look `id`'s folder.
    pub fn look(&self, id: &str) -> PathBuf {
        self.state.join("looks").join(id)
    }

    /// `repo`'s mirror, which only the producer reads.
    pub fn mirror(&self, repo: &str) -> PathBuf {
        self.state
            .join("git")
            .join(format!("{}.git", repo.to_lowercase()))
    }
}

impl Looks {
    pub fn new(
        cfg: Config,
        read: Read,
        units: BTreeMap<String, Box<dyn Units>>,
        builds: Box<dyn Units>,
        dial: Dial,
    ) -> Result<Self, String> {
        for dir in ["git", "looks", "runs"] {
            let dir = cfg.state.join(dir);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o750)
                .create(&dir)
                .map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let units = units.into_iter().map(|(k, v)| (k, Arc::from(v))).collect();
        let builds = Arc::from(builds);
        let slots = Arc::new(SlotGate::new(
            cfg.parallel,
            cfg.effective_max_jobs(),
            cfg.usage_holds.clone(),
        ));
        let watcher = VacateWatcher::start(cfg.settings.clone());
        Ok(Self {
            cfg,
            read,
            units,
            builds,
            dial,
            slots,
            watcher,
            adopted: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// At startup: stop every look and build a restart left, and clear
    /// their folders (their requests went with them). How many it stopped.
    pub fn reconcile(&self) -> Result<usize, String> {
        self.cleanup_orphans(&HashSet::new(), &HashSet::new())
    }

    /// `head`'s tree, as the mirror has it once it's fetched.
    fn tree(&self, repo: &str, head: &str) -> Result<String, String> {
        let mirror = self.cfg.mirror(repo).to_string_lossy().into_owned();
        let tree = git(
            &self.cfg.git,
            &[
                "--git-dir",
                &mirror,
                "rev-parse",
                "--verify",
                "-q",
                &format!("{head}^{{tree}}"),
            ],
        )?;
        Ok(tree.trim().to_owned())
    }

    /// `head` and `base` fetched into `repo`'s mirror, as the App, whose
    /// environment the producer runs in names git's only credential helper
    /// (github.nix).
    fn fetch(&self, repo: &str, head: &str, base: &str) -> Result<(), String> {
        let mirror = self.cfg.mirror(repo);
        let at = mirror.to_string_lossy().into_owned();
        if !mirror.is_dir() {
            git(&self.cfg.git, &["init", "-q", "--bare", &at])?;
        }
        let url = format!("{}/{repo}.git", self.cfg.github.trim_end_matches('/'));
        git(
            &self.cfg.git,
            &[
                "-C",
                &at,
                "fetch",
                "-q",
                "--no-tags",
                &url,
                &format!("+{head}:refs/judge/{head}"),
                &format!("+{base}:refs/judge/{base}"),
            ],
        )
        .map(drop)
    }
}

impl Looks {
    /// Resolve the live engine, model, effort, and configured engine surface
    /// for judging `repo`, verifying that the live settings route, optional
    /// request choice, and configured surfaces agree.
    fn resolve(
        &self,
        repo: &str,
        request: &Request,
    ) -> Result<(String, String, Option<String>, crate::EngineConfig), String> {
        let in_force = self.cfg.settings.role_view()?.in_force;
        let engine = in_force.route(&self.cfg.role, Some(repo)).engine.clone();
        let engine_cfg = self.cfg.engines.get(&engine).cloned().ok_or_else(|| {
            let have: Vec<&str> = self.cfg.engines.keys().map(String::as_str).collect();
            format!(
                "the {} role for {repo} routes to {engine}, which has no configured judge engine surface (configured: {})",
                self.cfg.role,
                if have.is_empty() {
                    "none".to_owned()
                } else {
                    have.join(", ")
                }
            )
        })?;
        let offer = in_force.offers.get(&engine).cloned().unwrap_or_default();
        let tuning = in_force.tuning(&self.cfg.role, Some(repo), &engine);
        let choice = request.execution.as_ref().and_then(|e| e.choice.as_ref());
        if let Some(c) = choice
            && c.engine != engine
        {
            return Err(format!(
                "the flow chose engine {}, while the {} role for {repo} routes to {engine}",
                c.engine, self.cfg.role
            ));
        }
        let model = choice
            .and_then(|c| c.model.clone())
            .or(tuning.model)
            .ok_or("the flow chose no model and live settings name none")?;
        let effort = match choice {
            Some(c) => c.effort.clone(),
            None => tuning.effort,
        };
        if !offer.models.contains(&model) {
            return Err(format!("{engine} doesn't offer model {model}"));
        }
        if let Some(e) = &effort
            && !offer.efforts.contains(e)
        {
            return Err(format!("{engine} doesn't offer effort {e}"));
        }
        if let Some(neg) = &request.negotiated {
            if neg.by.engine != engine {
                return Err(format!(
                    "negotiated engine {} disagrees with live route {engine}",
                    neg.by.engine
                ));
            }
            if !neg.offers.allows(Some(&model), effort.as_deref()) {
                return Err(format!(
                    "negotiated offers for {engine} do not allow model {model}{}",
                    effort
                        .as_deref()
                        .map_or(String::new(), |e| format!(" at effort {e}"))
                ));
            }
        }
        Ok((engine, model, effort, engine_cfg))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_look(
        &self,
        id: &str,
        dir: &Path,
        repo: &str,
        pr: u64,
        head: &str,
        base: &str,
        spec: &Spec,
        built: &[Built],
        engine_cfg: &crate::EngineConfig,
        work: &Work,
        on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
        adopted: Option<AdoptedLook>,
    ) -> Result<Looked, String> {
        let engine_units = self
            .units
            .get(&spec.engine)
            .ok_or_else(|| {
                format!(
                    "no look unit manager is configured for engine {}",
                    spec.engine
                )
            })?
            .clone();
        let watch_key = format!("look:{id}");
        let cancel = Arc::new(AtomicBool::new(false));
        let vacated = match &adopted {
            Some(a) => Arc::clone(&a.vacated),
            None => Arc::new(AtomicBool::new(false)),
        };
        let (unit_work, _forward_guard) = combined_work(work, Arc::clone(&cancel));
        let stop_units = Arc::clone(&engine_units);
        let stop_id = id.to_owned();
        self.watcher.register(
            watch_key.clone(),
            repo.to_owned(),
            Arc::clone(&cancel),
            Arc::clone(&vacated),
            Box::new(move || {
                let _ = stop_units.stop(&stop_id);
            }),
        );
        let ran = match adopted {
            Some(adopted_look) => {
                if adopted_look.vacated.load(Ordering::SeqCst) {
                    Err(format!("{repo} was paused while judging"))
                } else {
                    let until = Instant::now() + Duration::from_secs(self.cfg.timeout + 60);
                    let ended = engine_units.wait(id, &unit_work, until);
                    drop(adopted_look);
                    ended
                }
            }
            None => {
                let until = Instant::now() + Duration::from_secs(self.cfg.timeout + 60);
                self.slots
                    .acquire(
                        repo,
                        &self.cfg.settings,
                        self.cfg.usage_holds.as_deref(),
                        self.cfg.meters.as_deref(),
                        &spec.engine,
                        &unit_work,
                        until,
                    )
                    .and_then(|_lease| {
                        lay(&self.cfg, id, repo, head, base, spec)?;
                        on_phase(InflightPhase::Looking {
                            look_id: id.to_owned(),
                            engine: spec.engine.clone(),
                            spec: spec.clone(),
                            built: built.iter().map(BuiltRecord::from_built).collect(),
                        })?;
                        let gate =
                            Gate::open(&dir.join(GATE), &engine_cfg.hosts, self.dial.clone())
                                .map_err(|e| format!("its gate: {e}"))?;
                        let until = Instant::now() + Duration::from_secs(self.cfg.timeout + 60);
                        let ended = engine_units.run(id, &unit_work, until);
                        drop(gate);
                        ended
                    })
            }
        };
        self.watcher.unregister(&watch_key);
        if work.draining() {
            return Err("producer is draining for restart".into());
        }
        // Stopped, and read, once nothing of it is left running; its folder
        // goes either way.
        let stopped = engine_units.stop(id);
        let said = fs::read(dir.join(ANSWER));
        let _ = fs::remove_dir_all(dir);
        if vacated.load(Ordering::SeqCst) {
            return Err(format!("{repo} was paused while judging"));
        }
        match ran? {
            Ended::Exited(0) => {}
            Ended::Exited(n) => {
                eprintln!(
                    "burrow-judge: look {}@{id}.service for {repo}#{pr} exited with status {n}",
                    engine_cfg.unit
                );
                return Err(format!("the judge's look failed ({n})"));
            }
            Ended::Broke(why) => {
                eprintln!(
                    "burrow-judge: look {}@{id}.service for {repo}#{pr} broke: {why}",
                    engine_cfg.unit
                );
                return Err(format!("the judge's look broke: {why}"));
            }
        }
        stopped.map_err(|e| format!("the judge's look wouldn't stop: {e}"))?;
        Looked::read(&said.map_err(|e| format!("its answer: {e}"))?)
    }

    fn build_response(
        contract: &str,
        spec: &Spec,
        built: &[Built],
        looked: Looked,
    ) -> Result<Response, String> {
        if looked.engine != spec.engine {
            return Err(format!(
                "the judge's look answered as {}, not {}",
                looked.engine, spec.engine
            ));
        }
        if looked.model != spec.model {
            return Err(format!(
                "the judge's look ran {}, not {}",
                looked.model, spec.model
            ));
        }
        if looked.verdict == Judgment::Pass && !built.is_empty() && !build::passed(built) {
            return Err(
                "the judge's look passed a head none of whose checks passed when it was built: nothing is judged unbuilt"
                    .into(),
            );
        }
        // What was built, recorded by the producer, whatever the look said.
        let why = if built.is_empty() {
            looked.why
        } else {
            format!("{}\n\n{}", looked.why.trim(), build::summary(built))
        };
        Ok(Response {
            contract: contract.to_owned(),
            by: Identity {
                engine: looked.engine,
                session: Some(looked.session),
            },
            execution: Some(Executed {
                model: Some(looked.model),
                effort: spec.effort.clone(),
                context: Context::Fresh,
            }),
            answer: Answer::Judge {
                verdict: looked.verdict,
                why,
            },
        })
    }
    fn build_ci(
        &self,
        repo: &str,
        head: &str,
        work: &Work,
        resumed_build: Option<ResumedBuild>,
        resumed_guard: &AtomicBool,
        on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
    ) -> Result<Ci, String> {
        let tree = self.tree(repo, head)?;
        let flow = self.cfg.flow(repo)?;
        let resumed_id = resumed_build.as_ref().map(|r| r.build_id.clone());
        let before_start = |build_id: &str,
                            spec: &burrow_proof::work::Spec,
                            built_so_far: &[Built]|
         -> Result<build::BuildCancelFlags, String> {
            on_phase(InflightPhase::Building {
                build_id: build_id.to_owned(),
                spec: spec.clone(),
                built: built_so_far.iter().map(BuiltRecord::from_built).collect(),
            })?;
            let cancel = Arc::new(AtomicBool::new(false));
            let vacated = Arc::new(AtomicBool::new(false));
            let stop_builds = Arc::clone(&self.builds);
            let stop_id = build_id.to_owned();
            // Atomically replaces any startup-adopted watcher entry for the
            // same build id with zero gap in pause watching.
            self.watcher.register(
                format!("build:{build_id}"),
                repo.to_owned(),
                Arc::clone(&cancel),
                Arc::clone(&vacated),
                Box::new(move || {
                    let _ = stop_builds.stop(&stop_id);
                }),
            );
            if resumed_id.as_deref() == Some(build_id) {
                resumed_guard.store(true, Ordering::SeqCst);
            }
            Ok((cancel, vacated))
        };
        let after_unit = |build_id: &str| {
            self.watcher.unregister(&format!("build:{build_id}"));
            if resumed_id.as_deref() == Some(build_id) {
                resumed_guard.store(true, Ordering::SeqCst);
            }
        };
        Ok(Ci::Built(build::build_tracked(
            &self.cfg,
            &*self.builds,
            &flow,
            (repo, head, &tree),
            work,
            resumed_build,
            Some(BuildHooks {
                before_start: &before_start,
                after_unit: &after_unit,
            }),
        )?))
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_look(
        &self,
        contract: &str,
        repo: &str,
        pr: u64,
        head: &str,
        look_id: String,
        engine: String,
        spec: Spec,
        built: Vec<BuiltRecord>,
        work: &Work,
        on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
    ) -> Result<Response, String> {
        let handed_off = AtomicBool::new(false);
        let _guard = AdoptedCleanupGuard {
            looks: self,
            work,
            handed_off: &handed_off,
            phase: InflightPhase::Looking {
                look_id: look_id.clone(),
                engine: engine.clone(),
                spec: spec.clone(),
                built: Vec::new(),
            },
        };
        admission::repo_admitted(&self.cfg.settings, repo)?;
        let engine_cfg = self
            .cfg
            .engines
            .get(&engine)
            .ok_or_else(|| format!("missing judge engine surface for {engine}"))?;
        let adopted = self
            .adopted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&look_id)
            .ok_or_else(|| format!("adopted look {look_id} is no longer live"))?;
        handed_off.store(true, Ordering::SeqCst);
        let built: Vec<Built> = built.into_iter().map(BuiltRecord::into_built).collect();
        let dir = self.cfg.look(&look_id);
        let looked = self.run_look(
            &look_id,
            &dir,
            repo,
            pr,
            head,
            "",
            &spec,
            &built,
            engine_cfg,
            work,
            on_phase,
            Some(adopted),
        )?;
        Self::build_response(contract, &spec, &built, looked)
    }

    #[allow(clippy::too_many_arguments)]
    fn read_pr_context(
        &self,
        repo: &str,
        pr: u64,
        head: &str,
        against: &str,
        context: &str,
        why: &[Trigger],
        force_build: bool,
    ) -> Result<
        (
            conary_github::api::PullRequest,
            Discussion,
            Option<Vec<String>>,
        ),
        String,
    > {
        let source = (self.read)()?;
        let (pull, _) = current(&*source, repo, pr, head, against)?;
        let discussion = Discussion::read(&*source, repo, pr)?;
        if discussion.context() != context {
            return Err(format!(
                "{repo}#{pr}'s discussion isn't the one the judgment was asked on"
            ));
        }
        let reported = if why.contains(&Trigger::NoCi) || force_build {
            Some(Vec::new())
        } else if why.contains(&Trigger::Started) {
            Some(reported(&*source, &self.cfg.flow(repo)?, repo, head)?)
        } else {
            None
        };
        Ok((pull, discussion, reported))
    }

    fn resumed_look_matches(
        &self,
        request: &Request,
        repo: &str,
        look_id: &str,
        spec: &Spec,
        built: &[BuiltRecord],
    ) -> bool {
        let Ok((engine, model, effort, _)) = self.resolve(repo, request) else {
            return false;
        };
        if spec.engine != engine
            || !spec.repo.eq_ignore_ascii_case(repo)
            || spec.model != model
            || spec.effort != effort
        {
            return false;
        }
        let disk_ok = fs::read(self.cfg.look(look_id).join(SPEC))
            .ok()
            .and_then(|b| serde_json::from_slice::<Spec>(&b).ok())
            .is_some_and(|disk| disk == *spec);
        if !disk_ok {
            return false;
        }
        if !built.is_empty() {
            let Ok(flow) = self.cfg.flow(repo) else {
                return false;
            };
            let built_vec: Vec<Built> =
                built.iter().cloned().map(BuiltRecord::into_built).collect();
            if !build::built_matches_plan(&built_vec, &flow) {
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn try_resume_look(
        &self,
        request: &Request,
        repo: &str,
        pr: u64,
        head: &str,
        work: &Work,
        on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
        resumed: Option<InflightPhase>,
    ) -> Result<Result<Response, Option<InflightPhase>>, String> {
        let Some(InflightPhase::Looking {
            look_id,
            engine,
            spec,
            built,
        }) = resumed
        else {
            return Ok(Err(resumed));
        };
        if self.resumed_look_matches(request, repo, &look_id, &spec, &built) {
            return self
                .resume_look(
                    &request.contract,
                    repo,
                    pr,
                    head,
                    look_id,
                    engine,
                    spec,
                    built,
                    work,
                    on_phase,
                )
                .map(Ok);
        }
        let _ = self.stop_adopted(&InflightPhase::Looking {
            look_id,
            engine,
            spec,
            built: Vec::new(),
        });
        Ok(Err(None))
    }

    fn take_resumed_build<'a>(
        &'a self,
        work: &'a Work,
        handed_off: &'a AtomicBool,
        resumed: Option<InflightPhase>,
    ) -> Option<(ResumedBuild, AdoptedCleanupGuard<'a>)> {
        let Some(InflightPhase::Building {
            build_id,
            spec,
            built,
        }) = resumed
        else {
            return None;
        };
        // Keep `"build:{build_id}"` registered in `self.watcher` until
        // `build_ci` replaces/discards it or `AdoptedCleanupGuard` stops it on
        // early rejection.
        let guard = AdoptedCleanupGuard {
            looks: self,
            work,
            handed_off,
            phase: InflightPhase::Building {
                build_id: build_id.clone(),
                spec: spec.clone(),
                built: Vec::new(),
            },
        };
        Some((
            ResumedBuild {
                build_id,
                spec,
                built: built.into_iter().map(BuiltRecord::into_built).collect(),
            },
            guard,
        ))
    }
}

/// Stops and cleans up a re-adopted build/look unit if pre-join validation
/// rejects the request before ownership transfers to `build_tracked`/`run_look`
/// (unless the producer is draining for another restart).
struct AdoptedCleanupGuard<'a> {
    looks: &'a Looks,
    work: &'a Work,
    handed_off: &'a AtomicBool,
    phase: InflightPhase,
}

impl Drop for AdoptedCleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.handed_off.load(Ordering::SeqCst) && !self.work.draining() {
            let _ = self.looks.stop_adopted(&self.phase);
        }
    }
}

impl Judges for Looks {
    /// A head no CI reported on that the repo's flow names nothing to
    /// build with, a paused repo / usage-held engine, or a role/choice a
    /// configured engine surface can't run.
    fn refuses(&self, request: &Request) -> Result<(), String> {
        let Task::Judge {
            repo, head, why, ..
        } = &request.task
        else {
            return Err("the judge judges alone".into());
        };
        admission::repo_admitted(&self.cfg.settings, repo)?;
        if why.contains(&Trigger::NoCi) {
            build::unbuildable(&self.cfg.flow(repo)?, repo, head)?;
        }
        let (engine, _, _, _) = self.resolve(repo, request)?;
        admission::usage_admitted(
            self.cfg.usage_holds.as_deref(),
            self.cfg.meters.as_deref(),
            &engine,
            admission::now_secs(),
        )?;
        Ok(())
    }

    fn judge(&self, request: &Request, work: &Work) -> Result<Response, String> {
        self.judge_tracked(request, work, &|_| Ok(()), None)
    }

    fn judge_tracked(
        &self,
        request: &Request,
        work: &Work,
        on_phase: &dyn Fn(InflightPhase) -> Result<(), String>,
        resumed: Option<InflightPhase>,
    ) -> Result<Response, String> {
        crate::held(request)?;
        let Task::Judge {
            repo,
            pr,
            head,
            against,
            why,
            context,
            ..
        } = &request.task
        else {
            return Err("the judge judges alone".into());
        };
        let resumed =
            match self.try_resume_look(request, repo, *pr, head, work, on_phase, resumed)? {
                Ok(response) => return Ok(response),
                Err(rest) => rest,
            };
        let build_handed_off = AtomicBool::new(false);
        let (resumed_build, _build_guard) =
            match self.take_resumed_build(work, &build_handed_off, resumed) {
                Some((r, g)) => (Some(r), Some(g)),
                None => (None, None),
            };

        self.refuses(request)?;
        let _ = jobs::chosen(request.execution.as_ref().and_then(|e| e.choice.as_ref()))?;
        let (engine, model, effort, engine_cfg) = self.resolve(repo, request)?;

        let (pull, discussion, reported) = self.read_pr_context(
            repo,
            *pr,
            head,
            against,
            context,
            why,
            resumed_build.is_some(),
        )?;

        self.fetch(repo, head, &pull.base.sha)?;
        let ci = match reported {
            None => Ci::Green,
            Some(checks) if !checks.is_empty() => Ci::Reported(checks),
            Some(_) => {
                self.build_ci(repo, head, work, resumed_build, &build_handed_off, on_phase)?
            }
        };
        let built: &[Built] = match &ci {
            Ci::Built(built) => built,
            _ => &[],
        };
        let id = run_id();
        let dir = self.cfg.look(&id);
        let prompt = brief::task(&brief::Judge {
            repo,
            pr: *pr,
            head,
            base: &pull.base.name,
            title: &pull.title,
            body: pull.body.as_deref().unwrap_or(""),
            why,
            owner: &self.cfg.owner,
            discussion: &discussion,
            dir: &dir,
            ci: &ci,
        });
        let spec = Spec {
            engine,
            repo: repo.clone(),
            prompt,
            model,
            effort,
        };
        let looked = self.run_look(
            &id,
            &dir,
            repo,
            *pr,
            head,
            &pull.base.sha,
            &spec,
            built,
            &engine_cfg,
            work,
            on_phase,
            None,
        )?;
        Self::build_response(&request.contract, &spec, built, looked)
    }

    fn adopt_inflight(&self, inflight: &Inflight) -> Result<bool, String> {
        if admission::repo_admitted(&self.cfg.settings, &inflight.repo).is_err() {
            return Ok(false);
        }
        match &inflight.phase {
            InflightPhase::Looking {
                look_id, engine, ..
            } => {
                let Some(engine_units) = self.units.get(engine) else {
                    return Ok(false);
                };
                let Some(engine_cfg) = self.cfg.engines.get(engine) else {
                    return Ok(false);
                };
                let dir = self.cfg.look(look_id);
                if !dir.is_dir() || !engine_units.loaded()?.iter().any(|id| id == look_id) {
                    return Ok(false);
                }
                let state = engine_units.inspect(look_id)?;
                if !matches!(
                    state,
                    UnitState::Running | UnitState::Finished(Ended::Exited(0))
                ) {
                    return Ok(false);
                }
                let Some(lease) = self.slots.try_reserve_adopted() else {
                    return Ok(false);
                };
                let gate = matches!(state, UnitState::Running)
                    .then(|| {
                        Gate::open(&dir.join(GATE), &engine_cfg.hosts, self.dial.clone())
                            .map_err(|e| format!("re-open gate for look {look_id}: {e}"))
                    })
                    .transpose()?;
                let vacated = Arc::new(AtomicBool::new(false));
                let cancel = Arc::new(AtomicBool::new(false));
                self.adopted
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        look_id.clone(),
                        AdoptedLook {
                            _gate: gate,
                            _lease: lease,
                            vacated: Arc::clone(&vacated),
                        },
                    );
                let stop_units = Arc::clone(engine_units);
                let stop_id = look_id.clone();
                let adopted_map = Arc::clone(&self.adopted);
                let clean_dir = dir;
                self.watcher.register(
                    format!("look:{look_id}"),
                    inflight.repo.clone(),
                    cancel,
                    vacated,
                    Box::new(move || {
                        let _ = stop_units.stop(&stop_id);
                        adopted_map
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&stop_id);
                        let _ = fs::remove_dir_all(&clean_dir);
                    }),
                );
                Ok(true)
            }
            InflightPhase::Building { build_id, .. } => {
                let dir = self.cfg.bench().run(build_id);
                if !dir.is_dir() || !self.builds.loaded()?.iter().any(|id| id == build_id) {
                    return Ok(false);
                }
                let ok_state = matches!(
                    self.builds.inspect(build_id)?,
                    UnitState::Running | UnitState::Finished(Ended::Exited(0..=2))
                );
                if !ok_state {
                    return Ok(false);
                }
                let stop_builds = Arc::clone(&self.builds);
                let stop_id = build_id.clone();
                let clean_dir = dir;
                self.watcher.register(
                    format!("build:{build_id}"),
                    inflight.repo.clone(),
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(AtomicBool::new(false)),
                    Box::new(move || {
                        let _ = stop_builds.stop(&stop_id);
                        let _ = fs::remove_dir_all(&clean_dir);
                    }),
                );
                Ok(true)
            }
        }
    }

    fn stop_adopted(&self, phase: &InflightPhase) -> Result<(), String> {
        match phase {
            InflightPhase::Looking {
                look_id, engine, ..
            } => {
                self.watcher.unregister(&format!("look:{look_id}"));
                self.adopted
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(look_id);
                if let Some(units) = self.units.get(engine) {
                    let _ = units.stop(look_id);
                }
                let _ = fs::remove_dir_all(self.cfg.look(look_id));
                Ok(())
            }
            InflightPhase::Building { build_id, .. } => {
                self.watcher.unregister(&format!("build:{build_id}"));
                let _ = self.builds.stop(build_id);
                let _ = fs::remove_dir_all(self.cfg.bench().run(build_id));
                Ok(())
            }
        }
    }

    fn cleanup_orphans(
        &self,
        kept_looks: &HashSet<String>,
        kept_builds: &HashSet<String>,
    ) -> Result<usize, String> {
        let mut stopped = 0;
        for units in self.units.values() {
            for id in units.loaded()? {
                if !kept_looks.contains(&id) {
                    units.stop(&id)?;
                    stopped += 1;
                }
            }
        }
        for id in self.builds.loaded()? {
            if !kept_builds.contains(&id) {
                self.builds.stop(&id)?;
                stopped += 1;
            }
        }
        for (dir_name, kept) in [("looks", kept_looks), ("runs", kept_builds)] {
            let dir = self.cfg.state.join(dir_name);
            for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
                let path = entry.map_err(|e| e.to_string())?.path();
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if !kept.contains(&name) {
                    if path.is_dir() {
                        fs::remove_dir_all(&path)
                            .map_err(|e| format!("{}: {e}", path.display()))?;
                    } else {
                        fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                    }
                }
            }
        }
        Ok(stopped)
    }
}
