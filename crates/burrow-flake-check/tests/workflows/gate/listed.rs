//! The checks a gate evaluated, recorded in the unified result file
//! (`result.json`) and emitted in the Conary v1 predicate on pass (#1691):
//! their bare names, sorted, built or skipped, and no output that isn't a
//! check. A gate that didn't pass omits `checks` from its predicate.

use super::{EVERY, Gate, Run};
use crate::harness::{read, repo_file, script, step, workflow};

/// The predicate signed from the gate's `result.json`.
fn predicate_checks(g: &Gate, dir: &std::path::Path, outcome: &str) -> Option<Vec<String>> {
    g.s.stub("curl", "echo '{\"value\": \"token\"}'\n");
    let wf = workflow(".github/workflows/flake-check.yml");
    let sha = g.s.git(dir, &["rev-parse", "HEAD"]);
    let subject = g.s.bash(
        script(step(&wf["jobs"]["check"], "subject")),
        dir,
        &[
            ("RUNNER_TEMP", g.s.path().to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_SHA", &sha),
            ("GITHUB_REPOSITORY", "owner/repo"),
            ("OUTCOME", outcome),
            ("SKIP", "vm"),
            (
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "https://token.example/x?a=1",
            ),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "t"),
        ],
    );
    assert_eq!(subject.code, 0, "{}", subject.said());
    let pred: serde_json::Value =
        serde_json::from_str(&read(&g.s.join("conary/predicate.json"))).unwrap();
    pred.get("checks").map(|v| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_owned())
            .collect()
    })
}

#[test]
fn a_gate_that_passed_lists_the_checks_it_evaluated() {
    let g = Gate::new();
    let d = g.flake(EVERY);
    let r = g.run(
        &d,
        Run {
            skip: "vm",
            ..Run::default()
        },
    );
    assert_eq!(r.code, 0, "{}", r.out);
    let result: serde_json::Value = serde_json::from_str(&read(&g.s.join("result.json"))).unwrap();
    let names: Vec<&str> = result["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "vm"], "{result}");
    assert_eq!(
        predicate_checks(&g, &d, "success"),
        Some(vec!["a".to_owned(), "vm".to_owned()]),
        "{}",
        r.out
    );
}

#[test]
fn a_gate_that_didnt_pass_omits_checks_from_its_predicate() {
    let g = Gate::new();
    let d = g.flake(EVERY);
    let r = g.run(
        &d,
        Run {
            skip: "vm",
            build_fail: "-a.drv",
            ..Run::default()
        },
    );
    assert_ne!(r.code, 0, "{}", r.out);
    assert_eq!(predicate_checks(&g, &d, "failure"), None, "{}", r.out);
}
