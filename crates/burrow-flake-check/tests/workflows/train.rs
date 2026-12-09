//! burrow's own caller and its merge train: a push to a `conary/train/`
//! branch (the candidate the train would land) and a push to `main` run the
//! whole gate, its twelve legs and all, in `train`, from main's pinned copy
//! of the shared workflow, the only copy whose result Conary counts (its
//! docs/ci-attestation.md, "Checking one", rule 2) and matching workflow
//! identity so `gate-reuse` hits on `main` (Conary#388); `check` stays off
//! them, so a candidate or main push takes one gate, not two. A PR to main
//! gets its negative run from `train` alone, and runs `check` (with pr-gate
//! on) only when it edits `.github/workflows/flake-check.yml` or
//! `.github/flake-check/**` (failing closed if changed files can't be read);
//! a PR to any other base gets both from `check`. One negative run a head,
//! never two: each takes about 25 minutes on a hosted runner (burrow#1209).
//! The train asks for the check runs these name: `train / check` and
//! `train / negative`.

use yaml_serde::Value;

use crate::expr::{Ctx, V, condition, value};
use crate::harness::{Scratch, read, repo_file, script, step, workflow, write, yaml};

const CALLER: &str = ".github/workflows/flake.yml";
const RETARGET: &str = ".github/workflows/flake-retarget.yml";
/// The check runs the train's configuration names (remi's modules/burrow.nix,
/// `trainRequire` and `trainNegative`).
const GATE: &str = "train / check";
const NEGATIVE: &str = "train / negative";
/// The shared workflow prefix that `train` pins to a commit SHA on main (I7).
const TRAIN_WORKFLOW_PREFIX: &str = "FieldmouseWorks/burrow/.github/workflows/flake-check.yml@";

/// A run of the caller: its event, the pushed ref or the PR's base, and
/// (for a PR) the files changed by the PR (`None` simulates a `gh api` error).
struct Run {
    event: &'static str,
    git_ref: &'static str,
    base: &'static str,
    pr_files: Option<&'static [&'static str]>,
}

impl Run {
    fn ctx(&self) -> Ctx {
        let pr = self.event == "pull_request";
        [
            ("github.event_name", V::from(self.event)),
            ("github.ref", V::from(self.git_ref)),
            ("github.repository", V::from("FieldmouseWorks/burrow")),
            ("github.token", V::from("t")),
            (
                "github.event.pull_request.base.ref",
                if pr { V::from(self.base) } else { V::Null },
            ),
            (
                "github.event.pull_request.number",
                if pr { V::from(9) } else { V::Null },
            ),
            ("github.event.repository.default_branch", V::from("main")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect()
    }
}

/// Whether the caller's job runs: no `if` runs it on every run, and YAML's
/// own true or false says so whatever the run.
fn runs(job: &Value, ctx: &Ctx) -> bool {
    match job.get("if") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(_)) => condition(text_if(job), ctx),
        Some(other) => panic!("an if that's neither text nor a boolean: {other:?}"),
    }
}

/// Which of the caller's two calls a run takes.
fn routes(wf: &Value, run: &Run, from: Option<&str>) -> (bool, bool) {
    let ctx = routed(wf, run, from);
    (
        runs(&wf["jobs"]["check"], &ctx),
        runs(&wf["jobs"]["train"], &ctx),
    )
}

/// Execute the caller's router with the workflow's own environment bindings,
/// and give the run's context with its actual outputs, which the calls'
/// conditions and inputs read.
fn routed(wf: &Value, run: &Run, from: Option<&str>) -> Ctx {
    let mut ctx = run.ctx();
    ctx.insert(
        "github.event.changes.base".into(),
        from.map_or(V::Null, |base| {
            format!("{{ref: {{from: {base}}}}}").as_str().into()
        }),
    );
    let router = &wf["jobs"]["train-route"];
    assert_eq!(router["runs-on"], "ubuntu-latest");
    assert_eq!(
        router["permissions"],
        yaml("{contents: read, pull-requests: read}")
    );
    assert_eq!(
        router["outputs"]["train"],
        "${{ steps.route.outputs.train }}"
    );
    assert_eq!(
        router["outputs"]["pr-gate"],
        "${{ steps.route.outputs.pr-gate }}"
    );
    assert_eq!(wf["jobs"]["train"]["needs"], "train-route");
    assert_eq!(wf["jobs"]["check"]["needs"], "train-route");
    let (train_out, pr_gate_out) = if runs(router, &ctx) {
        let s = Scratch::default();
        match run.pr_files {
            Some(files) => {
                let body = files.join("\n");
                s.stub("gh", &format!("printf '%s\\n' '{body}'\n"));
            }
            None => s.stub("gh", "exit 1\n"),
        }
        let route = step(router, "route");
        let env: Vec<_> = route["env"]
            .as_mapping()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.as_str().unwrap(), value(v.as_str().unwrap(), &ctx).text()))
            .collect();
        let env: Vec<_> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let ran = s.bash(script(route), s.path(), &env);
        assert_eq!(ran.code, 0, "{}", ran.said());
        let mut train = None;
        let mut pr_gate = None;
        for line in ran.outputs.lines() {
            if let Some(v) = line.strip_prefix("train=") {
                train = Some(v.to_owned());
            } else if let Some(v) = line.strip_prefix("pr-gate=") {
                pr_gate = Some(v.to_owned());
            }
        }
        (
            train.expect("train output"),
            pr_gate.expect("pr-gate output"),
        )
    } else {
        (String::new(), String::new())
    };
    ctx.insert(
        "needs.train-route.outputs.train".into(),
        train_out.as_str().into(),
    );
    ctx.insert(
        "needs.train-route.outputs.pr-gate".into(),
        pr_gate_out.as_str().into(),
    );
    ctx
}

/// The `negative` input a call gives the shared workflow on a run: what its
/// `with` says, worked out, or the input's default.
fn negative_input(shared: &Value, call: &Value, ctx: &Ctx) -> V {
    match call["with"].get("negative") {
        Some(Value::Bool(b)) => V::Bool(*b),
        Some(Value::String(e)) => value(e, ctx),
        Some(other) => panic!("a negative that's neither text nor a boolean: {other:?}"),
        None => {
            let input = &shared["on"]["workflow_call"]["inputs"]["negative"];
            assert_eq!(input["type"], "boolean");
            V::Bool(input["default"].as_bool().expect("a default"))
        }
    }
}

/// The `pr-gate` input a call gives the shared workflow on a run.
fn pr_gate_input(call: &Value, ctx: &Ctx) -> bool {
    match call["with"].get("pr-gate") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(e)) => value(e, ctx).truthy(),
        None => true,
        Some(other) => panic!("a pr-gate that's neither text nor a boolean: {other:?}"),
    }
}

/// Which of the caller's two calls each run takes.
#[test]
fn a_candidate_takes_the_train_gate_and_only_it() {
    let wf = workflow(CALLER);
    // A candidate's push starts a run at all.
    assert_eq!(
        wf["on"]["push"]["branches"],
        yaml(r#"[main, "conary/train/**"]"#),
        "{CALLER} doesn't run on the train's candidates"
    );
    for (run, takes_check, takes_train) in [
        // main's own push: routes through `train` so workflow identity matches
        // the train candidate that just landed and gate-reuse hits (Conary#388).
        (
            Run {
                event: "push",
                git_ref: "refs/heads/main",
                base: "",
                pr_files: Some(&[]),
            },
            false,
            true,
        ),
        // Case variant of main is a distinct git branch: not routed to train.
        (
            Run {
                event: "push",
                git_ref: "refs/heads/Main",
                base: "",
                pr_files: Some(&[]),
            },
            true,
            false,
        ),
        // A candidate: main with PRs on top, as Conary names its branches
        // (remi's train has pushed conary/train/268tq1gyyzm3yg3pnkj745s281).
        (
            Run {
                event: "push",
                git_ref: "refs/heads/conary/train/268tq1gyyzm3yg3pnkj745s281",
                base: "",
                pr_files: Some(&[]),
            },
            false,
            true,
        ),
        (
            Run {
                event: "push",
                git_ref: "refs/heads/conary/train/a/b",
                base: "",
                pr_files: Some(&[]),
            },
            false,
            true,
        ),
        // A PR to main not editing flake-check.yml / .github/flake-check/**:
        // skips local PR gate (`pr-gate: false`) and runs only `train`.
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "main",
                pr_files: Some(&["crates/burrow-flake-check/src/whole.rs", "README.md"]),
            },
            false,
            true,
        ),
        // A PR to main editing flake-check.yml: runs local PR gate in `check`
        // alongside `train`'s negative run.
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "main",
                pr_files: Some(&[".github/workflows/flake-check.yml"]),
            },
            true,
            true,
        ),
        // A PR to main editing .github/flake-check/**: runs local PR gate too.
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "main",
                pr_files: Some(&[".github/flake-check/run.sh"]),
            },
            true,
            true,
        ),
        // When changed files cannot be listed from GitHub, fail closed to pr-gate=true.
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "main",
                pr_files: None,
            },
            true,
            true,
        ),
        // A PR to another branch, which the train never lands: its gate only.
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "release",
                pr_files: Some(&["README.md"]),
            },
            true,
            false,
        ),
        // Distinct branches even though GitHub's expression equality ignores case.
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "Main",
                pr_files: Some(&["README.md"]),
            },
            true,
            false,
        ),
        (
            Run {
                event: "pull_request",
                git_ref: "refs/pull/9/merge",
                base: "MAIN",
                pr_files: Some(&["README.md"]),
            },
            true,
            false,
        ),
        // A branch under conary/ that isn't the train's.
        (
            Run {
                event: "push",
                git_ref: "refs/heads/conary/trains",
                base: "",
                pr_files: Some(&[]),
            },
            true,
            false,
        ),
    ] {
        let at = format!(
            "{} {} {} {:?}",
            run.event, run.git_ref, run.base, run.pr_files
        );
        assert_eq!(routes(&wf, &run, None), (takes_check, takes_train), "{at}");
    }
}

/// Retargeting in either direction uses the new base, never the old one.
/// Edits that leave the base alone start neither gate nor router.
#[test]
fn retargets_and_case_variants_keep_only_their_intended_work() {
    let (caller, retarget) = (workflow(CALLER), workflow(RETARGET));
    let mut router = retarget["jobs"]["train-route"].clone();
    assert_eq!(router["if"], "github.event.changes.base");
    router.as_mapping_mut().unwrap().remove("if");
    assert_eq!(router, caller["jobs"]["train-route"]);
    let shared = workflow(".github/workflows/flake-check.yml");
    let s = Scratch::default();
    for (base, pr_files) in [
        ("main", &["crates/burrow-flake-check/src/whole.rs"][..]),
        ("main", &[".github/workflows/flake-check.yml"][..]),
        ("Main", &["README.md"][..]),
        ("MAIN", &["README.md"][..]),
        ("release", &["README.md"][..]),
        ("main2", &["README.md"][..]),
    ] {
        let run = Run {
            event: "pull_request",
            git_ref: "refs/pull/9/merge",
            base,
            pr_files: Some(pr_files),
        };
        let edits_workflow = pr_files.iter().any(|p| {
            *p == ".github/workflows/flake-check.yml" || p.starts_with(".github/flake-check/")
        });
        let expected = (base != "main" || edits_workflow, base == "main");
        assert_eq!(routes(&caller, &run, None), expected, "{base} {pr_files:?}");
        for from in ["main", "Main", "MAIN", "release"] {
            assert_eq!(
                routes(&retarget, &run, Some(from)),
                expected,
                "{from} -> {base} {pr_files:?}"
            );
        }
        assert_eq!(
            routes(&retarget, &run, None),
            (false, false),
            "edit, {base}"
        );

        // With the train selected, the shared workflow must give an exact
        // default PR only negative/commit work (and skip local `check` unless
        // the PR edits flake-check.yml / .github/flake-check/**). One call
        // runs the negative on a head, never both (burrow#1209): the train's
        // on a PR to main, the one it counts, and check's otherwise.
        for (wf, from) in [(&caller, None), (&retarget, Some("release"))] {
            let ctx = routed(wf, &run, from);
            let mut negatives = vec![];
            for (name, active) in [("check", expected.0), ("train", expected.1)] {
                if !active {
                    continue;
                }
                let call = &wf["jobs"][name];
                let negative = negative_input(&shared, call, &ctx);
                let pr_gate = pr_gate_input(call, &ctx);
                let ran = s.bash(
                    script(step(&shared["jobs"]["lane"], "base")),
                    s.path(),
                    &[
                        ("BASE", base),
                        ("DEFAULT", "main"),
                        ("PR_GATE", if pr_gate { "true" } else { "false" }),
                    ],
                );
                assert_eq!(ran.code, 0, "{}", ran.said());
                let lands = ran.outputs.trim() == "lands=true";
                assert_eq!(lands, name == "train", "{name}, {base}, {pr_files:?}");
                let mut ctx = run.ctx();
                ctx.extend([
                    ("cancelled()".into(), false.into()),
                    ("needs.lane.result".into(), "success".into()),
                    (
                        "needs.lane.outputs.gate".into(),
                        if lands { "train" } else { "full" }.into(),
                    ),
                    // A PR never asks gate-reuse (reuse.rs).
                    ("needs.reuse.outputs.hit".into(), V::Null),
                    ("inputs.install-nix".into(), true.into()),
                    ("inputs.legs".into(), V::from(12)),
                    ("inputs.negative".into(), negative),
                ]);
                assert_eq!(
                    runs(&shared["jobs"]["plan"], &ctx),
                    !lands,
                    "{name}, {base}"
                );
                assert!(runs(&shared["jobs"]["commits"], &ctx), "{name}, {base}");
                if runs(&shared["jobs"]["negative"], &ctx) {
                    negatives.push(name);
                }
            }
            let want = if expected.1 { "train" } else { "check" };
            assert_eq!(negatives, [want], "{base}, from {from:?}");
        }
    }
}

/// `train` is `check`'s gate, from main's copy, with the PR's own gate left to
/// `check`: the same inputs, pr-gate off.
#[test]
fn the_train_gate_is_the_whole_gate_from_mains_copy() {
    let wf = workflow(CALLER);
    let (check, train) = (&wf["jobs"]["check"], &wf["jobs"]["train"]);
    // Signed by the workflow pinned to a 40-char commit SHA on main (never
    // a mutable @main ref or a branch's `./` copy). Provenance of that SHA on
    // `main` is enforced against GitHub by `.github/workflows/house.yml`'s
    // `train-pin` step because Nix-sandboxed tests have no git history or network.
    let train_uses = train["uses"].as_str().expect("train uses");
    let pin = train_uses
        .strip_prefix(TRAIN_WORKFLOW_PREFIX)
        .unwrap_or_else(|| panic!("train must pin {TRAIN_WORKFLOW_PREFIX}<sha>, got {train_uses}"));
    assert!(
        pin.len() == 40 && pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "train workflow ref must be a 40-char lowercase hex commit SHA, got {pin:?}"
    );
    assert_eq!(check["uses"], "./.github/workflows/flake-check.yml");
    assert_eq!(train["permissions"], check["permissions"]);
    assert_eq!(train["permissions"]["id-token"], "write");
    // check's negative is off where train's runs, and train's is the
    // input's default (main's copy may predate the input).
    assert_eq!(check["needs"], "train-route");
    assert_eq!(
        check["with"]["negative"],
        "${{ needs.train-route.outputs.train != 'true' }}"
    );
    assert_eq!(
        check["with"]["pr-gate"],
        "${{ needs.train-route.outputs.pr-gate == 'true' }}"
    );
    assert!(train["with"].get("negative").is_none());
    assert_eq!(check["with"]["flaky"], true);
    let mut with = check["with"].clone();
    let w = with.as_mapping_mut().unwrap();
    w.remove("negative");
    w.insert("pr-gate".into(), false.into());
    assert_eq!(train["with"], with);
    assert_eq!(train["with"]["legs"], 12);
}

#[test]
fn train_pin_provenance_check_holds_house_workflow_to_main_commits() {
    let house = workflow(".github/workflows/house.yml")["jobs"]["house"].clone();
    let pin_step = step(&house, "train-pin");
    assert_eq!(pin_step["shell"], "bash");
    assert_eq!(pin_step["env"]["GH_TOKEN"], "${{ github.token }}");

    let s = Scratch::default();
    for path in [CALLER, RETARGET] {
        write(&s.join(path), &read(&repo_file(path)));
    }
    let log = s.join("gh.log");
    s.stub(
        "gh",
        "echo \"$*\" >> \"$GH_LOG\"\n[ -z \"$GH_FAIL\" ] || exit 1\nprintf '%s\\n' \"$STATUS\"\n",
    );

    let pin = workflow(CALLER)["jobs"]["train"]["uses"]
        .as_str()
        .unwrap()
        .strip_prefix(TRAIN_WORKFLOW_PREFIX)
        .unwrap()
        .to_owned();
    let want_call =
        format!("api repos/FieldmouseWorks/burrow/compare/{pin}...main?per_page=1 --jq .status");

    for status in ["identical", "ahead"] {
        let _ = std::fs::remove_file(&log);
        let ran = s.bash(
            script(pin_step),
            s.path(),
            &[
                ("GH_TOKEN", "t"),
                ("GH_LOG", log.to_str().unwrap()),
                ("GH_FAIL", ""),
                ("STATUS", status),
            ],
        );
        assert_eq!(ran.code, 0, "{status}: {}", ran.said());
        let calls: Vec<_> = read(&log).lines().map(str::to_owned).collect();
        assert_eq!(
            calls,
            vec![want_call.clone(), want_call.clone()],
            "{status}"
        );
    }

    for (status, fail) in [("behind", ""), ("diverged", ""), ("identical", "1")] {
        let ran = s.bash(
            script(pin_step),
            s.path(),
            &[
                ("GH_TOKEN", "t"),
                ("GH_LOG", log.to_str().unwrap()),
                ("GH_FAIL", fail),
                ("STATUS", status),
            ],
        );
        assert_ne!(ran.code, 0, "status={status} fail={fail} should fail");
    }

    let mutable = read(&repo_file(CALLER)).replace(&format!("@{pin}"), "@main");
    write(&s.join(CALLER), &mutable);
    let ran = s.bash(
        script(pin_step),
        s.path(),
        &[
            ("GH_TOKEN", "t"),
            ("GH_LOG", log.to_str().unwrap()),
            ("GH_FAIL", ""),
            ("STATUS", "identical"),
        ],
    );
    assert_ne!(ran.code, 0, "@main must be rejected: {}", ran.said());
}

/// Nothing burrow's gate is called with skips a check: the train counts no
/// result that skipped one (Conary's train/gate.rs), so a skip in `train`
/// would hold every candidate forever. The agents test, which hosted runners
/// can't boot, is a proof (legacyPackages.SYSTEM.proofs), not a check.
#[test]
fn no_call_skips_a_check() {
    for file in [CALLER, RETARGET] {
        let wf = workflow(file);
        for job in ["check", "train"] {
            assert!(
                wf["jobs"][job]["with"].get("build-skip").is_none(),
                "{file}'s {job} skips {:?}",
                wf["jobs"][job]["with"]["build-skip"]
            );
        }
    }
}

/// The names the train's configuration gives: the gate's own job, which with
/// legs is the one named check, and the negative's, each under `train`; the
/// gate runs and signs on a push, the negative on a PR.
#[test]
fn the_train_asks_for_names_the_shared_workflow_gives() {
    let shared = workflow(".github/workflows/flake-check.yml");
    let train = &workflow(CALLER)["jobs"]["train"];
    let legs = train["with"]["legs"].as_u64().expect("legs");
    let mut ctx: Ctx = [
        ("inputs.install-nix", V::from(true)),
        ("inputs.legs", V::from(legs)),
        ("github.event_name", V::from("push")),
        ("cancelled()", V::from(false)),
        ("needs.lane.result", V::from("skipped")),
        ("needs.lane.outputs.gate", V::Null),
        ("needs.plan.result", V::from("success")),
        ("needs.plan.outputs.has-legs", V::from("true")),
        ("needs.leg.result", V::from("success")),
        // A candidate never asks gate-reuse (reuse.rs).
        ("needs.reuse.outputs.hit", V::Null),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    let jobs = &shared["jobs"];
    let gate = &jobs["gate"];
    let name = value(gate["name"].as_str().expect("a name"), &ctx).text();
    assert_eq!(format!("train / {name}"), GATE);
    // On a candidate's push: plan, its build-only legs, then the join job (`gate`), which signs.
    assert!(condition(text_if(&jobs["plan"]), &ctx), "plan skips a push");
    assert!(
        condition(text_if(&jobs["leg"]), &ctx),
        "the legs skip a push"
    );
    assert!(condition(text_if(gate), &ctx), "the gate job skips a push");
    let subject = gate["steps"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "subject")
        .expect("a subject step");
    ctx.insert("steps.gate.outcome".into(), V::from("success"));
    assert!(
        condition(text_if(subject), &ctx),
        "a push's gate isn't signed"
    );

    // Its check run is named for its job, which has no name of its own.
    let negative = &jobs["negative"];
    assert!(negative.get("name").is_none(), "{:?}", negative["name"]);
    assert_eq!(NEGATIVE.strip_prefix("train / "), Some("negative"));
    ctx.insert("github.event_name".into(), V::from("pull_request"));
    ctx.insert(
        "inputs.negative".into(),
        negative_input(&shared, train, &ctx),
    );
    assert!(
        condition(text_if(negative), &ctx),
        "a PR has no negative run"
    );
}

fn text_if(job: &Value) -> &str {
    let c = job["if"].as_str().expect("an if");
    c.strip_prefix("${{")
        .and_then(|c| c.strip_suffix("}}"))
        .unwrap_or(c)
}
