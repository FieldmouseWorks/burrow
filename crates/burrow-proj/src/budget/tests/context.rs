//! No engine's context window is cut off: session context occupancy is
//! telemetry, so however full a session gets it never warns or stops a job
//! while spend stays under the USD ceilings, even under a `proj.json` that
//! still names the dropped `sessionContextTokens`. Warning and cap records
//! written while that ceiling was enforced still read, but one that breached
//! only that ceiling no longer holds its job.

use super::*;

/// The occupancies the tests hold under the USD ceilings: past the old
/// 200,000-token cutoff, and most of a million-token window.
const OCCUPANCIES: [u64; 2] = [250_000, 900_000];

/// Budgets as an older `proj.json` gives them, the dropped ceiling included.
fn legacy_budgets() -> Budgets {
    let budgets: Budgets = serde_json::from_value(json!({
        "sessionContextTokens": 200_000,
        "turnCostUsd": 3,
        "jobCostUsd": 25,
        "unavailableTelemetry": "estimate"
    }))
    .expect("a proj.json naming sessionContextTokens must still parse");
    budgets.validate().unwrap();
    budgets
}

/// The default budgets, then the legacy ones.
fn configs(dir: &Path) -> [Config; 2] {
    let [default, legacy] = [dir.join("default"), dir.join("legacy")];
    fs::create_dir_all(&default).unwrap();
    fs::create_dir_all(&legacy).unwrap();
    let default = test_cfg(&default);
    let mut legacy = test_cfg(&legacy);
    legacy.budgets = legacy_budgets();
    [default, legacy]
}

/// One finished turn whose single request held `ctx` context tokens (input
/// plus cache reads) and cost a measured $0.10.
fn seed_finished_turn(job: &Job, ctx: u64) {
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.prompt("1"), "Long verification task.\n").unwrap();
    let now = crate::now();
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(job.turn("1", "engine"), "claude").unwrap();
    let lines = [
        json!({"type":"burrow.run","at":now,"engine":"claude"}).to_string(),
        json!({"type":"assistant","session_id":"s-ctx","message":{"id":"m1","usage":{"input_tokens":ctx / 10,"output_tokens":50,"cache_read_input_tokens":ctx - ctx / 10,"cache_creation_input_tokens":0}}}).to_string(),
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"s-ctx","result":"ok","total_cost_usd":0.10,"usage":{"input_tokens":ctx / 10,"output_tokens":50,"cache_read_input_tokens":ctx - ctx / 10,"cache_creation_input_tokens":0}}).to_string(),
    ];
    fs::write(job.turn("1", "jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
}

#[test]
fn high_context_occupancy_under_the_usd_ceilings_never_warns_or_caps() {
    let tmp = tempfile::tempdir().unwrap();
    for cfg in configs(tmp.path()) {
        for ctx in OCCUPANCIES {
            let id = format!("ctx-{ctx}");
            let job = Job::new(&cfg, &id);
            seed_finished_turn(&job, ctx);

            let snap = snapshot_job(&job);
            assert_eq!(
                snap.current_session_context.max(snap.peak_session_context),
                ctx,
                "occupancy is still measured"
            );
            assert!(
                half_crossed_dimensions(&snap, &cfg.budgets).is_empty(),
                "{ctx} tokens must not warn"
            );
            assert_eq!(evaluate_breach(&snap, &cfg.budgets), None, "{ctx}");
            assert!(!record_warning_if_needed(&job, "1", &snap).unwrap());
            assert!(load_warning(&job).is_none());
            assert!(evaluate_after_run(&cfg, &job, "1", false).is_none());
            assert!(load_cap(&job).is_none());
            assert!(!is_capped(&job));
            assert!(admit(&job).is_ok(), "{ctx} tokens must not block a turn");
            assert!(
                matches!(
                    check_before_run(&cfg, &job, "2", "claude", None),
                    Ok(Some(_))
                ),
                "{ctx} tokens must not stop the next run"
            );

            let section = probe::render_jobs_section(&cfg, crate::now() - 3600, crate::now() + 60);
            let row = section.lines().find(|l| l.contains(&id)).unwrap();
            assert!(row.contains(&format!("context={ctx}tok")), "{row}");
            assert!(!row.contains("BUDGET"), "{row}");
            assert!(
                section.starts_with("Per-job totals (ceilings: turn=$3.00, job=$25.00;"),
                "{section}"
            );
        }
    }
}

#[test]
fn live_monitor_lets_a_filling_window_stream_on() {
    let tmp = tempfile::tempdir().unwrap();
    for cfg in configs(tmp.path()) {
        for ctx in OCCUPANCIES {
            let id = format!("live-ctx-{ctx}");
            let job = Job::new(&cfg, &id);
            fs::create_dir_all(&job.dir).unwrap();
            job.set_turns(1).unwrap();
            let mut monitor = LiveMonitor::new(&cfg, &job, "1", 0, "claude", None);
            // Still streaming: no result line, no measured cost, no pricing.
            let lines = [
                json!({"type":"burrow.run","at":crate::now(),"engine":"claude"}).to_string(),
                json!({"type":"assistant","session_id":"s-live-ctx","message":{"id":"m1","usage":{"input_tokens":ctx,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}).to_string(),
            ];
            fs::write(job.turn("1", "jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
            assert!(!monitor.poll(), "{ctx} tokens must not stop a live turn");
            assert!(!monitor.capped && monitor.take_trigger().is_none());
            assert!(load_cap(&job).is_none() && load_warning(&job).is_none());
        }
    }
}

#[test]
fn records_written_under_a_context_ceiling_still_read() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_cfg(tmp.path());
    let job = Job::new(&cfg, "old-context-cap");
    seed_finished_turn(&job, 250_000);
    let snap = snapshot_job(&job);

    // What this version writes names no context ceiling.
    let fresh = serde_json::to_value(state::CeilingsSnapshot::from(&legacy_budgets())).unwrap();
    assert!(fresh.get("session_context_tokens").is_none(), "{fresh}");

    // A cap and a warning as a version that still enforced one wrote them.
    let mut cap = serde_json::to_value(state::build_cap(
        &job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: String::new(),
        },
    ))
    .unwrap();
    cap["breach"] = json!({
        "dimensions": ["session-context"],
        "summary": "session context 250000 tokens >= ceiling 200000 tokens"
    });
    cap["ceilings"]["session_context_tokens"] = 200_000.into();
    let warning = json!({
        "recorded_at": crate::now(),
        "turn": "1",
        "dimensions": ["session-context"],
        "usage": cap["usage"],
        "ceilings": cap["ceilings"],
    });
    crate::ask::ensure(&job).unwrap();
    for (file, value) in [(state::CAP_FILE, cap), (state::WARNING_FILE, warning)] {
        fs::write(crate::ask::host_path(&job, file), value.to_string()).unwrap();
    }

    let cap = load_cap(&job).expect("an old cap record still reads");
    assert_eq!(cap.breach.dimensions, [BudgetDimension::SessionContext]);
    assert_eq!(cap.ceilings.session_context_tokens, Some(200_000));
    let warning = load_warning(&job).expect("an old warning record still reads");
    assert_eq!(warning.dimensions, [BudgetDimension::SessionContext]);
    // It no longer holds the job: the ceiling it names is gone.
    assert!(!is_capped(&job) && admit(&job).is_ok());
    let section = probe::render_jobs_section(&cfg, crate::now() - 3600, crate::now() + 60);
    let row = section.lines().find(|l| l.contains(job.id)).unwrap();
    assert!(!row.contains("BUDGET"), "probe flags no stale cap: {row}");

    let comment = report::render_cap_comment_body(job.id, &cap, None);
    assert!(
        comment.contains("`250000` tokens (accumulated input/cache traffic: `250000` tokens, output: `50` tokens; recorded under a since-dropped `200000`-token ceiling)"),
        "{comment}"
    );
    assert!(
        report::render_warning_body(job.id, &warning)
            .contains("since-dropped `200000`-token ceiling")
    );
}

#[test]
fn reports_show_occupancy_as_telemetry_only() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_cfg(tmp.path());
    let job = Job::new(&cfg, "spend-cap");
    seed_finished_turn(&job, 900_000);
    let snap = snapshot_job(&job);
    let cap = record_cap(
        &job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: "lifetime job cost $25.1000 (measured) >= ceiling $25.00".into(),
        },
    )
    .unwrap();
    let (_, bug) = report::render_planning_bug_issue(job.id, &cap);
    for body in [report::render_cap_comment_body(job.id, &cap, None), bug] {
        assert!(
            body.contains("- Session context occupancy: `900000` tokens (accumulated input/cache traffic: `900000` tokens, output: `50` tokens)\n"),
            "{body}"
        );
        assert!(!body.contains("tokens (ceiling"), "{body}");
        assert!(!body.contains("-token ceiling"), "{body}");
        assert!(!body.contains("endless summaries"), "{body}");
    }
}

/// Writes a `budget-cap` record as a version that still enforced a context
/// ceiling wrote it, breaching `dimensions` with `summary`.
fn write_legacy_cap(job: &Job, dimensions: Value, summary: &str) {
    let snap = snapshot_job(job);
    let mut cap = serde_json::to_value(state::build_cap(
        job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: String::new(),
        },
    ))
    .unwrap();
    cap["breach"] = json!({"dimensions": dimensions, "summary": summary});
    cap["ceilings"]["session_context_tokens"] = 200_000.into();
    crate::ask::ensure(job).unwrap();
    fs::write(crate::ask::host_path(job, state::CAP_FILE), cap.to_string()).unwrap();
}

#[test]
fn a_stale_session_context_cap_no_longer_holds_a_job() {
    const CONTEXT: &str = "session context 203344 tokens >= ceiling 200000 tokens";
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_cfg(tmp.path());
    let job = Job::new(&cfg, "stale-context-cap");
    seed_finished_turn(&job, 203_344);
    // The outcome the turn refused under the old ceiling ended with, alone and
    // then with the cap record it was written from.
    fs::write(
        job.turn("1", "outcome"),
        format!("budget cap exceeded: {CONTEXT}\n"),
    )
    .unwrap();
    for phase in ["outcome only", "outcome and record"] {
        if phase == "outcome and record" {
            write_legacy_cap(&job, json!(["session-context"]), CONTEXT);
            assert!(load_cap(&job).is_some(), "{phase}: the record still reads");
        }
        assert_eq!(cap_checked(&job), Ok(None), "{phase}: turns refuse on this");
        assert_eq!(state::cap_record_checked(&job), Ok(false), "{phase}");
        assert!(!is_capped(&job), "{phase}");
        assert!(admit(&job).is_ok(), "{phase}: a reply must be admitted");
        assert!(
            matches!(
                check_before_run(&cfg, &job, "2", "claude", None),
                Ok(Some(_))
            ),
            "{phase}: the next run must start"
        );
        assert!(
            evaluate_after_run(&cfg, &job, "1", false).is_none(),
            "{phase}"
        );
    }

    // A spend breach still holds, from its outcome and from a record that
    // also names session context.
    let usd = "turn cost $3.1000 (measured) >= ceiling $3.00";
    let spent = Job::new(&cfg, "stale-context-and-usd-cap");
    seed_finished_turn(&spent, 203_344);
    fs::write(
        spent.turn("1", "outcome"),
        format!("budget cap exceeded: {CONTEXT}; {usd}\n"),
    )
    .unwrap();
    assert!(is_capped(&spent) && admit(&spent).is_err(), "outcome only");
    write_legacy_cap(
        &spent,
        json!(["session-context", "turn-cost"]),
        &format!("{CONTEXT}; {usd}"),
    );
    assert!(matches!(cap_checked(&spent), Ok(Some(_))));
    assert!(
        is_capped(&spent) && admit(&spent).is_err(),
        "with its record"
    );
    assert!(check_before_run(&cfg, &spent, "2", "claude", None).is_err());
}
