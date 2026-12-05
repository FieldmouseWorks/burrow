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
    stop_attempts: usize,
    stop_failures_left: usize,
    loaded: Vec<String>,
    active: usize,
    peak: usize,
    release: bool,
    inspected: HashMap<String, UnitState>,
    write_answer: Option<Looked>,
    looks_dir: PathBuf,
    started_specs: Vec<String>,
    run_exit: Option<u8>,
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
        if let Ok(raw) = fs::read_to_string(s.looks_dir.join(id).join("spec.json")) {
            s.started_specs.push(raw);
        }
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
        Ok(Ended::Exited(s.run_exit.unwrap_or(0)))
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
        Ok(Ended::Exited(s.run_exit.unwrap_or(0)))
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
        s.stop_attempts += 1;
        if s.stop_failures_left > 0 {
            s.stop_failures_left -= 1;
            self.state.1.notify_all();
            return Err(format!("transient systemctl stop failure for {id}"));
        }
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
            "version": 2,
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
            "version": 2,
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

#[test]
fn rejected_resumed_build_stops_adopted_unit_instead_of_leaving_it_unwatched() {
    let r = rig();
    let jobs_dir = r.dir.path().join("jobs");
    fs::create_dir_all(&jobs_dir).unwrap();
    let mut cfg = config(r.dir.path());
    cfg.usage_holds = Some(jobs_dir.clone());
    // Configure a runnable check so a `NoCi` request enters the build phase.
    let flow_path = cfg.flow.join("acme/widget.json");
    let mut flow_json: serde_json::Value =
        serde_json::from_slice(&fs::read(&flow_path).unwrap()).unwrap();
    flow_json["settings"]["proofs"] = json!({"gate": {"Run": ["true"]}});
    fs::write(&flow_path, flow_json.to_string()).unwrap();

    let look_units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-b1"));
    let build_units = ControlledUnits {
        state: Arc::new((
            Mutex::new(ControlledState {
                looks_dir: cfg.state.join("runs"),
                write_answer: None,
                ..Default::default()
            }),
            Condvar::new(),
        )),
    };
    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let make_producer = |lu: ControlledUnits, bu: ControlledUnits| {
        let looks = Looks::new(
            cfg.clone(),
            read(&r.w),
            BTreeMap::from([("claude".into(), Box::new(lu) as Box<dyn Units>)]),
            Box::new(bu),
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

    let p1 = make_producer(look_units.clone(), build_units.clone());
    let req = judge_request(&r.w, vec![Trigger::NoCi]);
    let draining = Arc::new(AtomicBool::new(false));
    let work1 = Work::with_flags(Arc::new(AtomicBool::new(false)), draining.clone());
    let req1 = req.clone();
    let t1 = thread::spawn(move || p1.handle(req1, &work1));

    let started = build_units.wait_started(1);
    let original_build_id = started[0].clone();
    // Drain producer 1 mid-build: build unit survives for re-adoption.
    draining.store(true, Ordering::SeqCst);
    let err = t1.join().unwrap().unwrap_err();
    assert!(err.contains("draining"), "{err}");
    assert!(build_units.state.0.lock().unwrap().stopped.is_empty());

    // Restarted producer re-adopts the live build unit.
    let p2 = make_producer(look_units.clone(), build_units.clone());
    assert_eq!(p2.reconcile().unwrap(), 0);
    assert_eq!(p2.adopted_len(), 1);
    assert_eq!(
        build_units.loaded().unwrap(),
        vec![original_build_id.clone()]
    );

    // A usage hold arrives before redelivery so `refuses()` rejects the join.
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": {
                    "owner": false,
                    "until": admission::now_secs() + 3600,
                    "said": "usage cap",
                    "job": "j1",
                    "at": admission::now_secs() - 5
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let err = p2.handle(req, &work2).unwrap_err();
    assert!(err.contains("usage limit"), "{err}");
    // The rejected resumed build unit must be stopped and cleaned up, never
    // left running unwatched after its inflight record is removed.
    assert!(
        build_units.loaded().unwrap().is_empty(),
        "rejected resumed build unit stayed active"
    );
    assert!(
        build_units
            .state
            .0
            .lock()
            .unwrap()
            .stopped
            .contains(&original_build_id)
    );
    assert!(!cfg.state.join("runs").join(&original_build_id).exists());
}

#[test]
fn legacy_usage_json_updates_merge_into_stale_v2_hold_store() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    fs::create_dir_all(&jobs_dir).unwrap();
    let now = admission::now_secs();
    let future = now + 3600;

    // Valid empty v2 store while a retained pre-change turn wrote an active
    // refusal into legacy `.usage.json`.
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({"version": 2, "holds": {}}).to_string(),
    )
    .unwrap();
    fs::write(
        jobs_dir.join(".usage.json"),
        json!({
            "until": future,
            "said": "rate limit",
            "job": "j-legacy",
            "at": now - 5,
            "back": null,
            "told": 0,
            "last": null
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        admission::usage_admitted(Some(&jobs_dir), None, "claude", now).is_err(),
        "diverged legacy hold in .usage.json must block claude"
    );
    assert!(
        admission::usage_admitted(Some(&jobs_dir), None, "antigravity", now).is_ok(),
        "claude-only legacy hold must not block other engines"
    );

    // Valid v2 store holding an earlier released claude record while legacy
    // `.usage.json` records a newer active refusal after release.
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": {
                    "owner": false,
                    "until": now + 100,
                    "said": "old limit",
                    "job": "j-old",
                    "at": now - 300,
                    "back": now - 60,
                    "told": 0,
                    "last": null
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        admission::usage_admitted(Some(&jobs_dir), None, "claude", now).is_err(),
        "newer post-release legacy refusal must supersede released v2 record"
    );

    // Valid empty v2 store while legacy `.usage.json` carries a global owner
    // pause via `.usage-owner-<hex>` sidecar metadata.
    let mirror = ".usage-owner-abcdef0123456789";
    let owner_payload = json!({
        "until": future,
        "said": "owner pause",
        "job": "owner",
        "at": now - 10,
        "back": null,
        "told": 0,
        "last": future - 1
    });
    fs::write(jobs_dir.join(mirror), owner_payload.to_string()).unwrap();
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({"version": 2, "holds": {}}).to_string(),
    )
    .unwrap();
    fs::write(
        jobs_dir.join(".usage.json"),
        json!({
            "until": future,
            "said": "owner pause",
            "job": mirror,
            "at": now - 10,
            "back": null,
            "told": 0,
            "last": future - 1
        })
        .to_string(),
    )
    .unwrap();
    assert!(admission::usage_admitted(Some(&jobs_dir), None, "claude", now).is_err());
    assert!(admission::usage_admitted(Some(&jobs_dir), None, "antigravity", now).is_err());
}

#[test]
fn slot_gate_holds_exclusive_flock_on_proj_slot_file() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let slot1 = File::create(slots_dir.join("1")).unwrap();
    let _slot2 = File::create(slots_dir.join("2")).unwrap();

    // Proj holds slot 1 exclusively.
    flock(&slot1, FlockOperation::NonBlockingLockExclusive).unwrap();

    let cfg = config(dir.path());
    let gate = Arc::new(admission::SlotGate::new(2, 2, Some(jobs_dir.clone())));
    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let lease = gate
        .acquire(
            REPO,
            &cfg.settings,
            None,
            None,
            "claude",
            &work,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();

    // Judge's lease must hold an actual exclusive flock on slot 2 so a racing
    // `proj` turn cannot acquire slot 2 and oversubscribe `max_jobs = 2`.
    let proj_probe = File::create(slots_dir.join("2")).unwrap();
    assert!(
        proj_probe.try_lock().is_err(),
        "proj must see slot 2 locked while judge holds its lease"
    );
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 2);

    // Dropping the judge lease unlocks slot 2 immediately.
    drop(lease);
    proj_probe
        .try_lock()
        .expect("slot 2 must be free after judge lease drops");
    let _ = proj_probe.unlock();
    drop(slot1);
}

#[test]
fn slot_gate_and_proj_concurrent_race_never_exceeds_max_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let _slot1 = File::create(slots_dir.join("1")).unwrap();
    let _slot2 = File::create(slots_dir.join("2")).unwrap();

    let cfg = config(dir.path());
    let gate = Arc::new(admission::SlotGate::new(2, 2, Some(jobs_dir)));
    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let bump = |active: &AtomicUsize, peak: &AtomicUsize| {
        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
    };
    let mut handles = Vec::new();
    for _ in 0..3 {
        let (g, s, w, a, p) = (
            Arc::clone(&gate),
            cfg.settings.clone(),
            work.clone(),
            Arc::clone(&active),
            Arc::clone(&peak),
        );
        handles.push(thread::spawn(move || {
            for _ in 0..4 {
                let lease = g
                    .acquire(
                        REPO,
                        &s,
                        None,
                        None,
                        "claude",
                        &w,
                        Instant::now() + Duration::from_secs(5),
                    )
                    .unwrap();
                bump(&a, &p);
                thread::sleep(Duration::from_millis(10));
                a.fetch_sub(1, Ordering::SeqCst);
                drop(lease);
            }
        }));
    }
    for _ in 0..3 {
        let (sd, a, p) = (slots_dir.clone(), Arc::clone(&active), Arc::clone(&peak));
        handles.push(thread::spawn(move || {
            for _ in 0..4 {
                let held = loop {
                    let mut got = None;
                    for i in 1..=2 {
                        let f = File::create(sd.join(i.to_string())).unwrap();
                        if f.try_lock().is_ok() {
                            got = Some(f);
                            break;
                        }
                    }
                    if let Some(f) = got {
                        break f;
                    }
                    thread::sleep(Duration::from_millis(5));
                };
                bump(&a, &p);
                thread::sleep(Duration::from_millis(10));
                a.fetch_sub(1, Ordering::SeqCst);
                let _ = held.unlock();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "combined proj + judge concurrency exceeded max_jobs=2 (peak={})",
        peak.load(Ordering::SeqCst)
    );
}

#[test]
fn corrupt_unreadable_or_unsupported_usage_hold_store_fails_closed() {
    let now = admission::now_secs();

    // Malformed JSON in `.usage-holds.json` fails closed.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(".usage-holds.json"), "{not-json").unwrap();
    let err = admission::usage_admitted(Some(dir.path()), None, "claude", now).unwrap_err();
    assert!(err.contains("cannot parse"), "{err}");

    // Unsupported schema version in `.usage-holds.json` fails closed.
    fs::write(
        dir.path().join(".usage-holds.json"),
        json!({"version": 99, "holds": {}}).to_string(),
    )
    .unwrap();
    let err = admission::usage_admitted(Some(dir.path()), None, "claude", now).unwrap_err();
    assert!(err.contains("unsupported"), "{err}");

    // Unreadable `.usage-holds.json` (directory -> EISDIR) fails closed.
    fs::remove_file(dir.path().join(".usage-holds.json")).unwrap();
    fs::create_dir(dir.path().join(".usage-holds.json")).unwrap();
    let err = admission::usage_admitted(Some(dir.path()), None, "claude", now).unwrap_err();
    assert!(err.contains("cannot read"), "{err}");

    // Malformed legacy `.usage.json` (even beside a valid empty v2 store) fails closed.
    let dir2 = tempfile::tempdir().unwrap();
    fs::write(
        dir2.path().join(".usage-holds.json"),
        json!({"version": 2, "holds": {}}).to_string(),
    )
    .unwrap();
    fs::write(dir2.path().join(".usage.json"), "{broken").unwrap();
    let err = admission::usage_admitted(Some(dir2.path()), None, "claude", now).unwrap_err();
    assert!(err.contains("cannot parse"), "{err}");
}

#[test]
fn slot_gate_fails_closed_when_configured_proj_slot_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let slot1 = File::create(slots_dir.join("1")).unwrap();
    // Deliberately omit `.slots/2` under max_jobs=2.

    // Hold `.slots/1` as an active proj turn: with `.slots/2` missing,
    // SlotGate must fail closed instead of admitting an unbacked lease that
    // could race with `proj` recreating and locking `.slots/2`.
    flock(&slot1, FlockOperation::NonBlockingLockExclusive).unwrap();
    let cfg = config(dir.path());
    let gate = Arc::new(admission::SlotGate::new(2, 2, Some(jobs_dir.clone())));
    assert!(
        gate.try_reserve_adopted().is_none(),
        "must fail closed when the only remaining configured proj slot file is missing"
    );

    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let err = gate
        .acquire(
            REPO,
            &cfg.settings,
            None,
            None,
            "claude",
            &work,
            Instant::now() + Duration::from_millis(250),
        )
        .err()
        .expect("acquire must fail closed while `.slots/2` is absent and `.slots/1` is busy");
    assert!(err.contains("timed out"), "{err}");

    // Even with `.slots/1` free, only `.slots/1` can be backed; a second look
    // must still fail closed until `.slots/2` exists.
    flock(&slot1, FlockOperation::Unlock).unwrap();
    drop(slot1);
    let lease1 = gate
        .try_reserve_adopted()
        .expect("free `.slots/1` can be backed");
    assert!(
        gate.try_reserve_adopted().is_none(),
        "second look must fail closed while `.slots/2` is still missing"
    );

    // Once `.slots/2` exists, the second look acquires a real flock on it.
    let _slot2 = File::create(slots_dir.join("2")).unwrap();
    let lease2 = gate
        .acquire(
            REPO,
            &cfg.settings,
            None,
            None,
            "claude",
            &work,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 2);
    drop(lease2);
    drop(lease1);
}

#[test]
fn resumed_build_with_changed_recipe_stops_old_unit_and_runs_new_recipe() {
    let r = rig();
    let cfg = config(r.dir.path());
    let flow_path = cfg.flow.join("acme/widget.json");
    let set_recipe = |cmd: &str| {
        let mut flow_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&flow_path).unwrap()).unwrap();
        flow_json["settings"]["proofs"] = json!({"gate": {"Run": ["bash", "-c", cmd]}});
        fs::write(&flow_path, flow_json.to_string()).unwrap();
    };
    set_recipe("old-recipe");

    let look_units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-new-1"));
    look_units.release_all();
    let build_units = ControlledUnits {
        state: Arc::new((
            Mutex::new(ControlledState {
                looks_dir: cfg.state.join("runs"),
                write_answer: None,
                ..Default::default()
            }),
            Condvar::new(),
        )),
    };
    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let make_producer = |lu: ControlledUnits, bu: ControlledUnits| {
        let looks = Looks::new(
            cfg.clone(),
            read(&r.w),
            BTreeMap::from([("claude".into(), Box::new(lu) as Box<dyn Units>)]),
            Box::new(bu),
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

    let p1 = make_producer(look_units.clone(), build_units.clone());
    let req = judge_request(&r.w, vec![Trigger::NoCi]);
    let draining = Arc::new(AtomicBool::new(false));
    let work1 = Work::with_flags(Arc::new(AtomicBool::new(false)), draining.clone());
    let req1 = req.clone();
    let t1 = thread::spawn(move || p1.handle(req1, &work1));

    let started = build_units.wait_started(1);
    let old_build_id = started[0].clone();
    draining.store(true, Ordering::SeqCst);
    assert!(t1.join().unwrap().unwrap_err().contains("draining"));

    // Old build unit finished with exit 0 (pass) while the producer restarted.
    build_units
        .state
        .0
        .lock()
        .unwrap()
        .inspected
        .insert(old_build_id.clone(), UnitState::Finished(Ended::Exited(0)));
    let p2 = make_producer(look_units.clone(), build_units.clone());
    assert_eq!(p2.reconcile().unwrap(), 0);
    assert_eq!(p2.adopted_len(), 1);

    // Flow recipe changes before replay; the new recipe fails (exit 1), proving
    // the old build's exit 0 is NOT accepted as a pass for the new recipe.
    set_recipe("new-recipe");
    {
        let mut s = build_units.state.0.lock().unwrap();
        s.run_exit = Some(1);
        s.release = true;
    }

    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let err = p2.handle(req, &work2).unwrap_err();
    assert!(
        err.contains("none of whose checks passed"),
        "look pass must be refused because new recipe failed: {err}"
    );
    let s = build_units.state.0.lock().unwrap();
    assert!(
        s.waited.is_empty(),
        "must not join stale build: {:?}",
        s.waited
    );
    assert_eq!(
        s.started.len(),
        2,
        "must launch a fresh build for new recipe"
    );
    assert_ne!(s.started[1], old_build_id);
    assert!(s.started_specs[0].contains("old-recipe"));
    assert!(s.started_specs[1].contains("new-recipe"));
    assert_eq!(s.stopped, vec![old_build_id.clone(), s.started[1].clone()]);
    assert!(s.loaded.is_empty());
}

#[allow(clippy::too_many_arguments)]
fn seed_inflight_look(
    cfg: &crate::Config,
    records: &burrow_producer::records::Records,
    inflight: &crate::inflight::InflightStore,
    units: &ControlledUnits,
    pr_num: u64,
    look_id: &str,
    head: &str,
    against: &str,
    req_key: String,
) -> (String, String) {
    use crate::inflight::{Inflight, InflightPhase};
    use crate::look::{SPEC, Spec};
    use burrow_producer::records::Target;
    use burrow_producer::sign::Judgment as Kept;
    use conary_github::flow::Revision;

    let rec = records
        .begin::<Kept>(Target {
            repo: REPO.into(),
            head: head.into(),
            check: crate::producer::CHECK.into(),
        })
        .unwrap();
    let look_dir = cfg.look(look_id);
    fs::create_dir_all(&look_dir).unwrap();
    let spec = Spec {
        engine: "claude".into(),
        repo: REPO.into(),
        prompt: "Judge".into(),
        model: "a-model".into(),
        effort: Some("high".into()),
    };
    fs::write(look_dir.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
    fs::write(look_dir.join(ANSWER), b"").unwrap();
    inflight
        .write(&Inflight {
            id: rec.id().to_owned(),
            key: req_key,
            record_id: rec.id().to_owned(),
            repo: REPO.into(),
            pr: pr_num,
            revision: Revision {
                head: head.into(),
                base: "main".into(),
                description: against.into(),
            },
            tree: super::TREE.into(),
            generation: 1,
            offer_engine: "claude".into(),
            offer_models: burrow_producer::jobs::offered(&cfg.settings, &cfg.role)
                .unwrap()
                .models,
            phase: InflightPhase::Looking {
                look_id: look_id.into(),
                engine: "claude".into(),
                spec,
                built: Vec::new(),
            },
        })
        .unwrap();
    units.state.0.lock().unwrap().loaded.push(look_id.into());
    (rec.id().to_owned(), look_id.to_owned())
}

#[test]
fn restarting_with_lowered_parallel_adopts_up_to_cap_and_stops_excess_looks() {
    use crate::inflight::{InflightStore, request_key};
    use burrow_producer::records::Records;

    let r = rig();
    let jobs_dir = r.dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let _s1 = File::create(slots_dir.join("1")).unwrap();
    let _s2 = File::create(slots_dir.join("2")).unwrap();

    let mut cfg = config(r.dir.path());
    cfg.usage_holds = Some(jobs_dir.clone());
    cfg.parallel = 1;
    cfg.max_jobs = Some(2);

    let req = judge_request(&r.w, vec![Trigger::Asked]);
    let req_key = request_key(&req).unwrap();
    let records = Records::open(&cfg.state.join("records")).unwrap();
    let inflight = InflightStore::open(&cfg.state.join("inflight")).unwrap();
    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-cap-1"));
    let head = r.w.with(|p| p.head.clone());
    let against = r.w.against();

    let mut seeded = [
        seed_inflight_look(
            &cfg, &records, &inflight, &units, 5, "aaaa1111", &head, &against, req_key,
        ),
        seed_inflight_look(
            &cfg,
            &records,
            &inflight,
            &units,
            6,
            "bbbb2222",
            &head,
            &against,
            "other-pr-key".into(),
        ),
    ];
    seeded.sort_by(|a, b| a.0.cmp(&b.0));
    let (kept_id, kept_look) = seeded[0].clone();
    let (dropped_id, dropped_look) = seeded[1].clone();

    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let looks = Looks::new(
        cfg.clone(),
        read(&r.w),
        BTreeMap::from([("claude".into(), Box::new(units.clone()) as Box<dyn Units>)]),
        Box::new(Builds::new(cfg.clone())),
        dial,
    )
    .unwrap();
    let p = Producer::new(
        cfg.clone(),
        read(&r.w),
        github(&r.w),
        Box::new(looks),
        Signer::for_tests(PRODUCER, SECRET),
        seal(),
    )
    .unwrap();

    // Reconcile under parallel=1: keeps only the lowest-id look, withdraws the
    // excess look's uncommitted record (1 finished), stops its unit, and
    // cleans up its state.
    assert_eq!(p.reconcile().unwrap(), 1);
    assert_eq!(p.adopted_len(), 1);
    assert_eq!(units.loaded().unwrap(), vec![kept_look.clone()]);
    assert!(
        units
            .state
            .0
            .lock()
            .unwrap()
            .stopped
            .contains(&dropped_look)
    );
    assert!(cfg.look(&kept_look).is_dir());
    assert!(!cfg.look(&dropped_look).exists());
    assert!(
        cfg.state
            .join("inflight")
            .join(format!("{kept_id}.json"))
            .exists()
    );
    assert!(
        !cfg.state
            .join("inflight")
            .join(format!("{dropped_id}.json"))
            .exists()
    );
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 1);
}

#[test]
fn overflow_proj_slot_above_lowered_max_jobs_counts_toward_cap() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let _slot1 = File::create(slots_dir.join("1")).unwrap();
    let slot2 = File::create(slots_dir.join("2")).unwrap();
    let slot4 = File::create(slots_dir.join("4")).unwrap();

    // Lowered max_jobs=2 while an older proj turn still holds `.slots/4` AND a
    // second proj turn holds `.slots/2`: even though `.slots/1` is free, total
    // active slots already reach max_jobs=2 so admission must be refused and
    // `.slots/1` must not remain locked.
    flock(&slot2, FlockOperation::NonBlockingLockExclusive).unwrap();
    flock(&slot4, FlockOperation::NonBlockingLockExclusive).unwrap();
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 2);

    let cfg = config(dir.path());
    let gate = Arc::new(admission::SlotGate::new(2, 2, Some(jobs_dir.clone())));
    assert!(
        gate.try_reserve_adopted().is_none(),
        "must refuse when in-range slot 2 + overflow slot 4 already fill max_jobs=2"
    );
    assert_eq!(
        admission::count_proj_busy_slots(&jobs_dir, 2),
        2,
        "rejected candidate lock on slot 1 must be released immediately"
    );

    // Release slot 2 so only overflow `.slots/4` is held: SlotGate may admit
    // at most 1 look until `.slots/4` finishes.
    flock(&slot2, FlockOperation::Unlock).unwrap();
    drop(slot2);
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 1);

    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let lease1 = gate
        .acquire(
            REPO,
            &cfg.settings,
            None,
            None,
            "claude",
            &work,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 2), 2);
    assert!(
        gate.try_reserve_adopted().is_none(),
        "must not adopt a second look while look 1 + overflow slot 4 occupy max_jobs=2"
    );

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
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        acquired2.load(Ordering::SeqCst),
        0,
        "second look must wait while overflow slot 4 is still held"
    );

    // Releasing `.slots/4` frees capacity so the second look proceeds.
    flock(&slot4, FlockOperation::Unlock).unwrap();
    drop(slot4);
    t2.join().unwrap();
    assert_eq!(acquired2.load(Ordering::SeqCst), 1);
    drop(lease1);
}

#[test]
fn vacate_watcher_retries_transient_stop_failure_until_confirmed_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path());
    let watcher = admission::VacateWatcher::start(cfg.settings.clone());

    let cancel = Arc::new(AtomicBool::new(false));
    let vacated = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let allow_stop = Arc::new(AtomicBool::new(false));

    let a = Arc::clone(&attempts);
    let allow = Arc::clone(&allow_stop);
    watcher.register(
        "look:transient".into(),
        REPO.into(),
        Arc::clone(&cancel),
        Arc::clone(&vacated),
        Arc::new(move || {
            a.fetch_add(1, Ordering::SeqCst);
            if !allow.load(Ordering::SeqCst) {
                return Err("transient systemctl stop failure".into());
            }
            Ok(())
        }),
    );

    cfg.settings
        .command(&["pause".into(), REPO.into()], "test")
        .unwrap();

    // Wait for at least two failed stop attempts; unit must remain tracked
    // with neither `vacated` nor `cancel` set while stop is still failing.
    let deadline = Instant::now() + Duration::from_secs(5);
    while attempts.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "watcher must retry failed stop"
    );
    assert!(
        watcher.is_tracked("look:transient"),
        "unit must remain tracked in VacateWatcher while stop fails"
    );
    assert!(
        !vacated.load(Ordering::SeqCst),
        "vacated must stay false until stop succeeds"
    );
    assert!(
        !cancel.load(Ordering::SeqCst),
        "cancel must stay false until stop succeeds"
    );

    // Allow the next retry to succeed: watcher must set vacated + cancel and
    // drop the registration.
    allow_stop.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(5);
    while watcher.is_tracked("look:transient") && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!watcher.is_tracked("look:transient"));
    assert!(vacated.load(Ordering::SeqCst));
    assert!(cancel.load(Ordering::SeqCst));
}

#[test]
fn pause_vacate_retries_transient_stop_failure_before_releasing_look() {
    let r = rig();
    let cfg = config(r.dir.path());
    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-retry-stop"));
    units.state.0.lock().unwrap().stop_failures_left = 2;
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

    // Pause while the first two stop calls fail transiently: watcher must keep
    // retrying until the 3rd attempt succeeds, only then releasing the look.
    cfg.settings
        .command(&["pause".into(), REPO.into()], "test")
        .unwrap();

    let err = handle.join().unwrap().unwrap_err();
    assert!(err.contains("paused"), "{err}");
    let s = units.state.0.lock().unwrap();
    assert!(
        s.stop_attempts >= 3,
        "expected >= 3 stop attempts (2 failures + success), got {}",
        s.stop_attempts
    );
    assert!(s.loaded.is_empty(), "look unit must be stopped on retry");
    assert!(s.stopped.contains(&started[0]));
    assert!(r.w.posted().is_empty());
}

#[test]
fn resumed_look_is_refused_and_stopped_when_engine_usage_hold_is_active() {
    let r = rig();
    let jobs_dir = r.dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let _slot1 = File::create(slots_dir.join("1")).unwrap();
    let mut cfg = config(r.dir.path());
    cfg.usage_holds = Some(jobs_dir.clone());

    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-held-1"));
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
    let look_id = started[0].clone();
    draining.store(true, Ordering::SeqCst);
    assert!(t1.join().unwrap().unwrap_err().contains("draining"));

    // Restarted producer re-adopts the surviving look while no hold is active.
    let p2 = make_producer(units.clone());
    assert_eq!(p2.reconcile().unwrap(), 0);
    assert_eq!(p2.adopted_len(), 1);
    assert_eq!(units.loaded().unwrap(), vec![look_id.clone()]);

    // Activate a usage hold for `claude` before flow redelivers the request.
    let future = admission::now_secs() + 600;
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": { "at": admission::now_secs(), "until": future, "said": "quota" }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Redelivery must refuse under the usage hold, stop the adopted look unit,
    // clean up its folder and inflight state, and post nothing.
    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let err = p2.handle(req, &work2).unwrap_err();
    assert!(err.contains("usage limit"), "{err}");
    let s = units.state.0.lock().unwrap();
    assert!(s.loaded.is_empty(), "held adopted look must be stopped");
    assert!(s.stopped.contains(&look_id));
    assert!(s.waited.is_empty(), "must not join held adopted look");
    drop(s);
    assert!(!cfg.look(&look_id).exists());
    let inflight_left: Vec<_> = fs::read_dir(cfg.state.join("inflight")).unwrap().collect();
    assert!(inflight_left.is_empty(), "inflight entry must be removed");
    assert!(r.w.posted().is_empty());
}

fn sample_kept_judgment(head: &str) -> burrow_producer::sign::Judgment {
    use conary_core::plugin::{Context, Executed, Identity, Provenance};
    use conary_github::flow::{Basis, Revision};
    burrow_producer::sign::Judgment {
        repo: REPO.into(),
        pr: 5,
        revision: Revision {
            head: head.into(),
            base: "main".into(),
            description: "desc".into(),
        },
        tree: super::TREE.into(),
        basis: Some(Basis {
            why: vec![Trigger::Asked],
            context: "d".repeat(64),
        }),
        generation: 1,
        verdict: Some(Judgment::Pass),
        reasons: "ok".into(),
        provenance: Some(Provenance {
            by: Identity {
                engine: "claude".into(),
                session: Some("sess-promoted".into()),
            },
            execution: Executed {
                model: Some("a-model".into()),
                effort: Some("high".into()),
                context: Context::Fresh,
            },
        }),
    }
}

#[test]
fn startup_reconcile_removes_uncommitted_head_claim_while_preserving_committed_claims() {
    use burrow_producer::records::{Records, Target};
    use burrow_producer::sign::Judgment as Kept;

    let r = rig();
    let cfg = config(r.dir.path());
    let records = Records::open(&cfg.state.join("records")).unwrap();
    let heads_dir = cfg.state.join("heads");
    fs::create_dir_all(&heads_dir).unwrap();

    // 1) Uncommitted claim (crash after claim() before commit()): must be
    //    removed at startup so PR #6 can be judged on the same head.
    let head_uncommitted = r.w.with(|p| p.head.clone());
    let uncommitted_rec = records
        .begin::<Kept>(Target {
            repo: REPO.into(),
            head: head_uncommitted.clone(),
            check: crate::producer::CHECK.into(),
        })
        .unwrap();
    let uncommitted_claim = heads_dir.join(format!("acme+widget+{head_uncommitted}"));
    fs::write(&uncommitted_claim, format!("5 {}", uncommitted_rec.id())).unwrap();

    // 2) Already-committed head ("5") with a second uncommitted gen-2 record:
    //    permanent claim must remain untouched.
    let head_committed = "b".repeat(40);
    let _gen2_uncommitted = records
        .begin::<Kept>(Target {
            repo: REPO.into(),
            head: head_committed.clone(),
            check: crate::producer::CHECK.into(),
        })
        .unwrap();
    let committed_claim = heads_dir.join(format!("acme+widget+{head_committed}"));
    fs::write(&committed_claim, "5").unwrap();

    // 3) Committed record whose provisional claim had not yet been promoted
    //    (crash between commit() and promote_claim()): must be promoted to "5".
    let head_promoted = "c".repeat(40);
    let mut committed_rec = records
        .begin::<Kept>(Target {
            repo: REPO.into(),
            head: head_promoted.clone(),
            check: crate::producer::CHECK.into(),
        })
        .unwrap();
    records
        .keep(&mut committed_rec, sample_kept_judgment(&head_promoted))
        .unwrap();
    records.commit(&mut committed_rec).unwrap();
    let promoted_claim = heads_dir.join(format!("acme+widget+{head_promoted}"));
    fs::write(&promoted_claim, format!("5 {}", committed_rec.id())).unwrap();

    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-pr6"));
    units.release_all();
    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let looks = Looks::new(
        cfg.clone(),
        read(&r.w),
        BTreeMap::from([("claude".into(), Box::new(units) as Box<dyn Units>)]),
        Box::new(Builds::new(cfg.clone())),
        dial,
    )
    .unwrap();
    let p = Producer::new(
        cfg.clone(),
        read(&r.w),
        github(&r.w),
        Box::new(looks),
        Signer::for_tests(PRODUCER, SECRET),
        seal(),
    )
    .unwrap();

    assert_eq!(p.reconcile().unwrap(), 3);
    assert!(
        !uncommitted_claim.exists(),
        "provisional claim for uncommitted record must be rolled back at startup"
    );
    assert_eq!(
        fs::read_to_string(&committed_claim).unwrap(),
        "5",
        "already-committed claim must stay intact"
    );
    assert_eq!(
        fs::read_to_string(&promoted_claim).unwrap(),
        "5",
        "provisional claim for committed record must be promoted to permanent"
    );

    // PR #6 sharing `head_uncommitted` is no longer blocked by #5's
    // uncommitted claim and can now judge and claim the head permanently.
    let mut pr6_req = judge_request(&r.w, vec![Trigger::Asked]);
    if let conary_core::plugin::Task::Judge { pr, .. } = &mut pr6_req.task {
        *pr = 6;
    }
    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let resp = p.handle(pr6_req, &work).unwrap();
    assert_eq!(resp.by.session.as_deref(), Some("judge-pr6"));
    assert_eq!(
        fs::read_to_string(&uncommitted_claim).unwrap(),
        "6",
        "PR #6's committed judgment must claim the head permanently"
    );

    // PR #6 sharing `head_committed` must still be refused by #5's committed claim.
    let mut pr6_committed = judge_request(&r.w, vec![Trigger::Asked]);
    if let conary_core::plugin::Task::Judge { pr, head, .. } = &mut pr6_committed.task {
        *pr = 6;
        *head = head_committed;
    }
    let err = p.handle(pr6_committed, &work).unwrap_err();
    assert!(
        err.contains("carries #5's judgment"),
        "PR #6 must still be blocked by committed claim: {err}"
    );
}

#[test]
fn startup_rejected_inflight_look_keeps_tracking_until_stop_retry_succeeds() {
    use crate::inflight::{InflightStore, request_key};
    use burrow_producer::records::Records;

    let r = rig();
    let jobs_dir = r.dir.path().join("jobs");
    fs::create_dir_all(&jobs_dir).unwrap();
    // Active usage hold for `claude` (repo itself stays unpaused) causes
    // startup to reject the surviving inflight look.
    let future = admission::now_secs() + 600;
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": { "at": admission::now_secs(), "until": future, "said": "quota" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut cfg = config(r.dir.path());
    cfg.usage_holds = Some(jobs_dir);

    let req = judge_request(&r.w, vec![Trigger::Asked]);
    let req_key = request_key(&req).unwrap();
    let records = Records::open(&cfg.state.join("records")).unwrap();
    let inflight = InflightStore::open(&cfg.state.join("inflight")).unwrap();
    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-reject-retry"));
    let head = r.w.with(|p| p.head.clone());
    let against = r.w.against();

    let (rec_id, look_id) = seed_inflight_look(
        &cfg, &records, &inflight, &units, 5, "cccc3333", &head, &against, req_key,
    );
    // First two stop attempts fail transiently (initial startup reject + 1st
    // background retry), then the 3rd attempt succeeds.
    units.state.0.lock().unwrap().stop_failures_left = 2;

    let dial: crate::egress::Dial = Arc::new(|_| Err(std::io::Error::other("unused")));
    let looks = Looks::new(
        cfg.clone(),
        read(&r.w),
        BTreeMap::from([("claude".into(), Box::new(units.clone()) as Box<dyn Units>)]),
        Box::new(Builds::new(cfg.clone())),
        dial,
    )
    .unwrap();
    let p = Producer::new(
        cfg.clone(),
        read(&r.w),
        github(&r.w),
        Box::new(looks),
        Signer::for_tests(PRODUCER, SECRET),
        seal(),
    )
    .unwrap();

    // Startup reconcile withdraws the rejected record and completes without
    // aborting; the inflight file and look dir stay on disk while retries run.
    assert_eq!(p.reconcile().unwrap(), 1);
    assert_eq!(p.adopted_len(), 0);
    let inflight_path = cfg.state.join("inflight").join(format!("{rec_id}.json"));
    assert!(
        inflight_path.exists(),
        "inflight record must stay on disk until stop succeeds"
    );
    assert!(
        cfg.look(&look_id).is_dir(),
        "look dir must stay intact until stop succeeds"
    );
    assert_eq!(units.loaded().unwrap(), vec![look_id.clone()]);

    // VacateWatcher retries in the background until the 3rd attempt succeeds,
    // then removes both the look dir and the inflight record.
    let deadline = Instant::now() + Duration::from_secs(5);
    while (inflight_path.exists() || !units.loaded().unwrap().is_empty())
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(20));
    }
    let s = units.state.0.lock().unwrap();
    assert!(
        s.stop_attempts >= 3,
        "expected >= 3 stop attempts (2 failures + success), got {}",
        s.stop_attempts
    );
    assert!(
        s.loaded.is_empty(),
        "rejected look must be stopped on retry"
    );
    assert!(s.stopped.contains(&look_id));
    drop(s);
    assert!(
        !inflight_path.exists(),
        "inflight record must be removed after stop"
    );
    assert!(
        !cfg.look(&look_id).exists(),
        "look dir must be removed after stop"
    );
}

fn write_usage_hold(jobs_dir: &std::path::Path, engine: &str) {
    let now = admission::now_secs();
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                engine: { "at": now, "until": now + 600, "said": "quota" }
            }
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn refused_resumed_look_retries_transient_stop_failure_and_releases_lease_and_inflight() {
    let r = rig();
    let jobs_dir = r.dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let _slot1 = File::create(slots_dir.join("1")).unwrap();

    let mut cfg = config(r.dir.path());
    cfg.usage_holds = Some(jobs_dir.clone());
    cfg.parallel = 1;
    cfg.max_jobs = Some(1);

    let units = ControlledUnits::new(
        cfg.state.join("looks"),
        sample_looked("judge-refused-retry"),
    );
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

    let look_id = units.wait_started(1)[0].clone();
    draining.store(true, Ordering::SeqCst);
    assert!(t1.join().unwrap().unwrap_err().contains("draining"));

    // Restarted producer re-adopts the look (holding the 1 proj slot).
    let p2 = make_producer(units.clone());
    assert_eq!(p2.reconcile().unwrap(), 0);
    assert_eq!(p2.adopted_len(), 1);
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 1), 1);

    // Activate a usage hold for `claude` (repo stays unpaused) and inject 2
    // transient stop failures: `AdoptedCleanupGuard::drop` fails attempt 1,
    // background retry fails attempt 2, and attempt 3 succeeds.
    write_usage_hold(&jobs_dir, "claude");
    units.state.0.lock().unwrap().stop_failures_left = 2;

    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let err = p2.handle(req, &work2).unwrap_err();
    assert!(err.contains("usage limit"), "{err}");

    // Immediately after refusal while stop is still failing: the look unit,
    // its dir, its inflight file, and its proj slot lease remain held.
    let inflight_entries = || -> Vec<_> {
        fs::read_dir(cfg.state.join("inflight"))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    };
    assert_eq!(units.loaded().unwrap(), vec![look_id.clone()]);
    assert!(!inflight_entries().is_empty());
    assert!(cfg.look(&look_id).is_dir());
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 1), 1);

    // VacateWatcher retries unconditionally until attempt 3 succeeds, then
    // stops the unit, drops its AdoptedLook slot lease, and deletes its dir
    // and inflight record.
    let deadline = Instant::now() + Duration::from_secs(5);
    while (!inflight_entries().is_empty()
        || !units.loaded().unwrap().is_empty()
        || admission::count_proj_busy_slots(&jobs_dir, 1) != 0)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(20));
    }
    let s = units.state.0.lock().unwrap();
    assert!(
        s.stop_attempts >= 3,
        "expected >= 3 stop attempts (2 failures + success), got {}",
        s.stop_attempts
    );
    assert!(s.loaded.is_empty(), "refused adopted look must be stopped");
    assert!(s.stopped.contains(&look_id));
    drop(s);
    assert!(
        inflight_entries().is_empty(),
        "inflight record must be removed once stop succeeds"
    );
    assert!(!cfg.look(&look_id).exists());
    assert_eq!(
        admission::count_proj_busy_slots(&jobs_dir, 1),
        0,
        "adopted slot lease must be released once stop succeeds"
    );
}

#[test]
fn abandoned_look_with_failed_stop_holds_slot_lease_until_retry_succeeds() {
    let r = rig();
    let jobs_dir = r.dir.path().join("jobs");
    let slots_dir = jobs_dir.join(".slots");
    fs::create_dir_all(&slots_dir).unwrap();
    let _slot1 = File::create(slots_dir.join("1")).unwrap();

    let mut cfg = config(r.dir.path());
    cfg.usage_holds = Some(jobs_dir.clone());
    cfg.parallel = 1;
    cfg.max_jobs = Some(1);

    let units = ControlledUnits::new(cfg.state.join("looks"), sample_looked("judge-abandoned-2"));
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
    let abandoned1 = Arc::new(AtomicBool::new(false));
    let work1 = Work::with_flag(Arc::clone(&abandoned1));
    let (p1, req1) = (Arc::clone(&p), req.clone());
    let t1 = thread::spawn(move || p1.handle(req1, &work1));

    let look1 = units.wait_started(1)[0].clone();
    // Keep `stop` failing while request 1 is abandoned so look 1 stays active.
    units.state.0.lock().unwrap().stop_failures_left = 100;
    abandoned1.store(true, Ordering::SeqCst);
    let err = t1.join().unwrap().unwrap_err();
    assert!(err.contains("wouldn't stop"), "{err}");
    assert_eq!(units.loaded().unwrap(), vec![look1.clone()]);
    assert_eq!(
        admission::count_proj_busy_slots(&jobs_dir, 1),
        1,
        "slot lease must remain held while abandoned look has not stopped"
    );

    // Start a second look request under parallel=1 / max_jobs=1: it must block
    // until look 1's background stop retry succeeds and releases the lease.
    units.release_all();
    let (p2, req2) = (Arc::clone(&p), req);
    let t2 = thread::spawn(move || {
        let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
        p2.handle(req2, &work2)
    });
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        units.state.0.lock().unwrap().started.len(),
        1,
        "second look must wait while look 1's slot lease is still held"
    );

    // Allow the next stop retry to succeed: look 1 stops, releases the lease,
    // and look 2 immediately proceeds and finishes.
    units.state.0.lock().unwrap().stop_failures_left = 0;
    let resp = t2.join().unwrap().unwrap();
    assert_eq!(resp.by.session.as_deref(), Some("judge-abandoned-2"));
    let s = units.state.0.lock().unwrap();
    assert_eq!(s.started.len(), 2);
    assert!(s.stopped.contains(&look1));
    assert!(s.loaded.is_empty());
    drop(s);
    assert_eq!(admission::count_proj_busy_slots(&jobs_dir, 1), 0);
}

#[test]
fn meter_timestamp_validation_matches_proj_meter_proves() {
    let dir = tempfile::tempdir().unwrap();
    let jobs_dir = dir.path().join("jobs");
    let meters_dir = dir.path().join("meters");
    fs::create_dir_all(&jobs_dir).unwrap();
    fs::create_dir_all(&meters_dir).unwrap();

    let now: i64 = 10_000;
    let refused_at: i64 = now - 5_000;
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": {
                    "owner": false,
                    "until": now + 600,
                    "said": "quota",
                    "job": "j1",
                    "at": refused_at
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let write_meter = |read_at: f64, requested_at: Option<f64>| {
        let mut body = json!({
            "windows": { "five_hour": { "used": 20.0, "resets_at": (now + 3600) as f64 } },
            "credits": false,
            "read_at": read_at
        });
        if let Some(req) = requested_at {
            body["requested_at"] = json!(req);
        }
        fs::write(meters_dir.join("claude.json"), body.to_string()).unwrap();
    };

    // 1) Missing `requested_at`: cannot prove recovery.
    write_meter(now as f64 - 10.0, None);
    assert!(admission::usage_admitted(Some(&jobs_dir), Some(&meters_dir), "claude", now).is_err());

    // 2) `requested_at > read_at` (clock skew / inconsistent): must NOT lift hold.
    write_meter(now as f64 - 10.0, Some(now as f64 - 5.0));
    assert!(admission::usage_admitted(Some(&jobs_dir), Some(&meters_dir), "claude", now).is_err());

    // 3) Stale `requested_at` (`now - requested_at >= FRESH`, even though
    //    `read_at` itself is fresh): must NOT lift hold.
    write_meter(now as f64 - 10.0, Some(now as f64 - 3600.0));
    assert!(admission::usage_admitted(Some(&jobs_dir), Some(&meters_dir), "claude", now).is_err());

    // 4) Sub-second `requested_at` in the same floored second as `refused_at`
    //    (`refused_at + 0.7` floors to `refused_at`): must NOT lift hold.
    let recent_refused = now - 100;
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": {
                    "owner": false,
                    "until": now + 600,
                    "said": "quota",
                    "job": "j1",
                    "at": recent_refused
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    write_meter(now as f64 - 10.0, Some(recent_refused as f64 + 0.7));
    assert!(admission::usage_admitted(Some(&jobs_dir), Some(&meters_dir), "claude", now).is_err());

    // 5) Valid fresh post-refusal snapshot (`requested_at.floor() > refused_at`,
    //    `requested_at <= read_at <= now`, `now - requested_at < FRESH`, room()):
    //    lifts the non-owner hold cleanly.
    write_meter(now as f64 - 10.0, Some(recent_refused as f64 + 1.2));
    admission::usage_admitted(Some(&jobs_dir), Some(&meters_dir), "claude", now).unwrap();

    // 6) Owner hold is NEVER lifted even by the same valid fresh snapshot.
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "claude": {
                    "owner": true,
                    "until": now + 600,
                    "said": "owner pause",
                    "job": "owner",
                    "at": recent_refused
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(admission::usage_admitted(Some(&jobs_dir), Some(&meters_dir), "claude", now).is_err());

    // 7) Missing `version` in `.usage-holds.json` fails closed (matching proj).
    fs::write(
        jobs_dir.join(".usage-holds.json"),
        json!({ "holds": {} }).to_string(),
    )
    .unwrap();
    assert!(admission::usage_admitted(Some(&jobs_dir), None, "claude", now).is_err());
}
