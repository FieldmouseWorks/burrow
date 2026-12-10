//! Unit tests for `leg` plan/digest verification, `join` completeness and tree
//! validation, byte-for-byte Conary attestation predicate equivalence with
//! `.github/workflows/flake-check.yml`, step summary rendering, and disk parsing.
use crate::join::{JoinInputs, combine_logs, join_plan};
use crate::leg::{leg_nix_config, settle_shared_status, verify_leg_plan_bytes};
use crate::planner::{
    CONTRACT as PLAN_CONTRACT, CacheSource, CheckStatus, EvaluatedOutput, GatePlan, PlanSummary,
    PlanTiming, PlannedCheck, PlannedLeg, StoreInfo, TreeIdentity, canonical_json, plan_digest,
};
use crate::result::{
    CheckOutcome, DiskSpace, GateResult, GateVerdict, LEG_CONTRACT, LegCheckOutcome,
    LegCheckResult, LegResult, RESULT_CONTRACT, Revision, parse_df_free_bytes,
    parse_stat_free_bytes, sha256_file,
};
use std::collections::BTreeMap;
use std::process::Command;

fn mk_eval_out(name: &str, drv: &str, eval_ms: u64) -> EvaluatedOutput {
    EvaluatedOutput {
        what: format!("checks.x86_64-linux.{name}"),
        check: true,
        name: Some(name.to_owned()),
        nixos: false,
        drv: Some(drv.to_owned()),
        eval_ms,
    }
}

fn mk_out_map(ch: char, name: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert(
        "out".to_owned(),
        format!("/nix/store/{}-{name}", ch.to_string().repeat(32)),
    );
    m
}

fn sample_checks(
    drv_a: &str,
    drv_b: &str,
    drv_c: &str,
    drv_s: &str,
    dep_b: &str,
) -> Vec<PlannedCheck> {
    let mut out_src_a = BTreeMap::new();
    out_src_a.insert("out".to_owned(), CacheSource::BuildStore);
    vec![
        PlannedCheck {
            name: "a".to_owned(),
            what: "checks.x86_64-linux.a".to_owned(),
            drv: drv_a.to_owned(),
            outputs: mk_out_map('a', "a"),
            eval_ms: 200,
            status: CheckStatus::Cached,
            cache_source: Some(CacheSource::BuildStore),
            output_cache_sources: out_src_a,
            built_by: Some("https://github.com/owner/repo/actions/runs/42".to_owned()),
            cold_drvs: Vec::new(),
            shared_cold_drvs: Vec::new(),
            leg_cold_drvs: Vec::new(),
            cost: 0,
            assigned_leg: None,
        },
        PlannedCheck {
            name: "agents".to_owned(),
            what: "checks.x86_64-linux.agents".to_owned(),
            drv: drv_s.to_owned(),
            outputs: mk_out_map('s', "agents"),
            eval_ms: 300,
            status: CheckStatus::Skipped,
            cache_source: None,
            output_cache_sources: BTreeMap::new(),
            built_by: None,
            cold_drvs: Vec::new(),
            shared_cold_drvs: Vec::new(),
            leg_cold_drvs: Vec::new(),
            cost: 0,
            assigned_leg: None,
        },
        PlannedCheck {
            name: "b".to_owned(),
            what: "checks.x86_64-linux.b".to_owned(),
            drv: drv_b.to_owned(),
            outputs: mk_out_map('b', "b"),
            eval_ms: 450,
            status: CheckStatus::Build,
            cache_source: None,
            output_cache_sources: BTreeMap::new(),
            built_by: None,
            cold_drvs: vec![dep_b.to_owned(), drv_b.to_owned()],
            shared_cold_drvs: Vec::new(),
            leg_cold_drvs: vec![dep_b.to_owned(), drv_b.to_owned()],
            cost: 2,
            assigned_leg: Some(1),
        },
        PlannedCheck {
            name: "c".to_owned(),
            what: "checks.x86_64-linux.c".to_owned(),
            drv: drv_c.to_owned(),
            outputs: mk_out_map('c', "c"),
            eval_ms: 550,
            status: CheckStatus::Build,
            cache_source: None,
            output_cache_sources: BTreeMap::new(),
            built_by: None,
            cold_drvs: vec![drv_c.to_owned()],
            shared_cold_drvs: Vec::new(),
            leg_cold_drvs: vec![drv_c.to_owned()],
            cost: 1,
            assigned_leg: Some(2),
        },
    ]
}

fn sample_plan() -> (GatePlan, Vec<u8>, String) {
    let drv_a = "/nix/store/11111111111111111111111111111111-a.drv";
    let drv_b = "/nix/store/22222222222222222222222222222222-b.drv";
    let drv_c = "/nix/store/33333333333333333333333333333333-c.drv";
    let drv_s = "/nix/store/44444444444444444444444444444444-agents.drv";
    let dep_b = "/nix/store/55555555555555555555555555555555-dep-b.drv";

    let plan = GatePlan {
        contract: PLAN_CONTRACT.to_owned(),
        tree: TreeIdentity {
            git_tree: Some("a".repeat(40)),
            git_commit: Some("b".repeat(40)),
            dirty: false,
            flake_subpath: String::new(),
        },
        system: "x86_64-linux".to_owned(),
        eval_apart: true,
        max_legs: 4,
        store: StoreInfo {
            store_dir: "/nix/store".to_owned(),
            build_store: Some("https://builds.example/builds".to_owned()),
            build_store_public_key: Some("builds-1:abc".to_owned()),
            substituters: vec![
                "https://cache.nixos.org".to_owned(),
                "https://builds.example/builds".to_owned(),
            ],
        },
        timing: PlanTiming {
            discovery_ms: 120,
            eval_ms: 890,
            eval_outputs_sum_ms: 1500,
            store_query_ms: 220,
            total_ms: 1230,
            build_ms: None,
            queue_wait_ms: Some(1500),
        },
        disk: Some(DiskSpace {
            path: "/nix/store".to_owned(),
            start_free_bytes: Some(25 * 1024 * 1024 * 1024),
            end_free_bytes: Some(24 * 1024 * 1024 * 1024),
        }),
        unknown_outputs: Vec::new(),
        outputs: vec![
            mk_eval_out("a", drv_a, 200),
            mk_eval_out("b", drv_b, 450),
            mk_eval_out("c", drv_c, 550),
            mk_eval_out("agents", drv_s, 300),
        ],
        checks: sample_checks(drv_a, drv_b, drv_c, drv_s, dep_b),
        shared_cold: Vec::new(),
        legs: vec![
            PlannedLeg {
                leg: 1,
                cost: 2,
                checks: vec!["b".to_owned()],
                drvs: vec![drv_b.to_owned()],
                cold_drvs: vec![dep_b.to_owned(), drv_b.to_owned()],
            },
            PlannedLeg {
                leg: 2,
                cost: 1,
                checks: vec!["c".to_owned()],
                drvs: vec![drv_c.to_owned()],
                cold_drvs: vec![drv_c.to_owned()],
            },
        ],
        summary: PlanSummary {
            total_outputs: 4,
            total_checks: 4,
            cached_checks: 1,
            skipped_checks: 1,
            checks_to_build: 2,
            shared_cold_drvs: 0,
            leg_derivations_to_build: 2,
            leg_count: 2,
            nothing_to_build: false,
        },
    };
    let bytes = canonical_json(&plan).unwrap();
    let digest = plan_digest(&bytes);
    (plan, bytes, digest)
}

fn leg_result(
    plan: &GatePlan,
    digest: &str,
    leg: usize,
    name: &str,
    drv: &str,
    outcome: LegCheckOutcome,
    attempts: u32,
) -> LegResult {
    let status = match outcome {
        LegCheckOutcome::Built | LegCheckOutcome::Flaked => GateVerdict::Pass,
        LegCheckOutcome::Failed => GateVerdict::Fail,
    };
    LegResult {
        contract: LEG_CONTRACT.to_owned(),
        leg,
        run_attempt: None,
        plan_digest: digest.to_owned(),
        tree: plan.tree.clone(),
        status,
        error: None,
        checks: vec![LegCheckResult {
            name: name.to_owned(),
            drv: drv.to_owned(),
            outcome,
            duration_ms: Some(4200),
            cold_drvs: vec![drv.to_owned()],
            attempts,
            flaky_reported: outcome == LegCheckOutcome::Flaked,
        }],
        duration_ms: 4200,
        queue_wait_ms: Some(3100),
        disk: DiskSpace {
            path: "/nix/store".to_owned(),
            start_free_bytes: Some(20 * 1024 * 1024 * 1024),
            end_free_bytes: Some(18 * 1024 * 1024 * 1024),
        },
        log_sha256: None,
        log_path: None,
        degradations: Vec::new(),
    }
}

fn base_join_inputs(bytes: Vec<u8>, digest: String, legs: Vec<LegResult>) -> JoinInputs {
    JoinInputs {
        plan_bytes: bytes,
        expected_plan_digest: digest,
        expected_tree: None,
        leg_results: legs,
        leg_logs: BTreeMap::new(),
        shared_log: None,
        log_out: None,
        log_sha256: Some("e".repeat(64)),
        log_artifact: Some("flake-log-00000000-0000-0000-0000-000000000001".to_owned()),
        gate: None,
        commit: None,
        revision: None,
        skip_override: None,
        shared_build_ms: 0,
        shared_build_status: None,
        shared_build_error: None,
        plan_queue_wait_ms: None,
        plan_disk: None,
        join_queue_wait_ms: Some(400),
        join_disk: DiskSpace {
            path: "/nix/store".to_owned(),
            start_free_bytes: Some(19 * 1024 * 1024 * 1024),
            end_free_bytes: Some(19 * 1024 * 1024 * 1024),
        },
        flaky_filed: None,
        extra_degradations: Vec::new(),
        deadline: None,
    }
}

#[test]
fn leg_fails_immediately_when_plan_or_derivations_mismatch_digest() {
    let (_plan, bytes, digest) = sample_plan();
    // Valid digest succeeds for legs 1 and 2.
    let v1 = verify_leg_plan_bytes(&bytes, &digest, 1, Some(&"a".repeat(40))).unwrap();
    assert_eq!(v1.checks.len(), 1);
    assert_eq!(v1.checks[0].name, "b");

    // Wrong digest fails immediately.
    let bad_digest = "0".repeat(64);
    let err = verify_leg_plan_bytes(&bytes, &bad_digest, 1, None).unwrap_err();
    assert!(err.to_string().contains("plan digest mismatch"), "{err}");

    // Tampered derivation inside plan bytes fails digest check immediately.
    let tampered = String::from_utf8(bytes.clone())
        .unwrap()
        .replace(
            "22222222222222222222222222222222-b.drv",
            "99999999999999999999999999999999-b.drv",
        )
        .into_bytes();
    let err = verify_leg_plan_bytes(&tampered, &digest, 1, None).unwrap_err();
    assert!(err.to_string().contains("plan digest mismatch"), "{err}");

    // Mismatched leg drvs even with recomputed digest fails consistency check.
    let mut bad_plan: GatePlan = serde_json::from_slice(&bytes).unwrap();
    bad_plan.legs[0].drvs = vec!["/nix/store/99999999999999999999999999999999-evil.drv".to_owned()];
    let bad_bytes = canonical_json(&bad_plan).unwrap();
    let bad_rehash = plan_digest(&bad_bytes);
    let err = verify_leg_plan_bytes(&bad_bytes, &bad_rehash, 1, None).unwrap_err();
    assert!(
        err.to_string().contains("derivations do not match"),
        "{err}"
    );

    // Tree mismatch fails immediately.
    let err = verify_leg_plan_bytes(&bytes, &digest, 1, Some(&"f".repeat(40))).unwrap_err();
    assert!(err.to_string().contains("plan tree mismatch"), "{err}");

    // Non-existent leg number fails immediately.
    let err = verify_leg_plan_bytes(&bytes, &digest, 3, None).unwrap_err();
    assert!(err.to_string().contains("leg 3 is not in plan"), "{err}");
}

#[test]
fn join_fails_on_missing_planned_build_or_wrong_tree_or_wrong_plan() {
    let (plan, bytes, digest) = sample_plan();
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let l1 = leg_result(&plan, &digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Built, 1);

    // 1. Missing leg 2 entirely -> join fails.
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        digest.clone(),
        vec![l1.clone()],
    ))
    .unwrap_err();
    assert!(
        err.to_string().contains("missing result for planned leg 2"),
        "{err}"
    );

    // 2. Leg 2 present, but omits planned build "c" -> join fails.
    let mut l2_empty = l2.clone();
    l2_empty.checks.clear();
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        digest.clone(),
        vec![l1.clone(), l2_empty],
    ))
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("planned build \"c\" (leg 2) has no result"),
        "{err}"
    );

    // 3. Leg 2 ran a different tree -> join fails.
    let mut l2_other_tree = l2.clone();
    l2_other_tree.tree.git_tree = Some("f".repeat(40));
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        digest.clone(),
        vec![l1.clone(), l2_other_tree],
    ))
    .unwrap_err();
    assert!(err.to_string().contains("ran a different tree"), "{err}");

    // 4. Leg 2 ran a different plan digest -> join fails.
    let mut l2_other_plan = l2.clone();
    l2_other_plan.plan_digest = "9".repeat(64);
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        digest.clone(),
        vec![l1.clone(), l2_other_plan],
    ))
    .unwrap_err();
    assert!(err.to_string().contains("ran a different plan"), "{err}");

    // 5. Leg 2 built a different derivation than planned -> join fails.
    let mut l2_wrong_drv = l2.clone();
    l2_wrong_drv.checks[0].drv = "/nix/store/99999999999999999999999999999999-wrong.drv".to_owned();
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        digest.clone(),
        vec![l1.clone(), l2_wrong_drv],
    ))
    .unwrap_err();
    assert!(err.to_string().contains("built derivation"), "{err}");

    // 6. Plan digest mismatch at join -> join fails.
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        "0".repeat(64),
        vec![l1.clone(), l2.clone()],
    ))
    .unwrap_err();
    assert!(err.to_string().contains("plan digest mismatch"), "{err}");

    // 7. Unexpected leg log for a leg not in the plan -> join fails.
    let mut bad_log_inputs = base_join_inputs(bytes, digest, vec![l1, l2]);
    bad_log_inputs
        .leg_logs
        .insert(9, std::path::PathBuf::from("/nonexistent/leg-9.log"));
    let err = join_plan(bad_log_inputs).unwrap_err();
    assert!(
        err.to_string().contains("unexpected log for leg 9"),
        "{err}"
    );
}

#[test]
fn join_handles_checks_built_by_shared_cold() {
    let (mut plan, _, _) = sample_plan();
    let shared_drv = "/nix/store/66666666666666666666666666666666-shared-check.drv";
    plan.checks[2].drv = shared_drv.to_owned();
    plan.checks[2].assigned_leg = None;
    plan.checks[2].cold_drvs = vec![shared_drv.to_owned()];
    plan.checks[2].shared_cold_drvs = vec![shared_drv.to_owned()];
    plan.checks[2].leg_cold_drvs.clear();
    plan.legs.retain(|l| l.leg != 1);
    plan.shared_cold.push(crate::planner::SharedColdDrv {
        drv: shared_drv.to_owned(),
        name: "shared-check".to_owned(),
        outputs: mk_out_map('6', "shared-check"),
        needed_by: vec!["b".to_owned(), "c".to_owned()],
        is_root: true,
    });
    let bytes = canonical_json(&plan).unwrap();
    let digest = plan_digest(&bytes);
    let c_drv = &plan.checks[3].drv;
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Built, 1);

    // Missing shared_build_ok fails closed.
    let err = join_plan(base_join_inputs(
        bytes.clone(),
        digest.clone(),
        vec![l2.clone()],
    ))
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("planned build \"b\" (shared_cold) has no result"),
        "{err}"
    );

    // shared_build_status = Some(Pass) marks the shared check built and passes.
    let mut ok_inputs = base_join_inputs(bytes.clone(), digest.clone(), vec![l2.clone()]);
    ok_inputs.shared_build_ms = 900;
    ok_inputs.shared_build_status = Some(GateVerdict::Pass);
    let ok_res = join_plan(ok_inputs).unwrap();
    assert_eq!(ok_res.result, GateVerdict::Pass);
    assert_eq!(ok_res.checks[2].outcome, CheckOutcome::Built);
    assert_eq!(ok_res.checks[2].duration_ms, Some(900));

    // shared_build_status = Some(Fail) marks the shared check failed and fails the gate.
    let mut fail_inputs = base_join_inputs(bytes.clone(), digest.clone(), vec![l2.clone()]);
    fail_inputs.shared_build_status = Some(GateVerdict::Fail);
    let fail_res = join_plan(fail_inputs).unwrap();
    assert_eq!(fail_res.result, GateVerdict::Fail);
    assert_eq!(fail_res.checks[2].outcome, CheckOutcome::Failed);
    assert_eq!(fail_res.jobs[0].status, GateVerdict::Fail);

    // shared_build_status = Some(Error) preserves infrastructure error instead of Fail
    // and keeps the shared check out of `failed` (marking it `unrun` with 0 attempts).
    let mut err_inputs = base_join_inputs(bytes, digest, vec![l2]);
    err_inputs.shared_build_status = Some(GateVerdict::Error);
    err_inputs.shared_build_error = Some("nix was killed or couldn't run (exit 137)".to_owned());
    let err_res = join_plan(err_inputs).unwrap();
    assert_eq!(err_res.result, GateVerdict::Error);
    assert_eq!(err_res.checks[2].outcome, CheckOutcome::Unrun);
    assert_eq!(err_res.checks[2].attempts, 0);
    assert_eq!(err_res.checks[2].duration_ms, None);
    assert_eq!(
        err_res.error.as_deref(),
        Some("shared cold build: nix was killed or couldn't run (exit 137)")
    );
    assert_eq!(err_res.jobs[0].status, GateVerdict::Error);
    assert_eq!(
        err_res.jobs[0].error.as_deref(),
        Some("nix was killed or couldn't run (exit 137)")
    );
    let summary = err_res.render_step_summary();
    assert!(summary.contains("`b` | unrun"), "{summary}");
    assert!(summary.contains("shared (no result)"), "{summary}");
    assert!(!summary.contains("`b` | failed"), "{summary}");
    let pred = err_res.predicate().unwrap();
    assert_eq!(pred.result, "error");
    assert_eq!(
        pred.error.as_deref(),
        Some("shared cold build: nix was killed or couldn't run (exit 137)")
    );
    assert!(pred.checks.is_none());
}

#[test]
fn join_marks_errored_leg_checks_without_results_as_unrun() {
    let (plan, bytes, digest) = sample_plan();
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let mut l1 = leg_result(&plan, &digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    l1.status = GateVerdict::Error;
    l1.error = Some("it ran past its 0 minutes".to_owned());
    l1.checks.clear();
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Built, 1);

    let res = join_plan(base_join_inputs(bytes, digest, vec![l1, l2])).unwrap();
    assert_eq!(res.result, GateVerdict::Error);
    assert_eq!(
        res.error.as_deref(),
        Some("leg 1: it ran past its 0 minutes")
    );
    assert_eq!(res.checks[2].name, "b");
    assert_eq!(res.checks[2].outcome, CheckOutcome::Unrun);
    assert_eq!(res.checks[2].attempts, 0);
    assert_eq!(res.checks[3].name, "c");
    assert_eq!(res.checks[3].outcome, CheckOutcome::Built);

    let summary = res.render_step_summary();
    assert!(summary.contains("`b` | unrun"), "{summary}");
    assert!(summary.contains("leg 1 (no result)"), "{summary}");
    assert!(!summary.contains("`b` | failed"), "{summary}");

    let jq_prog = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("jq"))
        .find(|p| p.is_file())
        .expect("jq must be on PATH");
    let case = PredicateCase {
        name: "error_leg_unrun_check",
        verdict: GateVerdict::Error,
        why: "leg 1: it ran past its 0 minutes",
        revision: None,
        skip: "agents",
        gate: None,
    };
    let (expected_pretty, expected_compact) = run_workflow_jq(&jq_prog, &case, &res);
    assert_eq!(res.predicate_pretty_json().unwrap(), expected_pretty);
    assert_eq!(res.predicate_compact_json().unwrap(), expected_compact);
}

#[test]
fn settle_shared_status_preserves_broken_and_timeout_errors() {
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: 0,
                last: String::new(),
            }),
            true,
        ),
        (GateVerdict::Pass, None)
    );
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: 1,
                last: "error: build failed".to_owned(),
            }),
            true,
        ),
        (GateVerdict::Fail, None)
    );
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: 0,
                last: String::new(),
            }),
            false,
        ),
        (
            GateVerdict::Error,
            Some("shared cold build ended without writing a readable result report".to_owned())
        )
    );
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: 1,
                last: "error: build failed".to_owned(),
            }),
            false,
        ),
        (
            GateVerdict::Error,
            Some("shared cold build ended without writing a readable result report".to_owned())
        )
    );
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: crate::verdict::BROKEN,
                last: "nix was killed or couldn't run (exit 137)".to_owned(),
            }),
            false,
        ),
        (
            GateVerdict::Error,
            Some("nix was killed or couldn't run (exit 137)".to_owned())
        )
    );
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: crate::verdict::BROKEN,
                last: String::new(),
            }),
            false,
        ),
        (
            GateVerdict::Error,
            Some("shared cold build broke without saying why".to_owned())
        )
    );
    assert_eq!(
        settle_shared_status(
            Ok(crate::Ended {
                code: 137,
                last: String::new(),
            }),
            false,
        ),
        (
            GateVerdict::Error,
            Some("shared cold build's worker ended with 137".to_owned())
        )
    );
    assert_eq!(
        settle_shared_status(Err(crate::err("it ran past its 0 minutes")), false),
        (
            GateVerdict::Error,
            Some("it ran past its 0 minutes".to_owned())
        )
    );
}

#[test]
fn join_builds_unified_result_and_renders_step_summary() {
    let (plan, bytes, digest) = sample_plan();
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let l1 = leg_result(&plan, &digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Flaked, 2);

    let mut inputs = base_join_inputs(bytes, digest.clone(), vec![l1, l2]);
    inputs.shared_build_ms = 2500;
    let res = join_plan(inputs).unwrap();

    assert_eq!(res.contract, RESULT_CONTRACT);
    assert_eq!(res.result, GateVerdict::Pass);
    assert_eq!(res.plan_digest, digest);
    assert_eq!(res.timing.plan.eval_ms, 890);
    assert_eq!(res.timing.plan.total_ms, 1230);
    assert_eq!(res.timing.shared_build_ms, 2500);
    assert_eq!(res.timing.build_ms, 6700);
    assert_eq!(res.timing.build_sum_ms, 10900);
    assert_eq!(res.timing.queue_wait_ms, Some(1500 + 3100 + 400));
    assert_eq!(res.flaky_checks, vec!["c"]);

    // Verify per-check outcomes & built_by provenance.
    assert_eq!(res.checks[0].outcome, CheckOutcome::Cached);
    assert_eq!(
        res.checks[0].built_by.as_deref(),
        Some("https://github.com/owner/repo/actions/runs/42")
    );
    assert_eq!(res.checks[1].outcome, CheckOutcome::Skipped);
    assert_eq!(res.checks[2].outcome, CheckOutcome::Built);
    assert_eq!(res.checks[2].cold_drvs.len(), 2);
    assert_eq!(res.checks[3].outcome, CheckOutcome::Flaked);
    assert_eq!(res.checks[3].attempts, 2);

    // Verify jobs carry start/end free disk for plan, leg-1, leg-2, join.
    let job_names: Vec<&str> = res.jobs.iter().map(|j| j.job.as_str()).collect();
    assert_eq!(job_names, ["plan", "leg-1", "leg-2", "join"]);
    for j in &res.jobs {
        assert!(j.disk.start_free_bytes.is_some(), "{j:?}");
        assert!(j.disk.end_free_bytes.is_some(), "{j:?}");
    }

    // Verify step summary renders directly from GateResult with every required field.
    let summary = res.render_step_summary();
    assert!(summary.contains("## Flake gate: pass"), "{summary}");
    assert!(
        summary.contains("**Plan evaluation:** 1.23s total"),
        "{summary}"
    );
    assert!(summary.contains("eval 0.89s"), "{summary}");
    assert!(summary.contains("**Build time:** 6.70s"), "{summary}");
    assert!(
        summary.contains("**Runner queue wait:** 5.00s"),
        "{summary}"
    );
    assert!(summary.contains("`a` | cached"), "{summary}");
    assert!(
        summary.contains("build_store (https://github.com/owner/repo/actions/runs/42)"),
        "{summary}"
    );
    assert!(summary.contains("`b` | built"), "{summary}");
    assert!(summary.contains("`dep-b`"), "{summary}");
    assert!(summary.contains("`c` | flaked"), "{summary}");
    assert!(summary.contains("leg 2 (2 attempts)"), "{summary}");
    assert!(summary.contains("`agents` | skipped"), "{summary}");
    assert!(summary.contains("### Plan outputs (eval)"), "{summary}");
    assert!(
        summary.contains("`checks.x86_64-linux.c` | yes | 0.55s"),
        "{summary}"
    );
    assert!(summary.contains("### Jobs & Disk"), "{summary}");
    assert!(summary.contains("`plan` | pass"), "{summary}");
    assert!(summary.contains("25.00 GiB -> 24.00 GiB"), "{summary}");
    assert!(summary.contains("20.00 GiB -> 18.00 GiB"), "{summary}");
}

struct PredicateCase<'a> {
    name: &'a str,
    verdict: GateVerdict,
    why: &'a str,
    revision: Option<Revision>,
    skip: &'a str,
    gate: Option<serde_json::Value>,
}

fn run_workflow_jq(
    jq_prog: &std::path::Path,
    case: &PredicateCase<'_>,
    res: &GateResult,
) -> (String, String) {
    let tree = res.tree.git_tree.as_deref().unwrap();
    let sha256 = res.log.as_ref().unwrap().sha256.as_str();
    let artifact = res.log.as_ref().unwrap().artifact.as_str();
    let rev_json = case
        .revision
        .as_ref()
        .map_or_else(|| "null".to_owned(), |r| serde_json::to_string(r).unwrap());
    let gate_json = case
        .gate
        .as_ref()
        .map_or_else(|| "null".to_owned(), |g| serde_json::to_string(g).unwrap());

    let checks_json = match case.verdict {
        GateVerdict::Pass => {
            let mut names: Vec<&str> = res.checks.iter().map(|c| c.name.as_str()).collect();
            names.sort_unstable();
            names.dedup();
            serde_json::to_string(&names).unwrap()
        }
        GateVerdict::Fail | GateVerdict::Error => "null".to_owned(),
    };

    // Exact jq filter from `.github/workflows/flake-check.yml` lines 680-687.
    let jq_pretty = Command::new(jq_prog)
        .args([
            "-n",
            "--arg", "result", case.verdict.as_str(),
            "--arg", "why", case.why,
            "--argjson", "revision", &rev_json,
            "--arg", "tree", tree,
            "--arg", "skip", case.skip,
            "--arg", "sha256", sha256,
            "--arg", "artifact", artifact,
            "--argjson", "gate", &gate_json,
            "--argjson", "checks", &checks_json,
            r#"{$result, $revision, $tree, skipped: ($skip | split(" ") | map(select(. != ""))), log: {$sha256, $artifact}}
               + (if $why == "" then {} else {error: $why} end)
               + (if $checks == null then {} else {$checks} end)
               + if $gate == null then {} else {$gate} end"#,
        ])
        .output()
        .unwrap();
    assert!(
        jq_pretty.status.success(),
        "jq pretty failed on {}",
        case.name
    );
    let expected_pretty = String::from_utf8(jq_pretty.stdout).unwrap();

    let mut child = Command::new(jq_prog)
        .args(["-c", "."])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(expected_pretty.as_bytes())
        .unwrap();
    let jq_compact = child.wait_with_output().unwrap();
    assert!(jq_compact.status.success());
    (
        expected_pretty,
        String::from_utf8(jq_compact.stdout).unwrap(),
    )
}

fn assert_predicate_matches_jq(
    jq_prog: &std::path::Path,
    plan: &GatePlan,
    bytes: &[u8],
    digest: &str,
    case: &PredicateCase<'_>,
) {
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let mut l1 = leg_result(plan, digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    let l2 = leg_result(plan, digest, 2, "c", c_drv, LegCheckOutcome::Built, 1);
    match case.verdict {
        GateVerdict::Pass => {}
        GateVerdict::Fail => {
            l1.status = GateVerdict::Fail;
            l1.checks[0].outcome = LegCheckOutcome::Failed;
        }
        GateVerdict::Error => {
            l1.status = GateVerdict::Error;
            l1.error = Some(case.why.to_owned());
        }
    }
    let mut inputs = base_join_inputs(bytes.to_vec(), digest.to_owned(), vec![l1, l2]);
    inputs.revision = case.revision.clone();
    inputs.gate = case.gate.clone();
    inputs.skip_override = Some(
        case.skip
            .split(' ')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
    );
    let mut res: GateResult = join_plan(inputs).unwrap();
    if case.verdict == GateVerdict::Error {
        res.error = Some(case.why.to_owned());
    }

    let (expected_pretty, expected_compact) = run_workflow_jq(jq_prog, case, &res);
    assert_eq!(
        res.predicate_pretty_json().unwrap(),
        expected_pretty,
        "pretty predicate mismatch for {}",
        case.name
    );
    assert_eq!(
        res.predicate_compact_json().unwrap(),
        expected_compact,
        "compact predicate mismatch for {}",
        case.name
    );

    let subject = res.subject_text().unwrap();
    match &case.revision {
        Some(r) => assert_eq!(
            subject,
            format!("conary revision v1\n{}\n{}\n", r.base, r.head)
        ),
        None => assert_eq!(
            subject,
            format!("conary commit v1\n{}\n", res.commit.as_deref().unwrap())
        ),
    }
}

/// Invoke the exact `jq` expressions from `.github/workflows/flake-check.yml`'s
/// `subject` step and assert our unified result file produces byte-for-byte
/// identical pretty (`predicate.json`) and compact (`conary-attestation`) JSON
/// across pass, fail, error, skipped checks, commit/revision subjects, and gate
/// identity.
#[test]
fn predicate_is_byte_for_byte_identical_to_workflow_jq() {
    let jq_prog = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join("jq"))
        .find(|p| p.is_file())
        .expect("jq must be on PATH for byte-for-byte predicate comparison");

    let gate_with_builds: serde_json::Value = serde_json::from_str(
        r#"{"builds":{"public-key":"machine-1:K","url":"https://builds.example/builds"},"inputs":{"build-skip":["agents"],"eval-apart":true,"flaky":true,"install-nix":true,"legs":4,"runner":"ubuntu-latest"},"source":"tree","workflow":{"commit":"1111111111111111111111111111111111111111","file":".github/workflows/flake-check.yml","repository":"FieldmouseWorks/burrow","tree":"2222222222222222222222222222222222222222"}}"#,
    )
    .unwrap();
    let gate_without_builds: serde_json::Value = serde_json::from_str(
        r#"{"inputs":{"build-skip":[],"eval-apart":false,"flaky":false,"install-nix":false,"legs":1,"runner":"self-hosted"},"source":"commit","workflow":{"commit":"3333333333333333333333333333333333333333","file":".github/workflows/flake-check.yml","repository":"FieldmouseWorks/burrow","tree":"4444444444444444444444444444444444444444"}}"#,
    )
    .unwrap();

    let cases = [
        PredicateCase {
            name: "pass_commit_no_gate",
            verdict: GateVerdict::Pass,
            why: "",
            revision: None,
            skip: "",
            gate: None,
        },
        PredicateCase {
            name: "pass_commit_skipped_with_gate_builds",
            verdict: GateVerdict::Pass,
            why: "",
            revision: None,
            skip: "agents",
            gate: Some(gate_with_builds.clone()),
        },
        PredicateCase {
            name: "pass_revision_multi_skip_with_gate",
            verdict: GateVerdict::Pass,
            why: "",
            revision: Some(Revision {
                base: "c".repeat(40),
                head: "d".repeat(40),
            }),
            skip: "zeta alpha",
            gate: Some(gate_without_builds),
        },
        PredicateCase {
            name: "fail_commit_skipped_no_gate",
            verdict: GateVerdict::Fail,
            why: "",
            revision: None,
            skip: "agents",
            gate: None,
        },
        PredicateCase {
            name: "error_revision_special_chars_with_gate",
            verdict: GateVerdict::Error,
            why: "couldn't write \"its\" log: 100% full",
            revision: Some(Revision {
                base: "c".repeat(40),
                head: "d".repeat(40),
            }),
            skip: "",
            gate: Some(gate_with_builds),
        },
        PredicateCase {
            name: "error_commit_flaky_unfiled_no_gate",
            verdict: GateVerdict::Error,
            why: "its flaky checks' report couldn't be filed (docs/CANON.md#flaky-tests)",
            revision: None,
            skip: "",
            gate: None,
        },
    ];

    let (plan, bytes, digest) = sample_plan();
    for case in &cases {
        assert_predicate_matches_jq(&jq_prog, &plan, &bytes, &digest, case);
    }

    // Passing flake with zero checks emits `"checks": []`, matching `checks.json = []`.
    let (mut empty_plan, _, _) = sample_plan();
    empty_plan.checks.clear();
    empty_plan.legs.clear();
    empty_plan.summary.total_checks = 0;
    empty_plan.summary.cached_checks = 0;
    empty_plan.summary.skipped_checks = 0;
    empty_plan.summary.checks_to_build = 0;
    empty_plan.summary.leg_derivations_to_build = 0;
    empty_plan.summary.leg_count = 0;
    empty_plan.summary.nothing_to_build = true;
    let empty_bytes = canonical_json(&empty_plan).unwrap();
    let empty_digest = plan_digest(&empty_bytes);
    let empty_res = join_plan(base_join_inputs(empty_bytes, empty_digest, Vec::new())).unwrap();
    let empty_case = PredicateCase {
        name: "pass_zero_checks_no_gate",
        verdict: GateVerdict::Pass,
        why: "",
        revision: None,
        skip: "",
        gate: None,
    };
    let (expected_pretty, expected_compact) = run_workflow_jq(&jq_prog, &empty_case, &empty_res);
    assert_eq!(empty_res.predicate_pretty_json().unwrap(), expected_pretty);
    assert_eq!(
        empty_res.predicate_compact_json().unwrap(),
        expected_compact
    );
}

#[test]
fn disk_parsers_and_leg_nix_config_work() {
    assert_eq!(parse_stat_free_bytes("100 4096\n"), Some(409_600));
    assert_eq!(parse_stat_free_bytes("bad"), None);
    let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/nvme0 10000 2000 8000 20% /\n";
    assert_eq!(parse_df_free_bytes(df), Some(8000 * 1024));

    let cfg = leg_nix_config("extra-substituters = https://x", 3600, Some(900), true);
    assert!(cfg.contains("extra-substituters = https://x"), "{cfg}");
    assert!(cfg.contains("max-silent-time = 3600"), "{cfg}");
    assert!(cfg.contains("timeout = 900"), "{cfg}");
    assert!(cfg.contains("accept-flake-config = false"), "{cfg}");
    assert!(cfg.contains("sandbox = true"), "{cfg}");
}

#[test]
fn combine_logs_and_sha256_file_stream_across_multiple_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let shared_p = dir.path().join("shared.log");
    let empty_shared_p = dir.path().join("empty-shared.log");
    let leg1_p = dir.path().join("leg-1.log");
    let leg2_p = dir.path().join("leg-2.log");

    // Exceed LOG_STREAM_BUF_BYTES (64 KiB) per file to exercise multi-chunk streaming.
    let shared_bytes = b"shared-line\n".repeat(7000);
    let leg1_bytes = b"leg1-output\n".repeat(7000);
    let leg2_bytes = b"leg2-output\n".repeat(7000);
    std::fs::write(&shared_p, &shared_bytes).unwrap();
    std::fs::write(&empty_shared_p, b"").unwrap();
    std::fs::write(&leg1_p, &leg1_bytes).unwrap();
    std::fs::write(&leg2_p, &leg2_bytes).unwrap();

    let mut leg_logs = BTreeMap::new();
    leg_logs.insert(1, leg1_p);
    leg_logs.insert(2, leg2_p);

    let out_err = dir.path().join("combined-err.log");
    let digest = combine_logs(
        2,
        Some(&shared_p),
        &leg_logs,
        &out_err,
        GateVerdict::Error,
        Some("disk full"),
        None,
    )
    .unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(b"shared cold builds:\n");
    expected.extend_from_slice(&shared_bytes);
    expected.extend_from_slice(b"leg 1 of 2:\n");
    expected.extend_from_slice(&leg1_bytes);
    expected.extend_from_slice(b"leg 2 of 2:\n");
    expected.extend_from_slice(&leg2_bytes);
    expected.extend_from_slice(b"\nflake-check: error: disk full\n");

    let actual = std::fs::read(&out_err).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(digest, plan_digest(&expected));
    assert_eq!(sha256_file(&out_err).unwrap(), digest);

    // Empty shared log must not emit the "shared cold builds:\n" header.
    let out_pass = dir.path().join("combined-pass.log");
    let digest_pass = combine_logs(
        2,
        Some(&empty_shared_p),
        &leg_logs,
        &out_pass,
        GateVerdict::Pass,
        None,
        None,
    )
    .unwrap();
    let actual_pass = std::fs::read(&out_pass).unwrap();
    assert!(!actual_pass.starts_with(b"shared cold builds:\n"));
    assert_eq!(digest_pass, plan_digest(&actual_pass));
    assert_eq!(sha256_file(&out_pass).unwrap(), digest_pass);
}

#[test]
fn join_merges_extra_degradations_with_leg_degradations() {
    let (plan, bytes, digest) = sample_plan();
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let l1 = leg_result(&plan, &digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Built, 1);
    let mut inputs = base_join_inputs(bytes, digest, vec![l1, l2]);
    inputs.extra_degradations = vec![crate::builds::DEGRADED_BUILDS_FALLBACK.to_owned()];
    let res = join_plan(inputs).unwrap();
    assert_eq!(res.result, GateVerdict::Pass);
    assert_eq!(res.degradations, vec!["degraded/builds-fallback"]);
    let summary = res.render_step_summary();
    assert!(
        summary.contains("- **Degradations:** `degraded/builds-fallback`"),
        "{summary}"
    );
}

#[test]
fn single_options_resolve_paths_anchors_relative_paths_to_caller_cwd() {
    let cwd = std::path::Path::new("/caller/work");
    let opts = crate::single::SingleOptions {
        flake: std::path::PathBuf::from("../repo"),
        system: None,
        skip: Vec::new(),
        build_store: None,
        build_store_key: None,
        tree_override: None,
        gate_file: Some(std::path::PathBuf::from("gate.json")),
        commit: None,
        revision: None,
        out: Some(std::path::PathBuf::from("rel/result.json")),
        plan_out: Some(std::path::PathBuf::from("rel/plan.json")),
        log: Some(std::path::PathBuf::from("rel/run.log")),
        log_artifact: None,
        summary_out: Some(std::path::PathBuf::from("rel/summary.md")),
        predicate_out: Some(std::path::PathBuf::from("rel/pred.json")),
        predicate_compact_out: Some(std::path::PathBuf::from("/abs/pred.compact.json")),
        subject_out: Some(std::path::PathBuf::from("rel/subject.txt")),
        error_out: None,
        queue_wait_ms: None,
        max_silent_time: 3600,
        build_timeout: None,
        run_timeout: 10800,
        flaky_expired: Some(std::path::PathBuf::from("rel/expired")),
        flaky_report: Some(std::path::PathBuf::from("rel/report.jsonl")),
        flaky_filed: None,
        tree_source: true,
    };
    let resolved = opts.resolve_paths(cwd);
    assert_eq!(
        resolved.flake,
        std::path::PathBuf::from("/caller/work/../repo")
    );
    assert_eq!(
        resolved.gate_file.as_deref(),
        Some(std::path::Path::new("/caller/work/gate.json"))
    );
    assert_eq!(
        resolved.out.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/result.json"))
    );
    assert_eq!(
        resolved.plan_out.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/plan.json"))
    );
    assert_eq!(
        resolved.log.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/run.log"))
    );
    assert_eq!(
        resolved.summary_out.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/summary.md"))
    );
    assert_eq!(
        resolved.predicate_out.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/pred.json"))
    );
    assert_eq!(
        resolved.predicate_compact_out.as_deref(),
        Some(std::path::Path::new("/abs/pred.compact.json"))
    );
    assert_eq!(
        resolved.subject_out.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/subject.txt"))
    );
    assert_eq!(
        resolved.flaky_expired.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/expired"))
    );
    assert_eq!(
        resolved.flaky_report.as_deref(),
        Some(std::path::Path::new("/caller/work/rel/report.jsonl"))
    );
}

#[test]
fn join_plan_combine_logs_and_emit_outputs_enforce_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let sample_log = dir.path().join("leg-1.log");
    std::fs::write(&sample_log, b"hello\n").unwrap();
    let past = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);

    let hash_err = crate::result::sha256_file_until(&sample_log, Some(past)).unwrap_err();
    assert!(hash_err.to_string().contains("ran past its"), "{hash_err}");

    let mut leg_logs = BTreeMap::new();
    leg_logs.insert(1, sample_log);
    let combined_p = dir.path().join("combined.log");
    let combine_err = combine_logs(
        1,
        None,
        &leg_logs,
        &combined_p,
        GateVerdict::Pass,
        None,
        Some(past),
    )
    .unwrap_err();
    assert!(
        combine_err.to_string().contains("ran past its"),
        "{combine_err}"
    );
    assert!(!combined_p.exists());

    let (plan, bytes, digest) = sample_plan();
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let l1 = leg_result(&plan, &digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Built, 1);
    let mut inputs = base_join_inputs(bytes.clone(), digest.clone(), vec![l1.clone(), l2.clone()]);
    inputs.deadline = Some(past);
    let join_err = join_plan(inputs).unwrap_err();
    assert!(join_err.to_string().contains("ran past its"), "{join_err}");

    let res = join_plan(base_join_inputs(bytes, digest, vec![l1, l2])).unwrap();
    let out_p = dir.path().join("result.json");
    let sum_p = dir.path().join("summary.md");
    let emit_err = crate::result::emit_outputs(
        &res,
        Some(&out_p),
        Some(&sum_p),
        None,
        None,
        None,
        Some(past),
    )
    .unwrap_err();
    assert!(emit_err.to_string().contains("ran past its"), "{emit_err}");
    assert!(!out_p.exists());
    assert!(!sum_p.exists());
}

#[test]
fn summary_renders_batch_for_unmeasured_built_checks_and_dash_for_unbuilt() {
    let (plan, bytes, digest) = sample_plan();
    let b_drv = &plan.checks[2].drv;
    let c_drv = &plan.checks[3].drv;
    let mut l1 = leg_result(&plan, &digest, 1, "b", b_drv, LegCheckOutcome::Built, 1);
    l1.checks[0].duration_ms = None;
    let l2 = leg_result(&plan, &digest, 2, "c", c_drv, LegCheckOutcome::Flaked, 2);
    let res = join_plan(base_join_inputs(bytes, digest, vec![l1, l2])).unwrap();
    assert_eq!(res.checks[0].duration_ms, None);
    assert_eq!(res.checks[1].duration_ms, None);
    assert_eq!(res.checks[2].duration_ms, None);
    assert_eq!(res.checks[3].duration_ms, Some(4200));

    let summary = res.render_step_summary();
    assert!(
        summary.contains("| `a` | cached | 0.20s | - |"),
        "{summary}"
    );
    assert!(
        summary.contains("| `agents` | skipped | 0.30s | - |"),
        "{summary}"
    );
    assert!(
        summary.contains("| `b` | built | 0.45s | batch |"),
        "{summary}"
    );
    assert!(
        summary.contains("| `c` | flaked | 0.55s | 4.20s |"),
        "{summary}"
    );
}

#[test]
fn join_passes_with_shared_cold_drvs_when_shared_result_omitted() {
    let (mut plan, _, _) = sample_plan();
    let shared_dep = "/nix/store/66666666666666666666666666666666-shared-dep.drv".to_owned();
    plan.shared_cold.push(crate::planner::SharedColdDrv {
        drv: shared_dep.clone(),
        name: "shared-dep".to_owned(),
        outputs: mk_out_map('6', "shared-dep"),
        needed_by: vec!["b".to_owned(), "c".to_owned()],
        is_root: true,
    });
    plan.summary.shared_cold_drvs = 1;
    plan.checks[2].shared_cold_drvs.push(shared_dep.clone());
    plan.checks[3].shared_cold_drvs.push(shared_dep);

    let bytes = canonical_json(&plan).unwrap();
    let digest = plan_digest(&bytes);
    let l1 = leg_result(
        &plan,
        &digest,
        1,
        "b",
        &plan.checks[2].drv,
        LegCheckOutcome::Built,
        1,
    );
    let l2 = leg_result(
        &plan,
        &digest,
        2,
        "c",
        &plan.checks[3].drv,
        LegCheckOutcome::Built,
        1,
    );
    let mut inputs = base_join_inputs(bytes, digest, vec![l1, l2]);
    inputs.shared_build_status = None;
    inputs.shared_build_ms = 0;

    let res = join_plan(inputs).unwrap();
    assert_eq!(res.result, GateVerdict::Pass);
    assert_eq!(res.shared_cold.len(), 1);
    assert_eq!(res.timing.shared_build_ms, 0);
}

#[test]
fn parse_leg_dir_name_handles_plan_scoped_attempts_and_legacy_names() {
    use crate::join_cli::{ParsedLegDir, parse_leg_dir_name};

    let dig = "a".repeat(64);
    assert_eq!(
        parse_leg_dir_name(&format!(
            "flake-leg-{dig}-4-a2-00000000-0000-4000-8000-000000000000"
        ))
        .unwrap(),
        Some(ParsedLegDir {
            digest: Some(dig.clone()),
            leg: 4,
            attempt: Some(2),
        })
    );
    assert_eq!(
        parse_leg_dir_name("flake-leg-4-a1-ffffffff-ffff-4fff-8fff-ffffffffffff").unwrap(),
        Some(ParsedLegDir {
            digest: None,
            leg: 4,
            attempt: Some(1),
        })
    );
    assert_eq!(
        parse_leg_dir_name("flake-leg-4-a10-00000000-0000-4000-8000-000000000000").unwrap(),
        Some(ParsedLegDir {
            digest: None,
            leg: 4,
            attempt: Some(10),
        })
    );
    // Legacy single-attempt formats (no attempt tag).
    assert_eq!(
        parse_leg_dir_name("flake-leg-1-u").unwrap(),
        Some(ParsedLegDir {
            digest: None,
            leg: 1,
            attempt: None,
        })
    );
    assert_eq!(
        parse_leg_dir_name("flake-leg-2-test").unwrap(),
        Some(ParsedLegDir {
            digest: None,
            leg: 2,
            attempt: None,
        })
    );
    // A legacy UUID whose first 8-hex-char segment happens to be `a` + 7 digits
    // must not be misread as an attempt tag.
    assert_eq!(
        parse_leg_dir_name("flake-leg-4-a1234567-1234-4123-8123-123456789abc").unwrap(),
        Some(ParsedLegDir {
            digest: None,
            leg: 4,
            attempt: None,
        })
    );
    // Attempt 0 is invalid and rejected.
    let err = parse_leg_dir_name("flake-leg-4-a0-uuid").unwrap_err();
    assert!(err.to_string().contains("invalid attempt 0"), "{err}");
}

#[test]
fn leg_parse_args_reads_run_attempt_from_flag_and_env() {
    let base = ["--plan", "plan.json", "--plan-digest", "abc", "--leg", "2"].map(String::from);
    let opts = crate::leg::parse_args(&base, |_| None).unwrap().unwrap();
    assert_eq!(opts.run_attempt, None);

    let opts = crate::leg::parse_args(&base, |k| {
        (k == "GITHUB_RUN_ATTEMPT").then(|| "2".to_owned())
    })
    .unwrap()
    .unwrap();
    assert_eq!(opts.run_attempt, Some(2));

    let mut with_flag = base.to_vec();
    with_flag.extend(["--run-attempt".to_owned(), "3".to_owned()]);
    let opts = crate::leg::parse_args(&with_flag, |k| {
        (k == "GITHUB_RUN_ATTEMPT").then(|| "1".to_owned())
    })
    .unwrap()
    .unwrap();
    assert_eq!(opts.run_attempt, Some(3));

    let err = crate::leg::parse_args(&base, |k| {
        (k == "GITHUB_RUN_ATTEMPT").then(|| "0".to_owned())
    })
    .unwrap_err();
    assert!(err.to_string().contains("at least 1"), "{err}");
}

fn write_leg_artifact_dir(
    legs_dir: &std::path::Path,
    name: &str,
    lr: &LegResult,
    log_body: &str,
    flaky_failed: bool,
) {
    let d = legs_dir.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let log_path = d.join("leg.log");
    std::fs::write(&log_path, log_body).unwrap();
    let mut with_sha = lr.clone();
    with_sha.log_sha256 = Some(sha256_file(&log_path).unwrap());
    std::fs::write(
        d.join("leg-result.json"),
        serde_json::to_vec_pretty(&with_sha).unwrap(),
    )
    .unwrap();
    if flaky_failed {
        std::fs::write(d.join("flaky-failed"), "").unwrap();
    }
}

#[test]
fn join_legs_dir_picks_highest_attempt_regardless_of_uuid_order_and_ignores_stale_flaky_failed() {
    let (plan, bytes, digest) = sample_plan();
    let dir = tempfile::tempdir().unwrap();
    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, &bytes).unwrap();
    let legs_dir = dir.path().join("legs");

    // Leg 1 passed on attempt 1.
    let mut l1 = leg_result(
        &plan,
        &digest,
        1,
        "b",
        &plan.checks[2].drv,
        LegCheckOutcome::Built,
        1,
    );
    l1.run_attempt = Some(1);
    write_leg_artifact_dir(
        &legs_dir,
        &format!("flake-leg-{digest}-1-a1-11111111-1111-4111-8111-111111111111"),
        &l1,
        "leg 1 attempt 1 ok\n",
        false,
    );

    // Leg 2 FAILED on attempt 1 with a UUID sorting lexicographically AFTER
    // attempt 2's UUID, plus a stale `flaky-failed` marker and distinct digest A.
    let mut l2_a1 = leg_result(
        &plan,
        &digest,
        2,
        "c",
        &plan.checks[3].drv,
        LegCheckOutcome::Failed,
        2,
    );
    l2_a1.run_attempt = Some(1);
    write_leg_artifact_dir(
        &legs_dir,
        &format!("flake-leg-{digest}-2-a1-ffffffff-ffff-4fff-8fff-ffffffffffff"),
        &l2_a1,
        "leg 2 attempt 1 FAILED\n",
        true,
    );

    // Leg 2 PASSED on attempt 2 with a UUID sorting lexicographically BEFORE
    // attempt 1's UUID, distinct digest B, and NO `flaky-failed` marker.
    let mut l2_a2 = leg_result(
        &plan,
        &digest,
        2,
        "c",
        &plan.checks[3].drv,
        LegCheckOutcome::Built,
        1,
    );
    l2_a2.run_attempt = Some(2);
    write_leg_artifact_dir(
        &legs_dir,
        &format!("flake-leg-{digest}-2-a2-00000000-0000-4000-8000-000000000000"),
        &l2_a2,
        "leg 2 attempt 2 PASSED\n",
        false,
    );

    let out_path = dir.path().join("result.json");
    let log_out = dir.path().join("flake.log");
    let args = [
        "--plan",
        plan_path.to_str().unwrap(),
        "--plan-digest",
        &digest,
        "--legs-dir",
        legs_dir.to_str().unwrap(),
        "--out",
        out_path.to_str().unwrap(),
        "--log-out",
        log_out.to_str().unwrap(),
    ]
    .map(String::from);
    assert!(crate::join_cli::cli(&args).unwrap());

    let res = crate::result::read_gate_result(&out_path).unwrap();
    assert_eq!(res.result, GateVerdict::Pass);
    assert_eq!(res.error, None);
    let combined = std::fs::read_to_string(&log_out).unwrap();
    assert!(combined.contains("leg 2 attempt 2 PASSED"), "{combined}");
    assert!(!combined.contains("leg 2 attempt 1 FAILED"), "{combined}");

    // Double-digit attempt 10 beats attempt 2 numerically even though "a10" < "a2".
    let mut l2_a10 = l2_a2.clone();
    l2_a10.run_attempt = Some(10);
    write_leg_artifact_dir(
        &legs_dir,
        &format!("flake-leg-{digest}-2-a10-00000000-0000-4000-8000-000000000000"),
        &l2_a10,
        "leg 2 attempt 10 PASSED\n",
        false,
    );
    assert!(crate::join_cli::cli(&args).unwrap());
    let combined10 = std::fs::read_to_string(&log_out).unwrap();
    assert!(
        combined10.contains("leg 2 attempt 10 PASSED"),
        "{combined10}"
    );
    assert!(
        !combined10.contains("leg 2 attempt 2 PASSED"),
        "{combined10}"
    );
}

#[test]
fn join_legs_dir_handles_crashed_earlier_attempt_and_fails_closed_on_ambiguous_or_broken_latest() {
    let (plan, bytes, digest) = sample_plan();
    let dir = tempfile::tempdir().unwrap();
    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, &bytes).unwrap();

    let mut l1 = leg_result(
        &plan,
        &digest,
        1,
        "b",
        &plan.checks[2].drv,
        LegCheckOutcome::Built,
        1,
    );
    l1.run_attempt = Some(1);
    let mut l2 = leg_result(
        &plan,
        &digest,
        2,
        "c",
        &plan.checks[3].drv,
        LegCheckOutcome::Built,
        1,
    );
    l2.run_attempt = Some(2);

    // 1. Attempt 1 wrote corrupt/truncated JSON + flaky-failed, attempt 2 succeeded -> passes.
    let d1 = dir.path().join("case1");
    let l1_dir = d1.join("flake-leg-1-a1-uuid");
    let l2_a1_dir = d1.join("flake-leg-2-a1-ffff");
    let l2_a2_dir = d1.join("flake-leg-2-a2-0000");
    for d in [&l1_dir, &l2_a1_dir, &l2_a2_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(
        l1_dir.join("leg-result.json"),
        serde_json::to_vec(&l1).unwrap(),
    )
    .unwrap();
    std::fs::write(l2_a1_dir.join("leg-result.json"), "{truncated").unwrap();
    std::fs::write(l2_a1_dir.join("flaky-failed"), "").unwrap();
    std::fs::write(
        l2_a2_dir.join("leg-result.json"),
        serde_json::to_vec(&l2).unwrap(),
    )
    .unwrap();
    let sel = crate::join_cli::select_leg_artifacts(&d1).unwrap();
    assert_eq!(sel.leg_results.len(), 2);
    assert!(!sel.flaky_failed);

    // 2. Attempt 1 passed, attempt 2 crashed before writing leg-result.json -> fails closed.
    let d2 = dir.path().join("case2");
    let a1_ok = d2.join("flake-leg-2-a1-ffff");
    let a2_empty = d2.join("flake-leg-2-a2-0000");
    std::fs::create_dir_all(&a1_ok).unwrap();
    std::fs::create_dir_all(&a2_empty).unwrap();
    let mut l2_a1 = l2.clone();
    l2_a1.run_attempt = Some(1);
    std::fs::write(
        a1_ok.join("leg-result.json"),
        serde_json::to_vec(&l2_a1).unwrap(),
    )
    .unwrap();
    let err = crate::join_cli::select_leg_artifacts(&d2).unwrap_err();
    assert!(err.to_string().contains("missing leg-result.json"), "{err}");

    // 3. Duplicate artifacts for the same leg at the same attempt -> fails closed.
    let d3 = dir.path().join("case3");
    for name in ["flake-leg-2-a2-1111", "flake-leg-2-a2-2222"] {
        let p = d3.join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("leg-result.json"), serde_json::to_vec(&l2).unwrap()).unwrap();
    }
    let err = crate::join_cli::select_leg_artifacts(&d3).unwrap_err();
    assert!(
        err.to_string()
            .contains("duplicate result for leg 2 (attempt 2)"),
        "{err}"
    );

    // 4. Directory attempt tag disagrees with leg-result.json run_attempt -> fails closed.
    let d4 = dir.path().join("case4");
    let mismatch = d4.join("flake-leg-2-a3-uuid");
    std::fs::create_dir_all(&mismatch).unwrap();
    std::fs::write(
        mismatch.join("leg-result.json"),
        serde_json::to_vec(&l2).unwrap(),
    )
    .unwrap();
    let err = crate::join_cli::select_leg_artifacts(&d4).unwrap_err();
    assert!(err.to_string().contains("attempt mismatch"), "{err}");

    // 5. Duplicate `--leg-log` for the same leg on CLI -> fails closed instead of silently overwriting.
    let dup_args = [
        "--plan",
        plan_path.to_str().unwrap(),
        "--plan-digest",
        &digest,
        "--leg-log",
        "1=/tmp/a.log",
        "--leg-log",
        "1=/tmp/b.log",
    ]
    .map(String::from);
    let err = crate::join_cli::cli(&dup_args).unwrap_err();
    assert!(
        err.to_string().contains("duplicate --leg-log for leg 1"),
        "{err}"
    );
}

#[test]
fn join_legs_dir_handles_single_leg_flat_download() {
    let (mut plan, _, _) = sample_plan();
    plan.legs.truncate(1);
    plan.checks.retain(|c| c.name != "c");
    plan.summary.total_checks -= 1;
    let bytes = canonical_json(&plan).unwrap();
    let digest = plan_digest(&bytes);
    let dir = tempfile::tempdir().unwrap();
    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, &bytes).unwrap();
    let legs_dir = dir.path().join("legs");
    std::fs::create_dir_all(&legs_dir).unwrap();

    // When actions/download-artifact matches a single leg artifact with `pattern`,
    // it extracts `leg-result.json` and `leg.log` directly into `legs_dir`
    // without a `flake-leg-*` subdirectory.
    let mut l1 = leg_result(
        &plan,
        &digest,
        1,
        "b",
        &plan.checks[2].drv,
        LegCheckOutcome::Built,
        1,
    );
    l1.run_attempt = Some(2);
    let log_path = legs_dir.join("leg.log");
    std::fs::write(&log_path, "single leg ok\n").unwrap();
    l1.log_sha256 = Some(sha256_file(&log_path).unwrap());
    std::fs::write(
        legs_dir.join("leg-result.json"),
        serde_json::to_vec_pretty(&l1).unwrap(),
    )
    .unwrap();

    let out_path = dir.path().join("result.json");
    let log_out = dir.path().join("flake.log");
    let args = [
        "--plan",
        plan_path.to_str().unwrap(),
        "--plan-digest",
        &digest,
        "--legs-dir",
        legs_dir.to_str().unwrap(),
        "--out",
        out_path.to_str().unwrap(),
        "--log-out",
        log_out.to_str().unwrap(),
    ]
    .map(String::from);
    assert!(crate::join_cli::cli(&args).unwrap());

    let res = crate::result::read_gate_result(&out_path).unwrap();
    assert_eq!(res.result, GateVerdict::Pass);
    assert_eq!(res.error, None);
    let combined = std::fs::read_to_string(&log_out).unwrap();
    assert!(combined.contains("single leg ok"), "{combined}");
}
