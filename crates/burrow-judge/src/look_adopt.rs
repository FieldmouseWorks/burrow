//! Startup re-adoption, resume validation, and cleanup helpers for [`Looks`].

use crate::admission::{self, SlotLease};
use crate::build::{self, Built, ResumedBuild};
use crate::egress::Gate;
use crate::inflight::{BuiltRecord, Inflight, InflightPhase};
use crate::look::{GATE, Looks, SPEC, Spec};
use crate::producer::Judges;
use burrow_producer::serve::Work;
use burrow_producer::units::{Ended, UnitState};
use conary_core::plugin::{Request, Response};
use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Resources kept alive for a re-adopted live look unit until a re-delivered
/// request joins it or pause vacating stops it.
pub(crate) struct AdoptedLook {
    pub(crate) _gate: Option<Gate>,
    pub(crate) _lease: SlotLease,
    pub(crate) vacated: Arc<AtomicBool>,
}

/// Stops and cleans up a re-adopted build/look unit if pre-join validation
/// rejects the request before ownership transfers to `build_tracked`/`run_look`
/// (unless the producer is draining for another restart).
pub(crate) struct AdoptedCleanupGuard<'a> {
    pub(crate) looks: &'a Looks,
    pub(crate) work: &'a Work,
    pub(crate) handed_off: &'a AtomicBool,
    pub(crate) repo: String,
    pub(crate) phase: InflightPhase,
}

impl Drop for AdoptedCleanupGuard<'_> {
    fn drop(&mut self) {
        if !self.handed_off.load(Ordering::SeqCst)
            && !self.work.draining()
            && let Err(why) = self.looks.stop_adopted(&self.phase)
        {
            eprintln!(
                "burrow-judge: rejected adopted unit stop failed ({}): {why}; scheduling retry",
                self.repo
            );
            self.looks
                .schedule_stop_retry(&self.repo, &self.phase, None);
        }
    }
}

impl Looks {
    pub(crate) fn resumed_look_matches(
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
    pub(crate) fn try_resume_look(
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
                    request, repo, pr, head, look_id, engine, spec, built, work, on_phase,
                )
                .map(Ok);
        }
        let stale = InflightPhase::Looking {
            look_id,
            engine,
            spec,
            built: Vec::new(),
        };
        if let Err(why) = self.stop_adopted(&stale) {
            self.schedule_stop_retry(repo, &stale, None);
            return Err(why);
        }
        Ok(Err(None))
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_look(
        &self,
        request: &Request,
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
            repo: repo.to_owned(),
            phase: InflightPhase::Looking {
                look_id: look_id.clone(),
                engine: engine.clone(),
                spec: spec.clone(),
                built: Vec::new(),
            },
        };
        // Recheck full admission (repo pause, pipeline layer, usage holds, and
        // live route/offers) before joining the adopted look so an engine held
        // after restart is refused and stopped cleanly.
        self.refuses(request)?;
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
        Self::build_response(&request.contract, &spec, &built, looked)
    }

    pub(crate) fn take_resumed_build<'a>(
        &'a self,
        repo: &str,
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
            repo: repo.to_owned(),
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

    pub(crate) fn adopt_inflight_impl(&self, inflight: &Inflight) -> Result<bool, String> {
        if admission::repo_admitted(&self.cfg.settings, &inflight.repo).is_err() {
            return Ok(false);
        }
        match &inflight.phase {
            InflightPhase::Looking {
                look_id, engine, ..
            } => self.adopt_inflight_look(&inflight.repo, look_id, engine),
            InflightPhase::Building { build_id, .. } => {
                self.adopt_inflight_build(&inflight.repo, build_id)
            }
        }
    }

    fn adopt_inflight_look(&self, repo: &str, look_id: &str, engine: &str) -> Result<bool, String> {
        if admission::usage_admitted(
            self.cfg.usage_holds.as_deref(),
            self.cfg.meters.as_deref(),
            engine,
            admission::now_secs(),
        )
        .is_err()
        {
            return Ok(false);
        }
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
                look_id.to_owned(),
                AdoptedLook {
                    _gate: gate,
                    _lease: lease,
                    vacated: Arc::clone(&vacated),
                },
            );
        let stop_units = Arc::clone(engine_units);
        let stop_id = look_id.to_owned();
        let adopted_map = Arc::clone(&self.adopted);
        let clean_dir = dir;
        self.watcher.register(
            format!("look:{look_id}"),
            repo.to_owned(),
            cancel,
            vacated,
            Arc::new(move || {
                stop_units.stop(&stop_id)?;
                adopted_map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&stop_id);
                let _ = fs::remove_dir_all(&clean_dir);
                Ok(())
            }),
        );
        Ok(true)
    }

    fn adopt_inflight_build(&self, repo: &str, build_id: &str) -> Result<bool, String> {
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
        let stop_id = build_id.to_owned();
        let clean_dir = dir;
        self.watcher.register(
            format!("build:{build_id}"),
            repo.to_owned(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(move || {
                stop_builds.stop(&stop_id)?;
                let _ = fs::remove_dir_all(&clean_dir);
                Ok(())
            }),
        );
        Ok(true)
    }

    fn make_stop_cleanup_action(
        &self,
        phase: &InflightPhase,
        on_stopped: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Option<(String, admission::VacateAction)> {
        let on_stopped: Option<Arc<dyn Fn() + Send + Sync>> = on_stopped.map(Arc::from);
        match phase {
            InflightPhase::Looking {
                look_id, engine, ..
            } => {
                let stop_units = Arc::clone(self.units.get(engine)?);
                let stop_id = look_id.clone();
                let adopted_map = Arc::clone(&self.adopted);
                let clean_dir = self.cfg.look(look_id);
                let action: admission::VacateAction = Arc::new(move || {
                    stop_units.stop(&stop_id)?;
                    adopted_map
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&stop_id);
                    let _ = fs::remove_dir_all(&clean_dir);
                    if let Some(cb) = &on_stopped {
                        cb();
                    }
                    Ok(())
                });
                Some((format!("look:{look_id}"), action))
            }
            InflightPhase::Building { build_id, .. } => {
                let stop_builds = Arc::clone(&self.builds);
                let stop_id = build_id.clone();
                let clean_dir = self.cfg.bench().run(build_id);
                let action: admission::VacateAction = Arc::new(move || {
                    stop_builds.stop(&stop_id)?;
                    let _ = fs::remove_dir_all(&clean_dir);
                    if let Some(cb) = &on_stopped {
                        cb();
                    }
                    Ok(())
                });
                Some((format!("build:{build_id}"), action))
            }
        }
    }

    pub(crate) fn schedule_stop_retry(
        &self,
        repo: &str,
        phase: &InflightPhase,
        on_stopped: Option<Box<dyn Fn() + Send + Sync>>,
    ) {
        if let Some((key, action)) = self.make_stop_cleanup_action(phase, on_stopped) {
            self.watcher
                .register_stop_retry(key, repo.to_owned(), action);
        }
    }

    pub(crate) fn attach_stop_retry_impl(
        &self,
        phase: &InflightPhase,
        on_stopped: Box<dyn Fn() + Send + Sync>,
    ) -> bool {
        let Some((key, action)) = self.make_stop_cleanup_action(phase, Some(on_stopped)) else {
            return false;
        };
        self.watcher.replace_retry_action(&key, action)
    }

    pub(crate) fn reject_inflight_impl(
        &self,
        inflight: &Inflight,
        on_stopped: Box<dyn Fn() + Send + Sync>,
    ) -> Result<bool, String> {
        match self.stop_adopted_impl(&inflight.phase) {
            Ok(()) => {
                on_stopped();
                Ok(true)
            }
            Err(why) => {
                eprintln!(
                    "burrow-judge: startup stop failed ({}): {why}; scheduling retry",
                    inflight.repo
                );
                self.schedule_stop_retry(&inflight.repo, &inflight.phase, Some(on_stopped));
                Ok(false)
            }
        }
    }

    pub(crate) fn stop_adopted_impl(&self, phase: &InflightPhase) -> Result<(), String> {
        match phase {
            InflightPhase::Looking {
                look_id, engine, ..
            } => {
                if let Some(units) = self.units.get(engine) {
                    units.stop(look_id)?;
                }
                self.watcher.unregister(&format!("look:{look_id}"));
                self.adopted
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(look_id);
                let _ = fs::remove_dir_all(self.cfg.look(look_id));
                Ok(())
            }
            InflightPhase::Building { build_id, .. } => {
                self.builds.stop(build_id)?;
                self.watcher.unregister(&format!("build:{build_id}"));
                let _ = fs::remove_dir_all(self.cfg.bench().run(build_id));
                Ok(())
            }
        }
    }

    pub(crate) fn is_tracked_impl(&self, phase: &InflightPhase) -> bool {
        let key = match phase {
            InflightPhase::Looking { look_id, .. } => format!("look:{look_id}"),
            InflightPhase::Building { build_id, .. } => format!("build:{build_id}"),
        };
        self.watcher.is_tracked(&key)
    }

    pub(crate) fn cleanup_orphans_impl(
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
