//! The proof plugin, its producer and its worker: the producer against a
//! scripted GitHub and scripted units, through the plugin and the kit's
//! socket, as the flow reaches it, on real git repos; the worker's `Run`
//! recipes on a real mirror, with no cgroups.
use crate::fence::Fence;
use crate::plugin::{Config, describe, plugin};
use crate::producer::{GitHub, Producer, lay};
use crate::strikes;
use crate::work::{self, BROKE, FAILED, Mode, PASSED, SPEC, Spec};
use burrow_github::fake::{Fake, ok};
use burrow_github::{Api, Failed, Response as GhResponse};
use burrow_producer::publish;
use burrow_producer::records::{Records, Target};
use burrow_producer::serve::{Controller, Server, Work};
use burrow_producer::sign::{Proof, Signer};
use burrow_producer::units::{Ended, UnitState, Units, ended, run_id};
use conary_core::op::{Outcome, Repo};
use conary_core::plugin::{Answer, Capabilities, Kind, Model, Offers, Request, Sandbox};
use conary_github::attest::service::Producers;
use conary_github::attest::{Subject, Trust, attested};
use conary_github::flow::{self, Recipe};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const REPO: &str = "acme/widget";
const SECRET: [u8; 32] = [7; 32];
const PRODUCER: &str = "machine-proof";

/// A GitHub every request's handle shares, so a test sees all it was asked.
#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Fake>>);

impl Api for Shared {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<GhResponse, Failed> {
        self.0.lock().unwrap().request(method, path, body, etag)
    }
}

/// Units that run nothing: each run's end is scripted, and its log is
/// what the test says it printed.
#[derive(Clone, Default)]
struct Scripted(Arc<Mutex<Script>>);

#[derive(Default)]
struct Gate {
    state: Mutex<(usize, usize, bool)>,
    changed: Condvar,
}

#[derive(Default)]
struct Script {
    runs: PathBuf,
    ends: VecDeque<Ended>,
    /// Optional error returned from `Units::run` before producing `Ended`.
    run_err: Option<String>,
    /// Optional error returned from `Units::stop`.
    stop_err: Option<String>,
    printed: String,
    /// Whether a run waits until its work is abandoned.
    hang: bool,
    /// How many runs fail before any end, as a unit that won't start.
    fails: usize,
    /// Optional barrier tracking concurrent active/peak unit runs.
    gate: Option<Arc<Gate>>,
    started: Vec<Spec>,
    /// The derivation each started run was handed (prepared.rs), if any.
    handed: Vec<Option<String>>,
    started_ids: Vec<String>,
    waited_ids: Vec<String>,
    stopped: Vec<String>,
    loaded: Vec<String>,
    /// Per-unit scripted state returned by `inspect`.
    inspected: std::collections::HashMap<String, UnitState>,
}

impl Units for Scripted {
    fn run(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        let (hang, gate) = {
            let mut s = self.0.lock().unwrap();
            let spec: Spec =
                serde_json::from_slice(&std::fs::read(s.runs.join(id).join(SPEC)).unwrap())
                    .unwrap();
            s.started.push(spec);
            let handed = crate::prepared::handed(&s.runs.join(id));
            s.handed.push(handed);
            s.started_ids.push(id.to_owned());
            // The log the producer laid out, written as a worker would.
            let mut log = std::fs::OpenOptions::new()
                .append(true)
                .open(s.runs.join(id).join("log"))
                .unwrap();
            log.write_all(s.printed.as_bytes()).unwrap();
            (s.hang, s.gate.clone())
        };
        if let Some(gate) = gate {
            {
                let mut g = gate.state.lock().unwrap();
                g.0 += 1;
                g.1 = g.1.max(g.0);
                gate.changed.notify_all();
                while !g.2 && !work.cancelled() && Instant::now() < until {
                    let (guard, _) = gate
                        .changed
                        .wait_timeout(g, Duration::from_millis(10))
                        .unwrap();
                    g = guard;
                }
                g.0 -= 1;
                gate.changed.notify_all();
            }
            if work.draining() {
                return Err("producer is draining for restart".into());
            }
            if work.abandoned() {
                return Err("the request was abandoned".into());
            }
        }
        {
            let mut s = self.0.lock().unwrap();
            if s.fails > 0 {
                s.fails -= 1;
                return Err("its unit wouldn't start".into());
            }
        }
        if hang {
            while !work.cancelled() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            return Err(if work.draining() {
                "producer is draining for restart".into()
            } else {
                "the request was abandoned".into()
            });
        }
        let mut s = self.0.lock().unwrap();
        if let Some(err) = s.run_err.take() {
            return Err(err);
        }
        Ok(s.ends.pop_front().expect("a scripted end"))
    }

    fn wait(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        let mut s = self.0.lock().unwrap();
        s.waited_ids.push(id.to_owned());
        if s.hang {
            drop(s);
            while !work.cancelled() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            return Err(if work.draining() {
                "producer is draining for restart".into()
            } else {
                "the request was abandoned".into()
            });
        }
        if let Some(UnitState::Finished(ended)) = s.inspected.get(id).cloned() {
            return Ok(ended);
        }
        Ok(s.ends.pop_front().expect("a scripted end for wait"))
    }

    fn inspect(&self, id: &str) -> Result<UnitState, String> {
        let s = self.0.lock().unwrap();
        if let Some(state) = s.inspected.get(id) {
            return Ok(state.clone());
        }
        if s.loaded.iter().any(|l| l == id) {
            return Ok(UnitState::Running);
        }
        Ok(UnitState::Finished(Ended::Broke("unit not loaded".into())))
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        let mut s = self.0.lock().unwrap();
        if let Some(err) = s.stop_err.clone() {
            return Err(err);
        }
        s.stopped.push(id.into());
        s.loaded.retain(|l| l != id);
        Ok(())
    }

    fn loaded(&self) -> Result<Vec<String>, String> {
        Ok(self.0.lock().unwrap().loaded.clone())
    }
}

struct Rig {
    dir: tempfile::TempDir,
    cfg: Config,
    github: Shared,
    units: Scripted,
    producer: Arc<Producer>,
    /// The repo's commits: the first, and another with the same tree.
    head: String,
    twin: String,
    tree: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn config(d: &Path) -> Config {
    serde_json::from_value(json!({
        "socket": d.join("producer.sock"), "controller": "flow", "pipeline": "",
        "producer": PRODUCER, "credential": "proof-key",
        "flow": d.join("flow"), "gh": "gh", "git": "git",
        "github": format!("file://{}", d.join("github").display()),
        "state": d.join("state"),
        "unit": "autoland-proof-work", "systemctl": "systemctl",
        "timeout": 600, "nix": "/nix/bin", "heavy": null,
        "trees": d.join("trees"),
    }))
    .unwrap()
}

/// The repo's flow settings, with `recipes` its proofs.
fn settings(d: &Path, recipes: Value) {
    std::fs::create_dir_all(d.join("flow").join("acme")).unwrap();
    std::fs::write(
        d.join("flow").join("acme").join("widget.json"),
        json!({"settings": {"proofs": recipes}}).to_string(),
    )
    .unwrap();
}

fn rig() -> Rig {
    // A worker evaluates in this process: it reserves in the test binary's
    // stand-in for the machine's coordinator, never in this machine's own.
    burrow_process::eval_reserve::stand_in_machine(burrow_test::eval_machine().to_path_buf());
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    // GitHub's copy of the repo, with two commits of one tree.
    let work = d.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    std::fs::write(work.join("README"), "widget\n").unwrap();
    git(&work, &["add", "README"]);
    git(&work, &["commit", "-q", "-m", "one"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    let tree = git(&work, &["rev-parse", "HEAD^{tree}"]);
    let twin = git(&work, &["commit-tree", &tree, "-m", "the same tree again"]);
    git(&work, &["branch", "twin", &twin]);
    let github = d.join("github").join("acme");
    std::fs::create_dir_all(&github).unwrap();
    git(
        d,
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            github.join("widget.git").to_str().unwrap(),
        ],
    );
    git(
        &github.join("widget.git"),
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    settings(
        d,
        json!({"agents": {"Build": "legacyPackages.x86_64-linux.proofs.agents"},
               "gate": {"Run": ["bash", "-c", "make gate"]},
               "think": {"Job": "think hard"}}),
    );
    let cfg = config(d);
    let api = Shared::default();
    {
        let mut fake = api.0.lock().unwrap();
        for commit in [&head, &twin] {
            fake.on(
                "GET",
                &format!("repos/{REPO}/git/commits/{commit}"),
                vec![ok(200, json!({"tree": {"sha": tree}}), &[])],
            );
        }
        fake.on(
            "POST",
            &format!("repos/{REPO}/check-runs"),
            vec![ok(201, json!({"id": 7}), &[])],
        )
        .on(
            "PATCH",
            &format!("repos/{REPO}/check-runs/7"),
            vec![ok(200, json!({}), &[])],
        );
    }
    let units = Scripted::default();
    {
        let mut s = units.0.lock().unwrap();
        s.runs = cfg.state.join("runs");
        s.printed = "built\n".into();
    }
    let shared = api.clone();
    let github: GitHub = Box::new(move || Box::new(shared.clone()));
    let producer = Producer::new(
        cfg.clone(),
        github,
        Box::new(units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    Rig {
        dir,
        cfg,
        github: api,
        units,
        producer: Arc::new(producer),
        head,
        twin,
        tree,
    }
}

impl Rig {
    /// Serve `n` connections in the background.
    fn serve(&self, n: usize) -> thread::JoinHandle<()> {
        let me = Controller(rustix::process::getuid().as_raw());
        let server =
            Server::bind(&self.cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
        let producer = self.producer.clone();
        thread::spawn(move || {
            let handler = |r: Request, w: &Work| producer.handle(r, w);
            for _ in 0..n {
                server.once(&handler).unwrap();
            }
        })
    }

    fn ask(&self, request: &Value) -> Result<Value, String> {
        let served = self.serve(1);
        let mut out = Vec::new();
        let got = plugin(&self.cfg).answer(&mut request.to_string().as_bytes(), &mut out);
        served.join().unwrap();
        got.map(|()| serde_json::from_slice(&out).unwrap())
    }

    fn script(&self, ends: &[Ended]) {
        self.units.0.lock().unwrap().ends = ends.iter().cloned().collect();
    }

    fn started(&self) -> Vec<Spec> {
        self.units.0.lock().unwrap().started.clone()
    }

    fn stopped(&self) -> Vec<String> {
        self.units.0.lock().unwrap().stopped.clone()
    }

    /// What GitHub was asked to do to check runs, in order: each run
    /// started, and each completion's conclusion and output text.
    fn runs(&self) -> Vec<(String, Option<String>)> {
        let fake = self.github.0.lock().unwrap();
        fake.asked
            .iter()
            .filter(|a| a.0 != "GET")
            .map(|a| {
                let body = a.2.clone().unwrap_or_default();
                match a.0.as_str() {
                    "POST" => (format!("start {}", body["name"].as_str().unwrap()), None),
                    _ => (
                        body["conclusion"].as_str().unwrap_or_default().to_owned(),
                        body["output"]["text"].as_str().map(str::to_owned),
                    ),
                }
            })
            .collect()
    }
}

/// A `kind` request, carrying the describe snapshot a v5 request does.
fn request(kind: &str, head: &str, tree: &str, checks: &[&str]) -> Value {
    json!({"contract": conary_core::plugin::CONTRACT, "kind": kind, "repo": REPO,
        "head": head, "tree": tree, "checks": checks,
        "execution": {"choice": null, "context": {"kind": "fresh"}},
        "negotiated": {"by": {"engine": crate::plugin::ENGINE, "session": null},
            "offers": {"models": [],
                "capabilities": {"sandbox": "brings", "network": true, "devices": [], "mcp": false},
                "meters": []}}})
}

/// What Conary's verifier says of `text`, published as `name`'s check run
/// on `commit` (whose tree is `tree`), defined by `recipe`, by this
/// producer trusted for `name`.
fn verify(
    text: &str,
    conclusion: &str,
    name: &str,
    commit: &str,
    tree: &str,
    recipe: &Recipe,
) -> Result<(Outcome, Option<String>), String> {
    use base64::Engine as _;
    let public = ed25519_dalek::SigningKey::from_bytes(&SECRET).verifying_key();
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public.as_bytes());
    let producers = Producers::parse(
        json!([{"name": PRODUCER, "key": key, "checks": [name]}])
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let trust = Trust {
        signer: "acme/ci/.github/workflows/gate.yml".parse().unwrap(),
        fresh: None,
        producers,
    };
    let run: conary_github::api::CheckRun = serde_json::from_value(json!({
        "id": 1, "name": name, "status": "completed", "conclusion": conclusion,
        "html_url": null, "started_at": null, "check_suite": null,
        "output": {"text": text}}))
    .unwrap();
    let github =
        conary_github::Api::new("http://127.0.0.1:1", conary_github::Tokens::given("unused"));
    let repo: Repo = REPO.parse().unwrap();
    let definition = flow::recipe_digest(recipe);
    attested(
        &github,
        &github,
        &repo,
        Subject::Commit {
            commit,
            tree,
            definition: Some(&definition),
        },
        &run,
        &trust,
    )
    .unwrap()
    .map(|a| (a.result, a.log))
}

#[test]
fn the_plugin_is_a_program_and_conary_refuses_one_that_offers_a_model() {
    let Answer::Describe {
        models,
        capabilities,
        meters,
        kinds,
        v4_kinds,
        ..
    } = describe()
    else {
        panic!()
    };
    assert!(models.is_empty());
    let kinds: Vec<Kind> = kinds.into_iter().chain(v4_kinds).collect();
    let offers = |models| Offers {
        models,
        capabilities: capabilities.clone().unwrap(),
        meters: meters.clone(),
    };
    assert!(offers(vec![]).valid(&kinds));
    let model = Model {
        id: "a-model".into(),
        efforts: vec!["high".into()],
        context_tokens: None,
        max_output_tokens: None,
    };
    assert!(!offers(vec![model]).valid(&kinds), "a proof is a program");
}

#[test]
fn a_pass_is_signed_for_its_commit_and_its_recipe_alone() {
    let r = rig();
    r.script(&[Ended::Exited(PASSED)]);
    let got = r
        .ask(&request("proof", &r.head, &r.tree, &["AGENTS"]))
        .unwrap();
    assert_eq!(got["results"][0]["check"], "AGENTS", "{got}");
    assert_eq!(got["results"][0]["verdict"], "pass", "{got}");
    assert_eq!(got["head"], r.head.as_str());
    // The worker ran the flow's recipe on the commit, under the settings'
    // name for the check, and its unit is let go of.
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let started = r.started();
    assert_eq!(started.len(), 1);
    assert_eq!(
        (
            started[0].mode,
            &*started[0].check,
            &started[0].recipe,
            &*started[0].head
        ),
        (Mode::Proof, "agents", &recipe, r.head.as_str())
    );
    assert_eq!(r.stopped().len(), 1);
    let runs = r.runs();
    assert_eq!(runs[0].0, "start agents");
    assert_eq!(runs[1].0, "success");
    let text = runs[1].1.clone().unwrap();
    let (outcome, log) = verify(&text, "success", "agents", &r.head, &r.tree, &recipe).unwrap();
    assert_eq!(outcome, Outcome::Pass);
    assert_eq!(log.as_deref(), Some(&*flow::receipt_digest(b"built\n")));
    // A recipe changed since fails Conary's definition check.
    let changed = Recipe::Build("checks.x86_64-linux.other".into());
    assert!(verify(&text, "success", "agents", &r.head, &r.tree, &changed).is_err());
    // Its run folder is gone.
    assert_eq!(
        std::fs::read_dir(r.cfg.state.join("runs")).unwrap().count(),
        0
    );
}

#[test]
fn a_fail_is_signed_as_one() {
    let r = rig();
    r.script(&[Ended::Exited(FAILED)]);
    let got = r
        .ask(&request("proof", &r.head, &r.tree, &["gate"]))
        .unwrap();
    assert_eq!(got["results"][0]["verdict"], "fail", "{got}");
    let runs = r.runs();
    assert_eq!(runs[1].0, "failure");
    // Signed as a fail, which Conary counts as no pass, whatever run
    // carries it.
    let recipe = Recipe::Run(vec!["bash".into(), "-c".into(), "make gate".into()]);
    let text = runs[1].1.as_deref().unwrap();
    for conclusion in ["failure", "success"] {
        let why = verify(text, conclusion, "gate", &r.head, &r.tree, &recipe).unwrap_err();
        assert!(why.contains("says fail"), "{why}");
    }
}

#[test]
fn a_tree_that_isnt_the_heads_is_refused_before_anything_runs() {
    let r = rig();
    let other = "f".repeat(40);
    let why = r
        .ask(&request("proof", &r.head, &other, &["agents"]))
        .unwrap_err();
    assert!(why.contains("isn't") && why.contains("tree"), "{why}");
    assert!(r.started().is_empty());
    assert!(r.runs().is_empty(), "no check run");
}

#[test]
fn a_job_recipe_or_a_check_with_none_is_refused_before_anything_runs() {
    let r = rig();
    for check in ["think", "unknown"] {
        let why = r
            .ask(&request("proof", &r.head, &r.tree, &["agents", check]))
            .unwrap_err();
        assert!(why.contains(check), "{why}");
    }
    let why = r
        .ask(&request("prepare", &r.head, &r.tree, &["think"]))
        .unwrap_err();
    assert!(why.contains("a proof is a program"), "{why}");
    assert!(r.started().is_empty());
    assert!(r.runs().is_empty());
}

#[test]
fn a_run_with_no_verdict_signs_nothing_and_cancels_its_check_run() {
    let r = rig();
    r.script(&[Ended::Broke("killed".into()), Ended::Exited(BROKE)]);
    for _ in 0..2 {
        let why = r
            .ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
        assert!(why.contains("agents"), "{why}");
    }
    let runs = r.runs();
    assert_eq!(
        runs.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["start agents", "cancelled", "start agents", "cancelled"]
    );
    assert!(runs.iter().all(|r| r.1.is_none()), "nothing signed");
    assert_eq!(r.stopped().len(), 2);
}

#[test]
fn an_abandoned_request_stops_its_unit_and_publishes_no_success() {
    let r = rig();
    r.units.0.lock().unwrap().hang = true;
    let served = r.serve(1);
    let mut stream = UnixStream::connect(&r.cfg.socket).unwrap();
    let mut line = request("proof", &r.head, &r.tree, &["agents"]).to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while r.started().is_empty() && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(r.started().len(), 1);
    // The plugin is gone: killed, past its deadline, cancelled.
    drop(stream);
    served.join().unwrap();
    assert_eq!(r.stopped().len(), 1, "its unit is stopped");
    let runs = r.runs();
    assert_eq!(
        runs.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["start agents", "cancelled"]
    );
}

#[test]
fn another_commit_with_the_same_tree_runs_again_and_is_signed_for_itself() {
    let r = rig();
    r.script(&[Ended::Exited(PASSED), Ended::Exited(PASSED)]);
    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    r.ask(&request("proof", &r.twin, &r.tree, &["agents"]))
        .unwrap();
    let started = r.started();
    assert_eq!(
        started.iter().map(|s| s.head.as_str()).collect::<Vec<_>>(),
        [r.head.as_str(), r.twin.as_str()],
        "it ran again"
    );
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let texts: Vec<String> = r.runs().into_iter().filter_map(|r| r.1).collect();
    assert_eq!(texts.len(), 2);
    assert!(verify(&texts[1], "success", "agents", &r.twin, &r.tree, &recipe).is_ok());
    // The first commit's statement never counts for the second.
    assert!(verify(&texts[0], "success", "agents", &r.twin, &r.tree, &recipe).is_err());
    assert_ne!(texts[0], texts[1]);
}

#[test]
fn a_worker_that_broke_says_why_in_the_reason_and_names_no_path_of_the_machines() {
    let r = rig();
    let state = r.cfg.state.display().to_string();
    // What a worker leaves when the proof's attribute won't evaluate: nix's
    // own words, then its note of them (work.rs, `read`), as it was on
    // 2026-11-29 for PRs older than the attribute.
    r.units.0.lock().unwrap().printed = format!(
        "burrow-proof: agents on {REPO} at {head}\n\
         evaluation warning: something long\n\
         error: flake 'git+file://{state}/runs/x/repo.git?ref=refs/proof/{head}' does not provide attribute 'legacyPackages.x86_64-linux.proofs.agents.drvPath'\n\
         burrow-proof: nix exited exit status: 1: error: flake '{head}' does not provide attribute 'legacyPackages.x86_64-linux.proofs.agents.drvPath' \x1b[31mat {state}/runs/x/repo.git\x1b[0m\n",
        head = r.head,
    );
    let line = "error: flake '{head}' does not provide attribute 'legacyPackages.x86_64-linux.proofs.agents.drvPath'"
        .replace("{head}", &r.head);
    r.script(&[Ended::Exited(BROKE)]);
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    // Ready all the same: the proof decides (burrow#1603).
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    let why = got["why"].as_str().unwrap();
    assert!(why.ends_with("; the proof decides"), "{why}");
    assert!(why.contains("exit 2"), "{why}");
    assert!(why.contains(&line), "{why}");
    assert!(!why.contains(&state) && !why.contains("/runs/"), "{why}");
    assert!(!why.chars().any(char::is_control), "{why:?}");
    assert!(!why.contains("success"), "{why}");
    // A proof's the same, its check run withdrawn.
    r.script(&[Ended::Exited(BROKE)]);
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(why.contains("exit 2") && why.contains(&line), "{why}");
    assert!(!why.contains(&state), "{why}");
}

#[test]
fn what_ends_a_worker_outside_its_work_is_its_last_word() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        state: dir.path().into(),
        ..rig().cfg
    };
    std::fs::create_dir_all(cfg.run("abc")).unwrap();
    std::fs::write(cfg.log("abc"), "burrow-proof: agents on acme/widget at x\n").unwrap();
    work::note(cfg.bench(), "abc", "its worker panicked: boom");
    assert_eq!(
        crate::producer::said(&cfg.log("abc"), &cfg.state).as_deref(),
        Some("its worker panicked: boom")
    );
}

#[test]
fn what_a_command_says_is_logged_whole_and_only_its_end_kept() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    std::fs::write(&log, "").unwrap();
    let file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
    // Far more than is kept, then the line that says why.
    let mut c = Command::new("sh");
    c.args([
        "-c",
        "head -c 1000000 /dev/zero | tr '\\0' x >&2; echo >&2; echo 'error: the last word' >&2; exit 1",
    ]);
    let why = work::read(c, &file).unwrap_err();
    assert!(why.ends_with(": error: the last word"), "{why}");
    assert!(
        std::fs::metadata(&log).unwrap().len() > 1_000_000,
        "logged whole"
    );
    let kept = work::stream(&b"one\ntwo\n"[..], file);
    assert_eq!(kept, "one\ntwo\n");
}

#[test]
fn a_proof_that_failed_says_why_in_its_result() {
    let r = rig();
    r.units.0.lock().unwrap().printed = format!(
        "burrow-proof: agents on {REPO} at {head}\n\
         burrow-proof: its evaluation failed: nix exit status: 1: error: flake '{head}' does not provide attribute 'x'\n",
        head = r.head,
    );
    r.script(&[Ended::Exited(FAILED)]);
    let got = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    let result = &got["results"][0];
    assert_eq!(result["verdict"], "fail", "{got}");
    let why = result["why"].as_str().unwrap();
    assert!(
        why.contains("and failed: its evaluation failed:")
            && why.contains("does not provide attribute 'x'"),
        "{why}"
    );
}

#[test]
fn a_head_whose_build_never_gives_a_verdict_is_run_a_bounded_number_of_times() {
    let r = rig();
    r.units.0.lock().unwrap().printed =
        "burrow-proof: its evaluation failed: error: timed out (the PR's own throw, read as the machine's)\n".into();
    // A prepare and then the flow's retries of the proof, every one with no
    // verdict: the head is run LIMIT times, and then not at all.
    r.script(&vec![Ended::Exited(BROKE); strikes::LIMIT as usize]);
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(got["ready"], true, "{got}");
    for _ in 1..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }
    assert_eq!(r.started().len(), strikes::LIMIT as usize);
    for _ in 0..3 {
        let why = r
            .ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
        assert!(
            why.contains("3 runs on") && why.contains("isn't run again on this head"),
            "{why}"
        );
        assert!(
            why.contains("timed out"),
            "it says what the last said: {why}"
        );
    }
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert!(
        got["why"].as_str().unwrap().contains("isn't run again"),
        "{got}"
    );
    assert_eq!(r.started().len(), strikes::LIMIT as usize, "nothing ran");
    // Another head is another build, and a verdict clears its count.
    r.script(&[
        Ended::Exited(BROKE),
        Ended::Exited(PASSED),
        Ended::Exited(BROKE),
    ]);
    r.ask(&request("proof", &r.twin, &r.tree, &["agents"]))
        .unwrap_err();
    r.ask(&request("proof", &r.twin, &r.tree, &["agents"]))
        .unwrap();
    r.ask(&request("proof", &r.twin, &r.tree, &["agents"]))
        .unwrap_err();
    assert_eq!(r.started().len(), strikes::LIMIT as usize + 3);
}

#[test]
fn a_ready_prepare_is_no_verdict_and_clears_no_count() {
    let r = rig();
    // Two proofs with no verdict, a prepare that's ready, a third proof
    // with none: the head has had its runs.
    r.script(&[
        Ended::Exited(BROKE),
        Ended::Exited(BROKE),
        Ended::Exited(PASSED),
        Ended::Exited(BROKE),
    ]);
    for _ in 0..2 {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(got["slot"], false, "built already: {got}");
    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(why.contains("isn't run again on this head"), "{why}");
    assert_eq!(r.started().len(), 4);
}

#[test]
fn a_prepare_whose_run_never_ends_is_ready_and_counted() {
    let r = rig();
    r.units.0.lock().unwrap().fails = strikes::LIMIT as usize;
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    assert!(
        got["why"]
            .as_str()
            .unwrap()
            .contains("its unit wouldn't start; the proof decides"),
        "{got}"
    );
    // A proof's the same no verdict, and counted with the prepare's.
    for _ in 1..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(why.contains("isn't run again on this head"), "{why}");
}

#[test]
fn a_verdict_that_isnt_delivered_is_counted_as_none() {
    let r = rig();
    // GitHub takes the check run but not its result.
    {
        let mut fake = r.github.0.lock().unwrap();
        for (method, _, answers) in &mut fake.answers {
            if method == "PATCH" {
                *answers = [Err(Failed {
                    why: "GitHub is down".into(),
                    transient: false,
                })]
                .into();
            }
        }
    }
    r.script(&vec![Ended::Exited(PASSED); strikes::LIMIT as usize]);
    for _ in 0..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(why.contains("isn't run again on this head"), "{why}");
    assert_eq!(r.started().len(), strikes::LIMIT as usize);
}

#[test]
fn a_run_recipes_proof_with_no_verdict_is_counted_too() {
    let r = rig();
    r.script(&vec![Ended::Exited(BROKE); strikes::LIMIT as usize]);
    for _ in 0..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["gate"]))
            .unwrap_err();
    }
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["gate"]))
        .unwrap_err();
    assert!(why.contains("isn't run again on this head"), "{why}");
    assert_eq!(r.started().len(), strikes::LIMIT as usize);
}

#[test]
fn a_reason_from_a_worker_is_one_bounded_line() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    std::fs::write(
        &log,
        format!("burrow-proof: {}\nnix: more\n", "x".repeat(1000)),
    )
    .unwrap();
    let said = crate::producer::said(&log, Path::new("/state")).unwrap();
    assert_eq!(said.chars().count(), 240);
    assert!(said.ends_with('…'));
    std::fs::write(&log, "nothing of its own\n").unwrap();
    assert_eq!(crate::producer::said(&log, Path::new("/state")), None);
}

#[test]
fn a_prepare_posts_no_check_run() {
    let r = rig();
    r.script(&[Ended::Exited(PASSED)]);
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(false)),
        "{got}"
    );
    r.script(&[Ended::Exited(FAILED)]);
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents", "gate"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    // A prepare whose unit was killed is ready too, needing the slot: the
    // proof decides, never a prepare asked again and again.
    r.script(&[Ended::Broke("killed".into())]);
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    assert!(got["why"].as_str().unwrap().contains("killed"), "{got}");
    // A Run recipe's prepare starts no unit: there's nothing to build.
    assert!(
        r.started()
            .iter()
            .all(|s| s.mode == Mode::Prepare && s.check == "agents")
    );
    assert_eq!(r.started().len(), 3);
    assert!(r.runs().is_empty(), "{:?}", r.runs());
}

#[test]
fn a_prepare_whose_run_cant_start_still_answers_ready() {
    let r = rig();
    // If `lay` cannot create the run directory, prepare still answers ready
    // needing a slot so the proof decides instead of retrying prepare.
    std::fs::remove_dir(r.cfg.state.join("runs")).unwrap();
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    let why = got["why"].as_str().unwrap();
    assert!(
        why.contains("agents:") && why.ends_with("; the proof decides"),
        "{why}"
    );
    assert!(r.started().is_empty(), "lay failed before starting a unit");

    // Same if `Units::run` itself errors before producing `Ended`.
    std::fs::create_dir(r.cfg.state.join("runs")).unwrap();
    r.units.0.lock().unwrap().run_err = Some("systemctl start failed".into());
    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    let why = got["why"].as_str().unwrap();
    assert!(
        why.contains("agents:")
            && why.contains("systemctl start failed")
            && why.ends_with("; the proof decides"),
        "{why}"
    );
    assert_eq!(r.started().len(), 1);
    assert!(r.runs().is_empty(), "{:?}", r.runs());
}

#[test]
fn an_abandoned_prepare_stops_its_unit_and_runs_no_more_checks() {
    let r = rig();
    settings(
        r.dir.path(),
        json!({"agents": {"Build": "legacyPackages.x86_64-linux.proofs.agents"},
               "other": {"Build": "legacyPackages.x86_64-linux.proofs.other"}}),
    );
    r.units.0.lock().unwrap().hang = true;
    let served = r.serve(1);
    let mut stream = UnixStream::connect(&r.cfg.socket).unwrap();
    let mut line = request("prepare", &r.head, &r.tree, &["agents", "other"]).to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while r.started().is_empty() && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(r.started().len(), 1);
    drop(stream);
    served.join().unwrap();
    assert_eq!(r.stopped().len(), 1, "its unit is stopped");
    assert_eq!(
        r.started().len(),
        1,
        "an abandoned prepare does not move on to the next check"
    );
    assert!(r.runs().is_empty(), "{:?}", r.runs());
}

#[test]
fn a_v1_proof_names_no_commit_and_is_refused() {
    let r = rig();
    let mut asked = request("proof", &r.head, &r.tree, &["agents"]);
    asked["contract"] = json!(conary_core::plugin::CONTRACT_V3);
    let why = r.ask(&asked).unwrap_err();
    assert!(why.contains("conary-plugin v4"), "{why}");
}

#[test]
fn startup_stops_what_a_restart_left_and_withdraws_unfinished_runs() {
    let r = rig();
    r.units.0.lock().unwrap().loaded = vec!["abc".into()];
    // Its folder, and another whose unit a stop already ended.
    let spec_bytes = serde_json::to_vec(&Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe: Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into()),
    })
    .unwrap();
    std::fs::create_dir_all(r.cfg.run("abc")).unwrap();
    std::fs::write(r.cfg.run("abc").join(SPEC), &spec_bytes).unwrap();
    std::fs::create_dir_all(r.cfg.run("def").join("repo.git")).unwrap();
    std::fs::write(r.cfg.run("def").join(SPEC), &spec_bytes).unwrap();
    // A proof whose check run a crash left in progress, with no result.
    let records = Records::open(&r.cfg.state.join("records")).unwrap();
    let mut record = records
        .begin::<Proof>(Target {
            repo: REPO.into(),
            head: r.head.clone(),
            check: "agents".into(),
        })
        .unwrap();
    publish::start(&mut r.github.clone(), &records, &mut record).unwrap();
    assert_eq!(r.producer.reconcile().unwrap(), 1);
    assert_eq!(r.stopped(), ["abc"]);
    assert!(!r.cfg.run("abc").exists() && !r.cfg.run("def").exists());
    assert_eq!(
        r.runs(),
        [("start agents".into(), None), ("cancelled".into(), None)]
    );
    assert_eq!(r.producer.reconcile().unwrap(), 0, "finished once");
}

#[test]
fn reconciled_interrupted_runs_count_toward_the_strike_limit() {
    let r = rig();
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    for i in 0..strikes::LIMIT {
        let mode = if i % 2 == 0 {
            Mode::Proof
        } else {
            Mode::Prepare
        };
        let run = r.cfg.run(&format!("interrupted-{i}"));
        std::fs::create_dir_all(&run).unwrap();
        let spec = Spec {
            mode,
            repo: REPO.into(),
            head: r.head.clone(),
            tree: r.tree.clone(),
            check: "agents".into(),
            recipe: recipe.clone(),
        };
        std::fs::write(run.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
        if i + 1 == strikes::LIMIT {
            std::fs::write(run.join(crate::LOG), "burrow-proof: oom during eval\n").unwrap();
        }
    }
    assert_eq!(r.producer.reconcile().unwrap(), 0);
    for i in 0..strikes::LIMIT {
        assert!(!r.cfg.run(&format!("interrupted-{i}")).exists());
    }
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(
        why.contains(&format!("{} runs on", strikes::LIMIT))
            && why.contains("gave no verdict")
            && why.contains("oom during eval"),
        "{why}"
    );
    assert!(r.started().is_empty());
    assert_eq!(r.producer.reconcile().unwrap(), 0);
}

#[test]
fn only_an_exit_systemd_kept_as_the_units_success_is_one() {
    let shown = |active: &str, sub: &str, result: &str, code: &str, status: &str| {
        ended(&format!(
            "LoadState=loaded\nActiveState={active}\nSubState={sub}\nResult={result}\nExecMainCode={code}\nExecMainStatus={status}\n"
        ))
    };
    assert_eq!(
        shown("active", "exited", "success", "1", "0"),
        Ended::Exited(0)
    );
    assert_eq!(
        shown("active", "exited", "success", "1", "1"),
        Ended::Exited(1)
    );
    // Whatever its state says, a result systemd didn't take as success.
    assert!(matches!(
        shown("active", "exited", "exit-code", "1", "0"),
        Ended::Broke(_)
    ));
    // Killed: a signal's status is no exit.
    assert!(matches!(
        shown("active", "exited", "success", "2", "9"),
        Ended::Broke(_)
    ));
    assert!(matches!(
        shown("failed", "failed", "exit-code", "1", "2"),
        Ended::Broke(_)
    ));
    assert!(matches!(
        shown("failed", "failed", "timeout", "2", "15"),
        Ended::Broke(_)
    ));
    assert!(matches!(
        shown("inactive", "dead", "success", "0", "0"),
        Ended::Broke(_)
    ));
    // Collected: systemd shows its defaults, which are no word of the
    // unit's, and never read as one.
    let Ended::Broke(why) = ended(
        "LoadState=not-found\nActiveState=inactive\nSubState=dead\nResult=success\nExecMainCode=0\nExecMainStatus=0\n",
    ) else {
        panic!("a collected unit kept no exit");
    };
    assert!(why.contains("is gone") && !why.contains("success"), "{why}");
    assert!(matches!(ended(""), Ended::Broke(_)));
}

/// No cgroups: each command runs as it is, and clearing does nothing.
struct Bare;

impl Fence for Bare {
    fn around(&mut self, _: usize, program: &Path, args: &[&str]) -> std::io::Result<Command> {
        let mut c = Command::new(program);
        c.args(args);
        Ok(c)
    }
    fn clear(&mut self, _: usize) -> std::io::Result<()> {
        Ok(())
    }
    fn record(&self) -> Option<PathBuf> {
        None
    }
}

#[test]
fn a_run_recipe_is_its_command_in_a_fresh_clone_and_its_exit_the_verdict() {
    let r = rig();
    // The producer's mirror, as a fetch leaves it.
    r.ask(&request("prepare", &r.head, &r.tree, &["gate"]))
        .unwrap();
    let run = |argv: &[&str], tree: &str| {
        let id = format!("{:x}", rand_ish());
        let spec = Spec {
            mode: Mode::Proof,
            repo: REPO.into(),
            head: r.head.clone(),
            tree: tree.into(),
            check: "gate".into(),
            recipe: Recipe::Run(argv.iter().map(|c| (*c).to_owned()).collect()),
        };
        // Laid out as the producer lays a run out: the worker reads its
        // own copy of the repo, never the mirror.
        lay(r.cfg.bench(), &r.cfg.mirror(REPO), &id, &spec, &|| false).unwrap();
        std::fs::rename(r.cfg.mirror(REPO).dir(), r.dir.path().join("hidden")).unwrap();
        let code = work::work(r.cfg.bench(), &id, &mut Bare);
        let log = std::fs::read_to_string(r.cfg.log(&id)).unwrap();
        std::fs::rename(r.dir.path().join("hidden"), r.cfg.mirror(REPO).dir()).unwrap();
        (code, log)
    };
    let bash = |script: &'static str| ["bash", "-c", script];
    let (code, log) = run(
        &bash("test -f README && echo $PROOF_CHECK on $PROOF_HEAD"),
        &r.tree,
    );
    assert_eq!(code, PASSED, "{log}");
    assert!(log.contains(&format!("gate on {}", r.head)), "{log}");
    // Its home is the run's own, which it may write: nix and cargo cache
    // there, and nix refuses a home that isn't its user's.
    let (code, log) = run(
        &bash(r#"[[ $HOME == */*.home ]] && test -O "$HOME" && touch "$HOME/cached""#),
        &r.tree,
    );
    assert_eq!(code, PASSED, "{log}");
    assert_eq!(run(&bash("exit 3"), &r.tree).0, FAILED);
    assert_eq!(run(&["false"], &r.tree).0, FAILED);
    assert_eq!(
        run(&bash("kill -9 $$"), &r.tree).0,
        BROKE,
        "a signal is no verdict"
    );
    assert_eq!(run(&bash("exit 127"), &r.tree).0, BROKE);
    assert_eq!(run(&["/nonexistent/program"], &r.tree).0, BROKE);
    assert_eq!(run(&["true"], &"e".repeat(40)).0, BROKE, "another tree");
    assert_eq!(run(&[], &r.tree).0, BROKE);
    // Its clones and homes are gone.
    assert_eq!(std::fs::read_dir(&r.cfg.trees).unwrap().count(), 0);
    let _ = r.dir;
}

fn rand_ish() -> u128 {
    burrow_process::stamp().as_nanos()
}

#[test]
fn the_capabilities_are_a_programs() {
    let Answer::Describe { capabilities, .. } = describe() else {
        panic!()
    };
    assert_eq!(
        capabilities,
        Some(Capabilities {
            sandbox: Sandbox::Brings,
            network: true,
            devices: vec![],
            mcp: false,
        })
    );
}

#[test]
fn a_runs_id_names_a_user_of_its_own() {
    // systemd's user names: at most 31 characters, `proof-` and the id.
    let ids: Vec<String> = (0..1000).map(|_| run_id()).collect();
    for id in &ids {
        assert!(format!("proof-{id}").len() <= 31, "{id}");
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
    }
    let unique: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
}

#[test]
fn a_build_fails_when_nix_says_a_builder_in_it_did() {
    // nix-store's own words through the daemon, which exits 1 whatever
    // failed.
    let said = |failed: &str, reason: &str| {
        format!(
            "building '{failed}'...\n\
             error: Cannot build '{failed}'.\n       Reason: {reason}.\n       Output paths:\n         /nix/store/x-out\n\
             error: Cannot build '/nix/store/t-top.drv'.\n       Reason: 1 dependency failed.\n\
             error: Build failed due to failed dependency\n"
        )
    };
    let built = r#"Derive([("out","/nix/store/b-bad","","")],[],[],"x86_64-linux","/bin/sh",["-c","exit 2"],[("out","/nix/store/b-bad")])"#;
    let fetched = r#"Derive([("out","/nix/store/f-fetch","sha256","e3b0c44298fc1c149afbf4e35bc078b4c539668989de3cdcde285867c7dbb083")],[],[],"x86_64-linux","/bin/sh",["-c","exit 1"],[("out","/nix/store/f-fetch")])"#;
    let read = |drv: &str| match drv {
        "/nix/store/b-bad.drv" => Ok(built.to_owned()),
        "/nix/store/f-fetch.drv" => Ok(fetched.to_owned()),
        _ => Err(std::io::Error::other("not there")),
    };
    let builder = "builder failed with exit code 2";
    // A builder of the check's own, there or in what it needs: the verdict.
    assert_eq!(
        work::failed(&said("/nix/store/b-bad.drv", builder), read),
        Ok(true)
    );
    // A fetch failing is the network's.
    assert_eq!(
        work::failed(&said("/nix/store/f-fetch.drv", builder), read),
        Ok(false)
    );
    // And anything but a builder failing is nix's.
    assert_eq!(
        work::failed(
            &said("/nix/store/b-bad.drv", "timed out after 60 seconds"),
            read
        ),
        Ok(false)
    );
    assert_eq!(
        work::failed("error: cannot connect to socket", read),
        Ok(false)
    );
    let full = said("/nix/store/b-bad.drv", builder)
        + "note: build failure may have been caused by lack of free disk space\n";
    assert_eq!(work::failed(&full, read), Ok(false));
    // A derivation nix names that can't be read is no verdict.
    assert!(work::failed(&said("/nix/store/g-gone.drv", builder), read).is_err());
}

#[test]
fn build_derivation_eval_runs_in_heavy_slot() {
    let r = rig();
    r.ask(&request("prepare", &r.head, &r.tree, &["gate"]))
        .unwrap();
    let bin = r.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let seen = r.dir.path().join("heavy.log");
    let script = |name: &str, body: &str| {
        let p = bin.join(name);
        burrow_test::executable(&p, format!("#!/bin/sh\n{body}\n"));
        p
    };
    let heavy = script(
        "heavy",
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nshift\nexec \"$@\"",
            seen.display()
        ),
    );
    script("nix", "echo /nix/store/fake-agents.drv");
    script(
        "nix-store",
        "case \"$1\" in --query) echo /nix/store/fake-out ;; --check-validity) ;; esac",
    );
    let mut cfg = r.cfg.clone();
    cfg.nix = bin;
    cfg.heavy = Some(vec![heavy.to_string_lossy().into_owned(), "--".into()]);
    let id = format!("{:x}", rand_ish());
    let spec = Spec {
        mode: Mode::Prepare,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe: Recipe::Build("checks.x86_64-linux.agents".into()),
    };
    lay(cfg.bench(), &cfg.mirror(REPO), &id, &spec, &|| false).unwrap();
    let code = work::work(cfg.bench(), &id, &mut Bare);
    let log = std::fs::read_to_string(cfg.log(&id)).unwrap();
    assert_eq!(code, PASSED, "{log}");
    let ran = std::fs::read_to_string(&seen).unwrap_or_default();
    assert!(
        ran.contains("eval") && ran.contains("checks.x86_64-linux.agents.drvPath"),
        "expected nix eval to run through heavy, got: {ran:?}"
    );
}

#[test]
fn work_derivation_holds_shared_eval_lease_during_nix_eval_and_fails_closed_when_full() {
    use burrow_process::eval_reserve::{Admit, FLOOR, Pool};
    let r = rig();
    r.ask(&request("prepare", &r.head, &r.tree, &["gate"]))
        .unwrap();
    let bin = r.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let state_dir = r.dir.path().join("eval-state");
    let leases_path = state_dir.join("leases.json");
    let seen = r.dir.path().join("seen-leases.json");
    let nix_path = bin.join("nix");
    burrow_test::executable(
        &nix_path,
        format!(
            "#!/bin/sh\ncp '{}' '{}'\necho /nix/store/fake-agents.drv\n",
            leases_path.display(),
            seen.display()
        ),
    );
    let mut cfg = r.cfg.clone();
    cfg.nix = bin;
    let id = format!("{:x}", rand_ish());
    let spec = Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe: Recipe::Build("checks.x86_64-linux.agents".into()),
    };
    lay(cfg.bench(), &cfg.mirror(REPO), &id, &spec, &|| false).unwrap();
    let log = std::fs::OpenOptions::new()
        .append(true)
        .open(cfg.log(&id))
        .unwrap();
    let pool = Pool::in_dir(state_dir.clone(), format!("proof:{REPO}:agents"));
    let home = r.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let drv = work::derivation_in(
        cfg.bench(),
        &home,
        &spec,
        &cfg.repo(&id),
        "checks.x86_64-linux.agents",
        &log,
        &pool,
        || Ok(10i128 << 30),
        FLOOR,
        Duration::from_millis(80),
    )
    .unwrap();
    assert_eq!(drv, "/nix/store/fake-agents.drv");
    let during: Value = serde_json::from_slice(&std::fs::read(&seen).unwrap()).unwrap();
    assert!(
        during["leases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["key"].as_str() == Some("proof:acme/widget:agents")),
        "expected active proof lease in shared dir during nix eval: {during}"
    );
    let after: Value = serde_json::from_slice(&std::fs::read(&leases_path).unwrap()).unwrap();
    assert!(after["leases"].as_array().unwrap().is_empty(), "{after}");

    // Another active 6 GiB gate lease on a 10 GiB host prevents starting.
    let gate = Pool::in_dir(state_dir, "gate:apart".into());
    gate.record_peak(6i128 << 30);
    let _gate_lease = gate
        .try_acquire(&Admit {
            room: &|| Ok(10i128 << 30),
            headroom: FLOOR,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();
    let (err, blame) = work::derivation_in(
        cfg.bench(),
        &home,
        &spec,
        &cfg.repo(&id),
        "checks.x86_64-linux.agents",
        &log,
        &pool,
        || Ok(10i128 << 30),
        FLOOR,
        Duration::from_millis(80),
    )
    .unwrap_err();
    assert_eq!(blame, crate::blame::Blame::Machine);
    assert!(err.contains("eval reservation failed"), "{err}");
}

#[test]
fn concurrent_build_prepares_for_one_repo_serialize_and_abandon_cleanly() {
    let r = rig();
    {
        let mut fake = r.github.0.lock().unwrap();
        for commit in [&r.head, &r.twin] {
            fake.on(
                "GET",
                &format!("repos/{REPO}/git/commits/{commit}"),
                (0..4)
                    .map(|_| ok(200, json!({"tree": {"sha": r.tree}}), &[]))
                    .collect(),
            );
        }
    }
    let gate = Arc::new(Gate::default());
    {
        let mut s = r.units.0.lock().unwrap();
        s.gate = Some(gate.clone());
        s.ends = [Ended::Exited(PASSED), Ended::Exited(PASSED)].into();
    }
    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&r.cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let producer = r.producer.clone();
    thread::spawn(move || {
        let _ = server.serve(move |req: Request, w: &Work| producer.handle(req, w));
    });
    let call = |cfg: Config, req: Value| {
        thread::spawn(move || {
            let mut out = Vec::new();
            plugin(&cfg)
                .answer(&mut req.to_string().as_bytes(), &mut out)
                .map(|()| serde_json::from_slice::<Value>(&out).unwrap())
        })
    };
    let c1 = call(
        r.cfg.clone(),
        request("prepare", &r.head, &r.tree, &["agents"]),
    );
    // Wait until the first prepare enters its unit.
    {
        let mut g = gate.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while g.0 == 0 && Instant::now() < deadline {
            let (guard, _) = gate
                .changed
                .wait_timeout(g, Duration::from_millis(20))
                .unwrap();
            g = guard;
        }
        assert_eq!(g.0, 1, "first prepare should be active");
    }
    let c2 = call(
        r.cfg.clone(),
        request("prepare", &r.twin, &r.tree, &["agents"]),
    );
    // A third prepare arrives and abandons while waiting behind the first.
    let mut c3 = UnixStream::connect(&r.cfg.socket).unwrap();
    let mut line = request("prepare", &r.head, &r.tree, &["agents"]).to_string();
    line.push('\n');
    c3.write_all(line.as_bytes()).unwrap();
    thread::sleep(Duration::from_millis(80));
    drop(c3);
    thread::sleep(Duration::from_millis(80));
    {
        let mut g = gate.state.lock().unwrap();
        assert_eq!(g.1, 1, "at most one build prepare unit per repo at a time");
        g.2 = true;
        gate.changed.notify_all();
    }
    let r1 = c1.join().unwrap().unwrap();
    let r2 = c2.join().unwrap().unwrap();
    assert_eq!(
        (r1["ready"].clone(), r1["slot"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(
        (r2["ready"].clone(), r2["slot"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(gate.state.lock().unwrap().1, 1);
    assert_eq!(
        r.started().len(),
        2,
        "abandoned prepare never started a unit"
    );
}

#[test]
fn concurrent_fetches_for_same_repo_serialize_mirror_init() {
    let r = rig();
    // Wrap git to detect any two processes touching the repo's mirror at once.
    let bin = r.dir.path().join("git-wrap");
    std::fs::create_dir_all(&bin).unwrap();
    let guard = r.dir.path().join("mirror.busy");
    let git_wrap = bin.join("git");
    burrow_test::executable(
        &git_wrap,
        format!(
            "#!/bin/sh\n\
             if ! mkdir '{g}' 2>/dev/null; then\n\
               echo 'concurrent git on mirror' >&2\n\
               exit 99\n\
             fi\n\
             trap \"rmdir '{g}'\" EXIT\n\
             sleep 0.05\n\
             git \"$@\"\n",
            g = guard.display()
        ),
    );
    let mut cfg = r.cfg.clone();
    cfg.git = git_wrap;
    {
        let mut fake = r.github.0.lock().unwrap();
        fake.on(
            "GET",
            &format!("repos/{REPO}/git/commits/{}", r.head),
            (0..8)
                .map(|_| ok(200, json!({"tree": {"sha": r.tree}}), &[]))
                .collect(),
        );
    }
    let shared = r.github.clone();
    let github: GitHub = Box::new(move || Box::new(shared.clone()));
    let producer = Arc::new(
        Producer::new(
            cfg.clone(),
            github,
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );
    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let served = producer.clone();
    thread::spawn(move || {
        let _ = server.serve(move |req: Request, w: &Work| served.handle(req, w));
    });
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let cfg = cfg.clone();
            let req = request("prepare", &r.head, &r.tree, &["gate"]);
            thread::spawn(move || {
                let mut out = Vec::new();
                plugin(&cfg)
                    .answer(&mut req.to_string().as_bytes(), &mut out)
                    .map(|()| serde_json::from_slice::<Value>(&out).unwrap())
            })
        })
        .collect();
    for h in handles {
        let got = h.join().unwrap().unwrap();
        assert_eq!(
            (got["ready"].clone(), got["slot"].clone()),
            (json!(true), json!(true)),
            "{got}"
        );
    }
}

#[test]
fn a_failed_commands_reason_is_its_last_error_line() {
    // nix's two shapes, as it printed them: one line, and a trace ending
    // in the error itself.
    let missing = "evaluation warning: w\nerror: flake 'f' does not provide attribute 'a'\n";
    assert_eq!(
        work::last_error(missing),
        Some("error: flake 'f' does not provide attribute 'a'")
    );
    let thrown = "error:\n       … while calling the 'throw' builtin\n         at «f»/flake.nix:1:98:\n\n       error: boom here\n";
    assert_eq!(work::last_error(thrown), Some("error: boom here"));
    assert_eq!(work::last_error("no such file\n\n"), Some("no such file"));
    assert_eq!(work::last_error(""), None);
}

#[test]
fn run_evidence_is_retained_until_strike_persists_and_reconcile_recounts_it() {
    let r = rig();
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    r.units.0.lock().unwrap().printed = "burrow-proof: oom during eval\n".into();
    r.script(&[Ended::Exited(BROKE)]);
    std::fs::remove_dir_all(r.cfg.state.join("broke")).unwrap();

    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    let retained: Vec<_> = std::fs::read_dir(r.cfg.state.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(retained.len(), 1, "{retained:?}");
    let run_dir = &retained[0];
    assert!(run_dir.join(SPEC).is_file());
    assert!(run_dir.join(crate::LOG).is_file());
    assert!(!run_dir.join("repo.git").exists());

    // While strike persistence still fails, reconcile() fails and preserves
    // the run directory so the crash/retry never drops evidence.
    assert!(r.producer.reconcile().is_err());
    assert!(run_dir.exists());

    // Simulate a producer restart once state/broke is writable again.
    let shared = r.github.clone();
    let restarted = Arc::new(
        Producer::new(
            r.cfg.clone(),
            Box::new(move || Box::new(shared.clone())),
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert!(!run_dir.exists());
    let saved = strikes::Strikes::open(&r.cfg.state.join("broke"))
        .unwrap()
        .count(&key);
    assert_eq!(saved.runs, 1);
    assert_eq!(saved.last.as_deref(), Some("oom during eval"));

    // Remaining retries on the recovered producer hit the 3-run cap and clean
    // up runs/<id> once each strike is saved on disk.
    r.script(&vec![Ended::Exited(BROKE); (strikes::LIMIT - 1) as usize]);
    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&r.cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let served_p = restarted.clone();
    let t = thread::spawn(move || {
        let handler = |req: Request, w: &Work| served_p.handle(req, w);
        for _ in 0..strikes::LIMIT {
            server.once(&handler).unwrap();
        }
    });
    for _ in 1..strikes::LIMIT {
        let mut out = Vec::new();
        assert!(
            plugin(&r.cfg)
                .answer(
                    &mut request("proof", &r.head, &r.tree, &["agents"])
                        .to_string()
                        .as_bytes(),
                    &mut out
                )
                .is_err()
        );
    }
    let mut out = Vec::new();
    let why = plugin(&r.cfg)
        .answer(
            &mut request("proof", &r.head, &r.tree, &["agents"])
                .to_string()
                .as_bytes(),
            &mut out,
        )
        .unwrap_err();
    t.join().unwrap();
    assert!(
        why.contains("3 runs on")
            && why.contains("isn't run again")
            && why.contains("oom during eval"),
        "{why}"
    );
    assert_eq!(
        std::fs::read_dir(r.cfg.state.join("runs")).unwrap().count(),
        0
    );
}

#[test]
fn prepare_evidence_is_retained_on_strike_failure_and_cleaned_when_saved() {
    let r = rig();
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    r.units.0.lock().unwrap().printed = "burrow-proof: prepare killed\n".into();
    r.script(&[Ended::Exited(BROKE)]);
    std::fs::remove_dir_all(r.cfg.state.join("broke")).unwrap();

    let got = r
        .ask(&request("prepare", &r.head, &r.tree, &["agents"]))
        .unwrap();
    assert_eq!(
        (got["ready"].clone(), got["slot"].clone()),
        (json!(true), json!(true)),
        "{got}"
    );
    let retained: Vec<_> = std::fs::read_dir(r.cfg.state.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(retained.len(), 1, "{retained:?}");
    let run_dir = &retained[0];
    assert!(run_dir.join(SPEC).is_file());
    assert!(run_dir.join(crate::LOG).is_file());
    assert!(!run_dir.join("repo.git").exists());

    let shared = r.github.clone();
    let restarted = Arc::new(
        Producer::new(
            r.cfg.clone(),
            Box::new(move || Box::new(shared.clone())),
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert!(!run_dir.exists());
    let saved = strikes::Strikes::open(&r.cfg.state.join("broke"))
        .unwrap()
        .count(&key);
    assert_eq!(saved.runs, 1);
    assert_eq!(saved.last.as_deref(), Some("prepare killed"));

    // Once state/broke is healthy, a subsequent broken prepare cleans up its
    // run folder immediately after saving the strike.
    r.script(&[Ended::Exited(BROKE)]);
    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&r.cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let served_p = restarted.clone();
    let t = thread::spawn(move || {
        let handler = |req: Request, w: &Work| served_p.handle(req, w);
        server.once(&handler).unwrap();
    });
    let mut out = Vec::new();
    plugin(&r.cfg)
        .answer(
            &mut request("prepare", &r.head, &r.tree, &["agents"])
                .to_string()
                .as_bytes(),
            &mut out,
        )
        .unwrap();
    t.join().unwrap();
    assert_eq!(
        std::fs::read_dir(r.cfg.state.join("runs")).unwrap().count(),
        0
    );
    assert_eq!(
        strikes::Strikes::open(&r.cfg.state.join("broke"))
            .unwrap()
            .count(&key)
            .runs,
        2
    );
}

#[test]
fn reconcile_is_idempotent_when_an_already_counted_run_folder_survives() {
    let r = rig();
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    r.units.0.lock().unwrap().printed = "burrow-proof: oom during eval\n".into();
    r.script(&[Ended::Exited(BROKE)]);

    r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    let saved = strikes::Strikes::open(&r.cfg.state.join("broke"))
        .unwrap()
        .count(&key);
    assert_eq!(saved.runs, 1);
    assert_eq!(saved.last.as_deref(), Some("oom during eval"));
    assert_eq!(saved.ids.len(), 1, "{saved:?}");
    let counted_id = saved.ids[0].clone();

    let spec = Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe,
    };

    // Repeated crashes between saving the strike and deleting `runs/<id>` (or
    // failed cleanups) never double-count the same run id.
    for _ in 0..2 {
        let leftover = r.cfg.run(&counted_id);
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
        std::fs::write(
            leftover.join(crate::LOG),
            "burrow-proof: restarted after crash\n",
        )
        .unwrap();

        let shared = r.github.clone();
        let restarted = Producer::new(
            r.cfg.clone(),
            Box::new(move || Box::new(shared.clone())),
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap();
        assert_eq!(restarted.reconcile().unwrap(), 0);
        assert!(!leftover.exists());

        let after = strikes::Strikes::open(&r.cfg.state.join("broke"))
            .unwrap()
            .count(&key);
        assert_eq!(after.runs, 1);
        assert_eq!(after.last.as_deref(), Some("oom during eval"));
        assert_eq!(after.ids, vec![counted_id.clone()]);
    }

    // Two of the three runs remain available on the head.
    r.script(&vec![Ended::Exited(BROKE); (strikes::LIMIT - 1) as usize]);
    for _ in 1..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }
    let why = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(
        why.contains("3 runs on") && why.contains("isn't run again"),
        "{why}"
    );
}

fn top_up_github(r: &Rig) {
    let mut fake = r.github.0.lock().unwrap();
    fake.on(
        "GET",
        &format!("repos/{REPO}/git/commits/{}", r.head),
        (0..8)
            .map(|_| ok(200, json!({"tree": {"sha": r.tree}}), &[]))
            .collect(),
    )
    .on(
        "POST",
        &format!("repos/{REPO}/check-runs"),
        (0..8).map(|_| ok(201, json!({"id": 7}), &[])).collect(),
    )
    .on(
        "PATCH",
        &format!("repos/{REPO}/check-runs/7"),
        (0..8).map(|_| ok(200, json!({}), &[])).collect(),
    );
}

#[test]
fn reconcile_clears_strikes_and_does_not_count_published_run_folder() {
    use std::os::unix::fs::PermissionsExt;

    let r = rig();
    top_up_github(&r);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    r.units.0.lock().unwrap().printed = "burrow-proof: oom during eval\n".into();
    r.script(&vec![Ended::Exited(BROKE); (strikes::LIMIT - 1) as usize]);
    for _ in 1..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }

    // Keep state/broke readable for admit() but unwritable so clear() fails
    // after publish::complete publishes the verdict and the run folder remains.
    let broke_dir = r.cfg.state.join("broke");
    burrow_test::permissions(&broke_dir, 0o500);
    r.units.0.lock().unwrap().printed = "built\n".into();
    r.script(&[Ended::Exited(PASSED)]);
    let ans = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap();
    burrow_test::permissions(&broke_dir, 0o700);
    assert_eq!(ans["results"][0]["verdict"], "pass", "{ans:?}");

    let retained: Vec<_> = std::fs::read_dir(r.cfg.state.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(retained.len(), 1, "{retained:?}");
    let run_dir = &retained[0];
    assert!(run_dir.join(SPEC).is_file());
    assert_eq!(
        std::fs::metadata(run_dir.join("record"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        strikes::Strikes::open(&broke_dir).unwrap().count(&key).runs,
        strikes::LIMIT - 1
    );

    // Restarting reconciles the retained run folder as already published:
    // removes it, clears prior strikes instead of adding one, and admits more.
    let shared = r.github.clone();
    let restarted = Arc::new(
        Producer::new(
            r.cfg.clone(),
            Box::new(move || Box::new(shared.clone())),
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert!(!run_dir.exists());
    assert_eq!(
        strikes::Strikes::open(&broke_dir).unwrap().count(&key).runs,
        0
    );

    r.script(&[Ended::Exited(PASSED)]);
    let server = Server::bind(
        &r.cfg.socket,
        Controller(rustix::process::getuid().as_raw()),
        burrow_producer::serve::Gate::open(),
    )
    .unwrap();
    let served_p = restarted.clone();
    let t = thread::spawn(move || {
        server
            .once(&|req: Request, w: &Work| served_p.handle(req, w))
            .unwrap();
    });
    let mut out = Vec::new();
    plugin(&r.cfg)
        .answer(
            &mut request("proof", &r.head, &r.tree, &["agents"])
                .to_string()
                .as_bytes(),
            &mut out,
        )
        .unwrap();
    t.join().unwrap();
    let next_val: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(next_val["results"][0]["verdict"], "pass", "{next_val:?}");
}

fn seed_run_folder(r: &Rig, run_name: &str, check: &str, recipe: Recipe, rec_id: &str) -> PathBuf {
    let dir = r.cfg.run(run_name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(SPEC),
        serde_json::to_vec(&Spec {
            mode: Mode::Proof,
            repo: REPO.into(),
            head: r.head.clone(),
            tree: r.tree.clone(),
            check: check.into(),
            recipe,
        })
        .unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("record"), rec_id.as_bytes()).unwrap();
    dir
}

#[test]
fn reconcile_distinguishes_committed_published_and_uncommitted_withdrawn_run_folders() {
    let r = rig();
    top_up_github(&r);
    let recipe_pub = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key_pub = strikes::Strikes::key(REPO, &r.head, "agents", &recipe_pub);
    let recipe_wd = Recipe::Run(vec!["bash".into(), "-c".into(), "make gate".into()]);
    let key_wd = strikes::Strikes::key(REPO, &r.head, "gate", &recipe_wd);

    let strikes = strikes::Strikes::open(&r.cfg.state.join("broke")).unwrap();
    for _ in 0..2 {
        strikes.add(&key_pub, Some("earlier failure")).unwrap();
    }
    let records = Records::open(&r.cfg.state.join("records")).unwrap();
    let proof_for = |check: &str, recipe: Recipe| Proof {
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: check.into(),
        recipe,
        passed: true,
        log: "a".repeat(64),
    };

    let mut rec_pub = records
        .begin::<Proof>(Target {
            repo: REPO.into(),
            head: r.head.clone(),
            check: "agents".into(),
        })
        .unwrap();
    publish::start(&mut r.github.clone(), &records, &mut rec_pub).unwrap();
    records
        .keep(&mut rec_pub, proof_for("agents", recipe_pub.clone()))
        .unwrap();
    records.commit(&mut rec_pub).unwrap();
    let committed_run = seed_run_folder(&r, "committed-run", "agents", recipe_pub, rec_pub.id());

    let mut rec_wd = records
        .begin::<Proof>(Target {
            repo: REPO.into(),
            head: r.head.clone(),
            check: "gate".into(),
        })
        .unwrap();
    publish::start(&mut r.github.clone(), &records, &mut rec_wd).unwrap();
    records
        .keep(&mut rec_wd, proof_for("gate", recipe_wd.clone()))
        .unwrap();
    let withdrawn_run = seed_run_folder(&r, "withdrawn-run", "gate", recipe_wd, rec_wd.id());

    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 2);
    assert!(!committed_run.exists());
    assert!(!withdrawn_run.exists());
    assert_eq!(strikes.count(&key_pub).runs, 0);
    assert_eq!(strikes.count(&key_wd).runs, 1);
}

#[test]
fn prove_retains_published_run_when_strike_clear_dir_sync_fails() {
    let r = rig();
    top_up_github(&r);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    r.units.0.lock().unwrap().printed = "burrow-proof: oom during eval\n".into();
    r.script(&vec![Ended::Exited(BROKE); (strikes::LIMIT - 1) as usize]);
    for _ in 1..strikes::LIMIT {
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .unwrap_err();
    }

    // Keep state/broke searchable and writable for admit()/unlink, but unreadable so File::open
    // fails during clear()'s directory sync after publish::complete publishes the verdict.
    let broke_dir = r.cfg.state.join("broke");
    burrow_test::permissions(&broke_dir, 0o300);
    r.units.0.lock().unwrap().printed = "built\n".into();
    r.script(&[Ended::Exited(PASSED)]);
    let ans = r.ask(&request("proof", &r.head, &r.tree, &["agents"]));
    let strike_removed = !broke_dir.join(&key).exists();
    let retained: Vec<_> = std::fs::read_dir(r.cfg.state.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    let retry_err = restarted.reconcile();
    burrow_test::permissions(&broke_dir, 0o700);

    let ans = ans.unwrap();
    assert_eq!(ans["results"][0]["verdict"], "pass", "{ans:?}");
    assert!(strike_removed);
    assert_eq!(retained.len(), 1, "{retained:?}");
    assert!(retry_err.is_err());
    assert!(retained[0].exists());

    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert!(!retained[0].exists());
    assert_eq!(
        strikes::Strikes::open(&broke_dir).unwrap().count(&key).runs,
        0
    );
}

#[test]
fn reconcile_preserves_run_folders_when_spec_is_unreadable_or_malformed() {
    let r = rig();
    top_up_github(&r);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    let strikes = strikes::Strikes::open(&r.cfg.state.join("broke")).unwrap();
    for _ in 1..strikes::LIMIT {
        strikes.add(&key, Some("earlier failure")).unwrap();
    }

    let records = Records::open(&r.cfg.state.join("records")).unwrap();
    let mut rec_pub = records
        .begin::<Proof>(Target {
            repo: REPO.into(),
            head: r.head.clone(),
            check: "agents".into(),
        })
        .unwrap();
    publish::start(&mut r.github.clone(), &records, &mut rec_pub).unwrap();
    records
        .keep(
            &mut rec_pub,
            Proof {
                repo: REPO.into(),
                head: r.head.clone(),
                tree: r.tree.clone(),
                check: "agents".into(),
                recipe: recipe.clone(),
                passed: true,
                log: "a".repeat(64),
            },
        )
        .unwrap();
    records.commit(&mut rec_pub).unwrap();

    let pub_run = seed_run_folder(&r, "pub-bad-spec", "agents", recipe, rec_pub.id());
    let pub_spec = pub_run.join(SPEC);
    let valid_spec = std::fs::read(&pub_spec).unwrap();

    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();

    // 1. Malformed spec on a published run retains the run folder and prior strikes.
    std::fs::write(&pub_spec, b"{not json").unwrap();
    let err = restarted.reconcile().unwrap_err();
    assert!(err.contains(SPEC), "{err}");
    assert!(pub_run.exists());
    assert_eq!(strikes.count(&key).runs, strikes::LIMIT - 1);

    // 2. Missing spec on a published run retains the run folder and prior strikes.
    std::fs::remove_file(&pub_spec).unwrap();
    let err = restarted.reconcile().unwrap_err();
    assert!(err.contains(SPEC), "{err}");
    assert!(pub_run.exists());
    assert_eq!(strikes.count(&key).runs, strikes::LIMIT - 1);

    // 3. Unreadable spec on a published run retains the run folder and prior strikes.
    std::fs::write(&pub_spec, &valid_spec).unwrap();
    burrow_test::permissions(&pub_spec, 0o000);
    let unreadable = restarted.reconcile();
    let still_present = pub_run.exists();
    burrow_test::permissions(&pub_spec, 0o600);
    assert!(unreadable.unwrap_err().contains(SPEC));
    assert!(still_present);

    // Clean up the now-readable published folder and clear its strikes before checking unverified.
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert!(!pub_run.exists());
    assert_eq!(strikes.count(&key).runs, 0);

    // 4. Malformed spec on an unverified run retains the folder, then recounts once valid again.
    let unverified_run = r.cfg.run("unverified-bad-spec");
    std::fs::create_dir_all(&unverified_run).unwrap();
    std::fs::write(unverified_run.join(SPEC), b"{corrupt").unwrap();
    let err = restarted.reconcile().unwrap_err();
    assert!(err.contains(SPEC), "{err}");
    assert!(unverified_run.exists());

    std::fs::write(unverified_run.join(SPEC), &valid_spec).unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert!(!unverified_run.exists());
    assert_eq!(strikes.count(&key).runs, 1);
}

fn commit_proof_record(r: &Rig, records: &Records, recipe: &Recipe) -> String {
    let mut rec = records
        .begin::<Proof>(Target {
            repo: REPO.into(),
            head: r.head.clone(),
            check: "agents".into(),
        })
        .unwrap();
    publish::start(&mut r.github.clone(), records, &mut rec).unwrap();
    records
        .keep(
            &mut rec,
            Proof {
                repo: REPO.into(),
                head: r.head.clone(),
                tree: r.tree.clone(),
                check: "agents".into(),
                recipe: recipe.clone(),
                passed: true,
                log: "a".repeat(64),
            },
        )
        .unwrap();
    records.commit(&mut rec).unwrap();
    rec.id().to_owned()
}

#[test]
fn reconcile_replays_published_clears_and_strikes_in_run_order() {
    let set_old = |path: &Path| {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    };
    let r = rig();
    top_up_github(&r);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    let broke_dir = r.cfg.state.join("broke");
    let strikes = strikes::Strikes::open(&broke_dir).unwrap();
    let records = Records::open(&r.cfg.state.join("records")).unwrap();
    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();

    // Chronology 1: older published verdict clears prior strikes without erasing a newer failure.
    for _ in 1..strikes::LIMIT {
        strikes.add(&key, Some("earlier failure")).unwrap();
    }
    let rec_old = commit_proof_record(&r, &records, &recipe);
    let pub_old = seed_run_folder(&r, "run-1", "agents", recipe.clone(), &rec_old);
    set_old(&pub_old.join("record"));
    set_old(&pub_old.join(SPEC));

    let broke_new = r.cfg.run("run-2");
    std::fs::create_dir_all(&broke_new).unwrap();
    std::fs::write(
        broke_new.join(SPEC),
        std::fs::read(pub_old.join(SPEC)).unwrap(),
    )
    .unwrap();

    assert_eq!(restarted.reconcile().unwrap(), 1);
    assert!(!pub_old.exists() && !broke_new.exists());
    let after_c1 = strikes.count(&key);
    assert_eq!(after_c1.runs, 1);
    assert_eq!(after_c1.ids, vec!["run-2"]);

    // Chronology 2: older no-verdict run is cleared by a newer published verdict.
    let broke_old = r.cfg.run("run-3");
    std::fs::create_dir_all(&broke_old).unwrap();
    std::fs::write(
        broke_old.join(SPEC),
        serde_json::to_vec(&Spec {
            mode: Mode::Proof,
            repo: REPO.into(),
            head: r.head.clone(),
            tree: r.tree.clone(),
            check: "agents".into(),
            recipe: recipe.clone(),
        })
        .unwrap(),
    )
    .unwrap();
    set_old(&broke_old.join(SPEC));

    let rec_new = commit_proof_record(&r, &records, &recipe);
    let pub_new = seed_run_folder(&r, "run-4", "agents", recipe, &rec_new);
    assert_eq!(restarted.reconcile().unwrap(), 1);
    assert!(!broke_old.exists() && !pub_new.exists());
    assert_eq!(strikes.count(&key).runs, 0);

    // In-process clear failure keeps the key fail-closed until startup reconciles the folder.
    strikes.add(&key, Some("earlier")).unwrap();
    burrow_test::permissions(&broke_dir, 0o300);
    r.units.0.lock().unwrap().printed = "built\n".into();
    r.script(&[Ended::Exited(PASSED)]);
    let ans = r.ask(&request("proof", &r.head, &r.tree, &["agents"]));
    burrow_test::permissions(&broke_dir, 0o700);
    assert_eq!(ans.unwrap()["results"][0]["verdict"], "pass");
    assert_eq!(
        std::fs::read_dir(r.cfg.state.join("runs")).unwrap().count(),
        1
    );

    let blocked = r
        .ask(&request("proof", &r.head, &r.tree, &["agents"]))
        .unwrap_err();
    assert!(blocked.contains("wasn't saved"), "{blocked}");
    assert_eq!(strikes.count(&key).runs, 0);

    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(
        std::fs::read_dir(r.cfg.state.join("runs")).unwrap().count(),
        0
    );
    assert_eq!(strikes.count(&key).runs, 0);
}

fn read_event_ns(run_dir: &Path) -> u128 {
    std::fs::read_to_string(run_dir.join("event"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn call_proof_once(r: &Rig) -> Result<Value, String> {
    let req = request("proof", &r.head, &r.tree, &["agents"]);
    let mut out = Vec::new();
    plugin(&r.cfg)
        .answer(&mut req.to_string().as_bytes(), &mut out)
        .map(|()| serde_json::from_slice::<Value>(&out).unwrap())
}

fn wait_gate_active(gate: &Gate) {
    let mut g = gate.state.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while g.0 == 0 && Instant::now() < deadline {
        g = gate
            .changed
            .wait_timeout(g, Duration::from_millis(20))
            .unwrap()
            .0;
    }
    assert_eq!(g.0, 1);
}

#[test]
fn reconcile_preserves_strike_from_earlier_started_in_flight_run_after_failed_clear() {
    let r = rig();
    top_up_github(&r);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    let broke_dir = r.cfg.state.join("broke");
    let strikes = strikes::Strikes::open(&broke_dir).unwrap();
    strikes.add(&key, Some("earlier")).unwrap();

    let gate = Arc::new(Gate::default());
    r.units.0.lock().unwrap().gate = Some(gate.clone());
    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&r.cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let producer = r.producer.clone();
    thread::spawn(move || {
        let _ = server.serve(move |req: Request, w: &Work| producer.handle(req, w));
    });

    let cfg_b = r.cfg.clone();
    let req_b = request("proof", &r.head, &r.tree, &["agents"]).to_string();
    let run_b = thread::spawn(move || {
        let mut out = Vec::new();
        plugin(&cfg_b)
            .answer(&mut req_b.as_bytes(), &mut out)
            .map(|()| serde_json::from_slice::<Value>(&out).unwrap())
    });
    wait_gate_active(&gate);

    let id_b = std::fs::read_dir(r.cfg.state.join("runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .to_string_lossy()
        .into_owned();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    for file in [r.cfg.run(&id_b).join(SPEC), r.cfg.log(&id_b)] {
        std::fs::File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }

    {
        let mut s = r.units.0.lock().unwrap();
        s.gate = None;
        s.ends.push_back(Ended::Exited(PASSED));
    }
    burrow_test::permissions(&broke_dir, 0o300);
    let ans_a = call_proof_once(&r).unwrap();
    assert_eq!(ans_a["results"][0]["verdict"], "pass", "{ans_a:?}");
    burrow_test::permissions(&broke_dir, 0o700);

    r.units
        .0
        .lock()
        .unwrap()
        .ends
        .push_back(Ended::Broke("timed out".into()));
    {
        let mut g = gate.state.lock().unwrap();
        g.2 = true;
        gate.changed.notify_all();
    }
    assert!(run_b.join().unwrap().is_err());

    let runs: Vec<_> = std::fs::read_dir(r.cfg.state.join("runs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let run_a = runs
        .iter()
        .find(|p| p.file_name().unwrap().to_string_lossy() != id_b)
        .unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(read_event_ns(&r.cfg.run(&id_b)) > read_event_ns(run_a));
    let mtime = |p: PathBuf| std::fs::metadata(p).unwrap().modified().unwrap();
    assert!(mtime(r.cfg.run(&id_b).join(SPEC)) < mtime(run_a.join("record")));
    assert!(mtime(r.cfg.log(&id_b)) < mtime(run_a.join("record")));

    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(
        std::fs::read_dir(r.cfg.state.join("runs")).unwrap().count(),
        0
    );
    let after = strikes.count(&key);
    assert_eq!(after.runs, 1);
    assert_eq!(after.ids, vec![id_b]);
}

fn ask_producer(producer: Arc<Producer>, cfg: &Config, req: Value) -> Result<Value, String> {
    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let served = thread::spawn(move || {
        server.once(&|r, w| producer.handle(r, w)).unwrap();
    });
    let mut out = Vec::new();
    let got = plugin(cfg).answer(&mut req.to_string().as_bytes(), &mut out);
    served.join().unwrap();
    got.map(|()| serde_json::from_slice(&out).unwrap())
}

struct HookApi {
    inner: Shared,
    runs_dir: PathBuf,
    broke_dir: PathBuf,
    spec_bytes: Vec<u8>,
    stamps: Arc<Mutex<Option<(u128, u128)>>>,
}

impl Api for HookApi {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<GhResponse, Failed> {
        let resp = self.inner.request(method, path, body, etag)?;
        if method == "PATCH" && self.stamps.lock().unwrap().is_none() {
            let run_a = std::fs::read_dir(&self.runs_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let stamp_commit = read_event_ns(&run_a);
            thread::sleep(Duration::from_millis(2));
            let mid = self.runs_dir.join("during-patch");
            std::fs::create_dir_all(&mid).unwrap();
            std::fs::write(mid.join(SPEC), &self.spec_bytes).unwrap();
            let now_ns = burrow_process::stamp()
                .as_nanos()
                .max(stamp_commit.saturating_add(1));
            std::fs::write(mid.join("event"), now_ns.to_string()).unwrap();
            thread::sleep(Duration::from_millis(2));
            burrow_test::permissions(&self.broke_dir, 0o300);
            *self.stamps.lock().unwrap() = Some((stamp_commit, now_ns));
        }
        Ok(resp)
    }
}

fn assert_pre_commit_strike_replays_before_commit() {
    let r = rig();
    top_up_github(&r);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    let broke_dir = r.cfg.state.join("broke");
    let runs_dir = r.cfg.state.join("runs");

    burrow_test::permissions(&broke_dir, 0o300);
    r.script(&[Ended::Broke("oom".into())]);
    assert!(
        r.ask(&request("proof", &r.head, &r.tree, &["agents"]))
            .is_err()
    );
    burrow_test::permissions(&broke_dir, 0o700);
    let run_b = std::fs::read_dir(&runs_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let stamp_b = read_event_ns(&run_b);

    {
        let mut gh = r.github.0.lock().unwrap();
        gh.answers.retain(|(m, _, _)| m != "PATCH");
        gh.on(
            "PATCH",
            &format!("repos/{REPO}/check-runs/7"),
            vec![
                ok(422, json!({"message": "down"}), &[]),
                ok(200, json!({}), &[]),
            ],
        );
    }
    thread::sleep(Duration::from_millis(2));
    r.units.0.lock().unwrap().printed = "built\n".into();
    r.script(&[Ended::Exited(PASSED)]);
    let shared = r.github.clone();
    let prod_a = Arc::new(
        Producer::new(
            r.cfg.clone(),
            Box::new(move || Box::new(shared.clone())),
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );
    assert!(
        ask_producer(
            prod_a,
            &r.cfg,
            request("proof", &r.head, &r.tree, &["agents"])
        )
        .is_err()
    );

    let run_a = std::fs::read_dir(&runs_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| *p != run_b)
        .unwrap();
    assert!(read_event_ns(&run_a) > stamp_b);
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(run_a.join("record"))
        .unwrap()
        .set_modified(old)
        .unwrap();

    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 1);
    assert_eq!(std::fs::read_dir(&runs_dir).unwrap().count(), 0);
    assert_eq!(
        strikes::Strikes::open(&broke_dir).unwrap().count(&key).runs,
        0
    );
}

fn assert_mid_publish_strike_superseded_by_clear() {
    let r2 = rig();
    top_up_github(&r2);
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r2.head, "agents", &recipe);
    let broke_dir2 = r2.cfg.state.join("broke");
    let runs_dir2 = r2.cfg.state.join("runs");
    strikes::Strikes::open(&broke_dir2)
        .unwrap()
        .add(&key, Some("earlier"))
        .unwrap();
    let spec_bytes = serde_json::to_vec(&Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r2.head.clone(),
        tree: r2.tree.clone(),
        check: "agents".into(),
        recipe,
    })
    .unwrap();
    let stamps = Arc::new(Mutex::new(None));
    let (inner_gh, s_clone) = (r2.github.clone(), stamps.clone());
    let (rdir, bdir) = (runs_dir2.clone(), broke_dir2.clone());
    let prod2 = Arc::new(
        Producer::new(
            r2.cfg.clone(),
            Box::new(move || {
                Box::new(HookApi {
                    inner: inner_gh.clone(),
                    runs_dir: rdir.clone(),
                    broke_dir: bdir.clone(),
                    spec_bytes: spec_bytes.clone(),
                    stamps: s_clone.clone(),
                })
            }),
            Box::new(r2.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );
    r2.units.0.lock().unwrap().printed = "built\n".into();
    r2.script(&[Ended::Exited(PASSED)]);
    let ans = ask_producer(
        prod2,
        &r2.cfg,
        request("proof", &r2.head, &r2.tree, &["agents"]),
    )
    .unwrap();
    burrow_test::permissions(&broke_dir2, 0o700);
    assert_eq!(ans["results"][0]["verdict"], "pass");

    let (stamp_commit, stamp_mid) = stamps.lock().unwrap().unwrap();
    let run_a2 = std::fs::read_dir(&runs_dir2)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap() != "during-patch")
        .unwrap();
    let stamp_clear = read_event_ns(&run_a2);
    assert!(stamp_clear > stamp_mid && stamp_mid > stamp_commit);

    let shared2 = r2.github.clone();
    let restarted2 = Producer::new(
        r2.cfg.clone(),
        Box::new(move || Box::new(shared2.clone())),
        Box::new(r2.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted2.reconcile().unwrap(), 0);
    assert_eq!(std::fs::read_dir(&runs_dir2).unwrap().count(), 0);
    assert_eq!(
        strikes::Strikes::open(&broke_dir2)
            .unwrap()
            .count(&key)
            .runs,
        0
    );
}

#[test]
fn reconcile_orders_published_verdict_at_commit_and_clear_time() {
    assert_pre_commit_strike_replays_before_commit();
    assert_mid_publish_strike_superseded_by_clear();
}

struct PatchFailHookApi {
    inner: Shared,
    cfg: Config,
    broke_dir: PathBuf,
    runs_dir: PathBuf,
    head: String,
    tree: String,
    triggered: Arc<Mutex<bool>>,
    commit_stamp: Arc<Mutex<Option<(PathBuf, u128)>>>,
    b_res: Arc<Mutex<Option<Result<Value, String>>>>,
}

impl Api for PatchFailHookApi {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<GhResponse, Failed> {
        let resp = self.inner.request(method, path, body, etag)?;
        let is_success_patch =
            method == "PATCH" && body.is_some_and(|b| b["conclusion"] == "success");
        if is_success_patch {
            let should_trigger = {
                let mut done = self.triggered.lock().unwrap();
                if *done {
                    false
                } else {
                    *done = true;
                    true
                }
            };
            if should_trigger {
                let run_a = std::fs::read_dir(&self.runs_dir)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                let stamp_commit = read_event_ns(&run_a);
                *self.commit_stamp.lock().unwrap() = Some((run_a, stamp_commit));
                burrow_test::permissions(&self.broke_dir, 0o500);
                let req_b = request("proof", &self.head, &self.tree, &["agents"]).to_string();
                let mut out = Vec::new();
                let res = plugin(&self.cfg)
                    .answer(&mut req_b.as_bytes(), &mut out)
                    .map(|()| serde_json::from_slice::<Value>(&out).unwrap());
                *self.b_res.lock().unwrap() = Some(res);
            }
        }
        Ok(resp)
    }
}

#[test]
fn reconcile_preserves_later_strike_when_committed_patch_fails_under_broke_error() {
    let r = rig();
    top_up_github(&r);
    {
        let mut gh = r.github.0.lock().unwrap();
        gh.answers.retain(|(m, _, _)| m != "PATCH");
        gh.on(
            "PATCH",
            &format!("repos/{REPO}/check-runs/7"),
            vec![
                ok(422, json!({"message": "down"}), &[]),
                ok(200, json!({}), &[]),
                ok(200, json!({}), &[]),
            ],
        );
    }

    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    let broke_dir = r.cfg.state.join("broke");
    let runs_dir = r.cfg.state.join("runs");
    let triggered = Arc::new(Mutex::new(false));
    let commit_stamp = Arc::new(Mutex::new(None));
    let b_res = Arc::new(Mutex::new(None));

    let (gh, cfg, bdir, rdir) = (
        r.github.clone(),
        r.cfg.clone(),
        broke_dir.clone(),
        runs_dir.clone(),
    );
    let (head, tree) = (r.head.clone(), r.tree.clone());
    let (t_flag, c_stamp, b_out) = (triggered.clone(), commit_stamp.clone(), b_res.clone());
    let producer = Arc::new(
        Producer::new(
            r.cfg.clone(),
            Box::new(move || {
                Box::new(PatchFailHookApi {
                    inner: gh.clone(),
                    cfg: cfg.clone(),
                    broke_dir: bdir.clone(),
                    runs_dir: rdir.clone(),
                    head: head.clone(),
                    tree: tree.clone(),
                    triggered: t_flag.clone(),
                    commit_stamp: c_stamp.clone(),
                    b_res: b_out.clone(),
                })
            }),
            Box::new(r.units.clone()),
            Signer::for_tests(PRODUCER, SECRET),
        )
        .unwrap(),
    );

    r.units.0.lock().unwrap().printed = "built\n".into();
    r.script(&[Ended::Exited(PASSED), Ended::Broke("oom".into())]);

    let me = Controller(rustix::process::getuid().as_raw());
    let server = Server::bind(&r.cfg.socket, me, burrow_producer::serve::Gate::open()).unwrap();
    let served = producer.clone();
    thread::spawn(move || {
        let _ = server.serve(move |req: Request, w: &Work| served.handle(req, w));
    });

    let a_err = call_proof_once(&r);
    burrow_test::permissions(&broke_dir, 0o700);
    assert!(a_err.is_err());
    assert!(b_res.lock().unwrap().take().unwrap().is_err());

    let (run_a, stamp_commit) = commit_stamp.lock().unwrap().clone().unwrap();
    let run_b = std::fs::read_dir(&runs_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| *p != run_a)
        .unwrap();
    let id_b = run_b.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(read_event_ns(&run_a), stamp_commit);
    assert!(read_event_ns(&run_b) > stamp_commit);

    let shared = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(shared.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 1);
    assert_eq!(std::fs::read_dir(&runs_dir).unwrap().count(), 0);
    let after = strikes::Strikes::open(&broke_dir).unwrap().count(&key);
    assert_eq!(after.runs, 1);
    assert_eq!(after.ids, vec![id_b]);
}

#[test]
fn reconcile_fails_closed_on_orphan_runs_without_spec_and_counts_staged_spec() {
    let r = rig();
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let key = strikes::Strikes::key(REPO, &r.head, "agents", &recipe);
    let spec_bytes = serde_json::to_vec(&Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe,
    })
    .unwrap();

    // 1. Orphan run directory without `spec.json` fails closed and stays on disk.
    let orphan = r.cfg.run("orphan-no-spec");
    std::fs::create_dir_all(&orphan).unwrap();
    let err = r.producer.reconcile().unwrap_err();
    assert!(err.contains(SPEC), "{err}");
    assert!(orphan.exists());

    // Once its spec is present, reconcile removes it and records the strike.
    std::fs::write(orphan.join(SPEC), &spec_bytes).unwrap();
    assert_eq!(r.producer.reconcile().unwrap(), 0);
    assert!(!orphan.exists());
    let strikes = strikes::Strikes::open(&r.cfg.state.join("broke")).unwrap();
    assert_eq!(strikes.count(&key).runs, 1);
    assert_eq!(strikes.count(&key).ids, vec!["orphan-no-spec"]);

    // 2. Incomplete `.staging` directory without `spec.json` also fails closed.
    let staged = r.cfg.state.join("runs").join(".staged-empty.staging");
    std::fs::create_dir_all(&staged).unwrap();
    let err = r.producer.reconcile().unwrap_err();
    assert!(err.contains(SPEC), "{err}");
    assert!(staged.exists());

    // Once its spec is present, reconcile strips the `.staging` wrapper for `run_id`.
    std::fs::write(staged.join(SPEC), &spec_bytes).unwrap();
    assert_eq!(r.producer.reconcile().unwrap(), 0);
    assert!(!staged.exists());
    let after = strikes.count(&key);
    assert_eq!(after.runs, 2);
    assert_eq!(after.ids, vec!["orphan-no-spec", "staged-empty"]);
}

fn wait_for_active_lease(
    started: &Path,
    pid_file: &Path,
    leases_path: &Path,
    key: &str,
    signal: &std::sync::atomic::AtomicBool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if started.exists()
            && std::fs::read_to_string(pid_file).is_ok_and(|p| p.ends_with('\n'))
            && let Ok(bytes) = std::fs::read(leases_path)
            && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            && val["leases"]
                .as_array()
                .is_some_and(|ls| ls.iter().any(|l| l["key"] == key))
        {
            signal.store(true, std::sync::atomic::Ordering::SeqCst);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for active work lease"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn work_derivation_stops_eval_when_host_room_drops_below_headroom() {
    use burrow_process::eval_reserve::{FLOOR, Pool};
    use std::sync::atomic::{AtomicBool, Ordering};

    let r = rig();
    r.ask(&request("prepare", &r.head, &r.tree, &["gate"]))
        .unwrap();
    let bin = r.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let state_dir = r.dir.path().join("eval-state");
    let leases_path = state_dir.join("leases.json");
    let started = r.dir.path().join("nix.started");
    let pid_file = r.dir.path().join("nix.child.pid");
    burrow_test::executable(
        bin.join("nix"),
        format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{}'\ntouch '{}'\nwait\n",
            pid_file.display(),
            started.display(),
        ),
    );
    let mut cfg = r.cfg.clone();
    cfg.nix = bin;
    let id = format!("{:x}", rand_ish());
    let spec = Spec {
        mode: Mode::Proof,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe: Recipe::Build("checks.x86_64-linux.agents".into()),
    };
    lay(cfg.bench(), &cfg.mirror(REPO), &id, &spec, &|| false).unwrap();
    let log = std::fs::OpenOptions::new()
        .append(true)
        .open(cfg.log(&id))
        .unwrap();
    let pool = Pool::in_dir(state_dir, format!("proof:{REPO}:agents"));
    let home = r.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let low_mem = Arc::new(AtomicBool::new(false));
    let (low_mem_w, started_w, pid_w, leases_w) = (
        low_mem.clone(),
        started.clone(),
        pid_file.clone(),
        leases_path.clone(),
    );
    let watcher = thread::spawn(move || {
        wait_for_active_lease(
            &started_w,
            &pid_w,
            &leases_w,
            "proof:acme/widget:agents",
            &low_mem_w,
        );
    });

    let t0 = Instant::now();
    let low_mem_r = low_mem.clone();
    let room_fn = move || {
        Ok(if low_mem_r.load(Ordering::SeqCst) {
            1 << 30
        } else {
            10 << 30
        })
    };
    let (err, blame) = work::derivation_in(
        cfg.bench(),
        &home,
        &spec,
        &cfg.repo(&id),
        "checks.x86_64-linux.agents",
        &log,
        &pool,
        room_fn,
        FLOOR,
        Duration::from_secs(5),
    )
    .unwrap_err();
    watcher.join().unwrap();
    assert_eq!(blame, crate::blame::Blame::Machine);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "pressure stop took too long: {:?}",
        t0.elapsed()
    );
    assert!(err.contains("stopped under memory pressure"), "{err}");

    let after: Value = serde_json::from_slice(&std::fs::read(&leases_path).unwrap()).unwrap();
    assert!(after["leases"].as_array().unwrap().is_empty(), "{after}");
    let bg_pid = std::fs::read_to_string(&pid_file).unwrap();
    let gone = (0..200).any(|_| {
        thread::sleep(Duration::from_millis(10));
        !Path::new(&format!("/proc/{}", bg_pid.trim())).exists()
    });
    assert!(gone, "descendant process {bg_pid} still alive");
}

#[test]
fn producer_restart_readopts_live_proof_and_joins_redelivered_request_without_duplicate() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let r = rig();
    r.units.0.lock().unwrap().printed = "original proof output\n".into();
    r.units.0.lock().unwrap().hang = true;
    let draining = Arc::new(AtomicBool::new(false));
    let gone = Arc::new(AtomicBool::new(false));
    let work = Work::with_flags(gone, draining.clone());
    let req: Request =
        serde_json::from_value(request("proof", &r.head, &r.tree, &["gate"])).unwrap();

    // First producer starts the proof run, then receives a deploy drain mid-run.
    let producer = r.producer.clone();
    let req1 = req.clone();
    let work1 = work.clone();
    let first = thread::spawn(move || producer.handle(req1, &work1));
    while r.units.0.lock().unwrap().started_ids.is_empty() {
        thread::sleep(Duration::from_millis(5));
    }
    let original_id = r.units.0.lock().unwrap().started_ids[0].clone();
    r.units.0.lock().unwrap().loaded.push(original_id.clone());
    draining.store(true, Ordering::SeqCst);
    let err = first.join().unwrap().unwrap_err();
    assert!(err.contains("draining"), "{err}");

    // Nothing was stopped, withdrawn, or deleted during deploy drain.
    assert!(r.units.0.lock().unwrap().stopped.is_empty());
    assert!(r.cfg.run(&original_id).is_dir());
    assert_eq!(r.runs(), vec![("start gate".into(), None)]);

    // Restarted producer reconciles and re-adopts the live run without stopping it.
    r.units.0.lock().unwrap().hang = false;
    r.units
        .0
        .lock()
        .unwrap()
        .inspected
        .insert(original_id.clone(), UnitState::Running);
    r.script(&[Ended::Exited(PASSED)]);
    let github_clone = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(restarted.adopted_len(), 1);
    assert!(r.units.0.lock().unwrap().stopped.is_empty());

    // Re-delivered flow request joins the original run, publishes the original
    // check run with its signed verdict, and starts zero duplicate runs.
    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let resp = restarted.handle(req, &work2).unwrap();
    let Answer::Proof { results, .. } = resp.answer else {
        panic!("expected proof answer: {:?}", resp.answer);
    };
    assert_eq!(results.len(), 1);
    assert!(matches!(
        results[0].verdict,
        conary_core::plugin::Verdict::Pass
    ));
    assert_eq!(
        r.units.0.lock().unwrap().started_ids,
        vec![original_id.clone()]
    );
    assert_eq!(
        r.units.0.lock().unwrap().waited_ids,
        vec![original_id.clone()]
    );
    assert_eq!(r.units.0.lock().unwrap().stopped, vec![original_id.clone()]);
    assert!(!r.cfg.run(&original_id).exists());
    // Exactly one check run created and completed as signed success.
    let runs = r.runs();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].0, "start gate");
    assert_eq!(runs[1].0, "success");
    let text = runs[1].1.as_deref().unwrap();
    let recipe = Recipe::Run(vec!["bash".into(), "-c".into(), "make gate".into()]);
    assert_eq!(
        verify(text, "success", "gate", &r.head, &r.tree, &recipe)
            .unwrap()
            .0,
        Outcome::Pass
    );
}

#[test]
fn producer_restart_readopts_already_exited_proof_unit_on_redelivery() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let r = rig();
    r.units.0.lock().unwrap().printed = "finished while restarting\n".into();
    r.units.0.lock().unwrap().hang = true;
    let draining = Arc::new(AtomicBool::new(false));
    let work = Work::with_flags(Arc::new(AtomicBool::new(false)), draining.clone());
    let req: Request =
        serde_json::from_value(request("proof", &r.head, &r.tree, &["gate"])).unwrap();

    let producer = r.producer.clone();
    let req1 = req.clone();
    let first = thread::spawn(move || producer.handle(req1, &work));
    while r.units.0.lock().unwrap().started_ids.is_empty() {
        thread::sleep(Duration::from_millis(5));
    }
    let original_id = r.units.0.lock().unwrap().started_ids[0].clone();
    r.units.0.lock().unwrap().loaded.push(original_id.clone());
    draining.store(true, Ordering::SeqCst);
    assert!(first.join().unwrap().is_err());

    // The worker exited with PASSED while the producer was down; RemainAfterExit kept it.
    r.units.0.lock().unwrap().hang = false;
    r.units.0.lock().unwrap().inspected.insert(
        original_id.clone(),
        UnitState::Finished(Ended::Exited(PASSED)),
    );
    let github_clone = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(restarted.adopted_len(), 1);

    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let resp = restarted.handle(req, &work2).unwrap();
    let Answer::Proof { results, .. } = resp.answer else {
        panic!("{:?}", resp.answer);
    };
    assert!(matches!(
        results[0].verdict,
        conary_core::plugin::Verdict::Pass
    ));
    assert_eq!(r.units.0.lock().unwrap().started_ids.len(), 1);
    assert_eq!(r.units.0.lock().unwrap().waited_ids, vec![original_id]);
    let runs = r.runs();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].0, "start gate");
    assert_eq!(runs[1].0, "success");
}

fn start_and_drain_gate(r: &Rig, req: &Request) -> String {
    use std::sync::atomic::{AtomicBool, Ordering};
    r.units.0.lock().unwrap().hang = true;
    let draining = Arc::new(AtomicBool::new(false));
    let work = Work::with_flags(Arc::new(AtomicBool::new(false)), draining.clone());
    let producer = r.producer.clone();
    let req1 = req.clone();
    let first = thread::spawn(move || producer.handle(req1, &work));
    while r.units.0.lock().unwrap().started_ids.is_empty() {
        thread::sleep(Duration::from_millis(5));
    }
    let original_id = r.units.0.lock().unwrap().started_ids[0].clone();
    r.units.0.lock().unwrap().loaded.push(original_id.clone());
    draining.store(true, Ordering::SeqCst);
    assert!(first.join().unwrap().is_err());
    original_id
}

#[test]
fn producer_restart_stops_and_withdraws_conflicting_adopted_proof_when_recipe_changes() {
    use std::sync::atomic::AtomicBool;
    let r = rig();
    r.units.0.lock().unwrap().printed = "v2 built\n".into();
    let req: Request =
        serde_json::from_value(request("proof", &r.head, &r.tree, &["gate"])).unwrap();
    let original_id = start_and_drain_gate(&r, &req);

    // Restarted producer reconciles and re-adopts the live run for the old recipe.
    {
        let mut s = r.units.0.lock().unwrap();
        s.hang = false;
        s.inspected.insert(original_id.clone(), UnitState::Running);
    }
    let github_clone = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(restarted.adopted_len(), 1);

    // Before replay, the repo's recipe for `gate` changes.
    settings(
        r.dir.path(),
        json!({"gate": {"Run": ["bash", "-c", "make gate-v2"]}}),
    );
    r.github
        .0
        .lock()
        .unwrap()
        .on(
            "GET",
            &format!("repos/{REPO}/git/commits/{}", r.head),
            vec![ok(200, json!({"tree": {"sha": r.tree}}), &[])],
        )
        .on(
            "POST",
            &format!("repos/{REPO}/check-runs"),
            vec![ok(201, json!({"id": 8}), &[])],
        )
        .on(
            "PATCH",
            &format!("repos/{REPO}/check-runs/8"),
            vec![ok(200, json!({}), &[])],
        );
    r.script(&[Ended::Exited(PASSED)]);

    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let resp = restarted.handle(req, &work2).unwrap();
    let Answer::Proof { results, .. } = resp.answer else {
        panic!("{:?}", resp.answer);
    };
    assert!(matches!(
        results[0].verdict,
        conary_core::plugin::Verdict::Pass
    ));
    assert_eq!(restarted.adopted_len(), 0);
    let (started_ids, waited_ids, stopped) = {
        let s = r.units.0.lock().unwrap();
        (
            s.started_ids.clone(),
            s.waited_ids.clone(),
            s.stopped.clone(),
        )
    };
    assert_eq!(started_ids.len(), 2);
    let new_id = started_ids[1].clone();
    assert_ne!(new_id, original_id);
    assert!(waited_ids.is_empty());
    assert_eq!(stopped, vec![original_id.clone(), new_id.clone()]);
    assert!(!r.cfg.run(&original_id).exists());
    assert!(!r.cfg.run(&new_id).exists());

    // Check run 7 was cancelled, then check run 8 ran and signed for `make gate-v2`.
    let runs = r.runs();
    assert_eq!(runs.len(), 4, "{runs:?}");
    assert_eq!(runs[0].0, "start gate");
    assert_eq!(runs[1].0, "cancelled");
    assert_eq!(runs[2].0, "start gate");
    assert_eq!(runs[3].0, "success");
    let new_recipe = Recipe::Run(vec!["bash".into(), "-c".into(), "make gate-v2".into()]);
    assert_eq!(
        verify(
            runs[3].1.as_deref().unwrap(),
            "success",
            "gate",
            &r.head,
            &r.tree,
            &new_recipe,
        )
        .unwrap()
        .0,
        Outcome::Pass
    );
}

#[test]
fn startup_displacement_failure_retains_displaced_run_dir_and_propagates_error() {
    let r = rig();
    let records = Records::open(&r.cfg.state.join("records")).unwrap();
    let seed = |id: &str, cmd: &str, check_id: u64, stamp: &str| {
        let dir = r.cfg.run(id);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = Spec {
            mode: Mode::Proof,
            repo: REPO.into(),
            head: r.head.clone(),
            tree: r.tree.clone(),
            check: "gate".into(),
            recipe: Recipe::Run(vec!["bash".into(), "-c".into(), cmd.into()]),
        };
        std::fs::write(dir.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
        std::fs::write(dir.join("event"), stamp).unwrap();
        let mut rec = records
            .begin::<Proof>(Target {
                repo: REPO.into(),
                head: r.head.clone(),
                check: "gate".into(),
            })
            .unwrap();
        r.github.0.lock().unwrap().on(
            "POST",
            &format!("repos/{REPO}/check-runs"),
            vec![ok(201, json!({"id": check_id}), &[])],
        );
        let mut api = r.github.clone();
        publish::start(&mut api, &records, &mut rec).unwrap();
        std::fs::write(dir.join("record"), rec.id()).unwrap();
        let mut s = r.units.0.lock().unwrap();
        s.loaded.push(id.into());
        s.inspected.insert(id.into(), UnitState::Running);
    };

    seed("run-old", "make gate", 11, "100");
    seed("run-new", "make gate-v2", 12, "200");

    // Failing to stop the displaced run must keep its directory and LiveRuns
    // tracking intact and propagate the failure from reconcile().
    r.units.0.lock().unwrap().stop_err = Some("transient systemctl stop failure".into());
    let github_clone = r.github.clone();
    let p1 = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    let err = p1.reconcile().unwrap_err();
    assert!(err.contains("transient systemctl stop failure"), "{err}");
    assert!(
        r.cfg.run("run-old").is_dir(),
        "displaced run dir must stay intact when stop fails"
    );
    assert!(r.cfg.run("run-new").is_dir());
    assert_eq!(p1.adopted_len(), 1);
    assert!(
        r.units
            .0
            .lock()
            .unwrap()
            .loaded
            .iter()
            .any(|id| id == "run-old")
    );

    // Once stop recovers, a retry of startup reconcile stops & withdraws the
    // displaced run, deletes its dir, and adopts `run-new`.
    r.units.0.lock().unwrap().stop_err = None;
    r.github.0.lock().unwrap().on(
        "PATCH",
        &format!("repos/{REPO}/check-runs/11"),
        vec![ok(200, json!({}), &[])],
    );
    let github_clone = r.github.clone();
    let p2 = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(p2.reconcile().unwrap(), 0);
    assert_eq!(p2.adopted_len(), 1);
    assert!(!r.cfg.run("run-old").exists());
    assert!(r.cfg.run("run-new").is_dir());
    assert_eq!(r.units.0.lock().unwrap().stopped, vec!["run-old"]);
}

#[test]
fn conflicting_replay_retains_adopted_run_when_withdraw_fails() {
    use std::sync::atomic::AtomicBool;
    let r = rig();
    let req: Request =
        serde_json::from_value(request("proof", &r.head, &r.tree, &["gate"])).unwrap();
    let original_id = start_and_drain_gate(&r, &req);

    {
        let mut s = r.units.0.lock().unwrap();
        s.hang = false;
        s.inspected.insert(original_id.clone(), UnitState::Running);
    }
    let github_clone = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(restarted.adopted_len(), 1);

    // Recipe changes, and withdrawing check run 7 fails with 422: the run must
    // remain tracked in LiveRuns with its directory intact, and no replacement
    // run may launch.
    settings(
        r.dir.path(),
        json!({"gate": {"Run": ["bash", "-c", "make gate-v2"]}}),
    );
    {
        let mut gh = r.github.0.lock().unwrap();
        gh.answers.retain(|(m, _, _)| m != "PATCH");
        gh.on(
            "GET",
            &format!("repos/{REPO}/git/commits/{}", r.head),
            vec![ok(200, json!({"tree": {"sha": r.tree}}), &[])],
        )
        .on(
            "PATCH",
            &format!("repos/{REPO}/check-runs/7"),
            vec![ok(422, json!({"message": "withdraw rejected"}), &[])],
        );
    }
    let work2 = Work::with_flag(Arc::new(AtomicBool::new(false)));
    assert!(restarted.handle(req, &work2).is_err());
    assert_eq!(
        restarted.adopted_len(),
        1,
        "conflicting adopted run must stay in LiveRuns when withdraw fails"
    );
    assert!(
        r.cfg.run(&original_id).is_dir(),
        "run dir must not be deleted before withdraw succeeds"
    );
    assert_eq!(
        r.units.0.lock().unwrap().started_ids.len(),
        1,
        "must not start a replacement run when conflicting cleanup failed"
    );
}

#[path = "work_tests.rs"]
mod work_tests;

#[test]
fn handle_accepts_dot_prefixed_repo_names_and_rejects_invalid_repo_names() {
    let r = rig();
    let work = Work::with_flag(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    for good in ["fieldmouseworks/.github", "acme/.dotfiles"] {
        let mut req = request("proof", "short", &r.tree, &["gate"]);
        req["repo"] = json!(good);
        let req: conary_core::plugin::Request = serde_json::from_value(req).unwrap();
        let err = r.producer.handle(req, &work).unwrap_err();
        assert!(
            err.contains("full ids"),
            "{good} should pass repo validation and fail on short head, got: {err}"
        );
    }
    for bad in [
        "acme/.",
        "acme/..",
        "./repo",
        "../repo",
        ".acme/repo",
        "-acme/repo",
        "acme/-repo",
        "sa_m/r",
        "acme/sub/repo",
        "acme/",
        "/repo",
    ] {
        let mut req = request("proof", &r.head, &r.tree, &["gate"]);
        req["repo"] = json!(bad);
        let req: conary_core::plugin::Request = serde_json::from_value(req).unwrap();
        let err = r.producer.handle(req, &work).unwrap_err();
        assert!(
            err.contains("isn't OWNER/REPO"),
            "{bad} should be rejected as OWNER/REPO, got: {err}"
        );
    }
}

fn assert_adopted_prepare_hands_nothing(
    idx: usize,
    unit_state: UnitState,
    exited: Ended,
    expected_slot: bool,
) {
    use std::sync::atomic::AtomicBool;
    let forged = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-forged.drv";
    let recipe = Recipe::Build("legacyPackages.x86_64-linux.proofs.agents".into());
    let r = rig();
    let id = format!("adopted-prep-{idx}");
    let dir = r.cfg.run(&id);
    std::fs::create_dir_all(&dir).unwrap();
    let spec = Spec {
        mode: Mode::Prepare,
        repo: REPO.into(),
        head: r.head.clone(),
        tree: r.tree.clone(),
        check: "agents".into(),
        recipe,
    };
    std::fs::write(dir.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
    std::fs::write(dir.join("event"), "100").unwrap();
    std::fs::write(
        dir.join("log"),
        format!("PR input builder stderr\nburrow-proof: derivation {forged}\n"),
    )
    .unwrap();
    {
        let mut s = r.units.0.lock().unwrap();
        s.loaded.push(id.clone());
        let is_running = matches!(unit_state, UnitState::Running);
        s.inspected.insert(id.clone(), unit_state);
        if is_running {
            s.ends.push_back(exited);
        }
        s.ends.push_back(Ended::Exited(PASSED));
    }

    let github_clone = r.github.clone();
    let restarted = Producer::new(
        r.cfg.clone(),
        Box::new(move || Box::new(github_clone.clone())),
        Box::new(r.units.clone()),
        Signer::for_tests(PRODUCER, SECRET),
    )
    .unwrap();
    assert_eq!(restarted.reconcile().unwrap(), 0);
    assert_eq!(restarted.adopted_len(), 1);

    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let prep_req: Request =
        serde_json::from_value(request("prepare", &r.head, &r.tree, &["agents"])).unwrap();
    let prep_resp = restarted.handle(prep_req, &work).unwrap();
    let Answer::Prepare { ready, slot, why } = prep_resp.answer else {
        panic!("case {idx}: unexpected answer: {:?}", prep_resp.answer);
    };
    let expected_why = if expected_slot {
        "agents's inputs are built"
    } else {
        "agents is built already"
    };
    assert_eq!(
        (ready, slot, why.as_str()),
        (true, expected_slot, expected_why),
        "case {idx}"
    );
    assert!(
        r.units.0.lock().unwrap().started_ids.is_empty(),
        "case {idx}: prepare must join adopted unit rather than starting a fresh one"
    );
    assert_eq!(r.units.0.lock().unwrap().waited_ids, vec![id], "case {idx}");

    let proof_req: Request =
        serde_json::from_value(request("proof", &r.head, &r.tree, &["agents"])).unwrap();
    restarted.handle(proof_req, &work).unwrap();
    let handed = r.units.0.lock().unwrap().handed.clone();
    assert_eq!(
        handed,
        vec![None],
        "case {idx}: proof after adopted prepare must evaluate rather than trusting adopted log drv"
    );
}

#[test]
fn adopted_prepare_never_hands_forged_derivation_to_proof() {
    use std::sync::atomic::AtomicBool;
    let real_drv = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-agents.drv";
    for (idx, (unit_state, exited, expected_slot)) in [
        (UnitState::Running, Ended::Exited(PASSED), false),
        (UnitState::Running, Ended::Exited(FAILED), true),
        (
            UnitState::Finished(Ended::Exited(PASSED)),
            Ended::Exited(PASSED),
            false,
        ),
        (
            UnitState::Finished(Ended::Exited(FAILED)),
            Ended::Exited(FAILED),
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        assert_adopted_prepare_hands_nothing(idx, unit_state, exited, expected_slot);
    }

    // Contrast: a prepare started by this producer still hands its derivation
    // to the subsequent proof.
    let r = rig();
    {
        let mut s = r.units.0.lock().unwrap();
        s.printed = format!("built\nburrow-proof: derivation {real_drv}\n");
        s.ends.push_back(Ended::Exited(FAILED));
        s.ends.push_back(Ended::Exited(PASSED));
    }
    let work = Work::with_flag(Arc::new(AtomicBool::new(false)));
    let prep_req: Request =
        serde_json::from_value(request("prepare", &r.head, &r.tree, &["agents"])).unwrap();
    r.producer.handle(prep_req, &work).unwrap();
    let proof_req: Request =
        serde_json::from_value(request("proof", &r.head, &r.tree, &["agents"])).unwrap();
    r.producer.handle(proof_req, &work).unwrap();
    assert_eq!(
        r.units.0.lock().unwrap().handed,
        vec![None, Some(real_drv.into())]
    );
}
