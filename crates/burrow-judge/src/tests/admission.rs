//! Tests for S3 judge admission, usage holds, bounded concurrency, pause
//! vacating, heavy build wiring, and mid-look producer restart re-adoption.

use super::build::Builds;
use super::look::rig;
use super::world::{github, read};
use super::{PRODUCER, REPO, SECRET, ask, config, judge_request, seal};
use crate::admission;
use crate::look::{ANSWER, Looked, Looks};
use crate::producer::Producer;
use burrow_producer::serve::Work;
use burrow_producer::sign::Signer;
use burrow_producer::units::{Ended, UnitState, Units};
use conary_core::plugin::{Judgment, Trigger};
use rustix::fs::{FlockOperation, flock};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
struct ControlledState {
    started: Vec<String>,
    waited: Vec<String>,
    stopped: Vec<String>,
    loaded: Vec<String>,
    active: usize,
    peak: usize,
    release: bool,
    inspected: HashMap<String, UnitState>,
    write_answer: Option<Looked>,
    looks_dir: PathBuf,
}

#[derive(Clone, Default)]
struct ControlledUnits {
    state: Arc<(Mutex<ControlledState>, Condvar)>,
}

impl ControlledUnits {
    fn new(looks_dir: PathBuf, answer: Looked) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(ControlledState {
                    looks_dir,
                    write_answer: Some(answer),
                    ..Default::default()
                }),
                Condvar::new(),
            )),
        }
    }

    fn release_all(&self) {
        let mut s = self.state.0.lock().unwrap();
        s.release = true;
        self.state.1.notify_all();
    }

    fn wait_started(&self, count: usize) -> Vec<String> {
        let mut s = self.state.0.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.started.len() < count && Instant::now() < deadline {
            let (next, _) = self
                .state
                .1
                .wait_timeout(s, Duration::from_millis(20))
                .unwrap();
            s = next;
        }
        assert!(s.started.len() >= count, "only {} started", s.started.len());
        s.started.clone()
    }
}

impl Units for ControlledUnits {
    fn run(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        let mut s = self.state.0.lock().unwrap();
        s.started.push(id.to_owned());
        s.loaded.push(id.to_owned());
        s.active += 1;
        s.peak = s.peak.max(s.active);
        self.state.1.notify_all();
        while !s.release && !work.cancelled() && Instant::now() < until {
            let (next, _) = self
                .state
                .1
                .wait_timeout(s, Duration::from_millis(15))
                .unwrap();
            s = next;
        }
        s.active = s.active.saturating_sub(1);
        self.state.1.notify_all();
        if work.draining() {
            return Err("producer is draining for restart".into());
        }
        if work.abandoned() {
            return Err("its work was abandoned".into());
        }
        if let Some(ans) = s.write_answer.clone() {
            let path = s.looks_dir.join(id).join(ANSWER);
            fs::write(path, serde_json::to_vec(&ans).unwrap()).unwrap();
        }
        Ok(Ended::Exited(0))
    }

    fn wait(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        let mut s = self.state.0.lock().unwrap();
        s.waited.push(id.to_owned());
        self.state.1.notify_all();
        while !s.release && !work.cancelled() && Instant::now() < until {
            let (next, _) = self
                .state
                .1
                .wait_timeout(s, Duration::from_millis(15))
                .unwrap();
            s = next;
        }
        if work.draining() {
            return Err("producer is draining for restart".into());
        }
        if work.abandoned() {
            return Err("its work was abandoned".into());
        }
        if let Some(ans) = s.write_answer.clone() {
            let path = s.looks_dir.join(id).join(ANSWER);
            if path.exists() {
                fs::write(path, serde_json::to_vec(&ans).unwrap()).unwrap();
            }
        }
        if let Some(UnitState::Finished(ended)) = s.inspected.get(id).cloned() {
            return Ok(ended);
        }
        Ok(Ended::Exited(0))
    }

    fn inspect(&self, id: &str) -> Result<UnitState, String> {
        let s = self.state.0.lock().unwrap();
        if let Some(st) = s.inspected.get(id) {
            return Ok(st.clone());
        }
        if s.loaded.iter().any(|l| l == id) {
            return Ok(UnitState::Running);
        }
        Ok(UnitState::Finished(Ended::Broke("unit not loaded".into())))
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        let mut s = self.state.0.lock().unwrap();
        s.stopped.push(id.to_owned());
        s.loaded.retain(|l| l != id);
        self.state.1.notify_all();
        Ok(())
    }

    fn loaded(&self) -> Result<Vec<String>, String> {
        Ok(self.state.0.lock().unwrap().loaded.clone())
    }
}

fn sample_looked(session: &str) -> Looked {
    Looked {
        engine: "claude".into(),
        verdict: Judgment::Pass,
        why: "Looks sound.".into(),
        session: session.into(),
        model: "a-model".into(),
    }
}

#[test]
fn paused_repo_and_below_review_layer_are_refused_before_generation_or_look() {
    let r = rig();
    let cfg = config(r.dir.path());
    cfg.settings
        .command(&["pause".into(), REPO.into()], "test")
        .unwrap();
    let p = r.producer();
    let err = ask(r.dir.path(), &p, &judge_request(&r.w, vec![Trigger::Asked])).unwrap_err();
    assert!(
        err.contains("not admitted") || err.contains("paused"),
        "{err}"
    );
    assert!(r.asked().ran.is_empty());
    assert!(r.w.posted().is_empty());
    assert!(
        !r.dir.path().join("state/generations").exists(),
        "paused repo must not burn a generation"
    );

    // Re-allow repo, then drop pipeline below review -> also refused fail-closed.
    cfg.settings
        .command(&["allow".into(), REPO.into()], "test")
        .unwrap();
    burrow_settings::pipeline::seed(
        &cfg.settings.pipeline,
        burrow_settings::pipeline::Level::Proofs,
    )
    .unwrap();
    let err = ask(r.dir.path(), &p, &judge_request(&r.w, vec![Trigger::Asked])).unwrap_err();
    assert!(err.contains("not admitted"), "{err}");
    assert!(r.asked().ran.is_empty());
}

#[test]
fn usage_holds_block_judge_looks_for_held_engine_and_global_pause() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    fs::create_dir_all(&jobs_dir).unwrap();
    let future = admission::now_secs() + 3600;

    // Engine-specific hold blocks that engine only.
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "holds": {
                "claude": {
                    "owner": false,
                    "until": future,
                    "job": "j1",
                    "at": admission::now_secs() - 10
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        admission::usage_admitted(Some(&jobs_dir), None, "claude", admission::now_secs()).is_err()
    );
    assert!(
        admission::usage_admitted(Some(&jobs_dir), None, "antigravity", admission::now_secs())
            .is_ok()
    );

    // Global owner pause (`*`) blocks every engine.
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "holds": {
                "*": {
                    "owner": true,
                    "until": future,
                    "job": "owner",
                    "at": admission::now_secs() - 10
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        admission::usage_admitted(Some(&jobs_dir), None, "antigravity", admission::now_secs())
            .is_err()
    );
}

#[test]
fn pause_vacates_running_judge_look_unit_immediately() {
    let r = rig();
    let cfg = config(r.dir.path());
    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-vacate"));
    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let looks = Looks::new(
        cfg.clone(),
        read(&r.w),
        BTreeMap::from([("claude".into(), Box::new(units.clone()) as Box<dyn Units>)]),
        Box::new(Builds::new(cfg.clone())),
        dial,
    )
    .unwrap();
    let p = Arc::new(
        Producer::new(
            cfg.clone(),
            read(&r.w),
            github(&r.w),
            Box::new(looks),
            Signer::for_tests(PRODUCER, SECRET),
            seal(),
        )
        .unwrap(),
    );

    let req = judge_request(&r.w, vec![Trigger::Asked]);
    let p_bg = Arc::clone(&p);
    let handle = thread::spawn(move || {
        let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
        p_bg.handle(req, &work)
    });

    let started = units.wait_started(1);
    assert_eq!(started.len(), 1);
    assert_eq!(units.loaded().unwrap().len(), 1);

    // Pause the repo while the look unit is active: vacate watcher must stop it.
    cfg.settings
        .command(&["pause".into(), REPO.into()], "test")
        .unwrap();

    let err = handle.join().unwrap().unwrap_err();
    assert!(err.contains("paused"), "{err}");
    assert!(
        units.loaded().unwrap().is_empty(),
        "zero judge look units may stay active after pause vacate"
    );
    assert!(units.state.0.lock().unwrap().stopped.contains(&started[0]));
    assert!(r.w.posted().is_empty());
}

#[test]
fn concurrent_judge_looks_respect_parallel_and_proj_slot_caps() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let slot1 = File::create(slots_dir.join("1")).unwrap();
    let _slot2 = File::create(slots_dir.join("2")).unwrap();

    // Hold slot 1 as an active proj turn -> only 1 of max_jobs=2 slots free!
    flock(&slot1, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 1);

    let cfg = config(dir.path());
    let gate = Arc::new(admission::SlotGate::new(2, 2, Some(jobs_dir)));
    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let until = Instant::now() + Duration::from_secs(5);

    // First look acquires the one remaining slot.
    let lease1 = gate
        .acquire(REPO, &cfg.settings, None, None, "claude", &work, until)
        .unwrap();

    // Second look blocks because proj holds slot 1 and judge holds slot 2.
    let acquired2 = Arc::new(AtomicUsize::new(0));
    let (g2, s2, w2, a2) = (
        Arc::clone(&gate),
        cfg.settings.clone(),
        work.clone(),
        Arc::clone(&acquired2),
    );
    let t2 = thread::spawn(move || {
        let _l = g2
            .acquire(
                REPO,
                &s2,
                None,
                None,
                "claude",
                &w2,
                Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        a2.fetch_add(1, Ordering::SeqCst);
    });
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        acquired2.load(Ordering::SeqCst),
        0,
        "second look must wait while proj + judge occupy max_jobs"
    );

    // Releasing the first look frees a slot so the second look proceeds.
    drop(lease1);
    t2.join().unwrap();
    assert_eq!(acquired2.load(Ordering::SeqCst), 1);
    drop(slot1);
}

#[test]
fn judge_producer_restart_readopts_live_look_and_joins_redelivery_with_zero_duplicates() {
    let r = rig();
    let cfg = config(r.dir.path());
    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-readopt-1"));
    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let make_producer = |u: ControlledUnits| {
        let looks = Looks::new(
            cfg.clone(),
            read(&r.w),
            BTreeMap::from([("claude".into(), Box::new(u) as Box<dyn Units>)]),
            Box::new(Builds::new(cfg.clone())),
            dial.clone(),
        )
        .unwrap();
        Arc::new(
            Producer::new(
                cfg.clone(),
                read(&r.w),
                github(&r.w),
                Box::new(looks),
                Signer::for_tests(PRODUCER, SECRET),
                seal(),
            )
            .unwrap(),
        )
    };

    let p1 = make_producer(units.clone());
    let req = judge_request(&r.w, vec![Trigger::Asked]);
    let draining = Arc::new(AtomicBool::new(false));
    let work1 = Work::with_flags(Arc::new(AtomicBool::new(false)), draining.clone());
    let req1 = req.clone();
    let t1 = thread::spawn(move || p1.handle(req1, &work1));

    let started = units.wait_started(1);
    let original_look_id = started[0].clone();
    // Simulate deploy restart: producer drains without stopping look unit.
    draining.store(true, Ordering::SeqCst);
    let err = t1.join().unwrap().unwrap_err();
    assert!(err.contains("draining"), "{err}");
    assert!(units.state.0.lock().unwrap().stopped.is_empty());
    assert!(cfg.look(&original_look_id).is_dir());

    // Restarted producer reconciles and re-adopts the surviving look unit.
    let p2 = make_producer(units.clone());
    assert_eq!(p2.reconcile().unwrap(), 0);
    assert_eq!(p2.adopted_len(), 1);
    assert!(units.state.0.lock().unwrap().stopped.is_empty());
    // Egress gate was re-opened for the running look.
    assert!(cfg.look(&original_look_id).join(crate::look::GATE).exists());

    // Release the surviving look and re-deliver the identical flow request.
    units.release_all();
    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let resp = p2.handle(req, &work2).unwrap();
    assert_eq!(resp.by.session.as_deref(), Some("judge-readopt-1"));
    assert_eq!(
        units.state.0.lock().unwrap().started,
        vec![original_look_id.clone()],
        "must start zero duplicate look units"
    );
    assert_eq!(
        units.state.0.lock().unwrap().waited,
        vec![original_look_id.clone()]
    );
    assert_eq!(r.w.posted().len(), 1);
    assert!(
        r.w.posted()[0].contains(r#""generation":1"#),
        "re-adopted judgment keeps original generation 1: {}",
        r.w.posted()[0]
    );
    assert_eq!(r.w.completed().len(), 1);
    assert_eq!(r.w.completed()[0].0, "success");
}

#[test]
fn judge_bench_wires_heavy_slot_command() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    cfg.heavy = Some(vec!["/nix/store/fake-heavy/bin/heavy".into(), "--".into()]);
    assert_eq!(
        cfg.bench().heavy,
        Some(
            &[
                "/nix/store/fake-heavy/bin/heavy".to_owned(),
                "--".to_owned()
            ][..]
        )
    );
}
