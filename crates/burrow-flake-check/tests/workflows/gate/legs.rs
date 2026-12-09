//! Stage 2 `plan` -> build-only `leg` -> `gate` (`join`) workflow steps:
//! - `plan` evaluates the flake once, builds derivations shared cold across
//!   multiple checks before any leg starts, exports planned `.drv` closures
//!   with a SHA-256 digest, and emits a dynamic leg matrix sized
//!   `min(derivations_to_build, max_legs)` using `vars.BURROW_MAX_LEGS` with
//!   fallback to `inputs.legs` (including caps above 12, and zero legs when
//!   there is nothing to build);
//! - each `leg` evaluates nothing, verifies the plan and `.drv` archive
//!   digests, builds only its assigned share, and writes `leg-result.json` +
//!   `leg.log`;
//! - `gate` (`join`) verifies every planned build and tree match (including
//!   zero-leg runs and shared-build failures), writes the unified result file
//!   `result.json`, and prints the step summary from it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use super::{Gate, Run};
use crate::harness::read;

fn parse_outputs(raw: &str) -> BTreeMap<String, String> {
    raw.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

/// Run the workflow's `plan` step on `flake_dir`, returning its outputs and
/// Nix calls.
fn run_plan_step(
    g: &Gate,
    flake_dir: &Path,
    plan_temp: &Path,
    extra: &[(&str, &str)],
) -> (crate::harness::Ran, BTreeMap<String, String>, Vec<String>) {
    let mut env = vec![
        ("SKIP", ""),
        ("LEGS", "4"),
        ("BURROW_MAX_LEGS", ""),
        ("CAN_SHARE_COLD", "true"),
        ("TREE_SOURCE", "false"),
        ("BUILDS", ""),
        ("BUILDS_SUBSTITUTER", ""),
        ("BURROW_BUILDS_PUBLIC_KEY", ""),
    ];
    env.extend_from_slice(extra);
    let (ran, calls) = g.run_wf_step("plan", "plan", flake_dir, plan_temp, &env);
    let outs = parse_outputs(&ran.outputs);
    (ran, outs, calls)
}

/// Stage 2 `plan` evaluates once and emits a dynamic leg matrix sized
/// `min(derivations_to_build, max_legs)`, honoring `BURROW_MAX_LEGS` with
/// fallback to `LEGS` (`inputs.legs`) and supporting caps beyond 12.
#[test]
fn plan_evaluates_once_and_emits_dynamic_matrix_with_max_legs_fallback() {
    let g = Gate::new();
    let d = g.flake(
        r#"{
      checks.${system} = {
        a = drv "a"; b = drv "b"; c = drv "c"; d = drv "d"; vm = drv "vm";
      };
      packages.${system}.p = drv "p";
      nixosConfigurations.box.config.system.build.toplevel = drv "box";
    }"#,
    );

    // 4 buildable checks (vm skipped): BURROW_MAX_LEGS=2 caps to 2 legs even
    // when inputs.legs is 8.
    let t1 = g.s.mkdtemp();
    let (r1, o1, calls1) = run_plan_step(
        &g,
        &d,
        &t1,
        &[("SKIP", "vm"), ("LEGS", "8"), ("BURROW_MAX_LEGS", "2")],
    );
    assert_eq!(r1.code, 0, "{}", r1.said());
    assert_eq!(calls1[0], "eval plan", "{calls1:?}");
    // The seven outputs, in two evaluations, four at most each.
    let mut batches1 = super::batches(&calls1);
    batches1.sort_unstable();
    assert_eq!(batches1, ["0 1 2 3", "4 5 6"], "{calls1:?}");
    assert_eq!(o1["status"], "pass");
    assert_eq!(o1["legs"], "[1,2]");
    assert_eq!(o1["leg-count"], "2");
    assert_eq!(o1["has-legs"], "true");
    assert!(!o1["digest"].is_empty());
    assert!(!o1["drvs-digest"].is_empty());

    // Empty BURROW_MAX_LEGS falls back to LEGS (`inputs.legs`): LEGS=3 -> 3 legs.
    let t2 = g.s.mkdtemp();
    let (r2, o2, _) = run_plan_step(
        &g,
        &d,
        &t2,
        &[("SKIP", "vm"), ("LEGS", "3"), ("BURROW_MAX_LEGS", "")],
    );
    assert_eq!(r2.code, 0, "{}", r2.said());
    assert_eq!(o2["legs"], "[1,2,3]");
    assert_eq!(o2["leg-count"], "3");

    // BURROW_MAX_LEGS > 12 (no old 12-leg static cap): 4 buildable checks with
    // cap 32 emits min(4, 32) = 4 legs.
    let t3 = g.s.mkdtemp();
    let (r3, o3, _) = run_plan_step(
        &g,
        &d,
        &t3,
        &[("SKIP", "vm"), ("LEGS", "1"), ("BURROW_MAX_LEGS", "32")],
    );
    assert_eq!(r3.code, 0, "{}", r3.said());
    assert_eq!(o3["legs"], "[1,2,3,4]");
    assert_eq!(o3["leg-count"], "4");
}

fn stage_plan_for_leg(plan_temp: &Path, leg_temp: &Path) {
    fs::create_dir_all(leg_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.json"),
        leg_temp.join("plan/plan.json"),
    );
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/drvs.export"),
        leg_temp.join("plan/drvs.export"),
    );
}

fn assert_tampered_digests_rejected(
    g: &Gate,
    d: &Path,
    plan_temp: &Path,
    plan_out: &BTreeMap<String, String>,
) {
    let bad_temp = g.s.mkdtemp();
    stage_plan_for_leg(plan_temp, &bad_temp);
    let zeros = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    for (label, p_dig, d_dig) in [
        ("tampered plan", zeros, plan_out["drvs-digest"].as_str()),
        ("tampered drv archive", plan_out["digest"].as_str(), zeros),
    ] {
        let (ran, calls) = g.run_wf_step(
            "leg",
            "leg",
            d,
            &bad_temp,
            &[
                ("PLAN_DIGEST", p_dig),
                ("DRVS_DIGEST", d_dig),
                ("LEG", "1"),
                ("TREE", &plan_out["tree"]),
                ("BUILDS", ""),
                ("BUILDS_SUBSTITUTER", ""),
                ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ],
        );
        assert_ne!(ran.code, 0, "{label}: {}", ran.said());
        assert!(
            ran.said().contains("digest mismatch"),
            "{label}: {}",
            ran.said()
        );
        assert!(calls.is_empty(), "{label} ran nix: {calls:?}");
    }
}

fn run_all_legs(
    g: &Gate,
    d: &Path,
    plan_temp: &Path,
    plan_out: &BTreeMap<String, String>,
    leg_ids: &[usize],
    join_temp: &Path,
) -> Vec<String> {
    let mut built_targets = Vec::new();
    for k in leg_ids {
        let leg_temp = g.s.mkdtemp();
        stage_plan_for_leg(plan_temp, &leg_temp);
        let k_s = k.to_string();
        let (ran, calls) = g.run_wf_step(
            "leg",
            "leg",
            d,
            &leg_temp,
            &[
                ("PLAN_DIGEST", &plan_out["digest"]),
                ("DRVS_DIGEST", &plan_out["drvs-digest"]),
                ("LEG", &k_s),
                ("TREE", &plan_out["tree"]),
                ("BUILDS", ""),
                ("BUILDS_SUBSTITUTER", ""),
                ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ],
        );
        assert_eq!(ran.code, 0, "leg {k}: {}", ran.said());
        assert!(
            calls.iter().all(|c| !c.starts_with("eval ")),
            "leg {k} evaluated the flake: {calls:?}"
        );
        for b in calls.iter().filter(|c| c.starts_with("build ")) {
            built_targets.extend(
                b.split_whitespace()
                    .filter(|t| t.ends_with(".drv^*"))
                    .map(|t| t.split_once('-').unwrap().1.to_owned()),
            );
        }
        let dst = join_temp.join("legs").join(format!("flake-leg-{k}-test"));
        fs::create_dir_all(&dst).unwrap();
        burrow_test::copy_file(
            leg_temp.join("leg-artifact/leg-result.json"),
            dst.join("leg-result.json"),
        );
        burrow_test::copy_file(leg_temp.join("leg-artifact/leg.log"), dst.join("leg.log"));
    }
    built_targets.sort();
    built_targets
}

/// Build-only legs evaluate nothing, verify plan and `.drv` digests before
/// building, build only their assigned share, and `gate` (`join`) combines
/// every leg into the unified result file, log, and step summary.
#[test]
fn build_only_legs_evaluate_nothing_and_verify_plan_and_drv_digests() {
    let g = Gate::new();
    let d = g.flake(
        r#"{
      checks.${system} = { a = drv "a"; b = drv "b"; c = drv "c"; d = drv "d"; vm = drv "vm"; };
      packages.${system}.p = drv "p";
    }"#,
    );
    let plan_temp = g.s.mkdtemp();
    let (planned, plan_out, _) = run_plan_step(
        &g,
        &d,
        &plan_temp,
        &[("SKIP", "vm"), ("LEGS", "3"), ("BURROW_MAX_LEGS", "3")],
    );
    assert_eq!(planned.code, 0, "{}", planned.said());
    let leg_ids: Vec<usize> = serde_json::from_str(&plan_out["legs"]).unwrap();
    assert_eq!(leg_ids, [1, 2, 3]);

    assert_tampered_digests_rejected(&g, &d, &plan_temp, &plan_out);

    let join_temp = g.s.mkdtemp();
    fs::create_dir_all(join_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.json"),
        join_temp.join("plan/plan.json"),
    );
    let built_targets = run_all_legs(&g, &d, &plan_temp, &plan_out, &leg_ids, &join_temp);
    assert_eq!(built_targets, ["a.drv^*", "b.drv^*", "c.drv^*", "d.drv^*"]);

    let (joined, join_calls) = g.run_wf_step(
        "gate",
        "gate",
        &d,
        &join_temp,
        &[
            ("PLAN_RESULT", "success"),
            ("PLAN_DIGEST", &plan_out["digest"]),
            ("PLAN_STATUS", "pass"),
            ("PLAN_ERROR", ""),
            ("PLAN_BUILDS_DEGRADED", "false"),
            ("PLAN_BUILDS_FALLBACK", "false"),
            ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
            ("SKIP", "vm"),
            ("BUILDS_SUBSTITUTER", ""),
        ],
    );
    assert_eq!(joined.code, 0, "{}", joined.said());
    assert!(join_calls.is_empty(), "join ran nix: {join_calls:?}");
    let result: serde_json::Value =
        serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap();
    assert_eq!(result["contract"], "burrow-flake-result/v1");
    assert_eq!(result["result"], "pass");
    assert_eq!(result["plan_digest"], plan_out["digest"]);
    let names: BTreeSet<&str> = result["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, BTreeSet::from(["a", "b", "c", "d", "vm"]));
    let log = read(&join_temp.join("flake.log"));
    assert!(
        log.contains("leg 1 of 3:") && log.contains("leg 3 of 3:"),
        "{log}"
    );
}

/// Shared cold derivations referenced by multiple checks are built once in
/// `plan`'s `shared` step before legs start; when `shared` fails, legs are
/// skipped and `join` records `result: "fail"` with zero leg results.
#[test]
fn shared_cold_derivations_built_once_before_legs_and_failure_skips_legs() {
    let g = Gate::new();
    let d = g.flake(
        r#"{
      checks.${system} =
        let
          shared = derivation {
            name = "shared-dep";
            inherit system;
            builder = "/bin/sh";
            args = [ "-c" "echo shared > $out" ];
          };
          using = name: derivation {
            inherit name system shared;
            builder = "/bin/sh";
            args = [ "-c" "cat $shared > $out" ];
          };
        in {
          a = using "a";
          b = using "b";
        };
    }"#,
    );
    let plan_temp = g.s.mkdtemp();
    let (planned, plan_out, _) = run_plan_step(&g, &d, &plan_temp, &[("LEGS", "2")]);
    assert_eq!(planned.code, 0, "{}", planned.said());
    assert_eq!(plan_out["shared-count"], "1", "{plan_out:?}");

    // Passing shared step builds shared-dep once and writes shared-result.json.
    let (shared_ok, shared_calls) = g.run_wf_step(
        "plan",
        "shared",
        &d,
        &plan_temp,
        &[
            ("PLAN_DIGEST", &plan_out["digest"]),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", ""),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
        ],
    );
    assert_eq!(shared_ok.code, 0, "{}", shared_ok.said());
    assert!(
        shared_calls
            .iter()
            .any(|c| c.starts_with("build ") && c.contains("-shared-dep.drv^*")),
        "{shared_calls:?}"
    );
    let shared_json: serde_json::Value =
        serde_json::from_str(&read(&plan_temp.join("plan-artifact/shared-result.json"))).unwrap();
    assert_eq!(shared_json["status"], "pass");

    // Failing shared step writes status=fail and exits non-zero; join with 0
    // leg results produces unified result=fail.
    let fail_temp = g.s.mkdtemp();
    let (planned2, plan_out2, _) = run_plan_step(&g, &d, &fail_temp, &[("LEGS", "2")]);
    assert_eq!(planned2.code, 0, "{}", planned2.said());
    let (shared_fail, _) = g.run_wf_step(
        "plan",
        "shared",
        &d,
        &fail_temp,
        &[
            ("PLAN_DIGEST", &plan_out2["digest"]),
            ("BUILD_FAIL", "-shared-dep.drv"),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", ""),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
        ],
    );
    assert_ne!(shared_fail.code, 0, "{}", shared_fail.said());
    let join_temp = g.s.mkdtemp();
    fs::create_dir_all(join_temp.join("plan")).unwrap();
    for f in ["plan.json", "shared-result.json", "shared.log"] {
        burrow_test::copy_file(
            fail_temp.join("plan-artifact").join(f),
            join_temp.join("plan").join(f),
        );
    }
    let (joined, _) = g.run_wf_step(
        "gate",
        "gate",
        &d,
        &join_temp,
        &[
            ("PLAN_RESULT", "failure"),
            ("PLAN_DIGEST", &plan_out2["digest"]),
            ("PLAN_STATUS", "pass"),
            ("PLAN_ERROR", ""),
            ("PLAN_BUILDS_DEGRADED", "false"),
            ("PLAN_BUILDS_FALLBACK", "false"),
            ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
            ("SKIP", ""),
            ("BUILDS_SUBSTITUTER", ""),
        ],
    );
    assert_ne!(joined.code, 0, "{}", joined.said());
    let result: serde_json::Value =
        serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap();
    assert_eq!(result["result"], "fail", "{result}");
}

/// When there is nothing to build (all checks skipped or already cached),
/// `plan` emits zero legs (`legs=[]`, `has-legs=false`) and `gate` (`join`)
/// passes cleanly with zero leg results.
#[test]
fn zero_leg_run_when_nothing_to_build_passes_join() {
    let g = Gate::new();
    let d = g.flake(r#"{ checks.${system}.vm = drv "vm"; packages.${system}.p = drv "p"; }"#);
    let plan_temp = g.s.mkdtemp();
    let (planned, plan_out, _) = run_plan_step(&g, &d, &plan_temp, &[("SKIP", "vm")]);
    assert_eq!(planned.code, 0, "{}", planned.said());
    assert_eq!(plan_out["legs"], "[]");
    assert_eq!(plan_out["leg-count"], "0");
    assert_eq!(plan_out["has-legs"], "false");

    let join_temp = g.s.mkdtemp();
    fs::create_dir_all(join_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.json"),
        join_temp.join("plan/plan.json"),
    );
    let (joined, _) = g.run_wf_step(
        "gate",
        "gate",
        &d,
        &join_temp,
        &[
            ("PLAN_RESULT", "success"),
            ("PLAN_DIGEST", &plan_out["digest"]),
            ("PLAN_STATUS", "pass"),
            ("PLAN_ERROR", ""),
            ("PLAN_BUILDS_DEGRADED", "false"),
            ("PLAN_BUILDS_FALLBACK", "false"),
            ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
            ("SKIP", "vm"),
            ("BUILDS_SUBSTITUTER", ""),
        ],
    );
    assert_eq!(joined.code, 0, "{}", joined.said());
    let result: serde_json::Value =
        serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap();
    assert_eq!(result["result"], "pass", "{result}");
    assert_eq!(result["checks"][0]["name"], "vm");
    assert_eq!(result["checks"][0]["outcome"], "skipped");
    // Single-job mode (`check` job) handles the same zero-build flake cleanly.
    let single = g.run(
        &d,
        Run {
            skip: "vm",
            ..Run::default()
        },
    );
    assert_eq!(single.code, 0, "{}", single.out);
    assert!(single.builds().is_empty(), "{:?}", single.calls);
}

fn assert_plan_failure_join_verdict(
    g: &Gate,
    d: &Path,
    plan_temp: &Path,
    plan_out: &BTreeMap<String, String>,
    want_verdict: &str,
) {
    let join_temp = g.s.mkdtemp();
    fs::create_dir_all(join_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.log"),
        join_temp.join("plan/plan.log"),
    );
    let plan_error = plan_out.get("error").map(String::as_str).unwrap_or("");
    let (joined, _) = g.run_wf_step(
        "gate",
        "gate",
        d,
        &join_temp,
        &[
            ("PLAN_RESULT", "failure"),
            ("PLAN_DIGEST", ""),
            ("PLAN_STATUS", &plan_out["status"]),
            ("PLAN_ERROR", plan_error),
            ("PLAN_BUILDS_DEGRADED", "false"),
            ("PLAN_BUILDS_FALLBACK", "false"),
            ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
            ("SKIP", ""),
            ("BUILDS_SUBSTITUTER", ""),
        ],
    );
    assert_ne!(joined.code, 0, "{}", joined.said());
    let result: serde_json::Value =
        serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap();
    assert_eq!(result["result"], want_verdict, "{result}");
}

/// Regression test: `run.sh` bootstrap failures (non-substituter `nix build`
/// failure, exhausted upstream retries, or any `set -e` command failure before
/// invoking `burrow-flake-check`) exit `2` and produce `status=error` -> `join`
/// attests `error`, never `fail`; only an explicit planner failure (`rc=1` and
/// `plan.status=fail`) produces `status=fail` -> `join` attests `fail`.
#[test]
fn plan_bootstrap_failure_is_error_while_explicit_plan_failure_is_fail() {
    let g = Gate::new();
    let ok_flake = g.flake(r#"{ checks.${system}.a = drv "a"; }"#);
    let broken_flake = g.flake(r#"{ checks.${system}.bad = throw "broken flake"; }"#);

    // 1. Bootstrap failures via custom PATH ahead of Gate's stubs:
    //    (a) non-substituter nix build failure (run.sh line 23)
    //    (b) exhausted upstream 503 retries (run.sh line 46)
    //    (c) mktemp failure before runner starts (run.sh ERR trap)
    let cases: [(&str, &str, &str); 3] = [
        (
            "nix-build-fail",
            "nix",
            "echo 'error: build of burrow-flake-check failed' >&2; exit 1\n",
        ),
        (
            "upstream-exhausted",
            "nix",
            "echo \"disabling binary cache 'https://cache.nixos.org' for 60 seconds\" >&2\nexit 1\n",
        ),
        (
            "mktemp-fail",
            "mktemp",
            "echo 'mktemp: no space' >&2; exit 1\n",
        ),
    ];
    for (label, bin, body) in cases {
        let wrap = g.s.mkdtemp();
        crate::harness::executable(&wrap.join(bin), body);
        crate::harness::executable(&wrap.join("sleep"), "exit 0\n");
        let path = format!("{}:{}", wrap.display(), g.s.path_var());
        let boot_temp = g.s.mkdtemp();
        let (ran, outs, _) = run_plan_step(&g, &ok_flake, &boot_temp, &[("PATH", &path)]);
        assert_eq!(outs["status"], "error", "{label}: {outs:?}");
        assert_eq!(ran.code, 2, "{label}: {}", ran.said());
        assert!(
            !outs
                .get("error")
                .map(String::as_str)
                .unwrap_or("")
                .is_empty(),
            "{label}: {outs:?}"
        );
        assert_plan_failure_join_verdict(&g, &ok_flake, &boot_temp, &outs, "error");
    }

    // 2. Explicit planner failure (broken flake): exit 1, plan.status=fail,
    //    plan step emits status=fail, join writes result=fail.
    let fail_temp = g.s.mkdtemp();
    let (r_fail, o_fail, _) = run_plan_step(&g, &broken_flake, &fail_temp, &[]);
    assert_eq!(r_fail.code, 1, "{}", r_fail.said());
    assert_eq!(read(&fail_temp.join("plan.status")).trim(), "fail");
    assert_eq!(o_fail["status"], "fail", "{o_fail:?}");
    assert_plan_failure_join_verdict(&g, &broken_flake, &fail_temp, &o_fail, "fail");
}

/// Run every planned leg and the `gate` (`join`) step with no
/// `shared-result.json`, returning the parsed unified `result.json`.
fn run_legs_and_join_without_shared(
    g: &Gate,
    d: &Path,
    plan_temp: &Path,
    plan_out: &BTreeMap<String, String>,
    leg_nums: &[&str],
) -> serde_json::Value {
    let join_temp = g.s.mkdtemp();
    fs::create_dir_all(join_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.json"),
        join_temp.join("plan/plan.json"),
    );
    for &leg_num in leg_nums {
        let leg_temp = g.s.mkdtemp();
        fs::create_dir_all(leg_temp.join("plan")).unwrap();
        burrow_test::copy_file(
            plan_temp.join("plan-artifact/plan.json"),
            leg_temp.join("plan/plan.json"),
        );
        let (leg_ran, _) = g.run_wf_step(
            "leg",
            "leg",
            d,
            &leg_temp,
            &[
                ("PLAN_DIGEST", &plan_out["digest"]),
                ("DRVS_DIGEST", ""),
                ("LEG", leg_num),
                ("TREE", &plan_out["tree"]),
                ("BUILDS", ""),
                ("BUILDS_SUBSTITUTER", ""),
                ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ],
        );
        assert_eq!(leg_ran.code, 0, "leg {leg_num}: {}", leg_ran.said());
        let dst = join_temp.join(format!("legs/flake-leg-{leg_num}-test"));
        fs::create_dir_all(&dst).unwrap();
        burrow_test::copy_file(
            leg_temp.join("leg-artifact/leg-result.json"),
            dst.join("leg-result.json"),
        );
        burrow_test::copy_file(leg_temp.join("leg-artifact/leg.log"), dst.join("leg.log"));
    }
    let (joined, _) = g.run_wf_step(
        "gate",
        "gate",
        d,
        &join_temp,
        &[
            ("PLAN_RESULT", "success"),
            ("PLAN_DIGEST", &plan_out["digest"]),
            ("PLAN_STATUS", "pass"),
            ("PLAN_ERROR", ""),
            ("PLAN_BUILDS_DEGRADED", "false"),
            ("PLAN_BUILDS_FALLBACK", "false"),
            ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
            ("SKIP", ""),
            ("BUILDS_SUBSTITUTER", ""),
        ],
    );
    assert_eq!(joined.code, 0, "{}", joined.said());
    serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap()
}

/// When the build store is not writable (`CAN_SHARE_COLD=false`), `plan` skips
/// shared cold extraction (`shared-count=0`) and assigns every check (including
/// duplicate-derivation aliases and checks sharing a common dependency) directly
/// to legs so `join` passes cleanly without `shared-result.json`; `join` also
/// passes cleanly if `shared-result.json` is absent on a plan whose
/// `shared_cold` contains only intermediate dependencies.
#[test]
fn without_writable_build_store_plan_skips_shared_cold_and_join_succeeds() {
    let g = Gate::new();
    let d_all = g.flake(
        r#"{
      checks.${system} =
        let
          shared = derivation { name = "shared-dep"; inherit system; builder = "/bin/sh"; args = [ "-c" "echo shared > $out" ]; };
          using = name: derivation { inherit name system shared; builder = "/bin/sh"; args = [ "-c" "cat $shared > $out" ]; };
          aliased = derivation { name = "aliased"; inherit system; builder = "/bin/sh"; args = [ "-c" "echo alias > $out" ]; };
        in { a = using "a"; b = using "b"; c1 = aliased; c2 = aliased; };
    }"#,
    );

    // 1. CAN_SHARE_COLD=false -> shared-count=0, all 4 checks assigned to legs,
    //    legs + join pass with no shared-result.json.
    let plan_temp = g.s.mkdtemp();
    let (planned, plan_out, _) = run_plan_step(
        &g,
        &d_all,
        &plan_temp,
        &[("LEGS", "2"), ("CAN_SHARE_COLD", "false")],
    );
    assert_eq!(planned.code, 0, "{}", planned.said());
    assert_eq!(plan_out["shared-count"], "0", "{plan_out:?}");
    assert_eq!(plan_out["leg-count"], "2", "{plan_out:?}");
    let res = run_legs_and_join_without_shared(&g, &d_all, &plan_temp, &plan_out, &["1", "2"]);
    assert_eq!(res["result"], "pass");
    assert_eq!(res["checks"].as_array().unwrap().len(), 4);

    // 2. Plan with intermediate shared_cold_drvs > 0 joined without shared-result.json.
    let d_dep = g.flake(
        r#"{
      checks.${system} =
        let
          shared = derivation { name = "shared-dep"; inherit system; builder = "/bin/sh"; args = [ "-c" "echo shared > $out" ]; };
          using = name: derivation { inherit name system shared; builder = "/bin/sh"; args = [ "-c" "cat $shared > $out" ]; };
        in { a = using "a"; b = using "b"; };
    }"#,
    );
    let dep_temp = g.s.mkdtemp();
    let (dep_planned, dep_out, _) = run_plan_step(
        &g,
        &d_dep,
        &dep_temp,
        &[("LEGS", "2"), ("CAN_SHARE_COLD", "true")],
    );
    assert_eq!(dep_planned.code, 0, "{}", dep_planned.said());
    assert_eq!(dep_out["shared-count"], "1", "{dep_out:?}");
    let res2 = run_legs_and_join_without_shared(&g, &d_dep, &dep_temp, &dep_out, &["1", "2"]);
    assert_eq!(res2["result"], "pass");
    assert_eq!(res2["shared_cold"].as_array().unwrap().len(), 1);
}

struct LegAttemptSpec<'a> {
    leg: usize,
    attempt: &'a str,
    build_fail_text: &'a str,
    filed: &'a str,
}

fn run_leg_attempt(
    g: &Gate,
    d: &Path,
    plan_temp: &Path,
    plan_out: &BTreeMap<String, String>,
    spec: &LegAttemptSpec<'_>,
) -> (std::path::PathBuf, crate::harness::Ran, String) {
    let leg_temp = g.s.mkdtemp();
    stage_plan_for_leg(plan_temp, &leg_temp);
    let k_s = spec.leg.to_string();
    let digest = plan_out["digest"].as_str();
    let (ran, _) = g.run_wf_step(
        "leg",
        "leg",
        d,
        &leg_temp,
        &[
            ("PLAN_DIGEST", digest),
            ("DRVS_DIGEST", &plan_out["drvs-digest"]),
            ("LEG", &k_s),
            ("ATTEMPT", spec.attempt),
            ("GITHUB_RUN_ATTEMPT", spec.attempt),
            ("TREE", &plan_out["tree"]),
            ("BUILD_FAIL_TEXT", spec.build_fail_text),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", ""),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
        ],
    );
    let (art, _) = g.run_wf_step(
        "leg",
        "leg-artifact",
        d,
        &leg_temp,
        &[
            ("PLAN_DIGEST", digest),
            ("LEG", &k_s),
            ("ATTEMPT", spec.attempt),
            ("GITHUB_RUN_ATTEMPT", spec.attempt),
            ("FILED", spec.filed),
        ],
    );
    assert_eq!(
        art.code,
        0,
        "leg-artifact {} a{}: {}",
        spec.leg,
        spec.attempt,
        art.said()
    );
    let name = parse_outputs(&art.outputs)["name"].clone();
    (leg_temp, ran, name)
}

fn stage_leg_artifact_dir(src_temp: &Path, join_temp: &Path, dst_name: &str) {
    let dst = join_temp.join("legs").join(dst_name);
    fs::create_dir_all(&dst).unwrap();
    for f in ["leg-result.json", "leg.log", "flaky-failed"] {
        let src = src_temp.join("leg-artifact").join(f);
        if src.is_file() {
            burrow_test::copy_file(src, dst.join(f));
        }
    }
}

fn run_gate_join_step(
    g: &Gate,
    d: &Path,
    join_temp: &Path,
    digest: &str,
) -> (crate::harness::Ran, Vec<String>) {
    g.run_wf_step(
        "gate",
        "gate",
        d,
        join_temp,
        &[
            ("PLAN_RESULT", "success"),
            ("PLAN_DIGEST", digest),
            ("PLAN_STATUS", "pass"),
            ("PLAN_ERROR", ""),
            ("PLAN_BUILDS_DEGRADED", "false"),
            ("PLAN_BUILDS_FALLBACK", "false"),
            ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
            ("SKIP", ""),
            ("BUILDS_SUBSTITUTER", ""),
        ],
    )
}

fn assert_workflow_download_scoping(digest: &str, artifact_names: &[(usize, &str, String)]) {
    for (k, attempt, name) in artifact_names {
        assert!(
            name.starts_with(&format!("flake-leg-{digest}-{k}-a{attempt}-")),
            "unexpected artifact name: {name}"
        );
    }
    let wf = crate::harness::workflow(".github/workflows/flake-check.yml");
    let leg_dl = crate::harness::steps(&wf["jobs"]["gate"])
        .iter()
        .find(|s| {
            s["uses"]
                .as_str()
                .is_some_and(|u| u.starts_with("actions/download-artifact@"))
                && s["with"].get("pattern").is_some()
        })
        .expect("gate leg download-artifact step");
    assert_eq!(
        leg_dl["with"]["pattern"],
        "flake-leg-${{ needs.plan.outputs.digest }}-*"
    );
    for job_name in ["leg", "gate"] {
        let plan_dl = crate::harness::steps(&wf["jobs"][job_name])
            .iter()
            .find(|s| {
                s["uses"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("actions/download-artifact@"))
                    && s["with"].get("name").is_some()
            })
            .unwrap_or_else(|| panic!("{job_name} plan download-artifact step"));
        assert_eq!(
            plan_dl["with"]["name"],
            "${{ needs.plan.outputs.artifact }}"
        );
    }
}

fn assert_winning_flaky_failed_fails_closed(
    g: &Gate,
    d: &Path,
    join_temp: &Path,
    digest: &str,
    winning_dir: &str,
) {
    fs::write(
        join_temp
            .join("legs")
            .join(winning_dir)
            .join("flaky-failed"),
        "",
    )
    .unwrap();
    let (joined_flaky, _) = run_gate_join_step(g, d, join_temp, digest);
    assert_ne!(
        joined_flaky.code, 0,
        "winning-attempt flaky-failed must fail"
    );
    let res_flaky: serde_json::Value =
        serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap();
    assert_eq!(res_flaky["result"], "error", "{res_flaky}");
    assert!(
        res_flaky["error"].as_str().unwrap_or("").contains("flaky"),
        "{res_flaky}"
    );
}

fn read_leg_result_json(leg_temp: &Path) -> serde_json::Value {
    serde_json::from_str(&read(&leg_temp.join("leg-artifact/leg-result.json"))).unwrap()
}

/// Regression test for burrow#1763: when a failed leg is rerun via
/// `gh run rerun --failed`, `actions/download-artifact` downloads leg artifacts
/// from every attempt of the plan. `leg-artifact` tags each leg with the plan
/// digest and `a$ATTEMPT`, `burrow-flake-check leg` records `run_attempt`, and
/// `gate` (`join --legs-dir`) selects ONLY the highest attempt per leg —
/// pairing that winning attempt's `leg-result.json`, `leg.log`, and
/// `flaky-failed` marker — even when Attempt 1's UUID sorts lexicographically
/// AFTER Attempt 2's UUID. Also checks that `plan`/`shared` downloads stay
/// exact-named and `gate`'s leg download pattern is scoped to the plan digest.
#[test]
fn rerun_failed_leg_selects_highest_attempt_regardless_of_uuid_order() {
    let g = Gate::new();
    let d = g.flake(
        r#"{ checks.${system} = { a = drv "a"; b = drv "b"; c = drv "c"; d = drv "d"; }; }"#,
    );
    let plan_temp = g.s.mkdtemp();
    let (planned, plan_out, _) = run_plan_step(
        &g,
        &d,
        &plan_temp,
        &[("LEGS", "4"), ("BURROW_MAX_LEGS", "4")],
    );
    assert_eq!(planned.code, 0, "{}", planned.said());
    let digest = plan_out["digest"].as_str();
    assert_eq!(plan_out["legs"], "[1,2,3,4]");

    let plan_json: serde_json::Value =
        serde_json::from_str(&read(&plan_temp.join("plan-artifact/plan.json"))).unwrap();
    let leg4_check = plan_json["legs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["leg"] == 4)
        .unwrap()["checks"][0]
        .as_str()
        .unwrap()
        .to_owned();

    let join_temp = g.s.mkdtemp();
    fs::create_dir_all(join_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.json"),
        join_temp.join("plan/plan.json"),
    );

    let mut artifact_names = Vec::new();
    for k in 1..=3 {
        let spec = LegAttemptSpec {
            leg: k,
            attempt: "1",
            build_fail_text: "",
            filed: "success",
        };
        let (leg_temp, ran, name) = run_leg_attempt(&g, &d, &plan_temp, &plan_out, &spec);
        assert_eq!(ran.code, 0, "leg {k}: {}", ran.said());
        artifact_names.push((k, "1", name.clone()));
        stage_leg_artifact_dir(&leg_temp, &join_temp, &name);
    }

    let fail_pat = format!(r#""name":"{leg4_check}""#);
    let a1_spec = LegAttemptSpec {
        leg: 4,
        attempt: "1",
        build_fail_text: &fail_pat,
        filed: "failure",
    };
    let (leg4_a1, a1_ran, a1_name) = run_leg_attempt(&g, &d, &plan_temp, &plan_out, &a1_spec);
    assert_ne!(a1_ran.code, 0, "attempt 1 leg 4 should fail");
    assert!(leg4_a1.join("leg-artifact/flaky-failed").is_file());
    artifact_names.push((4, "1", a1_name));
    let a1_json = read_leg_result_json(&leg4_a1);

    let a2_spec = LegAttemptSpec {
        leg: 4,
        attempt: "2",
        build_fail_text: "",
        filed: "success",
    };
    let (leg4_a2, a2_ran, a2_name) = run_leg_attempt(&g, &d, &plan_temp, &plan_out, &a2_spec);
    assert_eq!(a2_ran.code, 0, "attempt 2 leg 4: {}", a2_ran.said());
    assert!(!leg4_a2.join("leg-artifact/flaky-failed").is_file());
    artifact_names.push((4, "2", a2_name));
    let a2_json = read_leg_result_json(&leg4_a2);
    assert_ne!(a1_json["log_sha256"], a2_json["log_sha256"]);

    // Stage BOTH attempts with Attempt 1's UUID sorting lexicographically AFTER Attempt 2's.
    let a1_dir = format!("flake-leg-{digest}-4-a1-ffffffff-ffff-4fff-8fff-ffffffffffff");
    let a2_dir = format!("flake-leg-{digest}-4-a2-00000000-0000-4000-8000-000000000000");
    stage_leg_artifact_dir(&leg4_a1, &join_temp, &a1_dir);
    stage_leg_artifact_dir(&leg4_a2, &join_temp, &a2_dir);

    let (joined, join_calls) = run_gate_join_step(&g, &d, &join_temp, digest);
    assert_eq!(joined.code, 0, "join failed: {}", joined.said());
    assert!(join_calls.is_empty(), "join ran nix: {join_calls:?}");
    let result: serde_json::Value =
        serde_json::from_str(&read(&join_temp.join("result.json"))).unwrap();
    assert_eq!(result["result"], "pass", "{result}");
    assert!(result["error"].is_null(), "{result}");
    for c in result["checks"].as_array().unwrap() {
        assert_eq!(c["outcome"], "built", "{c}");
    }
    let combined_log = read(&join_temp.join("flake.log"));
    assert!(
        !combined_log.contains("error: Cannot build"),
        "{combined_log}"
    );
    assert_eq!(a1_json["run_attempt"], 1);
    assert_eq!(a2_json["run_attempt"], 2);
    assert_workflow_download_scoping(digest, &artifact_names);
    assert_winning_flaky_failed_fails_closed(&g, &d, &join_temp, digest, &a2_dir);
}
