//! Comprehensive tests for #625 (and #567 preservation):
//! - Shared incremental vs complete accounting across resumes, retries, fresh
//!   sessions, and engine switches without double-counting cumulative counters.
//! - Distinction between session context occupancy and accumulated input/cache
//!   traffic, and between measured money, host-configured estimates, and
//!   unavailable telemetry.
//! - Live mid-run ceiling stops BEFORE a later sentinel action executes (both
//!   Claude-style and Antigravity-style streaming plugins, including descendant
//!   processes in separate process groups, and human-opened jobs).
//! - Session context occupancy is telemetry only and never warns or stops a
//!   job (`tests/context.rs`).
//! - Half-budget warnings flagged immediately on the day a job starts, both in
//!   `proj probe usage` and on its issue.
//! - Capped jobs cannot revive via cutoff recovery, usage retries, retained
//!   deploy retries, await wakeups, question defaults, or ordinary replies,
//!   while genuine uncapped cutoffs still recover.
//! - Durable, idempotent notification & planning-bug reporting across restarts,
//!   lost responses, duplicate deliveries, and failed writes, preserving
//!   original task, authorization boundaries, scratch/worktree commits,
//!   unresolved PRs/waits, open questions, full-log links, and unposted inbox
//!   answer watermarks.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::*;
use crate::config::{Config, tests::example};
use crate::job::Job;

fn test_cfg(dir: &Path) -> Config {
    let mut v = example();
    v["jobs"] = dir.join("jobs").to_str().unwrap().into();
    v["projects"] = dir.join("projects").to_str().unwrap().into();
    v["scratch"] = dir.join("scratch").to_str().unwrap().into();
    v["hostState"] = dir.join("host-state").to_str().unwrap().into();
    v["wake"] = dir.join("watch-wake.json").to_str().unwrap().into();
    v["inbox"]["state"] = dir.join("inbox-state").to_str().unwrap().into();
    v["inbox"]["wake"] = dir.join("inbox-wake.json").to_str().unwrap().into();
    v["inbox"]["drainWake"] = dir.join("drain-wake.json").to_str().unwrap().into();
    let ctl = dir.join("systemctl");
    burrow_test::executable(
        &ctl,
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3 ;; *LoadState*) echo not-found ;; *ActiveState*) echo inactive ;; esac\n",
    );
    v["tools"]["bash"] = "bash".into();
    v["tools"]["flock"] = "flock".into();
    v["tools"]["git"] = "git".into();
    v["tools"]["timeout"] = "timeout".into();
    v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
    v["tools"]["systemdRun"] = "true".into();
    let wrapper = dir.join("proj-self");
    burrow_test::executable(
        &wrapper,
        "#!/bin/sh\nset -eu\nif [ \"$1\" = \"_plugin\" ]; then\n  shift\n  exec \"$1\"\nfi\nexit 0\n",
    );
    let notify = dir.join("notify-noop");
    burrow_test::executable(&notify, "#!/bin/sh\nexit 0\n");
    v["deployed"] = wrapper.to_str().unwrap().into();
    v["notify"] = notify.to_str().unwrap().into();
    v["minFreeMemory"] = 0.into();
    v["kick"] = "".into();
    let mut cfg: Config = serde_json::from_value(v).unwrap();
    cfg.me = wrapper;
    crate::config::tests::set(&mut cfg, dir, &[]);
    cfg.probe = Some(
        serde_json::from_value(json!({
            "repo": "sam/machine",
            "label": "probe",
            "authors": [],
            "host": "box",
            "user": "dev",
            "stateDir": dir,
            "journal": {"units": [], "userUnits": []},
            "proj": null,
            "jobs": cfg.jobs,
            "tools": {"journalctl": "false", "systemctl": "false"}
        }))
        .unwrap(),
    );
    fs::create_dir_all(&cfg.jobs).unwrap();
    fs::create_dir_all(&cfg.scratch).unwrap();
    fs::create_dir_all(cfg.projects.join("web")).unwrap();
    cfg
}

/// Build a fake `conary-plugin` executable that streams lines to stderr as
/// `{"event":"stream","line":...}`, spawns a grandchild in its own process
/// group (`setsid`), sleeps briefly, and then touches `sentinel_path` if it was
/// NOT stopped live by budget enforcement.
fn write_streaming_plugin(
    dir: &Path,
    name: &str,
    engine: &str,
    stream_lines: &[String],
    sentinel: &Path,
    sleep_secs: &str,
    answer: &str,
) -> PathBuf {
    use conary_core::plugin::{
        Answer, CONTRACT_V1, CONTRACTS, Capabilities, Context, Executed, Identity, Kind, Model,
        Next, Response, Sandbox,
    };
    let path = dir.join(name);
    let mut emit = String::new();
    for raw in stream_lines {
        let diag = json!({"event": "stream", "line": raw}).to_string();
        emit.push_str(&format!(
            "printf '%s\\n' '{}' >&2\n",
            diag.replace('\'', "'\\''")
        ));
    }
    let describe_resp = serde_json::to_string(&Response {
        contract: CONTRACT_V1.into(),
        by: Identity {
            engine: engine.into(),
            session: None,
        },
        answer: Answer::Describe {
            versions: CONTRACTS.iter().map(|c| (*c).into()).collect(),
            kinds: vec![],
            v2_kinds: vec![Kind::Job],
            v4_kinds: vec![],
            models: vec![Model {
                id: "test-model".into(),
                efforts: vec![],
                context_tokens: None,
                max_output_tokens: None,
            }],
            capabilities: Some(Capabilities {
                network: true,
                mcp: false,
                devices: vec![],
                sandbox: Sandbox::None,
            }),
            meters: vec![],
        },
        execution: None,
    })
    .unwrap();
    let job_resp = serde_json::to_string(&Response {
        contract: CONTRACTS.last().copied().unwrap().into(),
        by: Identity {
            engine: engine.into(),
            session: Some(format!("sess-{engine}")),
        },
        answer: Answer::Job {
            summary: answer.into(),
            next: Next::Done,
        },
        execution: Some(Executed {
            model: Some("test-model".into()),
            effort: None,
            context: Context::Fresh,
        }),
    })
    .unwrap();
    let ready = dir.join(format!("{name}.ready"));
    let script = format!(
        "#!/bin/sh\n\
         req=$(cat)\n\
         case \"$req\" in\n\
           *'\"kind\":\"describe\"'*)\n\
             printf '%s\\n' '{describe_resp}'\n\
             exit 0\n\
             ;;\n\
         esac\n\
         rm -f '{ready}'\n\
         setsid sh -c 'printf ready > \"$2\"; sleep {sleep_secs}; printf \"sentinel-ran\\n\" > \"$1\"' _ '{sentinel}' '{ready}' &\n\
         bg=$!\n\
         while [ ! -e '{ready}' ]; do sleep 0.01; done\n\
         {emit}\n\
         wait $bg\n\
         printf '%s\\n' '{job_resp}'\n",
        sentinel = sentinel.display(),
        ready = ready.display()
    );
    burrow_test::executable(&path, &script);
    path
}

#[test]
fn accounting_distinguishes_context_from_traffic_and_avoids_double_counting() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.pricing.insert(
        "antigravity".into(),
        TokenPricing {
            input_per_million: 2.0,
            output_per_million: 8.0,
            cache_read_per_million: 0.2,
            cache_write_per_million: 2.5,
        },
    );
    let job = Job::new(&cfg, "multi-session");
    fs::create_dir_all(&job.dir).unwrap();
    let now = crate::now();

    // Turn 1 (claude): 3 assistant steps of 40k context each -> accumulated
    // input+cache traffic is 120k, but session context occupancy is only 40k.
    // Cumulative cost is $1.00.
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job.turn("1", "engine"), "claude").unwrap();
    let t1_lines = [
        json!({"type":"burrow.run","at":now,"engine":"claude"}).to_string(),
        json!({"type":"system","subtype":"init","session_id":"s-claude"}).to_string(),
        json!({"type":"assistant","session_id":"s-claude","message":{"id":"m1","usage":{"input_tokens":10000,"output_tokens":50,"cache_read_input_tokens":20000,"cache_creation_input_tokens":10000}}}).to_string(),
        // Duplicate block for m1 must merge by max, never double-count.
        json!({"type":"assistant","session_id":"s-claude","message":{"id":"m1","usage":{"input_tokens":10000,"output_tokens":100,"cache_read_input_tokens":20000,"cache_creation_input_tokens":10000}}}).to_string(),
        json!({"type":"assistant","session_id":"s-claude","message":{"id":"m2","usage":{"input_tokens":10000,"output_tokens":50,"cache_read_input_tokens":25000,"cache_creation_input_tokens":5000}}}).to_string(),
        json!({"type":"assistant","session_id":"s-claude","message":{"id":"m3","usage":{"input_tokens":5000,"output_tokens":50,"cache_read_input_tokens":30000,"cache_creation_input_tokens":5000}}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"s-claude","result":"t1","num_turns":3,"total_cost_usd":1.00,"usage":{"input_tokens":25000,"output_tokens":300,"cache_read_input_tokens":75000,"cache_creation_input_tokens":20000}}).to_string(),
    ];
    fs::write(job.turn("1", "jsonl"), format!("{}\n", t1_lines.join("\n"))).unwrap();
    let choice1 = crate::engine::Choice::default();
    record_turn_usage(&job, "1", &choice1, now);

    // Turn 2 (resumed s-claude, crashed run with zeroed cost, then retry with
    // cumulative total_cost_usd=1.75 -> incremental delta is $0.75, NOT $1.75!).
    fs::write(job.turn("2", "started"), format!("{}\n", now + 10)).unwrap();
    fs::write(job.turn("2", "engine"), "claude").unwrap();
    let t2_lines = [
        json!({"type":"burrow.run","at":now + 10,"engine":"claude"}).to_string(),
        json!({"type":"assistant","session_id":"s-claude","message":{"id":"m4","usage":{"input_tokens":5000,"output_tokens":20,"cache_read_input_tokens":45000,"cache_creation_input_tokens":0}}}).to_string(),
        json!({"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s-claude","total_cost_usd":0.0,"usage":{"input_tokens":0}}).to_string(),
        json!({"type":"burrow.run","at":now + 20,"engine":"claude"}).to_string(),
        json!({"type":"assistant","session_id":"s-claude","message":{"id":"m5","usage":{"input_tokens":10000,"output_tokens":30,"cache_read_input_tokens":50000,"cache_creation_input_tokens":5000}}}).to_string(),
        // Repeated cumulative counter (1.75) followed by identical 1.75 must NOT double-count.
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"s-claude","result":"t2","total_cost_usd":1.75,"usage":{"input_tokens":10000,"output_tokens":200,"cache_read_input_tokens":50000,"cache_creation_input_tokens":5000}}).to_string(),
    ];
    fs::write(job.turn("2", "jsonl"), format!("{}\n", t2_lines.join("\n"))).unwrap();
    record_turn_usage(&job, "2", &choice1, now + 10);

    // Turn 3 (engine switch to antigravity, omits measured cost -> estimated via
    // host pricing, explicitly distinct from measured money).
    fs::write(job.turn("3", "started"), format!("{}\n", now + 30)).unwrap();
    fs::write(job.turn("3", "engine"), "antigravity").unwrap();
    let t3_lines = [
        json!({"type":"burrow.run","at":now + 30,"engine":"antigravity"}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"conv-ag-1","result":"t3","num_turns":1,"usage":{"input_tokens":500000,"output_tokens":100000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}).to_string(),
    ];
    fs::write(job.turn("3", "jsonl"), format!("{}\n", t3_lines.join("\n"))).unwrap();
    let ag_choice = crate::engine::Choice {
        engine: "antigravity".into(),
        model: None,
        effort: None,
    };
    record_turn_usage(&job, "3", &ag_choice, now + 30);

    // Complete replay from disk.
    let complete = snapshot_job(&job);
    assert_eq!(complete.turns.len(), 3);
    // Turn 1: context occupancy = 40k, accumulated input+cache traffic = 120k!
    assert_eq!(complete.turns[0].peak_context_tokens, 40_000);
    assert_eq!(complete.turns[0].accumulated_input_traffic(), 120_000);
    // Turn 2: context = 65k, measured delta = $0.75 (not $1.75), gap recovered.
    assert_eq!(complete.turns[1].peak_context_tokens, 65_000);
    assert!(
        (complete.turns[1].cost.measured_usd - 0.75).abs() < 1e-6,
        "{:?}",
        complete.turns[1].cost
    );
    assert!(!complete.turns[1].cost.recovered.is_empty());
    // Lifetime measured = $1.75 (exact deduplicated cumulative counter!).
    assert!(
        (complete.lifetime_cost.measured_usd - 1.75).abs() < 1e-6,
        "measured={}",
        complete.lifetime_cost.measured_usd
    );
    // Turn 3 estimated from host pricing: 0.5M * $2 + 0.1M * $8 = $1.80.
    assert!(
        (complete.turns[2].cost.estimated_usd - 1.80).abs() < 1e-6,
        "estimated={}",
        complete.turns[2].cost.estimated_usd
    );
    assert_eq!(complete.turns[2].cost.measured_usd, 0.0);
    assert!(
        complete
            .lifetime_cost
            .pricing_used
            .contains_key("antigravity")
    );
    assert_eq!(
        complete.lifetime_cost.coverage_label(),
        "measured + estimated (host pricing)"
    );

    // Incremental replay of turn 3 must agree with complete replay!
    let mut tracker =
        LiveJobTracker::open_prefix(&job, 3, Some(0), "antigravity", None, &cfg.budgets);
    for line in &t3_lines {
        tracker.feed_line(line);
    }
    let incremental = tracker.snapshot();
    assert!(
        (incremental.lifetime_cost.measured_usd - complete.lifetime_cost.measured_usd).abs() < 1e-6
    );
    assert!(
        (incremental.lifetime_cost.estimated_usd - complete.lifetime_cost.estimated_usd).abs()
            < 1e-6
    );
    assert_eq!(incremental.total_tokens, complete.total_tokens);
}

/// Price `engine`'s unmetered input and cache-read tokens at $100 per million,
/// so 10,000 of them estimate to $1.00 while a turn still streams.
fn price_at_100_per_million(cfg: &mut Config, engine: &str) {
    cfg.budgets.pricing.insert(
        engine.into(),
        TokenPricing {
            input_per_million: 100.0,
            output_per_million: 0.0,
            cache_read_per_million: 100.0,
            cache_write_per_million: 0.0,
        },
    );
}

fn seed_live_job<'a>(cfg: &'a Config, job_id: &'a str, engine: &str) -> (Job<'a>, PathBuf) {
    let job = Job::new(cfg, job_id);
    fs::create_dir_all(&job.dir).unwrap();
    let project = cfg.projects.join("web");
    fs::write(job.path("project"), format!("{}\n", project.display())).unwrap();
    fs::write(job.path("engine"), format!("{engine}\n")).unwrap();
    let req = crate::job::Request {
        project: project.to_string_lossy().into_owned(),
        engine: Some(engine.into()),
        model: None,
        effort: None,
        override_engine: None,
        role: None,
        app: None,
        agent: None,
        agent_engine: None,
        owned: false,
    };
    req.save(&job).unwrap();
    crate::policy::bind(
        &job,
        crate::policy::Identity::Local,
        crate::policy::Kind::Manual,
    )
    .unwrap();
    let sched = crate::job::Schedule {
        unstick: false,
        pipeline: false,
        timeout: Some("1m".into()),
        idle: None,
        kick: vec![],
        link: Some("https://github.com/sam/web/issues/42".into()),
    };
    sched.save(&job).unwrap();
    // Seed prior await + scratch worktree to verify preservation across cap!
    job.set_turns(1).unwrap();
    fs::write(
        job.prompt("1"),
        "Original human task. Authorization: read-only.\n",
    )
    .unwrap();
    fs::write(job.path("await"), "sam/web#77\t100\t{\"state\":\"open\"}\n").unwrap();
    let scratch = crate::scratch::dir(cfg, job_id);
    fs::create_dir_all(scratch.join("work")).unwrap();
    fs::write(scratch.join("work/wip.txt"), "uncommitted progress\n").unwrap();
    (job, scratch)
}

#[test]
fn live_enforcement_stops_both_engines_before_sentinel_and_blocks_revival() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 1.00;
    cfg.budgets.job_cost_usd = 2.00;
    price_at_100_per_million(&mut cfg, "claude");
    price_at_100_per_million(&mut cfg, "antigravity");

    // 1. Claude-like plugin crosses the turn cost ceiling mid-run BEFORE sentinel.
    let claude_sentinel = tmp.path().join("claude-sentinel");
    let claude_plugin = write_streaming_plugin(
        tmp.path(),
        "fake-claude-plugin",
        "claude",
        &[
            json!({"type":"system","subtype":"init","session_id":"s-live-1"}).to_string(),
            // Step 1: 12k input + cache-read tokens at $100/1M = $1.20 >= $1.00
            // turn ceiling while the turn is still running!
            json!({"type":"assistant","session_id":"s-live-1","message":{"id":"m1","usage":{"input_tokens":7000,"output_tokens":50,"cache_read_input_tokens":5000,"cache_creation_input_tokens":0}}}).to_string(),
        ],
        &claude_sentinel,
        "6",
        "should never finish",
    );
    cfg.plugins.insert("claude".into(), claude_plugin);

    // 2. Antigravity-like plugin crosses turn cost via host-configured estimate BEFORE sentinel.
    let ag_sentinel = tmp.path().join("ag-sentinel");
    let ag_plugin = write_streaming_plugin(
        tmp.path(),
        "fake-ag-plugin",
        "antigravity",
        &[
            json!({"event":"init","conversation_id":"conv-ag-live"}).to_string(),
            // 15,000 input tokens at $100/1M = $1.50 >= $1.00 turn ceiling!
            json!({"event":"step_update","step_update":{"conversation_id":"conv-ag-live","step_type":"agent_response","usage":{"input_tokens":15000,"output_tokens":100}}}).to_string(),
        ],
        &ag_sentinel,
        "6",
        "should never finish",
    );
    cfg.plugins.insert("antigravity".into(), ag_plugin);

    for (job_id, engine, sentinel) in [
        ("human-claude-live", "claude", &claude_sentinel),
        ("human-ag-live", "antigravity", &ag_sentinel),
    ] {
        let (job, scratch) = seed_live_job(&cfg, job_id, engine);

        let started = std::time::Instant::now();
        let result = crate::turn::exec(&cfg, job_id, "normal");
        assert!(result.is_err(), "{job_id}: capped turn must return error");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "{job_id}: live enforcement took {:?}, expected mid-run stop before 6s sleep",
            started.elapsed()
        );
        assert!(
            !sentinel.exists(),
            "{job_id}: live enforcement must stop plugin and its descendant group before sentinel action"
        );
        let cap = load_cap(&job).expect("durable budget-cap must be persisted");
        assert!(
            cap.preserved.waits.iter().any(|w| w.contains("sam/web#77")),
            "preserved waits lost: {:?}",
            cap.preserved.waits
        );
        assert!(
            cap.preserved
                .original_task_excerpt
                .as_deref()
                .is_some_and(|t| t.contains("Authorization: read-only")),
            "original task/auth boundary lost"
        );
        assert!(
            !crate::scratch::over(&job),
            "capped job must retain scratch/worktrees"
        );
        assert!(scratch.join("work/wip.txt").exists());
        assert!(
            !job.cut_off("1"),
            "budget stop must be distinguishable from recoverable cutoff"
        );

        // Every resumption path must stay blocked for capped jobs!
        assert!(admit(&job).is_err());
        assert!(crate::turn::start(&cfg, job_id, "await wakeup", false).is_err());
        assert!(crate::turn::start_answer(&cfg, job_id, "ordinary reply", false).is_err());
        assert!(crate::cmd::reply(&cfg, job_id, "cutoff retry", true, Some("1")).is_err());
        assert!(crate::cmd::reply(&cfg, job_id, "normal reply", false, None).is_err());
        assert!(
            crate::retry::Checkpoint::retry(&job, "1", false, crate::now_nanos(), "usage").is_err(),
            "retained retry checkpoint must refuse capped job"
        );
    }
}

#[test]
fn genuine_uncapped_cutoff_recovery_still_works_while_capped_does_not() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_cfg(tmp.path());
    let job = Job::new(&cfg, "uncapped-cutoff");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(
        job.turn("1", "jsonl"),
        "{\"type\":\"system\",\"session_id\":\"s-ok\"}\n",
    )
    .unwrap();
    assert!(
        job.cut_off("1"),
        "genuine uncapped cutoff must remain recoverable"
    );

    // Once capped, the same job is no longer a recoverable cutoff.
    let snap = snapshot_job(&job);
    record_cap(
        &job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::TurnCost],
            summary: "turn cost exceeded".into(),
        },
    )
    .unwrap();
    assert!(
        !job.cut_off("1"),
        "capped job must never qualify as cut_off"
    );
}

#[test]
fn probe_usage_exposes_per_job_totals_half_warnings_and_pricing_assumptions() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 2.00;
    cfg.budgets.job_cost_usd = 10.00;
    cfg.budgets.pricing.insert(
        "antigravity".into(),
        TokenPricing {
            input_per_million: 4.0,
            output_per_million: 12.0,
            cache_read_per_million: 0.0,
            cache_write_per_million: 0.0,
        },
    );

    let now = crate::now();
    let job = Job::new(&cfg, "warn-day-one");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("link"), "https://github.com/sam/web/issues/99\n").unwrap();
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job.turn("1", "engine"), "claude").unwrap();
    // 60k context (telemetry, never a ceiling) and $1.20 turn cost (> 50% of
    // $2.00) on turn 1!
    let lines = [
        json!({"type":"burrow.run","at":now,"engine":"claude"}).to_string(),
        json!({"type":"assistant","session_id":"s-w1","message":{"id":"m1","usage":{"input_tokens":10000,"output_tokens":50,"cache_read_input_tokens":50000,"cache_creation_input_tokens":0}}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"s-w1","result":"ok","total_cost_usd":1.20,"usage":{"input_tokens":10000,"output_tokens":200,"cache_read_input_tokens":50000,"cache_creation_input_tokens":0}}).to_string(),
    ];
    fs::write(job.turn("1", "jsonl"), format!("{}\n", lines.join("\n"))).unwrap();

    // Second job using host pricing estimate (unpriced antigravity).
    let job2 = Job::new(&cfg, "est-job");
    fs::create_dir_all(&job2.dir).unwrap();
    fs::write(job2.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job2.turn("1", "engine"), "antigravity").unwrap();
    fs::write(
        job2.turn("1", "jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"burrow.run","at":now,"engine":"antigravity"}),
            json!({"type":"result","subtype":"success","is_error":false,"session_id":"ag1","result":"ok","usage":{"input_tokens":250000,"output_tokens":0}})
        ),
    )
    .unwrap();

    let section = probe::render_jobs_section(&cfg, now - 3600, now + 60);
    assert!(section.contains("Per-job totals"), "{section}");
    assert!(section.contains("warn-day-one sam/web#99"), "{section}");
    assert!(section.contains("context=60000tok"), "{section}");
    assert!(section.contains("measured=$1.2000"), "{section}");
    assert!(
        section.contains("[BUDGET WARNING: >50% turn cost]"),
        "{section}"
    );
    assert!(section.contains("est-job"), "{section}");
    assert!(section.contains("estimated=$1.0000"), "{section}");
    assert!(
        section.contains("Host pricing assumptions (estimates only, not measured provider money):"),
        "{section}"
    );
    assert!(section.contains("antigravity: in=$4.0000/1M"), "{section}");
}

#[test]
fn unavailable_telemetry_stop_policy_enforces_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.unavailable_telemetry = UnavailableTelemetry::Stop;
    let job = Job::new(&cfg, "unpriced-stop");
    fs::create_dir_all(&job.dir).unwrap();
    let now = crate::now();
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job.turn("1", "engine"), "antigravity").unwrap();
    fs::write(
        job.turn("1", "jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"burrow.run","at":now,"engine":"antigravity"}),
            json!({"type":"result","subtype":"success","is_error":false,"session_id":"ag-u","result":"ok","usage":{"input_tokens":1000,"output_tokens":100}})
        ),
    )
    .unwrap();

    let snap = snapshot_job(&job);
    assert_eq!(snap.lifetime_cost.measured_usd, 0.0);
    assert_eq!(snap.lifetime_cost.estimated_usd, 0.0);
    assert_eq!(snap.lifetime_cost.unavailable_runs, 1);
    assert_eq!(snap.lifetime_cost.coverage_label(), "unavailable");
    let breach = evaluate_breach(&snap, &cfg.budgets).expect("stop policy must breach");
    assert!(
        breach
            .dimensions
            .contains(&BudgetDimension::UnavailableTelemetry)
    );
}

fn write_fake_gh_server(dir: &Path) -> (PathBuf, PathBuf) {
    let gh_state = dir.join("gh-state");
    fs::create_dir_all(&gh_state).unwrap();
    fs::write(gh_state.join("comments.json"), "[]").unwrap();
    fs::write(gh_state.join("issues.json"), "[]").unwrap();
    fs::write(gh_state.join("next_issue"), "101").unwrap();
    let gh = dir.join("fake-gh");
    burrow_test::executable(
        &gh,
        format!(
            r#"#!/bin/sh
STATE="{}"
method="GET"
path=""
body=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    api) shift ;;
    -i|--paginate|--slurp) shift ;;
    -X|--method) method="$2"; shift 2 ;;
    --input) body=$(cat); shift 2 ;;
    -H) shift 2 ;;
    -*) shift ;;
    *) if [ -z "$path" ]; then path="$1"; fi; shift ;;
  esac
done
case "$method:$path" in
  GET:repos/*/issues/*/comments*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    cat "$STATE/comments.json"
    ;;
  POST:repos/*/issues/*/comments)
    if [ -e "$STATE/fail_comment" ]; then
      printf 'HTTP/2.0 500 Internal Server Error\r\n\r\n{{"message":"boom"}}'
      exit 1
    fi
    jq --argjson new "$body" '. + [{{id: (length + 1), body: $new.body}}]' "$STATE/comments.json" > "$STATE/comments.tmp" && mv "$STATE/comments.tmp" "$STATE/comments.json"
    if [ -e "$STATE/lost_comment_resp" ]; then
      rm -f "$STATE/lost_comment_resp"
      printf 'HTTP/2.0 502 Bad Gateway\r\n\r\n'
      exit 1
    fi
    printf 'HTTP/2.0 201 Created\r\n\r\n{{"id": 1}}'
    ;;
  GET:repos/*/issues\?*)
    printf 'HTTP/2.0 200 OK\r\n\r\n'
    cat "$STATE/issues.json"
    ;;
  POST:repos/*/issues)
    if [ -e "$STATE/fail_issue" ]; then
      printf 'HTTP/2.0 500 Internal Server Error\r\n\r\n{{"message":"quota"}}'
      exit 1
    fi
    num=$(cat "$STATE/next_issue")
    echo $((num + 1)) > "$STATE/next_issue"
    jq --argjson num "$num" --argjson new "$body" '. + [{{number: $num, title: $new.title, body: $new.body, html_url: ("https://github.com/sam/web/issues/" + ($num|tostring))}}]' "$STATE/issues.json" > "$STATE/issues.tmp" && mv "$STATE/issues.tmp" "$STATE/issues.json"
    if [ -e "$STATE/lost_issue_resp" ]; then
      rm -f "$STATE/lost_issue_resp"
      printf 'HTTP/2.0 502 Bad Gateway\r\n\r\n'
      exit 1
    fi
    printf 'HTTP/2.0 201 Created\r\n\r\n{{"number": %s, "html_url": "https://github.com/sam/web/issues/%s"}}' "$num" "$num"
    ;;
  *)
    printf 'HTTP/2.0 404 Not Found\r\n\r\n{{}}'
    exit 1
    ;;
esac
"#,
            gh_state.display()
        ),
    );
    (gh, gh_state)
}

#[test]
fn durable_reporting_reconciles_lost_responses_retries_failures_and_preserves_answer_watermarks() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let (gh, gh_state) = write_fake_gh_server(tmp.path());
    cfg.tools.gh = gh;

    let job = Job::new(&cfg, "durable-cap");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "2\n").unwrap();
    fs::write(job.path("prompt.1"), "Original task: preserve authority.\n").unwrap();
    fs::write(job.path("inbox-issue"), "true\n").unwrap();
    let now = crate::now();
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job.turn("1", "result"), "Turn 1 unposted answer\n").unwrap();
    fs::write(
        job.turn("1", "jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"burrow.run","at":now,"engine":"claude"}),
            json!({"type":"result","subtype":"success","is_error":false,"session_id":"s1","result":"Turn 1 unposted answer","total_cost_usd":2.0,"usage":{"input_tokens":50000,"output_tokens":100}})
        ),
    )
    .unwrap();
    let snap = snapshot_job(&job);
    record_warning_if_needed(&job, "1", &snap).unwrap();
    record_cap(
        &job,
        "2",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: "lifetime job cost exceeded".into(),
        },
    )
    .unwrap();

    // Pass 1: fail issue creation & comment writes -> nothing marked delivered.
    fs::write(gh_state.join("fail_issue"), "").unwrap();
    fs::write(gh_state.join("fail_comment"), "").unwrap();
    assert!(!report::deliver_for_issue(&cfg, &job, "sam/web", "50").unwrap());
    let d1 = load_delivery(&job).unwrap();
    assert!(!d1.warning_delivered);
    assert!(!d1.planning_bug_delivered);
    assert!(!d1.cap_comment_delivered);
    assert!(report::has_pending_reports(&job));

    // Pass 2: simulate LOST responses (writes land on GitHub, HTTP returns 502).
    fs::remove_file(gh_state.join("fail_issue")).unwrap();
    fs::remove_file(gh_state.join("fail_comment")).unwrap();
    fs::write(gh_state.join("lost_issue_resp"), "").unwrap();
    fs::write(gh_state.join("lost_comment_resp"), "").unwrap();
    assert!(!report::deliver_for_issue(&cfg, &job, "sam/web", "50").unwrap());
    // GitHub now has 1 warning comment and 1 planning-bug issue, but local
    // receipts did not confirm them yet!

    // Pass 3: retry after lost response -> reconciles by marker, creates ZERO
    // duplicates, posts the remaining cap notice comment once, and completes!
    assert!(report::deliver_for_issue(&cfg, &job, "sam/web", "50").unwrap());
    // Pass 4: duplicate delivery event -> strict no-op, still ZERO duplicates!
    assert!(report::deliver_for_issue(&cfg, &job, "sam/web", "50").unwrap());

    let issues: Vec<Value> =
        serde_json::from_slice(&fs::read(gh_state.join("issues.json")).unwrap()).unwrap();
    let comments: Vec<Value> =
        serde_json::from_slice(&fs::read(gh_state.join("comments.json")).unwrap()).unwrap();
    assert_eq!(
        issues.len(),
        1,
        "must file exactly one planning-bug issue: {issues:?}"
    );
    assert_eq!(
        comments.len(),
        2,
        "must post exactly one warning comment and one cap comment: {comments:?}"
    );
    let bug_body = issues[0]["body"].as_str().unwrap();
    assert!(bug_body.contains("Original task: preserve authority"));
    assert!(bug_body.contains("proj log durable-cap --turn 1 --raw"));
    assert!(bug_body.contains(&report::planning_bug_marker("durable-cap")));
    let cap_comment = comments[1]["body"].as_str().unwrap();
    assert!(cap_comment.contains("https://github.com/sam/web/issues/101"));
    assert!(cap_comment.contains(&report::cap_comment_marker("durable-cap")));
    assert!(!report::has_pending_reports(&job));
    // Capped worker stays capped and unrevived throughout notification recovery.
    assert!(is_capped(&job));
    assert!(admit(&job).is_err());
}

#[test]
fn standalone_job_without_source_issue_reports_to_configured_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let notify_log = tmp.path().join("notify.log");
    let notify = tmp.path().join("notify");
    burrow_test::executable(
        &notify,
        format!(
            "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" \"$4\" >> '{}'\n",
            notify_log.display()
        ),
    );
    cfg.notify = Some(notify);
    cfg.budgets.report_repo = None;

    let job = Job::new(&cfg, "standalone-local");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(job.path("prompt.1"), "Local standalone task.\n").unwrap();
    let snap = snapshot_job(&job);
    record_cap(
        &job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: "lifetime job cost $25.1000 (measured) >= ceiling $25.00".into(),
        },
    )
    .unwrap();

    assert!(report::deliver_standalone(&cfg, &job).unwrap());
    // Second call is idempotent (no duplicate notification).
    assert!(report::deliver_standalone(&cfg, &job).unwrap());
    let log = fs::read_to_string(&notify_log).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    // --handled: proj has it in hand, so the inbox never sorts it into a job.
    assert!(
        log.starts_with("open|--handled|proj-budget-cap-standalone-local|planning: split"),
        "{log}"
    );
}

#[test]
fn probe_usage_over_bridge_socket_exposes_per_job_totals_and_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 2.00;
    cfg.budgets.job_cost_usd = 10.00;

    let now = crate::now();
    let job = Job::new(&cfg, "bridge-usage-job");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job.turn("1", "engine"), "claude").unwrap();
    let lines = [
        json!({"type":"burrow.run","at":now,"engine":"claude"}).to_string(),
        json!({"type":"assistant","session_id":"s-br","message":{"id":"m1","usage":{"input_tokens":55000,"output_tokens":100,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"s-br","result":"ok","total_cost_usd":1.10,"usage":{"input_tokens":55000,"output_tokens":100}}).to_string(),
    ];
    fs::write(job.turn("1", "jsonl"), format!("{}\n", lines.join("\n"))).unwrap();

    let bridge = crate::probe::Bridge::start(&cfg, &job, "1", None).unwrap();
    let sock = crate::probe::socket(&cfg, &job, "1");
    let raw = crate::probe::request(&sock, b"usage", 65536).unwrap();
    drop(bridge);
    let answer: Result<String, String> = serde_json::from_str(&raw).unwrap();
    let text = answer.unwrap();
    assert!(text.contains("Per-job totals ("), "{text}");
    assert!(text.contains("bridge-usage-job"), "{text}");
    assert!(text.contains("BUDGET WARNING"), "{text}");
}

#[test]
fn live_monitor_reopens_stream_after_delayed_creation() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 1.00;
    cfg.budgets.job_cost_usd = 5.00;
    price_at_100_per_million(&mut cfg, "claude-api");

    let job = Job::new(&cfg, "delayed-jsonl-job");
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.prompt("1"), "Credit-metered delayed stream task.\n").unwrap();

    // `1.jsonl` does not exist yet when `LiveMonitor::new` starts (matching a
    // first credit-metered run before admission writes its `burrow.run` marker).
    assert!(!job.turn("1", "jsonl").exists());
    let mut monitor = LiveMonitor::new(&cfg, &job, "1", 0, "claude-api", None);
    assert!(!monitor.poll());
    assert!(!monitor.capped);
    assert!(load_cap(&job).is_none());

    // Once the engine creates `1.jsonl` and streams usage past the turn cost
    // ceiling (12k tokens at $100/1M = $1.20), a subsequent `poll()` must
    // reopen the stream and persist the cap.
    let now = crate::now();
    let lines = [
        json!({"type":"burrow.run","at":now,"engine":"claude-api"}).to_string(),
        json!({"type":"assistant","session_id":"s-api-delay","message":{"id":"m1","usage":{"input_tokens":12000,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}).to_string(),
    ];
    fs::write(job.turn("1", "jsonl"), format!("{}\n", lines.join("\n"))).unwrap();

    assert!(
        monitor.poll(),
        "LiveMonitor::poll must open delayed 1.jsonl and trip the cap"
    );
    assert!(monitor.capped);
    let cap = load_cap(&job).expect("durable budget-cap persisted after delayed reopen");
    assert!(
        cap.breach.dimensions == [BudgetDimension::TurnCost],
        "{:?}",
        cap.breach
    );
}

#[test]
fn cap_persist_failure_stops_live_surfaces_error_and_blocks_revival() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 1.00;
    cfg.budgets.job_cost_usd = 2.00;
    price_at_100_per_million(&mut cfg, "claude");

    // Obstruct `budget-cap` with a directory right before emitting the breaching
    // line so `check_before_run` passes and the write failure hits `LiveMonitor::poll()`
    // and `finalize_capped_turn()` retry (works regardless of uid).
    let cap_path = crate::ask::host_path(&Job::new(&cfg, "persist-fail-job"), state::CAP_FILE);
    let sentinel = tmp.path().join("persist-fail-sentinel");
    let base_plugin = write_streaming_plugin(
        tmp.path(),
        "fake-claude-persist-inner",
        "claude",
        &[
            json!({"type":"system","subtype":"init","session_id":"s-pf"}).to_string(),
            json!({"type":"assistant","session_id":"s-pf","message":{"id":"m1","usage":{"input_tokens":12000,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}).to_string(),
        ],
        &sentinel,
        "6",
        "should never finish",
    );
    let wrapper = tmp.path().join("fake-claude-persist-fail");
    burrow_test::executable(
        &wrapper,
        format!(
            "#!/bin/sh\nreq=$(cat)\ncase \"$req\" in *'\"kind\":\"describe\"'*) ;; *) mkdir -p '{}' ;; esac\nprintf '%s' \"$req\" | exec '{}'\n",
            cap_path.display(),
            base_plugin.display()
        ),
    );
    cfg.plugins.insert("claude".into(), wrapper);
    let (job, _scratch) = seed_live_job(&cfg, "persist-fail-job", "claude");

    let started = std::time::Instant::now();
    let err = crate::turn::exec(&cfg, "persist-fail-job", "normal")
        .expect_err("cap persistence failure must propagate an error");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "live stop must still fire immediately when budget-cap persistence fails: {:?}",
        started.elapsed()
    );
    assert!(
        !sentinel.exists(),
        "plugin must be stopped fail-closed before sentinel even if budget-cap write fails"
    );
    assert!(
        err.say
            .as_deref()
            .is_some_and(|s| s.contains("failed to persist budget-cap")),
        "expected persistence error to be surfaced, got: {err:?}"
    );
    let outcome = crate::read(&job.turn("1", "outcome")).unwrap_or_default();
    assert!(
        outcome.starts_with("budget cap exceeded")
            && outcome.contains("failed to persist budget-cap"),
        "turn must NOT end as an ordinary retryable failure: {outcome:?}"
    );
    // Revival/retry must stay blocked even if the obstructing directory is later
    // removed without a `budget-cap` file ever having been written!
    for phase in ["with-dir-obstruction", "after-obstruction-removed"] {
        assert!(is_capped(&job), "{phase}: must remain capped");
        assert!(!job.cut_off("1"), "{phase}: must not qualify as cut_off");
        assert!(admit(&job).is_err(), "{phase}: admit must fail closed");
        assert!(
            crate::turn::start(&cfg, "persist-fail-job", "await wakeup", false).is_err(),
            "{phase}: await wakeup must stay blocked"
        );
        assert!(
            crate::cmd::reply(&cfg, "persist-fail-job", "cutoff retry", true, Some("1")).is_err(),
            "{phase}: cutoff retry must stay blocked"
        );
        assert!(
            crate::retry::Checkpoint::retry(&job, "1", false, crate::now_nanos(), "usage").is_err(),
            "{phase}: retained retry must stay blocked"
        );
        let _ = fs::remove_dir(&cap_path);
    }
}

#[test]
fn transient_cap_persist_error_in_live_monitor_recovers_on_finalize_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 1.00;
    price_at_100_per_million(&mut cfg, "claude");
    let job = Job::new(&cfg, "persist-transient-job");
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.prompt("1"), "Transient persistence check.\n").unwrap();
    let cap_path = crate::ask::host_path(&job, state::CAP_FILE);
    fs::create_dir_all(&cap_path).unwrap();
    let now = crate::now();
    fs::write(
        job.turn("1", "jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"burrow.run","at":now,"engine":"claude"}),
            json!({"type":"assistant","session_id":"s-tr","message":{"id":"m1","usage":{"input_tokens":12000,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}})
        ),
    )
    .unwrap();
    let mut monitor = LiveMonitor::new(&cfg, &job, "1", 0, "claude", None);
    assert!(monitor.poll());
    let trigger = monitor
        .take_trigger()
        .expect("trigger retained on persist error");
    assert!(trigger.persist_error.is_some());
    // Clear obstruction before finalization -> retry succeeds and writes budget-cap.
    fs::remove_dir(&cap_path).unwrap();
    let recorded_outcome = std::cell::RefCell::new(String::new());
    let finalized = finalize_capped_turn(&cfg, &job, "1", Some(trigger), &|s| {
        *recorded_outcome.borrow_mut() = s.to_owned();
    })
    .expect("retry after clearing obstruction should succeed");
    assert!(finalized);
    assert!(
        recorded_outcome
            .borrow()
            .starts_with("budget cap exceeded:")
    );
    assert!(load_cap(&job).is_some());
}

#[test]
fn has_cap_record_checks_host_cap_and_outcome_without_jsonl_replay() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    cfg.budgets.turn_cost_usd = 1.00;
    price_at_100_per_million(&mut cfg, "claude");
    let job = Job::new(&cfg, "o1-cap-check");
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.prompt("1"), "Check O(1) cap predicate.\n").unwrap();

    // JSONL breach alone without persisted `budget-cap` or capped outcome is NOT
    // reported by `has_cap_record` (unlike `is_capped`, it does not replay JSONL).
    let now = crate::now();
    fs::write(
        job.turn("1", "jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"burrow.run","at":now,"engine":"claude"}),
            json!({"type":"assistant","session_id":"s-1","message":{"id":"m1","usage":{"input_tokens":12000,"output_tokens":50,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}})
        ),
    )
    .unwrap();
    assert!(!has_cap_record(&job));
    assert!(is_capped(&job));

    // A cap outcome that names a ceiling still in force sets `has_cap_record`;
    // one naming only the dropped session-context ceiling does not.
    fs::write(
        job.turn("1", "outcome"),
        "budget cap exceeded: session context 12000 tokens >= ceiling 10000 tokens\n",
    )
    .unwrap();
    assert!(!has_cap_record(&job));
    fs::write(
        job.turn("1", "outcome"),
        "budget cap exceeded: turn cost $1.2050 (estimated) >= ceiling $1.00\n",
    )
    .unwrap();
    assert!(has_cap_record(&job));

    // Absent outcome + persisted `budget-cap` sets `has_cap_record`.
    fs::remove_file(job.turn("1", "outcome")).unwrap();
    assert!(!has_cap_record(&job));
    let snap = JobSnapshot::default();
    let cap = state::build_cap(
        &job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::TurnCost],
            summary: "turn cost $1.2050 (estimated) >= ceiling $1.00".into(),
        },
    );
    state::save_cap(&job, &cap).unwrap();
    assert!(has_cap_record(&job));

    // Corrupt `budget-cap` fails closed.
    fs::write(crate::ask::host_path(&job, state::CAP_FILE), "{corrupt").unwrap();
    assert!(has_cap_record(&job));
}

mod context;
mod notices;
