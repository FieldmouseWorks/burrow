//! The shared CI's attestation step, its own script run with curl and gh
//! stood in for: every repo's job signs its gate's result with its own
//! token, whose audience names the digest of the statement it keeps beside
//! the token (FieldmouseWorks/Conary, docs/ci-attestation.md), the only
//! evidence Conary's train reads, a public repo's too, whose result
//! actions/attest also bundles; a gate a check failed is attested as failed,
//! one that broke as an error, and a run with no OIDC token attests nothing.
//! In Stage 2 multi-job runs, `plan` plans once, `leg` jobs evaluate nothing
//! and attest nothing, and `gate` (named `check`) runs `burrow-flake-check
//! join` to verify every planned build and tree match, writes the unified
//! result file, and attests from it with the same `subject` step as
//! single-job `check` (`burrow-flake-check run`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use sha2::{Digest, Sha256};

use crate::harness::{
    Scratch, read, repo_file, runner_build_hook, script, step, steps, which, workflow, write, yaml,
};

const TOKEN: &str = "eyJhbGciOiJSUzI1NiJ9.eyJhdWQiOiJ4In0.c2ln";

fn job() -> yaml_serde::Value {
    workflow(".github/workflows/flake-check.yml")["jobs"]["check"].clone()
}

/// The step, and where it is among the job's.
fn subject(job: &yaml_serde::Value) -> (usize, &yaml_serde::Value) {
    steps(job)
        .iter()
        .enumerate()
        .find(|(_, s)| s["id"] == "subject")
        .expect("a subject step")
}

/// Build a minimal valid `burrow-flake-result/v1` JSON document for testing
/// `subject` (`burrow-flake-check predicate`).
fn sample_result(
    verdict: &str,
    error: Option<&str>,
    tree: &str,
    checks: &[&str],
    skipped: &[&str],
) -> String {
    let check_entries: Vec<serde_json::Value> = checks
        .iter()
        .map(|name| {
            let outcome = if skipped.contains(name) {
                "skipped"
            } else if verdict == "fail" {
                "failed"
            } else {
                "built"
            };
            serde_json::json!({
                "name": name,
                "what": format!("checks.x86_64-linux.{name}"),
                "drv": format!("/nix/store/00000000000000000000000000000000-{name}.drv"),
                "eval_ms": 1,
                "outcome": outcome,
                "cold_drvs": [],
                "attempts": if outcome == "skipped" { 0 } else { 1 }
            })
        })
        .collect();
    serde_json::json!({
        "contract": "burrow-flake-result/v1",
        "result": verdict,
        "error": error,
        "tree": {
            "git_tree": tree,
            "dirty": false,
            "flake_subpath": ""
        },
        "plan_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
        "system": "x86_64-linux",
        "store": {
            "store_dir": "/nix/store",
            "substituters": []
        },
        "skipped": skipped,
        "timing": {
            "plan": { "discovery_ms": 0, "eval_ms": 1, "eval_outputs_sum_ms": 1, "store_query_ms": 0, "total_ms": 1 },
            "shared_build_ms": 0,
            "build_ms": 0,
            "build_sum_ms": 0,
            "queue_wait_ms": null,
            "join_ms": 0
        },
        "unknown_outputs": [],
        "outputs": [],
        "checks": check_entries,
        "shared_cold": [],
        "jobs": [],
        "flaky_checks": [],
        "degradations": []
    })
    .to_string()
}

#[test]
fn every_push_and_pr_attests_and_uploads() {
    let wf = workflow(".github/workflows/flake-check.yml");
    let check_job = &wf["jobs"]["check"];
    // Single-job `check` inherits the caller's OIDC and attestations grants,
    // checked for every shipped caller below.
    assert!(check_job.get("permissions").is_none());
    for path in [
        ".github/workflows/flake.yml",
        ".github/workflows/flake-retarget.yml",
        "templates/project/.github/workflows/flake.yml",
        "templates/project/.github/workflows/flake-retarget.yml",
    ] {
        let caller_wf = workflow(path);
        for (name, call) in caller_wf["jobs"].as_mapping().unwrap() {
            if call["uses"]
                .as_str()
                .is_some_and(|u| u.contains("/flake-check.yml"))
            {
                for (scope, level) in [
                    ("contents", "read"),
                    ("id-token", "write"),
                    ("attestations", "write"),
                ] {
                    assert_eq!(
                        call["permissions"][scope], level,
                        "{path} {name:?}: {scope}"
                    );
                }
            }
        }
    }
    for j in [check_job, &wf["jobs"]["gate"]] {
        let (at, step) = subject(j);
        assert_eq!(step["shell"], "bash");
        assert_eq!(
            step["if"],
            "${{ !cancelled() && steps.gate.outcome != 'skipped' && (github.event_name == 'push' || github.event_name == 'pull_request') }}"
        );
        assert!(step["env"].get("PRIVATE").is_none(), "{:?}", step["env"]);
        assert_eq!(step["env"]["OUTCOME"], "${{ steps.gate.outcome }}");
        assert_eq!(step["env"]["FILED"], "${{ steps.flaky-file.outcome }}");
        assert!(
            script(step).contains(r#"bash "$TOOLS/run.sh" predicate"#),
            "{}",
            script(step)
        );
        // After it: the log, the token's attestation, the Sigstore bundle
        // (public repos only), and the unified result file.
        let after = &steps(j)[at + 1..at + 5];
        let uses = |s: &yaml_serde::Value, action: &str| {
            s["uses"].as_str().is_some_and(|u| u.starts_with(action))
        };
        let (log_up, token_up, bundle, result_up) = (&after[0], &after[1], &after[2], &after[3]);
        assert!(uses(log_up, "actions/upload-artifact@"), "{log_up:?}");
        assert_eq!(log_up["with"]["name"], "${{ steps.subject.outputs.log }}");
        assert!(uses(token_up, "actions/upload-artifact@"), "{token_up:?}");
        assert_eq!(
            token_up["if"],
            "${{ !cancelled() && steps.subject.outputs.attestation }}"
        );
        assert_eq!(
            token_up["with"],
            yaml(
                r#"
                name: "${{ steps.subject.outputs.attestation-name }}"
                path: "${{ steps.subject.outputs.attestation }}"
                "#
            )
        );
        assert!(uses(bundle, "actions/attest@"), "{bundle:?}");
        assert_eq!(
            bundle["if"],
            "${{ !cancelled() && steps.subject.outputs.path && !github.event.repository.private }}"
        );
        assert!(uses(result_up, "actions/upload-artifact@"), "{result_up:?}");
        assert_eq!(
            result_up["with"]["name"],
            "${{ steps.subject.outputs.result-name }}"
        );
        assert_eq!(result_up["with"]["path"], "${{ runner.temp }}/result.json");
    }
}

/// A repo, curl answering with a token (every call logged), and gh answering
/// the compare a PR's subject asks for.
struct Repo {
    s: Scratch,
    repo: PathBuf,
    /// main's first commit.
    tip: String,
}

/// What the step did.
struct Attested {
    code: i32,
    said: String,
    outputs: BTreeMap<String, String>,
    /// The file it attested to, if any.
    attested: Option<String>,
    /// curl's arguments.
    curl: Vec<String>,
}

impl Repo {
    fn new() -> Repo {
        let s = Scratch::default();
        let hook = runner_build_hook(&s);
        let real_nix = which("nix");
        s.stub(
            "nix",
            &format!("{hook}exec {} \"$@\"\n", real_nix.display()),
        );
        s.stub(
            "curl",
            &format!(
                "printf '%s\\n' \"$@\" >> \"$CURL_LOG\"\n[ -z \"$CURL_FAIL\" ] || exit 22\necho '{{\"count\": 1, \"value\": \"{TOKEN}\"}}'\n"
            ),
        );
        s.stub("gh", "echo \"$MERGE_BASE\"\n");
        let repo = s.join("repo");
        std::fs::create_dir(&repo).unwrap();
        s.git(&repo, &["init", "-q"]);
        let tip = s.commit(&repo, "a", "a");
        Repo { s, repo, tip }
    }

    fn rev(&self, what: &str) -> String {
        self.s.git(&self.repo, &["rev-parse", what])
    }

    fn run(&self, c: Case) -> Attested {
        let runner_temp = self.s.mkdtemp();
        write(&runner_temp.join("flake.log"), "checks passed\n");
        let tree = self.rev("HEAD^{tree}");
        match c.result_json {
            Some(raw) => write(&runner_temp.join("result.json"), raw),
            None if c.write_result => {
                write(
                    &runner_temp.join("result.json"),
                    &sample_result(c.verdict, c.error, &tree, c.checks, &["agents"]),
                );
            }
            None => {}
        }
        if let Some(err_text) = c.gate_error {
            write(&runner_temp.join("gate-error"), err_text);
        }
        if let Some(gate) = c.gate {
            write(&runner_temp.join("gate.json"), gate);
        }
        let curl_log = runner_temp.join("curl.log");
        write(&curl_log, "");
        let sha = self.rev("HEAD");
        let pr_head = match c.pr_head {
            Some(head) => head.to_owned(),
            None if c.event == "pull_request" => self.rev("HEAD^2"),
            None => String::new(),
        };
        let tools = repo_file(".github/flake-check");
        let mut env = vec![
            ("RUNNER_TEMP", runner_temp.to_str().unwrap()),
            ("TOOLS", tools.to_str().unwrap()),
            ("GITHUB_EVENT_NAME", c.event),
            ("GITHUB_SHA", &sha),
            ("GITHUB_REPOSITORY", "owner/repo"),
            ("OUTCOME", c.outcome),
            ("FILED", c.filed),
            ("SKIP", "agents"),
            ("PR_HEAD", &pr_head),
            ("CURL_LOG", curl_log.to_str().unwrap()),
            ("CURL_FAIL", if c.token_fails { "1" } else { "" }),
            ("MERGE_BASE", c.merge_base),
            ("GH_TOKEN", "t"),
        ];
        if c.oidc {
            env.push(("ACTIONS_ID_TOKEN_REQUEST_URL", c.token_url));
            env.push(("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token"));
        }
        let job = job();
        let ran = self.s.bash(script(subject(&job).1), &self.repo, &env);
        let outputs: BTreeMap<String, String> = ran
            .outputs
            .lines()
            .map(|l| {
                let (k, v) = l.split_once('=').expect("name=value");
                (k.to_owned(), v.to_owned())
            })
            .collect();
        let attested = outputs.get("attestation").map(|p| read(p.as_ref()));
        Attested {
            code: ran.code,
            said: ran.said(),
            outputs,
            attested,
            curl: read(&curl_log).lines().map(str::to_owned).collect(),
        }
    }

    /// A PR's merge, as the merge step leaves it: main moved on, then the
    /// PR's head merged onto it. The head.
    fn merge_a_pr(&self) -> String {
        self.s.git(&self.repo, &["checkout", "-q", "-b", "pr"]);
        let head = self.s.commit(&self.repo, "b", "b");
        self.s.git(&self.repo, &["checkout", "-q", "main"]);
        self.s.commit(&self.repo, "c", "c");
        self.s
            .git(&self.repo, &["merge", "-q", "--no-ff", "--no-edit", &head]);
        head
    }
}

/// A run of the step: a push with a passing gate and an OIDC token, unless
/// it says otherwise.
struct Case<'a> {
    outcome: &'a str,
    write_result: bool,
    verdict: &'a str,
    error: Option<&'a str>,
    /// Raw `result.json` override, if testing malformed/custom files.
    result_json: Option<&'a str>,
    /// Error message left in `gate-error` when `result.json` wasn't written.
    gate_error: Option<&'a str>,
    event: &'a str,
    oidc: bool,
    token_fails: bool,
    token_url: &'a str,
    merge_base: &'a str,
    pr_head: Option<&'a str>,
    filed: &'a str,
    checks: &'a [&'a str],
    gate: Option<&'a str>,
}

impl Default for Case<'_> {
    fn default() -> Self {
        Case {
            outcome: "success",
            write_result: true,
            verdict: "pass",
            error: None,
            result_json: None,
            gate_error: None,
            event: "push",
            oidc: true,
            token_fails: false,
            token_url: "https://token.example/idtoken?api-version=2.0",
            merge_base: "",
            pr_head: None,
            filed: "",
            checks: &[],
            gate: None,
        }
    }
}

/// The statement and the token, as a verifier splits the file.
fn statement_of(attested: &str) -> (String, &str) {
    let (statement, token) = attested
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .expect("a token line");
    (format!("{statement}\n"), token)
}

fn predicate(statement: &str, line: usize) -> serde_json::Value {
    serde_json::from_str(statement.lines().nth(line).expect("a predicate")).unwrap()
}

/// A push: the subject, the predicate on one line, the token. Its audience
/// names the statement's digest, the request carries the run's own request
/// token, and the attestation's artifact shares the log's uuid.
#[test]
fn a_push_attests_with_its_own_token() {
    let r = Repo::new();
    let a = r.run(Case::default());
    assert_eq!(a.code, 0, "{}", a.said);
    let (statement, token) = statement_of(a.attested.as_deref().expect("an attestation"));
    assert_eq!(token, TOKEN);
    let lines: Vec<&str> = statement.lines().collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[..2], ["conary commit v1", r.rev("HEAD").as_str()]);
    let p = predicate(&statement, 2);
    assert_eq!(
        p,
        serde_json::json!({"result": "pass", "revision": null, "tree": r.rev("HEAD^{tree}"),
                           "skipped": ["agents"], "checks": [], "log": p["log"]})
    );
    assert_eq!(
        format!("{}{}\n", read(a.outputs["path"].as_ref()), lines[2]),
        statement
    );
    let digest: String = Sha256::digest(statement.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let audience = format!("conary-attestation:v1:sha256:{digest}");
    assert!(
        a.curl
            .contains(&"Authorization: bearer request-token".to_owned()),
        "{:?}",
        a.curl
    );
    let url = a.curl.last().expect("a token request");
    assert_eq!(
        url,
        &format!("https://token.example/idtoken?api-version=2.0&audience={audience}")
    );
    let uuid = a.outputs["log"]
        .strip_prefix("flake-log-")
        .expect("a log name");
    assert_eq!(
        a.outputs["attestation-name"],
        format!("conary-attestation-{uuid}")
    );
    assert_eq!(a.outputs["result-name"], format!("flake-result-{uuid}"));
    assert_eq!(p["log"]["artifact"], a.outputs["log"].as_str());
}

/// A gate that passed names the checks it evaluated (#1691), sorted, beside
/// the gate's identity; an empty list is preserved as `[]`; a corrupt
/// `result.json` fails rather than signing.
#[test]
fn a_pass_names_the_checks_it_evaluated() {
    let r = Repo::new();
    let gate = r#"{"workflow":{"repository":"o/w","commit":"c"},"inputs":{"legs":1}}"#;
    let with = r.run(Case {
        checks: &["vm", "a"],
        gate: Some(gate),
        ..Case::default()
    });
    let none = r.run(Case {
        checks: &[],
        gate: Some(gate),
        ..Case::default()
    });
    let predicate_of = |a: &Attested| {
        assert_eq!(a.code, 0, "{}", a.said);
        let (statement, _) = statement_of(a.attested.as_deref().expect("an attestation"));
        predicate(&statement, 2)
    };
    let (mut with, mut none) = (predicate_of(&with), predicate_of(&none));
    assert_eq!(with["checks"], serde_json::json!(["a", "vm"]));
    assert_eq!(none["checks"], serde_json::json!([]));
    assert_eq!(
        with["gate"],
        serde_json::from_str::<serde_json::Value>(gate).unwrap()
    );
    with["checks"] = none["checks"].clone();
    with["log"] = none["log"].clone();
    assert_eq!(with, none);
    none.as_object_mut().unwrap().remove("checks");
    // A result file it can't parse is no pass to sign.
    let bad = r.run(Case {
        result_json: Some(r#"{"not":"a result"}"#),
        ..Case::default()
    });
    assert!(bad.code != 0 && bad.attested.is_none(), "{}", bad.said);
}

/// A gate a check failed is attested too, as failed (omitting `checks`).
#[test]
fn a_failed_gate_attests_a_fail() {
    let r = Repo::new();
    let a = r.run(Case {
        outcome: "failure",
        verdict: "fail",
        checks: &["a"],
        ..Case::default()
    });
    assert_eq!(a.code, 0, "{}", a.said);
    let (statement, _) = statement_of(a.attested.as_deref().expect("an attestation"));
    let p = predicate(&statement, 2);
    assert_eq!(p["result"], "fail");
    assert!(p.get("checks").is_none(), "{p}");
}

/// Any gate that ended without writing a result file (or with an error
/// verdict / `gate-error`) attests `error` with the reason (#1400).
#[test]
fn a_gate_that_didnt_say_fail_attests_an_error() {
    const NONE: &str = "the gate ended without saying a check failed";
    for (write_result, verdict, error, gate_error, why) in [
        (false, "error", None, None, NONE),
        (false, "error", None, Some(""), NONE),
        (
            false,
            "error",
            None,
            Some("couldn't write \"its\" log: 100% full\n"),
            "couldn't write \"its\" log: 100% full",
        ),
        (
            true,
            "error",
            Some("leg 2 of 3 missing"),
            None,
            "leg 2 of 3 missing",
        ),
    ] {
        let r = Repo::new();
        let a = r.run(Case {
            outcome: "failure",
            write_result,
            verdict,
            error,
            gate_error,
            ..Case::default()
        });
        assert_eq!(a.code, 0, "{}", a.said);
        let (statement, _) = statement_of(a.attested.as_deref().expect("an attestation"));
        let p = predicate(&statement, 2);
        assert_eq!(p["result"], "error", "{why}");
        let got = p["error"].as_str().unwrap_or_default();
        assert!(got.starts_with(why), "{why}: {got}");
    }
}

/// A pass whose flaky checks' report wasn't filed is an error: an
/// unrecorded flake is one nobody fixes (docs/CANON.md#flaky-tests).
#[test]
fn a_pass_whose_flaky_report_wasnt_filed_attests_an_error() {
    for (filed, result) in [("failure", "error"), ("success", "pass"), ("", "pass")] {
        let r = Repo::new();
        let a = r.run(Case {
            filed,
            ..Case::default()
        });
        assert_eq!(a.code, 0, "{}", a.said);
        let (statement, _) = statement_of(a.attested.as_deref().expect("an attestation"));
        let p = predicate(&statement, 2);
        assert_eq!(p["result"], result, "{filed:?}");
        if result == "error" {
            let error = p["error"].as_str().unwrap_or_default();
            assert!(error.contains("flaky"), "{error}");
        }
    }
}

/// No OIDC token: nothing attested, and the job goes on.
#[test]
fn a_run_with_no_oidc_token_attests_nothing() {
    let r = Repo::new();
    let a = r.run(Case {
        oidc: false,
        ..Case::default()
    });
    assert!(
        a.code == 0 && a.outputs.is_empty() && a.curl.is_empty(),
        "{:?}",
        a.outputs
    );
}

/// A token GitHub won't give fails the step rather than attest without one.
#[test]
fn a_token_request_that_fails_fails_the_step() {
    let r = Repo::new();
    let a = r.run(Case {
        token_fails: true,
        ..Case::default()
    });
    assert!(
        a.code != 0 && !a.outputs.contains_key("attestation"),
        "{:?}",
        a.outputs
    );
}

/// GitHub's token service sometimes answers with a 503: the job asks again
/// rather than fail a gate that passed.
#[test]
fn a_token_request_answered_try_later_is_asked_again() {
    let r = Repo::new();
    r.s.stub(
        "curl",
        "printf '%s\\n' \"$@\" >> \"$CURL_LOG\"\nPATH=${PATH#*:} exec curl \"$@\"\n",
    );
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/idtoken?api-version=2.0",
        server.local_addr().unwrap()
    );
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = asked.clone();
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        for mut conn in server.incoming().flatten() {
            let mut request = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            while request.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let answer = if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            } else {
                let body = format!("{{\"count\": 1, \"value\": \"{TOKEN}\"}}");
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = conn.write_all(answer.as_bytes());
        }
    });
    let a = r.run(Case {
        token_url: &url,
        ..Case::default()
    });
    assert_eq!(a.code, 0, "{}", a.said);
    let (_, token) = statement_of(a.attested.as_deref().expect("an attestation"));
    assert_eq!(token, TOKEN);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A PR: the revision, the merge step's merge of the head onto the base
/// branch's tip.
#[test]
fn a_pr_attests_its_revision() {
    let r = Repo::new();
    let head = r.merge_a_pr();
    let a = r.run(Case {
        event: "pull_request",
        merge_base: &r.tip,
        ..Case::default()
    });
    assert_eq!(a.code, 0, "{}", a.said);
    let (statement, _) = statement_of(a.attested.as_deref().expect("an attestation"));
    let lines: Vec<&str> = statement.lines().collect();
    assert_eq!(
        lines[..3],
        ["conary revision v1", r.tip.as_str(), head.as_str()]
    );
    assert_eq!(
        predicate(&statement, 3)["revision"],
        serde_json::json!({"base": r.tip, "head": head})
    );
}

/// A checked commit that isn't the merge of the PR's head, as the event
/// names it, attests nothing.
#[test]
fn a_pr_whose_checked_commit_isnt_its_merge_attests_nothing() {
    let r = Repo::new();
    r.merge_a_pr();
    let a = r.run(Case {
        event: "pull_request",
        merge_base: &r.tip,
        pr_head: Some(&r.tip),
        ..Case::default()
    });
    assert!(
        a.code != 0 && a.outputs.is_empty() && a.said.contains("isn't a merge of"),
        "{} {:?}",
        a.said,
        a.outputs
    );
}

/// Stage 2 multi-job structure: `plan` emits dynamic legs and uploads the
/// plan artifact; `leg` downloads the plan, attests nothing, and uploads
/// `flake-leg-*`; `gate` (named `check`) runs `burrow-flake-check join` and
/// shares the exact same `subject`, artifact upload, bundle, and `reused`
/// steps as single-job `check`.
#[test]
fn multi_job_gate_joins_legs_and_attests_from_unified_result() {
    let wf = workflow(".github/workflows/flake-check.yml");
    let (plan, leg, gate, check) = (
        &wf["jobs"]["plan"],
        &wf["jobs"]["leg"],
        &wf["jobs"]["gate"],
        &wf["jobs"]["check"],
    );
    assert_eq!(plan["outputs"]["legs"], "${{ steps.plan.outputs.legs }}");
    assert_eq!(
        plan["outputs"]["digest"],
        "${{ steps.plan.outputs.digest }}"
    );
    assert_eq!(
        plan["outputs"]["drvs-digest"],
        "${{ steps.plan.outputs.drvs-digest }}"
    );
    assert_eq!(
        leg["strategy"]["matrix"]["leg"],
        "${{ fromJSON(needs.plan.outputs.legs) }}"
    );
    assert!(leg.get("outputs").is_none(), "no static leg-1..N outputs");
    assert!(
        steps(leg).iter().all(|s| s["id"] != "subject"),
        "legs never attest"
    );
    assert_eq!(gate["needs"], yaml("[lane, reuse, plan, leg]"));
    assert_eq!(
        gate["permissions"],
        yaml("contents: read\nid-token: write\nattestations: write")
    );
    let (g_at, g_subj) = subject(gate);
    let (c_at, c_subj) = subject(check);
    assert_eq!(g_subj, c_subj);
    assert_eq!(
        steps(gate)[g_at + 1..g_at + 6],
        steps(check)[c_at + 1..c_at + 6]
    );
    // Join step invokes `run.sh join` (no shell join).
    let join_script = script(step(gate, "gate"));
    assert!(
        join_script.contains(r#"bash "$TOOLS/run.sh" join"#),
        "{join_script}"
    );
    assert!(!join_script.contains("gate-result"), "{join_script}");
}

fn synthetic_leg_result(tree: &str, digest: &str, k: usize) -> String {
    let log_body = format!("built c{k}\n");
    let log_sha: String = Sha256::digest(log_body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let name = format!("c{k}");
    let drv = format!("/nix/store/{k:032}-c{k}.drv");
    serde_json::json!({
        "contract": "burrow-flake-leg/v1",
        "plan_digest": digest,
        "leg": k,
        "tree": { "git_tree": tree, "dirty": false, "flake_subpath": "" },
        "status": "pass",
        "duration_ms": 5,
        "queue_wait_ms": null,
        "disk": { "path": "/nix/store", "free_before_bytes": 1000, "free_after_bytes": 900 },
        "checks": [{
            "name": name,
            "drv": drv,
            "outcome": "built",
            "duration_ms": 5,
            "cold_drvs": [drv],
            "attempts": 1,
            "flaky_reported": false
        }],
        "degradations": [],
        "log_sha256": log_sha
    })
    .to_string()
}

/// Helper to construct a synthetic canonical plan + matching leg results for
/// testing `gate`'s `join` step and its attestation error handling.
fn make_plan_and_legs(tree: &str, leg_count: usize) -> (String, String, Vec<(usize, String)>) {
    let mut checks = Vec::new();
    let mut legs = Vec::new();
    for k in 1..=leg_count {
        let name = format!("c{k}");
        let drv = format!("/nix/store/{k:032}-c{k}.drv");
        checks.push(serde_json::json!({
            "name": name,
            "what": format!("checks.x86_64-linux.{name}"),
            "drv": drv,
            "outputs": {},
            "eval_ms": 1,
            "status": "build",
            "cache_source": null,
            "output_cache_sources": {},
            "built_by": null,
            "cold_drvs": [drv],
            "shared_cold_drvs": [],
            "leg_cold_drvs": [drv],
            "cost": 1,
            "assigned_leg": k
        }));
        legs.push(serde_json::json!({
            "leg": k, "cost": 1, "checks": [name], "drvs": [drv], "cold_drvs": [drv]
        }));
    }
    let plan = serde_json::json!({
        "contract": "burrow-flake-plan/v1",
        "system": "x86_64-linux",
        "eval_apart": true,
        "tree": { "git_tree": tree, "git_commit": null, "dirty": false, "flake_subpath": "" },
        "store": { "store_dir": "/nix/store", "build_store": null, "build_store_public_key": null, "substituters": [] },
        "unknown_outputs": [],
        "outputs": [],
        "checks": checks,
        "shared_cold": [],
        "legs": legs,
        "max_legs": leg_count.max(1),
        "timing": {
            "discovery_ms": 0, "eval_ms": 1, "eval_outputs_sum_ms": 1,
            "store_query_ms": 0, "total_ms": 1, "build_ms": null, "queue_wait_ms": null
        },
        "summary": {
            "total_outputs": leg_count,
            "total_checks": leg_count,
            "cached_checks": 0,
            "skipped_checks": 0,
            "checks_to_build": leg_count,
            "shared_cold_drvs": 0,
            "leg_derivations_to_build": leg_count,
            "leg_count": leg_count,
            "nothing_to_build": leg_count == 0
        }
    });
    let plan_bytes = serde_json::to_string(&plan).unwrap();
    let digest = format!(
        "sha256:{}",
        Sha256::digest(plan_bytes.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let leg_results = (1..=leg_count)
        .map(|k| (k, synthetic_leg_result(tree, &digest, k)))
        .collect();
    (plan_bytes, digest, leg_results)
}

fn run_join_and_subject(
    r: &Repo,
    temp: &std::path::Path,
    extra: &[(&str, &str)],
) -> (i32, String, serde_json::Value) {
    let wf = workflow(".github/workflows/flake-check.yml");
    let join_step = step(&wf["jobs"]["gate"], "gate");
    let subj_step = step(&wf["jobs"]["gate"], "subject");
    let tools = repo_file(".github/flake-check");
    let mut env = vec![
        ("RUNNER_TEMP", temp.to_str().unwrap()),
        ("TOOLS", tools.to_str().unwrap()),
        ("PLAN_RESULT", "success"),
        ("PLAN_STATUS", "pass"),
        ("PLAN_ERROR", ""),
        ("PLAN_BUILDS_DEGRADED", "false"),
        ("PLAN_BUILDS_FALLBACK", "false"),
        ("PLAN_BUILDS_WRITE_DEGRADED", "false"),
        ("SKIP", ""),
        ("BUILDS_SUBSTITUTER", ""),
    ];
    env.extend_from_slice(extra);
    let joined = r.s.bash(script(join_step), &r.repo, &env);
    let outcome = if joined.code == 0 {
        "success"
    } else {
        "failure"
    };
    let head = r.rev("HEAD^2");
    let sha = r.rev("HEAD");
    let curl_log = temp.join("curl.log");
    write(&curl_log, "");
    let subj = r.s.bash(
        script(subj_step),
        &r.repo,
        &[
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("TOOLS", tools.to_str().unwrap()),
            ("GITHUB_EVENT_NAME", "pull_request"),
            ("GITHUB_SHA", &sha),
            ("GITHUB_REPOSITORY", "owner/repo"),
            ("OUTCOME", outcome),
            ("FILED", ""),
            ("SKIP", ""),
            ("PR_HEAD", &head),
            ("MERGE_BASE", &r.tip),
            ("GH_TOKEN", "t"),
            ("CURL_LOG", curl_log.to_str().unwrap()),
            ("CURL_FAIL", ""),
            (
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "https://token.example/idtoken?api-version=2.0",
            ),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "request-token"),
        ],
    );
    assert_eq!(subj.code, 0, "subject failed: {}", subj.said());
    let pred: serde_json::Value =
        serde_json::from_str(&read(&temp.join("conary/predicate.json"))).unwrap();
    (joined.code, joined.said(), pred)
}

/// Stage 2 `gate` (`join`) verifies plan digest, tree identity, every leg's
/// result and log digest, zero-leg runs, flaky-failed markers, and plan
/// failures, then `subject` attests the unified result file.
#[test]
fn stage2_join_verifies_legs_and_handles_zero_leg_and_failure_modes() {
    let r = Repo::new();
    r.merge_a_pr();
    let tree = r.rev("HEAD^{tree}");

    // 1. Multi-leg pass -> pass predicate listing all sorted checks.
    let (plan_json, digest, legs) = make_plan_and_legs(&tree, 3);
    let stage = |missing: Option<usize>, tamper_log: Option<usize>, flaky_fail: bool| {
        let temp = r.s.mkdtemp();
        write(&temp.join("plan/plan.json"), &plan_json);
        for (k, lr) in &legs {
            if missing == Some(*k) {
                continue;
            }
            let dir = temp.join("legs").join(format!("flake-leg-{k}-u"));
            write(&dir.join("leg-result.json"), lr);
            let body = if tamper_log == Some(*k) {
                format!("built c{k}\ntampered\n")
            } else {
                format!("built c{k}\n")
            };
            write(&dir.join("leg.log"), &body);
            if flaky_fail && *k == 2 {
                write(&dir.join("flaky-failed"), "");
            }
        }
        temp
    };

    let t_ok = stage(None, None, false);
    let (code, said, pred) = run_join_and_subject(&r, &t_ok, &[("PLAN_DIGEST", &digest)]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(pred["result"], "pass", "{pred}");
    assert_eq!(pred["checks"], serde_json::json!(["c1", "c2", "c3"]));

    // 2. Missing leg, tampered leg log, wrong plan digest, flaky-failed -> error.
    let zeros = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    for (temp, dig, want) in [
        (stage(Some(2), None, false), digest.as_str(), "missing"),
        (
            stage(None, Some(3), false),
            digest.as_str(),
            "digest mismatch",
        ),
        (stage(None, None, false), zeros, "digest mismatch"),
        (stage(None, None, true), digest.as_str(), "flaky"),
    ] {
        let (code, _, pred) = run_join_and_subject(&r, &temp, &[("PLAN_DIGEST", dig)]);
        assert_ne!(code, 0, "{want}");
        assert_eq!(pred["result"], "error", "{want}: {pred}");
        assert!(
            pred["error"].as_str().unwrap().contains(want),
            "{want}: {pred}"
        );
    }

    // 3. Zero-leg plan -> pass.
    let (zero_plan, zero_digest, _) = make_plan_and_legs(&tree, 0);
    let t_zero = r.s.mkdtemp();
    write(&t_zero.join("plan/plan.json"), &zero_plan);
    let (code, said, pred) = run_join_and_subject(&r, &t_zero, &[("PLAN_DIGEST", &zero_digest)]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(pred["result"], "pass", "{pred}");
    assert_eq!(pred["checks"], serde_json::json!([]));

    // 4. Plan failed with flake/eval failure -> fail; plan broken -> error.
    let t_pfail = r.s.mkdtemp();
    write(&t_pfail.join("plan/plan.log"), "error: broken flake\n");
    let (code, _, pred) = run_join_and_subject(
        &r,
        &t_pfail,
        &[
            ("PLAN_RESULT", "failure"),
            ("PLAN_DIGEST", ""),
            ("PLAN_STATUS", "fail"),
        ],
    );
    assert_ne!(code, 0);
    assert_eq!(pred["result"], "fail", "{pred}");

    let t_perr = r.s.mkdtemp();
    write(&t_perr.join("plan/plan.log"), "killed\n");
    let (code, _, pred) = run_join_and_subject(
        &r,
        &t_perr,
        &[
            ("PLAN_RESULT", "failure"),
            ("PLAN_DIGEST", ""),
            ("PLAN_STATUS", "error"),
            ("PLAN_ERROR", "nix eval killed by signal 9"),
        ],
    );
    assert_ne!(code, 0);
    assert_eq!(pred["result"], "error", "{pred}");
    assert!(
        pred["error"]
            .as_str()
            .unwrap()
            .contains("nix eval killed by signal 9"),
        "{pred}"
    );
}
