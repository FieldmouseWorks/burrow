//! gate-reuse: off unless a caller turns it on, and then only a push to the
//! default branch asks its lookup, before anything is built, whether CI
//! attested a pass of this same gate on this exact tree. A hit, and only a
//! hit the runner read whole, for this request, naming one of this
//! repository's runs, builds, attests and keeps nothing: the job named check
//! (the gate job, with legs) reports the pass and links that run. A miss,
//! an error, an answer it can't read or one that can't tell runs the whole
//! gate, keeping its builds as it always has. The gate a run is (its
//! workflow's repository, file, commit and the commit's tree, and the
//! inputs that can change a result) is what every attestation names and
//! what the lookup is asked for, from one step.
//!
//! The runner's own reading of answers has unit tests beside it
//! (crates/burrow-flake-check/src/reuse.rs); these run the workflow's steps,
//! the lookup's with the real runner and a stand-in for the lookup that
//! keeps the contract (crates/burrow-flake-check/README.md).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use regex::Regex;
use yaml_serde::Value;

use crate::expr::{Ctx, V, value};
use crate::harness::{Scratch, read, script, step, steps, text, workflow, write};

mod lookup;

const WF: &str = ".github/workflows/flake-check.yml";
const CONTRACT: &str = "burrow-gate-reuse/v1";
const RUN: &str = "https://github.com/owner/repo/actions/runs/41";

fn wf() -> Value {
    workflow(WF)
}

fn ctx(pairs: &[(&str, V)]) -> Ctx {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

/// Whether `cond` (an `if:`, with or without `${{ }}`) holds.
fn holds(cond: &str, c: &Ctx) -> bool {
    let t = cond.trim();
    if t.starts_with("${{") {
        value(t, c).truthy()
    } else {
        value(&format!("${{{{ {t} }}}}"), c).truthy()
    }
}

fn job_runs(job: &Value, c: &Ctx) -> bool {
    holds(text(&job["if"]), c)
}

/// What a step is called in what these say: its id, its name, or the action
/// it uses.
fn label(s: &Value) -> String {
    s["id"]
        .as_str()
        .or_else(|| s["name"].as_str())
        .or_else(|| s["uses"].as_str().and_then(|u| u.split('@').next()))
        .or_else(|| s["run"].as_str())
        .unwrap_or("?")
        .to_owned()
}

/// The steps of `job` that run, in order, as a runner works their `if`s out
/// on `c`: each one that runs succeeds, and every step output is empty.
fn ran(job: &Value, c: &Ctx) -> Vec<String> {
    let mut c = c.clone();
    let refs = Regex::new(r"steps\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+").unwrap();
    for s in steps(job) {
        if let Some(cond) = s["if"].as_str() {
            for m in refs.find_iter(cond) {
                c.entry(m.as_str().to_owned()).or_insert(V::Null);
            }
        }
    }
    let mut out = Vec::new();
    for s in steps(job) {
        let runs = match &s["if"] {
            Value::Null => true,
            Value::Bool(b) => *b,
            Value::String(cond) => holds(cond, &c),
            other => panic!("an if that's neither text nor a boolean: {other:?}"),
        };
        if let Some(id) = s["id"].as_str() {
            let outcome = if runs { "success" } else { "skipped" };
            c.insert(format!("steps.{id}.outcome"), outcome.into());
        }
        if runs {
            out.push(label(s));
        }
    }
    out
}

/// A push to `git_ref`, with the lookup's hit as `hit` says (null: no
/// answer, gate-reuse off or the reuse job skipped or failed).
fn push(git_ref: &str, legs: u64, reuse: bool, hit: V) -> Ctx {
    ctx(&[
        ("cancelled()", false.into()),
        ("always()", true.into()),
        ("inputs.install-nix", true.into()),
        ("inputs.legs", legs.into()),
        ("inputs.gate-reuse", reuse.into()),
        (
            "inputs.gate-reuse-lookup",
            "https://lookup.example/reuse".into(),
        ),
        ("inputs.flaky", false.into()),
        ("github.event_name", "push".into()),
        ("github.ref", git_ref.into()),
        ("github.event.repository.default_branch", "main".into()),
        ("github.event.repository.private", false.into()),
        ("github.repository", "owner/repo".into()),
        ("github.event.pull_request.head.repo.full_name", V::Null),
        ("needs.lane.result", "skipped".into()),
        ("needs.lane.outputs.gate", V::Null),
        ("needs.reuse.outputs.hit", hit),
        // No build store named: the steps are what they were without one
        // (builds.rs).
        ("vars.BURROW_BUILDS_URL", "".into()),
        ("vars.BURROW_BUILDS_PUBLIC_KEY", "".into()),
    ])
}

const MAIN: &str = "refs/heads/main";

/// Off by default in `flake-check.yml` and in the project template callers;
/// burrow's own callers enable `gate-reuse` against the machine's lookup
/// (Conary#388). Only a push to the default branch asks, never a train's
/// candidate (whose attestation the train counts), a PR, or a manual run.
#[test]
fn off_by_default_and_only_a_default_branch_push_asks() {
    let wf = wf();
    let inputs = &wf["on"]["workflow_call"]["inputs"];
    assert_eq!(inputs["gate-reuse"]["type"], "boolean");
    assert_eq!(inputs["gate-reuse"]["default"], false);
    assert_eq!(inputs["gate-reuse-lookup"]["type"], "string");
    assert_eq!(inputs["gate-reuse-lookup"]["default"], "");
    for caller in [
        "templates/project/.github/workflows/flake.yml",
        "templates/project/.github/workflows/flake-retarget.yml",
    ] {
        let jobs = workflow(caller)["jobs"].clone();
        for (name, job) in jobs.as_mapping().unwrap() {
            assert!(
                job["with"].get("gate-reuse").is_none()
                    && job["with"].get("gate-reuse-lookup").is_none(),
                "{caller}: {name:?} turns gate-reuse on"
            );
        }
    }
    for caller in [
        ".github/workflows/flake.yml",
        ".github/workflows/flake-retarget.yml",
    ] {
        let jobs = workflow(caller)["jobs"].clone();
        for (name, job) in jobs.as_mapping().unwrap() {
            if job["uses"]
                .as_str()
                .is_some_and(|u| u.contains("/flake-check.yml"))
            {
                assert_eq!(
                    job["with"]["gate-reuse"], true,
                    "{caller}: {name:?} must enable gate-reuse"
                );
                assert_eq!(
                    job["with"]["gate-reuse-lookup"],
                    "https://remi.fieldmouseworks.com/conary/gate-reuse",
                    "{caller}: {name:?} must set gate-reuse-lookup"
                );
            }
        }
    }
    let reuse = &wf["jobs"]["reuse"];
    for (event, git_ref, on, asks) in [
        ("push", MAIN, true, true),
        ("push", MAIN, false, false),
        ("push", "refs/heads/conary/train/7", true, false),
        ("push", "refs/heads/feature", true, false),
        ("pull_request", "refs/pull/12/merge", true, false),
        ("workflow_dispatch", MAIN, true, false),
    ] {
        let mut c = push(git_ref, 1, on, V::Null);
        c.insert("github.event_name".into(), event.into());
        assert_eq!(
            job_runs(reuse, &c),
            asks,
            "{event} {git_ref} gate-reuse {on}"
        );
    }
    // It reads nothing of the caller's repo, and can sign its request.
    assert_eq!(
        reuse["permissions"],
        crate::harness::yaml("{contents: read, id-token: write}")
    );
    assert_eq!(reuse["outputs"]["hit"], "${{ steps.lookup.outputs.hit }}");
    assert_eq!(reuse["outputs"]["run"], "${{ steps.lookup.outputs.run }}");
    // Its failure is soft, and says so where the API shows it.
    let lookup = step(reuse, "lookup");
    assert_eq!(lookup["continue-on-error"], true);
    assert_eq!(lookup["name"], "soft/gate-reuse");
    assert_eq!(script(lookup), "bash \"$TOOLS/run.sh\" reuse");
    assert_eq!(
        step(reuse, "tools")["with"]["sparse-checkout"],
        ".github/flake-check\ncrates\nlib\n"
    );
    // Unreachable or 502/5xx lookup skips Nix install, tools checkout, identity, and lookup.
    let s = Scratch::default();
    let probe = script(step(reuse, "reuse-probe"));
    s.stub("curl", "echo -n 502\n");
    let r = s.bash(
        probe,
        s.path(),
        &[("LOOKUP", "https://lookup.example/reuse")],
    );
    assert_eq!(r.code, 0, "{}", r.said());
    assert_eq!(r.outputs, "reachable=false\n");
    s.stub("curl", "echo -n 405\n");
    let r = s.bash(
        probe,
        s.path(),
        &[("LOOKUP", "https://lookup.example/reuse")],
    );
    assert_eq!(r.code, 0, "{}", r.said());
    assert_eq!(r.outputs, "reachable=true\n");
    let mut skipped = push(MAIN, 1, true, V::Null);
    skipped.insert("steps.reuse-probe.outputs.reachable".into(), "false".into());
    assert_eq!(ran(reuse, &skipped), ["reuse-probe"]);
}

/// Off (the default), every run's steps are what they were: the lookup's
/// job is skipped and leaves no hit, so the gate runs, names no gate in what
/// it attests (without a build store), and nothing reports a reuse.
#[test]
fn off_nothing_changes() {
    let wf = wf();
    let (plan, leg, gate, check) = (
        &wf["jobs"]["plan"],
        &wf["jobs"]["leg"],
        &wf["jobs"]["gate"],
        &wf["jobs"]["check"],
    );
    // Machine runner (single-job mode: install-nix: false, legs: 1).
    let mut single = push(MAIN, 1, false, V::Null);
    single.insert("inputs.install-nix".into(), false.into());
    assert!(job_runs(check, &single));
    assert!(!job_runs(plan, &single));
    let single_steps = ran(check, &single);
    for want in ["actions/checkout", "tools", "gate", "subject"] {
        assert!(
            single_steps.iter().any(|s| s == want),
            "single: {want}: {single_steps:?}"
        );
    }
    for never in ["identity", "reused"] {
        assert!(
            !single_steps.iter().any(|s| s == never),
            "single: {never}: {single_steps:?}"
        );
    }

    // Multi-job mode (`install-nix: true`).
    for legs in [1, 4] {
        let mut c = push(MAIN, legs, false, V::Null);
        assert!(job_runs(plan, &c), "{legs} legs");
        assert!(!job_runs(check, &c), "{legs} legs");
        let plan_steps = ran(plan, &c);
        for want in [
            "actions/checkout",
            "cachix/install-nix-action",
            "tools",
            "plan",
        ] {
            assert!(
                plan_steps.iter().any(|s| s == want),
                "{legs} legs plan: {want}: {plan_steps:?}"
            );
        }
        c.insert("needs.plan.result".into(), "success".into());
        c.insert("needs.plan.outputs.has-legs".into(), "true".into());
        c.insert("needs.plan.outputs.artifact".into(), "flake-plan-1".into());
        assert!(job_runs(leg, &c), "{legs} legs");
        let leg_steps = ran(leg, &c);
        assert!(leg_steps.iter().any(|s| s == "leg"), "{leg_steps:?}");
        c.insert("needs.leg.result".into(), "success".into());
        assert!(job_runs(gate, &c), "{legs} legs");
        let gate_steps = ran(gate, &c);
        assert!(gate_steps.iter().any(|s| s == "gate"), "{gate_steps:?}");
        assert!(
            !gate_steps.iter().any(|s| s == "identity" || s == "reused"),
            "{gate_steps:?}"
        );
    }
}

/// A hit in single-job mode (`install-nix: false`, `legs: 1`): the job named
/// check runs, and of its steps only the one that reports the reuse does.
#[test]
fn a_hit_with_one_leg_builds_nothing() {
    let wf = wf();
    let mut c = push(MAIN, 1, true, "true".into());
    c.insert("inputs.install-nix".into(), false.into());
    assert!(job_runs(&wf["jobs"]["check"], &c));
    assert_eq!(ran(&wf["jobs"]["check"], &c), ["reused"]);
    assert!(!job_runs(&wf["jobs"]["plan"], &c));
    c.insert("needs.plan.result".into(), "skipped".into());
    c.insert("needs.leg.result".into(), "skipped".into());
    assert!(
        !job_runs(&wf["jobs"]["gate"], &c),
        "the gate job runs in single-job mode"
    );
}

/// flaky, when the caller asks: the flaky action's start step right before
/// each build-only leg (and before single-job `gate`), from the workflow's own
/// commit, and its file step after it. Never on a hit, which builds nothing,
/// and never unless asked.
#[test]
fn flaky_runs_around_the_gate_only_when_asked() {
    let wf = wf();
    let (leg, check) = (&wf["jobs"]["leg"], &wf["jobs"]["check"]);

    // Build-only leg job (multi-job mode).
    let mut c = push(MAIN, 4, false, V::Null);
    c.insert("needs.plan.result".into(), "success".into());
    c.insert("needs.plan.outputs.has-legs".into(), "true".into());
    let off = ran(leg, &c);
    assert!(!off.iter().any(|s| s.starts_with("flaky")), "{off:?}");
    c.insert("inputs.flaky".into(), true.into());
    let on = ran(leg, &c);
    let at = |list: &[String], id: &str| {
        list.iter()
            .position(|s| s == id)
            .unwrap_or_else(|| panic!("{id}: {list:?}"))
    };
    assert_eq!(at(&on, "flaky-start") + 1, at(&on, "leg"), "{on:?}");
    assert_eq!(at(&on, "leg") + 1, at(&on, "flaky-file"), "{on:?}");
    let without: Vec<_> = on.iter().filter(|s| !s.starts_with("flaky")).collect();
    assert_eq!(without, off.iter().collect::<Vec<_>>());

    // Single-job mode (`check`).
    let mut sc = push(MAIN, 1, false, V::Null);
    sc.insert("inputs.install-nix".into(), false.into());
    let soff = ran(check, &sc);
    assert!(!soff.iter().any(|s| s.starts_with("flaky")), "{soff:?}");
    sc.insert("inputs.flaky".into(), true.into());
    let son = ran(check, &sc);
    assert_eq!(at(&son, "flaky-start") + 1, at(&son, "gate"), "{son:?}");
    assert_eq!(at(&son, "gate") + 1, at(&son, "flaky-file"), "{son:?}");
    assert_eq!(at(&son, "flaky-file") + 1, at(&son, "subject"), "{son:?}");

    let mut hit = push(MAIN, 1, true, "true".into());
    hit.insert("inputs.install-nix".into(), false.into());
    hit.insert("inputs.flaky".into(), true.into());
    assert_eq!(ran(check, &hit), ["reused"]);
    for (job_name, job) in [("leg", leg), ("check", check)] {
        for id in ["flaky-start", "flaky-file"] {
            assert_eq!(
                step(job, id)["uses"],
                "./.flake-check/.github/actions/flaky",
                "{job_name}/{id}"
            );
        }
        let tools = text(&step(job, "tools")["with"]["sparse-checkout"]);
        assert!(
            tools.lines().any(|l| l == ".github/actions/flaky"),
            "{job_name}: {tools}"
        );
    }
    let input = &wf["on"]["workflow_call"]["inputs"]["flaky"];
    assert_eq!(input["type"], "boolean");
    assert_eq!(input["default"], false);
}

/// A hit in multi-job mode: neither plan nor any leg runs, and the join job
/// (`gate`, named `check`) runs only the step that reports the reuse.
#[test]
fn a_hit_with_legs_runs_no_leg() {
    let wf = wf();
    let (plan, leg, gate, check) = (
        &wf["jobs"]["plan"],
        &wf["jobs"]["leg"],
        &wf["jobs"]["gate"],
        &wf["jobs"]["check"],
    );
    for legs in [1, 2, 4, 8, 12] {
        let mut c = push(MAIN, legs, true, "true".into());
        assert!(!job_runs(plan, &c), "{legs} legs: plan runs");
        c.insert("needs.plan.result".into(), "skipped".into());
        c.insert("needs.plan.outputs.has-legs".into(), V::Null);
        assert!(!job_runs(leg, &c), "{legs} legs: a leg runs");
        c.insert("needs.leg.result".into(), "skipped".into());
        assert!(job_runs(gate, &c), "{legs} legs");
        assert_eq!(value(text(&gate["name"]), &c).text(), "check");
        assert_eq!(ran(gate, &c), ["reused"], "{legs} legs");
    }
    let reused = step(check, "reused");
    assert_eq!(reused, step(gate, "reused"));
    assert_eq!(reused["env"]["RUN"], "${{ needs.reuse.outputs.run }}");
    let s = Scratch::default();
    let summary = s.join("summary");
    let r = s.bash(
        script(reused),
        s.path(),
        &[
            ("RUN", RUN),
            ("GITHUB_STEP_SUMMARY", summary.to_str().unwrap()),
        ],
    );
    assert_eq!(r.code, 0, "{}", r.said());
    assert!(
        r.said().contains(RUN) && read(&summary).contains(RUN),
        "{}",
        r.said()
    );
}

/// No hit (a miss, or no answer at all): the whole gate runs and names the
/// gate in what it attests.
#[test]
fn no_hit_runs_the_whole_gate() {
    let wf = wf();
    let (plan, gate, check) = (
        &wf["jobs"]["plan"],
        &wf["jobs"]["gate"],
        &wf["jobs"]["check"],
    );
    for hit in [V::from("false"), V::from(""), V::Null] {
        // Single-job machine runner (`install-nix: false`, `legs: 1`).
        let mut single = push(MAIN, 1, true, hit.clone());
        single.insert("inputs.install-nix".into(), false.into());
        assert!(job_runs(check, &single), "{hit:?} single");
        let steps = ran(check, &single);
        for want in ["actions/checkout", "tools", "identity", "gate", "subject"] {
            assert!(
                steps.iter().any(|s| s == want),
                "{hit:?} single: {want}: {steps:?}"
            );
        }
        assert!(!steps.iter().any(|s| s == "reused"), "{steps:?}");

        // Multi-job mode (`install-nix: true`).
        for legs in [1, 4] {
            let mut c = push(MAIN, legs, true, hit.clone());
            assert!(job_runs(plan, &c), "{hit:?} {legs}");
            c.insert("needs.plan.result".into(), "success".into());
            c.insert("needs.leg.result".into(), "success".into());
            c.insert("needs.plan.outputs.artifact".into(), "flake-plan-1".into());
            c.insert("needs.plan.outputs.has-legs".into(), "true".into());
            let steps = ran(gate, &c);
            for want in ["tools", "identity", "gate", "subject"] {
                assert!(steps.iter().any(|s| s == want), "{want}: {steps:?}");
            }
            assert!(!steps.iter().any(|s| s == "reused"), "{steps:?}");
        }
    }
}

/// The identity step's environment, as the workflow gives it.
fn identity_env<'a>(over: &[(&'a str, &'a str)], sha: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut env: BTreeMap<&str, &str> = [
        ("WORKFLOW_REPOSITORY", "FieldmouseWorks/burrow"),
        ("WORKFLOW_FILE", ".github/workflows/flake-check.yml"),
        ("WORKFLOW_SHA", sha),
        ("RUNNER_LABEL", "ubuntu-latest"),
        ("INSTALL_NIX", "true"),
        ("BURROW_MAX_LEGS", ""),
        ("LEGS", "4"),
        ("SKIP", "agents"),
        ("FLAKY", "true"),
        ("REUSE", "true"),
        ("BUILDS", ""),
        ("BUILDS_KEY", ""),
    ]
    .into_iter()
    .collect();
    for (k, v) in over {
        assert!(env.insert(k, v).is_some(), "no {k}");
    }
    env.into_iter().collect()
}

/// The workflow's own checkout, as `.flake-check` beside the step: a commit
/// of its own.
fn workflow_repo(s: &Scratch, at: &Path, text: &str) -> String {
    let repo = at.join(".flake-check");
    if !repo.exists() {
        fs::create_dir_all(&repo).unwrap();
        s.git(&repo, &["init", "-q"]);
    }
    s.commit(&repo, "flake-check.yml", text)
}

/// Runs the identity step in `cwd` (which holds `.flake-check`): its exit
/// code and what it wrote.
fn identity(s: &Scratch, cwd: &Path, env: &[(&str, &str)]) -> (i32, String, Option<String>) {
    let wf = wf();
    let temp = s.mkdtemp();
    let mut env = env.to_vec();
    env.push(("RUNNER_TEMP", temp.to_str().unwrap()));
    let r = s.bash(script(step(&wf["jobs"]["reuse"], "identity")), cwd, &env);
    let gate = temp.join("gate.json");
    (r.code, r.said(), gate.exists().then(|| read(&gate)))
}

/// The gate a run is: the workflow by its repository, file, commit and the
/// commit's tree, and the inputs that can change a result, build-skip as a
/// set; one sorted line. The step is one step, in the reuse job and in each
/// job that attests, and only runs there with gate-reuse on and the
/// workflow's files checked out.
#[test]
fn the_identity_is_the_workflows_commit_and_the_inputs_that_change_a_result() {
    let wf = wf();
    let id = step(&wf["jobs"]["reuse"], "identity");
    assert_eq!(id, step(&wf["jobs"]["check"], "identity"));
    assert_eq!(id, step(&wf["jobs"]["gate"], "identity"));
    assert_eq!(id["env"]["BURROW_MAX_LEGS"], "${{ vars.BURROW_MAX_LEGS }}");
    assert_eq!(
        id["if"],
        "${{ (inputs.gate-reuse || (inputs.install-nix && vars.BURROW_BUILDS_URL != '' && vars.BURROW_BUILDS_PUBLIC_KEY != '')) && steps.tools.outcome == 'success' }}"
    );
    for job in ["reuse", "check", "gate"] {
        let tools = step(&wf["jobs"][job], "tools");
        assert_eq!(tools["with"]["path"], ".flake-check", "{job}");
        assert_eq!(tools["with"]["ref"], "${{ job.workflow_sha }}", "{job}");
        assert_eq!(
            tools["with"]["repository"], "${{ job.workflow_repository }}",
            "{job}"
        );
    }
    let s = Scratch::default();
    let at = s.mkdtemp();
    let sha = workflow_repo(&s, &at, "v1");
    let tree = s.git(&at.join(".flake-check"), &["rev-parse", "HEAD^{tree}"]);
    let (code, said, gate) = identity(&s, &at, &identity_env(&[("SKIP", " b  agents a b ")], &sha));
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        gate.as_deref().unwrap(),
        format!(
            "{{\"inputs\":{{\"build-skip\":[\"a\",\"agents\",\"b\"],\"flaky\":true,\"install-nix\":true,\"legs\":4,\"runner\":\"ubuntu-latest\"}},\"source\":\"tree\",\
             \"workflow\":{{\"commit\":\"{sha}\",\"file\":\".github/workflows/flake-check.yml\",\"repository\":\"FieldmouseWorks/burrow\",\"tree\":\"{tree}\"}}}}\n"
        )
    );
    // With a build store configured, the gate identity names it too.
    let (code, said, gate) = identity(
        &s,
        &at,
        &identity_env(
            &[
                ("REUSE", "false"),
                ("BUILDS", "https://builds.example/builds"),
                ("BUILDS_KEY", "machine-1:K"),
            ],
            &sha,
        ),
    );
    assert_eq!(code, 0, "{said}");
    assert_eq!(
        gate.as_deref().unwrap(),
        format!(
            "{{\"builds\":{{\"public-key\":\"machine-1:K\",\"url\":\"https://builds.example/builds\"}},\"inputs\":{{\"build-skip\":[\"agents\"],\"flaky\":true,\"install-nix\":true,\"legs\":4,\"runner\":\"ubuntu-latest\"}},\"source\":\"commit\",\
             \"workflow\":{{\"commit\":\"{sha}\",\"file\":\".github/workflows/flake-check.yml\",\"repository\":\"FieldmouseWorks/burrow\",\"tree\":\"{tree}\"}}}}\n"
        )
    );
    // Not the workflow's commit: nothing.
    let (code, said, gate) = identity(&s, &at, &identity_env(&[], &"0".repeat(40)));
    assert_ne!(code, 0, "{said}");
    assert!(said.contains("not 0000"), "{said}");
    let _ = gate;
}

/// The gate identity records the effective leg cap that `plan` (multi-job) or
/// `run` (single-job) actually uses: `BURROW_MAX_LEGS` when set in multi-job
/// mode (falling back to `inputs.legs`, or `12` if both are blank), and `1` in
/// single-job mode (`install-nix: false` and `legs <= 1`).
#[test]
fn the_identity_records_the_effective_leg_cap() {
    let s = Scratch::default();
    let at = s.mkdtemp();
    let sha = workflow_repo(&s, &at, "v1");

    let gate_json = |over: &[(&str, &str)]| -> serde_json::Value {
        let (code, said, gate) = identity(&s, &at, &identity_env(over, &sha));
        assert_eq!(code, 0, "{over:?}: {said}");
        serde_json::from_str(gate.as_deref().unwrap()).unwrap()
    };

    // Unset or whitespace-only BURROW_MAX_LEGS falls back identically to LEGS.
    let unset = gate_json(&[]);
    let blank = gate_json(&[("BURROW_MAX_LEGS", "   ")]);
    assert_eq!(unset, blank);
    assert_eq!(unset["inputs"]["legs"], 4);

    // Setting BURROW_MAX_LEGS overrides LEGS in multi-job mode, changing gate
    // identity and matching an equivalent LEGS value when unset.
    let capped = gate_json(&[("BURROW_MAX_LEGS", "16")]);
    assert_eq!(capped["inputs"]["legs"], 16);
    assert_ne!(capped, unset);
    assert_eq!(capped, gate_json(&[("LEGS", "16")]));
    assert_eq!(capped, gate_json(&[("BURROW_MAX_LEGS", " 016 ")]));

    // Multi-job mode via LEGS > 1 (even with install-nix: false) uses BURROW_MAX_LEGS.
    let multi_no_nix = gate_json(&[
        ("INSTALL_NIX", "false"),
        ("LEGS", "4"),
        ("BURROW_MAX_LEGS", "16"),
    ]);
    assert_eq!(multi_no_nix["inputs"]["legs"], 16);

    // Multi-job with both BURROW_MAX_LEGS and LEGS blank uses planner default 12.
    let default_cap = gate_json(&[("LEGS", "")]);
    assert_eq!(default_cap["inputs"]["legs"], 12);

    // Single-job mode (install-nix: false, legs <= 1) always runs with max_legs=1,
    // ignoring BURROW_MAX_LEGS.
    let single = gate_json(&[
        ("INSTALL_NIX", "false"),
        ("LEGS", "1"),
        ("BURROW_MAX_LEGS", "16"),
    ]);
    assert_eq!(single["inputs"]["legs"], 1);
    assert_eq!(
        single,
        gate_json(&[("INSTALL_NIX", "false"), ("LEGS", "1")])
    );

    // Invalid caps in multi-job mode fail the identity step rather than writing
    // a misleading gate.json.
    for bad in [
        &[("BURROW_MAX_LEGS", "0")][..],
        &[("BURROW_MAX_LEGS", "-2")][..],
        &[("BURROW_MAX_LEGS", "abc")][..],
        &[("BURROW_MAX_LEGS", "1.5")][..],
        &[("BURROW_MAX_LEGS", "10000000000000000000")][..],
        &[("LEGS", "0")][..],
    ] {
        let (code, said, gate) = identity(&s, &at, &identity_env(bad, &sha));
        assert_ne!(code, 0, "{bad:?}: {said}");
        assert!(gate.is_none(), "{bad:?}: wrote gate.json");
    }
}

/// With gate-reuse on, what a gate attests names the gate it was, as the
/// identity step wrote it, after everything it said before; off, the
/// predicate is what it always was (attestation.rs holds it to that).
#[test]
fn the_attestation_names_the_gate() {
    let wf = wf();
    let subject = step(&wf["jobs"]["gate"], "subject");
    let s = Scratch::default();
    let hook = crate::harness::runner_build_hook(&s);
    let real_nix = crate::harness::which("nix");
    s.stub(
        "nix",
        &format!("{hook}exec {} \"$@\"\n", real_nix.display()),
    );
    s.stub(
        "curl",
        "echo '{\"count\": 1, \"value\": \"eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJ4In0.c2ln\"}'\n",
    );
    let repo = s.join("repo");
    fs::create_dir(&repo).unwrap();
    s.git(&repo, &["init", "-q"]);
    s.commit(&repo, "a", "a");
    let sha = s.git(&repo, &["rev-parse", "HEAD"]);
    let tree = s.git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let gate = "{\"inputs\":{\"legs\":1},\"workflow\":{\"commit\":\"c\"}}";
    let base_result = serde_json::json!({
        "contract": "burrow-flake-result/v1",
        "result": "pass",
        "tree": {"git_tree": tree, "git_commit": sha, "dirty": false, "flake_subpath": ""},
        "commit": sha,
        "revision": null,
        "plan_digest": "a".repeat(64),
        "system": "x86_64-linux",
        "store": {"store_dir": "/nix/store", "build_store": null, "build_store_public_key": null, "substituters": []},
        "skipped": [],
        "timing": {"plan": {"discovery_ms": 0, "eval_ms": 0, "eval_outputs_sum_ms": 0, "store_query_ms": 0, "total_ms": 0}, "shared_build_ms": 0, "build_ms": 0, "build_sum_ms": 0, "queue_wait_ms": null, "join_ms": 0},
        "unknown_outputs": [],
        "outputs": [],
        "checks": [],
        "shared_cold": [],
        "jobs": [],
        "flaky_checks": [],
        "degradations": []
    });
    let mut predicates = Vec::new();
    for with in [true, false] {
        let temp = s.mkdtemp();
        write(&temp.join("flake.log"), "checks passed\n");
        write(&temp.join("result.json"), &base_result.to_string());
        if with {
            write(&temp.join("gate.json"), &format!("{gate}\n"));
        }
        let r = s.bash(
            script(subject),
            &repo,
            &[
                ("RUNNER_TEMP", temp.to_str().unwrap()),
                ("GITHUB_EVENT_NAME", "push"),
                ("GITHUB_SHA", &sha),
                ("GITHUB_REPOSITORY", "owner/repo"),
                ("OUTCOME", "success"),
                ("FILED", ""),
                ("SKIP", ""),
                ("PR_HEAD", ""),
                (
                    "TOOLS",
                    crate::harness::repo_file(".github/flake-check")
                        .to_str()
                        .unwrap(),
                ),
                (
                    "ACTIONS_ID_TOKEN_REQUEST_URL",
                    "https://token.example/x?a=1",
                ),
                ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "t"),
            ],
        );
        assert_eq!(r.code, 0, "{}", r.said());
        let attested = read(&temp.join("conary/conary-attestation"));
        let line = attested.lines().nth(2).unwrap().to_owned();
        predicates.push(line);
    }
    // Last, so what came before it reads as it did.
    assert!(
        predicates[0].ends_with(&format!(",\"gate\":{gate}}}")),
        "{}",
        predicates[0]
    );
    let before = |p: &str| p.split(",\"log\":").next().unwrap().to_owned();
    assert_eq!(before(&predicates[0]), before(&predicates[1]));
    assert!(!predicates[1].contains("gate"), "{}", predicates[1]);
}

/// Both `plan` (multi-job) and `check` (single-job) check from the tree source
/// when gate-reuse is on.
#[test]
fn the_gate_checks_the_tree_source() {
    let wf = wf();
    assert_eq!(
        step(&wf["jobs"]["plan"], "plan")["env"]["TREE_SOURCE"],
        "${{ inputs.gate-reuse }}"
    );
    assert_eq!(
        step(&wf["jobs"]["check"], "gate")["env"]["TREE_SOURCE"],
        "${{ inputs.gate-reuse }}"
    );
}
