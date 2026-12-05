use super::*;
use crate::reviewer::answer::{Answer, Finding, Severity};
use crate::reviewer::config::EngineConfig;
use crate::reviewer::post::{RECEIPT, STATE};
use crate::reviewer::worker::{EXIT_REFUSED_USAGE, LookError, Worker};
use burrow_github::Failed;
use burrow_github::fake::{Fake, ok};
use burrow_test::executable;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::net::{TcpListener, TcpStream};
use std::process::Command;

type PrepublishHook = (String, usize, Box<dyn FnOnce() + Send>);

#[derive(Default)]
struct MockGhState {
    pulls: BTreeMap<String, Value>,
    files: BTreeMap<String, Value>,
    pr_comments: BTreeMap<String, Value>,
    reviews: BTreeMap<String, Vec<Value>>,
    issue_comments: BTreeMap<String, Vec<Value>>,
    posts: Vec<(String, Value)>,
    next_id: u64,
    get_hits: BTreeMap<String, usize>,
    prepublish_hook: Option<PrepublishHook>,
}

impl MockGhState {
    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn handle(&mut self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        if method == "GET" {
            if let Some(v) = self.pulls.get(path) {
                return (200, v.clone());
            }
            if let Some(v) = self.files.get(path) {
                return (200, v.clone());
            }
            if let Some(v) = self.pr_comments.get(path) {
                return (200, v.clone());
            }
            if let Some(key) = path.strip_suffix("?per_page=100") {
                if let Some(v) = self.files.get(key) {
                    return (200, v.clone());
                }
                if let Some(v) = self.pr_comments.get(key) {
                    return (200, v.clone());
                }
                if let Some(list) = self.reviews.get(key) {
                    return (200, Value::Array(list.clone()));
                }
                if let Some(list) = self.issue_comments.get(key) {
                    return (200, Value::Array(list.clone()));
                }
                if key.ends_with("/reviews") || key.ends_with("/comments") {
                    return (200, json!([]));
                }
            }
            return (404, json!({"message": format!("unmocked GET {path}")}));
        }
        if method == "POST" {
            let payload = body.cloned().unwrap_or(Value::Null);
            let id = self.alloc_id();
            self.posts.push((path.to_owned(), payload.clone()));
            if path.ends_with("/reviews") {
                let mut rev = payload.clone();
                rev["id"] = json!(id);
                rev["user"] = json!({"id": 777});
                self.reviews.entry(path.to_owned()).or_default().push(rev);
                return (200, json!({"id": id}));
            }
            if path.ends_with("/comments") {
                let mut com = payload.clone();
                com["id"] = json!(id);
                com["user"] = json!({"id": 777});
                self.issue_comments
                    .entry(path.to_owned())
                    .or_default()
                    .push(com);
                return (201, json!({"id": id}));
            }
        }
        (
            400,
            json!({"message": format!("unsupported {method} {path}")}),
        )
    }
}

#[derive(Clone)]
struct SharedGh {
    state: Arc<Mutex<MockGhState>>,
    notify: Arc<Condvar>,
}

impl Api for SharedGh {
    fn request(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        accept: Option<&str>,
    ) -> Result<burrow_github::Response, Failed> {
        let (status, val, hook) = {
            let mut st = self.state.lock().unwrap();
            let hook = if method == "GET" {
                let hit = {
                    let c = st.get_hits.entry(path.to_owned()).or_insert(0);
                    *c += 1;
                    *c
                };
                if st
                    .prepublish_hook
                    .as_ref()
                    .is_some_and(|(p, n, _)| p == path && *n == hit)
                {
                    st.prepublish_hook.take().map(|(_, _, cb)| cb)
                } else {
                    None
                }
            } else {
                None
            };
            let res = st.handle(method, path, body);
            if method == "POST" {
                self.notify.notify_all();
            }
            (res.0, res.1, hook)
        };
        if let Some(cb) = hook {
            cb();
        }
        let mut f = Fake::default();
        f.on(method, path, vec![ok(status, val, &[])]);
        f.request(method, path, body, accept)
    }
}

#[derive(Clone)]
struct RecordedRun {
    spec: Spec,
    had_fix_diff: bool,
    abandoned: bool,
}

#[derive(Default)]
struct UnitsLog {
    loaded: Vec<String>,
    stopped: Vec<String>,
    runs: Vec<RecordedRun>,
    fail_unit: bool,
    wait_for_cancel: Option<Arc<AtomicBool>>,
}

#[derive(Clone)]
struct InProcessUnits {
    looks_dir: PathBuf,
    engines: BTreeMap<String, EngineConfig>,
    home: PathBuf,
    creds: BTreeMap<String, Vec<u8>>,
    log: Arc<Mutex<UnitsLog>>,
}

impl Units for InProcessUnits {
    fn run(&self, id: &str, work: &Work, until: Instant) -> Result<Ended, String> {
        assert!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "look id {id:?} must be non-empty ASCII hex"
        );
        assert!(
            "reviewer-".len() + id.len() <= 31,
            "dynamic username reviewer-{id} exceeds systemd's 31-character limit"
        );
        let dir = self.looks_dir.join(id);
        let spec_bytes = fs::read(dir.join(SPEC)).map_err(|e| format!("read spec: {e}"))?;
        let spec: Spec = serde_json::from_slice(&spec_bytes).map_err(|e| e.to_string())?;
        let had_fix_diff = dir
            .join(TREE)
            .join(crate::reviewer::brief::FIX_DIFF)
            .is_file();

        let waiter = self.log.lock().unwrap().wait_for_cancel.clone();
        if let Some(started) = waiter {
            started.store(true, Ordering::SeqCst);
            while !work.abandoned() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
            let abandoned = work.abandoned();
            self.log.lock().unwrap().runs.push(RecordedRun {
                spec,
                had_fix_diff,
                abandoned,
            });
            return Ok(if abandoned {
                Ended::Broke("abandoned".into())
            } else {
                Ended::Exited(0)
            });
        }

        let fail = self.log.lock().unwrap().fail_unit;
        self.log.lock().unwrap().runs.push(RecordedRun {
            spec: spec.clone(),
            had_fix_diff,
            abandoned: work.abandoned(),
        });
        if fail {
            return Ok(Ended::Exited(1));
        }

        let creds = self.creds.clone();
        let worker = Worker {
            engines: self.engines.clone(),
            dir,
            home: self.home.clone(),
            read_credential: Box::new(move |name| {
                creds
                    .get(name)
                    .cloned()
                    .ok_or_else(|| format!("missing test cred {name}"))
            }),
        };
        Ok(match worker.look() {
            Ok(()) => Ended::Exited(0),
            Err(LookError::UsageRefused(why)) => {
                eprintln!("test worker usage refused: {why}");
                Ended::Exited(EXIT_REFUSED_USAGE)
            }
            Err(LookError::Failed(why)) => {
                eprintln!("test worker failed: {why}");
                Ended::Exited(1)
            }
        })
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        self.log.lock().unwrap().stopped.push(id.to_owned());
        Ok(())
    }

    fn loaded(&self) -> Result<Vec<String>, String> {
        Ok(self.log.lock().unwrap().loaded.clone())
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn dummy_dial() -> Dial {
    Arc::new(|_host: &str| {
        let l = TcpListener::bind("127.0.0.1:0")?;
        let addr = l.local_addr()?;
        thread::spawn(move || {
            let _ = l.accept();
        });
        TcpStream::connect(addr)
    })
}

fn write_plugin_script(path: &Path, engine: &str, ans: &Answer) {
    let ans_json = serde_json::to_string(ans).unwrap();
    let resp = serde_json::to_string(&conary_core::plugin::Response {
        contract: conary_core::plugin::CONTRACT.into(),
        by: conary_core::plugin::Identity {
            engine: engine.into(),
            session: Some(format!("{engine}-sess")),
        },
        execution: Some(conary_core::plugin::Executed {
            model: Some(format!("{engine}-m1")),
            effort: Some("high".into()),
            context: conary_core::plugin::Context::Fresh,
        }),
        answer: conary_core::plugin::Answer::Job {
            summary: ans_json,
            next: conary_core::plugin::Next::Done,
        },
    })
    .unwrap();
    let body_file = path.with_extension("resp.json");
    fs::write(&body_file, resp).unwrap();
    executable(
        path,
        format!("#!/bin/sh\ncat >/dev/null\ncat {}\n", body_file.display()),
    );
}

struct Harness {
    _tmp: tempfile::TempDir,
    cfg: Config,
    gh_state: Arc<Mutex<MockGhState>>,
    notify: Arc<Condvar>,
    units_log: Arc<Mutex<UnitsLog>>,
    svc: Arc<Service>,
    work_dir: PathBuf,
    base_sha: String,
    head1_sha: String,
    origin_root: PathBuf,
}

fn init_repo_fixture(
    dir: &Path,
    origin_root: &Path,
    idx: usize,
    repo: &str,
    gh_state: &mut MockGhState,
) -> (PathBuf, String, String) {
    let origin = origin_root.join(format!("{repo}.git"));
    let w = dir.join(format!("work-{idx}"));
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(
        dir,
        &["clone", &origin.to_string_lossy(), &w.to_string_lossy()],
    );
    fs::write(w.join("AGENTS.md"), "## Code Review Rules\n- Flag bugs\n").unwrap();
    fs::write(w.join("lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
    git(&w, &["add", "-A"]);
    git(&w, &["commit", "-m", "base"]);
    let b = git(&w, &["rev-parse", "HEAD"]);
    git(&w, &["push", "origin", "HEAD:refs/heads/main"]);
    fs::write(w.join("lib.rs"), "pub fn f() -> u8 { 2 }\n").unwrap();
    git(&w, &["add", "lib.rs"]);
    git(&w, &["commit", "-m", "pr"]);
    let h = git(&w, &["rev-parse", "HEAD"]);
    git(&w, &["push", "origin", "HEAD:refs/pull/1/head"]);

    gh_state.pulls.insert(
        format!("repos/{repo}/pulls/1"),
        json!({
            "state": "open", "title": "Change lib.rs", "body": "Updates f()",
            "base": { "sha": b, "ref": "main" }, "head": { "sha": h }
        }),
    );
    gh_state.files.insert(
        format!("repos/{repo}/pulls/1/files"),
        json!([{"filename": "lib.rs", "patch": "@@ -1 +1 @@\n-pub fn f() -> u8 { 1 }\n+pub fn f() -> u8 { 2 }\n"}]),
    );
    let flow_repo = dir
        .join("flow")
        .join(format!("{}.json", repo.to_lowercase()));
    fs::create_dir_all(flow_repo.parent().unwrap()).unwrap();
    fs::write(
        flow_repo,
        json!({
            "trusted_authors": [{"login": "alice", "id": 200}],
            "settings": { "review_adapter": "conary", "review_authors": [{"login": "rev[bot]", "id": 777}], "flow_authors": [] }
        })
        .to_string(),
    )
    .unwrap();
    (w, b, h)
}

fn setup_test_settings(dir: &Path, repos: &[&str]) -> burrow_settings::Config {
    let settings = burrow_settings::Config {
        overlay: dir.join("overlay.json"),
        pipeline: dir.join("pipeline.json"),
        engines: vec!["antigravity".into(), "claude".into()],
        allowed: repos.iter().map(|s| (*s).to_owned()).collect(),
        ..Default::default()
    };
    settings
        .command(
            &["pipeline".into(), "start".into(), "review".into()],
            "test",
        )
        .unwrap();
    for eng in ["antigravity", "claude"] {
        settings
            .command(
                &[
                    "offer".into(),
                    eng.into(),
                    "models".into(),
                    format!("{eng}-m1"),
                ],
                "test",
            )
            .unwrap();
        settings
            .command(
                &["offer".into(), eng.into(), "efforts".into(), "high".into()],
                "test",
            )
            .unwrap();
        settings
            .command(
                &[
                    "model".into(),
                    "review".into(),
                    eng.into(),
                    format!("{eng}-m1"),
                    "high".into(),
                ],
                "test",
            )
            .unwrap();
    }
    settings
        .command(
            &["role".into(), "review".into(), "antigravity".into()],
            "test",
        )
        .unwrap();
    settings
}

fn setup_test_engines(dir: &Path) -> (BTreeMap<String, EngineConfig>, BTreeMap<String, Vec<u8>>) {
    let blocking_ans = Answer {
        findings: vec![Finding {
            path: "lib.rs".into(),
            line: Some(1),
            severity: Severity::P1,
            title: "Returns 2".into(),
            body: "Expected 3".into(),
            covers: "Return 3".into(),
        }],
        summary: "Found 1 P1 bug.".into(),
    };
    let clean_ans = Answer {
        findings: vec![],
        summary: "Clean after fix.".into(),
    };
    let ag_plugin = dir.join("ag-plugin.sh");
    let claude_plugin = dir.join("claude-plugin.sh");
    write_plugin_script(&ag_plugin, "antigravity", &blocking_ans);
    write_plugin_script(&claude_plugin, "claude", &clean_ans);

    let mut engines = BTreeMap::new();
    let mut creds = BTreeMap::new();
    for (name, path) in [("antigravity", ag_plugin), ("claude", claude_plugin)] {
        let cred_name = format!("reviewer-login-{name}");
        creds.insert(
            cred_name.clone(),
            format!("{name}-secret-token-0123456789").into_bytes(),
        );
        engines.insert(
            name.to_owned(),
            EngineConfig {
                plugin: path,
                unit: format!("autoland-reviewer-look-{name}"),
                credential: cred_name,
                credential_env: "TEST_LOGIN".into(),
                hosts: vec!["api.example.com".into()],
            },
        );
    }
    (engines, creds)
}

fn setup_harness(repos: &[&str], lead: &[&str], pipeline_repos: &[&str], uid: u32) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let origin_root = dir.join("github");
    let work_dir = dir.join("work");
    let mut first_base = String::new();
    let mut first_head = String::new();
    let mut gh_state_init = MockGhState {
        next_id: 100,
        ..Default::default()
    };

    for (idx, repo) in repos.iter().enumerate() {
        let (w, b, h) = init_repo_fixture(dir, &origin_root, idx, repo, &mut gh_state_init);
        if idx == 0 {
            first_base = b;
            first_head = h;
            fs::rename(&w, &work_dir).unwrap();
        }
    }

    let settings = setup_test_settings(dir, repos);
    let (engines, creds) = setup_test_engines(dir);
    let state = dir.join("state");
    let cfg = Config {
        socket: dir.join("rev.sock"),
        controller: "flow".into(),
        pipeline: dir.join("pipeline.json"),
        settings,
        flow: dir.join("flow"),
        role: "review".into(),
        owner: "Sam".into(),
        account_id: 777,
        repos: repos.iter().map(|s| (*s).to_owned()).collect(),
        lead_repos: lead.iter().map(|s| (*s).to_owned()).collect(),
        pipeline_repos: pipeline_repos.iter().map(|s| (*s).to_owned()).collect(),
        gh: PathBuf::from("gh"),
        git: PathBuf::from("git"),
        github: format!("file://{}", origin_root.display()),
        state: state.clone(),
        systemctl: PathBuf::from("systemctl"),
        timeout: 60,
        parallel: 1,
        skip_paths: vec![],
        engines: engines.clone(),
        meters: Some(dir.join("meters")),
        usage_holds: Some(dir.join("usage-holds")),
    };

    let gh_state = Arc::new(Mutex::new(gh_state_init));
    let notify = Arc::new(Condvar::new());
    let shared_gh = SharedGh {
        state: gh_state.clone(),
        notify: notify.clone(),
    };
    let api: ApiFactory = Arc::new(move || Box::new(shared_gh.clone()));
    let home = dir.join("worker-home");
    fs::create_dir_all(&home).unwrap();
    let units_log = Arc::new(Mutex::new(UnitsLog::default()));
    let mut units: BTreeMap<String, Box<dyn Units>> = BTreeMap::new();
    for name in ["antigravity", "claude"] {
        units.insert(
            name.into(),
            Box::new(InProcessUnits {
                looks_dir: state.join("looks"),
                engines: engines.clone(),
                home: home.clone(),
                creds: creds.clone(),
                log: units_log.clone(),
            }),
        );
    }
    let svc = Arc::new(
        Service::with_controller(cfg.clone(), api, units, dummy_dial(), Controller(uid)).unwrap(),
    );
    Harness {
        _tmp: tmp,
        cfg,
        gh_state,
        notify,
        units_log,
        svc,
        work_dir,
        base_sha: first_base,
        head1_sha: first_head,
        origin_root,
    }
}

fn wait_posts(h: &Harness, want: usize) {
    let mut st = h.gh_state.lock().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while st.posts.len() < want {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timed out waiting for {want} posts (got {})",
            st.posts.len()
        );
        let (next, _) = h.notify.wait_timeout(st, left).unwrap();
        st = next;
    }
}

fn push_fix_and_mock_threads(h: &Harness) -> String {
    fs::write(h.work_dir.join("lib.rs"), "pub fn f() -> u8 { 3 }\n").unwrap();
    git(&h.work_dir, &["add", "lib.rs"]);
    git(&h.work_dir, &["commit", "-m", "fix return value"]);
    let head2_sha = git(&h.work_dir, &["rev-parse", "HEAD"]);
    git(&h.work_dir, &["push", "origin", "HEAD:refs/pull/1/head"]);
    git(
        &h.work_dir,
        &[
            "push",
            "origin",
            &format!("{}:refs/heads/keep-c1", h.head1_sha),
        ],
    );

    let mut st = h.gh_state.lock().unwrap();
    st.pulls.insert(
        "repos/acme/widget/pulls/1".into(),
        json!({
            "state": "open", "title": "Change lib.rs", "body": "Updates f()",
            "base": { "sha": h.base_sha, "ref": "main" }, "head": { "sha": head2_sha }
        }),
    );
    st.pr_comments.insert(
        "repos/acme/widget/pulls/1/comments".into(),
        json!([
            { "id": 10, "user": {"id": 777}, "path": "lib.rs", "line": 1, "body": "[P1] Returns 2" },
            { "id": 11, "in_reply_to_id": 10, "user": {"id": 200}, "body": "TRUSTED_ALICE_REPLY" },
            { "id": 12, "in_reply_to_id": 10, "user": {"id": 999}, "body": "UNTRUSTED_OUTSIDER_REPLY" }
        ]),
    );
    head2_sha
}

#[test]
fn service_runs_pass1_then_live_role_switch_to_pass2_and_same_commit() {
    let h = setup_harness(
        &["acme/widget"],
        &[],
        &[],
        rustix::process::getuid().as_raw(),
    );
    let workers = h.svc.spawn_workers();

    let r1 = h.svc.enqueue(AskRequest {
        repo: "acme/widget".into(),
        pr: 1,
        head: h.head1_sha.clone(),
        round: 1,
        since: None,
    });
    assert!(r1.accepted, "{}", r1.message);
    wait_posts(&h, 2);

    {
        let st = h.gh_state.lock().unwrap();
        assert_eq!(st.posts[0].0, "repos/acme/widget/pulls/1/reviews");
        let body = st.posts[1].1["body"].as_str().unwrap();
        assert!(body.contains(STATE) && body.contains(r#""has_any_findings":true"#));
    }

    h.cfg
        .settings
        .command(&["role".into(), "review".into(), "claude".into()], "test")
        .unwrap();
    let head2_sha = push_fix_and_mock_threads(&h);

    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: head2_sha.clone(),
                round: 2,
                since: Some(h.head1_sha.clone()),
            })
            .accepted
    );
    wait_posts(&h, 3);

    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: head2_sha.clone(),
                round: 3,
                since: Some(head2_sha),
            })
            .accepted
    );
    wait_posts(&h, 4);

    h.svc.stop();
    for w in workers {
        w.join().unwrap();
    }

    let runs = &h.units_log.lock().unwrap().runs;
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].spec.engine, "antigravity");
    assert!(!runs[0].had_fix_diff);
    assert_eq!(runs[1].spec.engine, "claude");
    assert!(runs[1].had_fix_diff);
    assert!(runs[1].spec.prompt.contains("fix.diff"));
    assert!(runs[1].spec.prompt.contains("TRUSTED_ALICE_REPLY"));
    assert!(!runs[1].spec.prompt.contains("UNTRUSTED_OUTSIDER_REPLY"));
    assert_eq!(runs[2].spec.engine, "claude");
    assert!(!runs[2].had_fix_diff);
    assert!(runs[2].spec.prompt.contains("at the same commit"));
    let _ = h.origin_root;
}

#[test]
fn service_enforces_controller_peercred_and_pipeline_gate() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid + 1);

    let listener = bind_socket(&h.cfg.socket).unwrap();
    let svc_clone = Arc::clone(&h.svc);
    let sock_path = h.cfg.socket.clone();
    let j = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        svc_clone.handle_connection(stream);
    });

    let reply = ask_client(
        &sock_path,
        &AskRequest {
            repo: "acme/widget".into(),
            pr: 1,
            head: h.head1_sha.clone(),
            round: 1,
            since: None,
        },
        Duration::from_secs(5),
    )
    .unwrap();
    j.join().unwrap();
    assert!(!reply.accepted);
    assert!(reply.message.contains("controller"));

    // Right UID, but pipeline lowered below review -> rejected.
    let h2 = setup_harness(&["acme/widget"], &[], &[], uid);
    h2.cfg
        .settings
        .command(
            &["pipeline".into(), "start".into(), "proofs".into()],
            "test",
        )
        .unwrap();
    let refused = h2.svc.enqueue(AskRequest {
        repo: "acme/widget".into(),
        pr: 1,
        head: h2.head1_sha.clone(),
        round: 1,
        since: None,
    });
    assert!(!refused.accepted);
    assert!(refused.message.contains("review"));

    // Restore review layer, then pause repo -> per-repo pause is enforced at Layer::Review.
    h2.cfg
        .settings
        .command(
            &["pipeline".into(), "start".into(), "review".into()],
            "test",
        )
        .unwrap();
    h2.cfg
        .settings
        .command(&["pause".into(), "acme/widget".into()], "test")
        .unwrap();
    let paused = h2.svc.enqueue(AskRequest {
        repo: "acme/widget".into(),
        pr: 1,
        head: h2.head1_sha.clone(),
        round: 1,
        since: None,
    });
    assert!(!paused.accepted);
    assert!(paused.message.contains("paused"));
}

#[test]
fn service_orders_by_priority_and_cancels_superseded_running_look() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(
        &["acme/normal", "acme/pipe", "acme/lead"],
        &["acme/lead"],
        &["acme/pipe"],
        uid,
    );

    // Enqueue reverse priority while workers are not yet started -> verify scheduling order.
    for repo in ["acme/normal", "acme/pipe", "acme/lead"] {
        let h_sha = {
            let st = h.gh_state.lock().unwrap();
            st.pulls[&format!("repos/{repo}/pulls/1")]["head"]["sha"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(
            h.svc
                .enqueue(AskRequest {
                    repo: repo.into(),
                    pr: 1,
                    head: h_sha,
                    round: 1,
                    since: None,
                })
                .accepted
        );
    }

    let workers = h.svc.spawn_workers();
    wait_posts(&h, 6);
    h.svc.stop();
    for w in workers {
        w.join().unwrap();
    }

    let ran_repos: Vec<String> = h
        .units_log
        .lock()
        .unwrap()
        .runs
        .iter()
        .map(|r| r.spec.repo.clone())
        .collect();
    assert_eq!(ran_repos, vec!["acme/lead", "acme/pipe", "acme/normal"]);

    // Verify supersede cancels active running look cleanly and rejects duplicates.
    let h2 = setup_harness(&["acme/widget"], &[], &[], uid);
    let started = Arc::new(AtomicBool::new(false));
    h2.units_log.lock().unwrap().wait_for_cancel = Some(started.clone());
    let w2 = h2.svc.spawn_workers();

    assert!(
        h2.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h2.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    let dup = h2.svc.enqueue(AskRequest {
        repo: "acme/widget".into(),
        pr: 1,
        head: h2.head1_sha.clone(),
        round: 1,
        since: None,
    });
    assert!(dup.accepted);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }

    // Newer head supersedes running look -> sets cancel/abandoned flag immediately.
    let newer = "cccccccccccccccccccccccccccccccccccccccc".to_string();
    assert!(
        h2.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: newer,
                round: 1,
                since: None,
            })
            .accepted
    );

    h2.svc.stop();
    for w in w2 {
        w.join().unwrap();
    }
    let runs2 = &h2.units_log.lock().unwrap().runs;
    assert!(runs2[0].abandoned);
    assert!(h2.gh_state.lock().unwrap().posts.is_empty());
}

#[test]
fn service_fails_closed_when_unit_exits_nonzero() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);
    h.units_log.lock().unwrap().fail_unit = true;
    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let empty = h.svc.queue.lock().unwrap().running.is_empty()
            && h.svc.queue.lock().unwrap().pending.is_empty();
        let queue_files = fs::read_dir(h.cfg.state.join("queue")).unwrap().count();
        if empty && queue_files == 0 {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
}

#[test]
fn service_reconciles_stray_units_posting_and_queue_after_restart() {
    let uid = rustix::process::getuid().as_raw();
    let h2 = setup_harness(&["acme/widget"], &[], &[], uid);
    h2.units_log.lock().unwrap().loaded.push("stray01".into());
    fs::create_dir_all(h2.cfg.look("straydir")).unwrap();
    fs::write(h2.cfg.look("straydir").join("junk"), b"x").unwrap();

    let pending = PendingPost {
        id: "rec01".into(),
        queue_id: None,
        repo: "acme/widget".into(),
        pr: 1,
        head: h2.head1_sha.clone(),
        base_sha: h2.base_sha.clone(),
        base_ref: "main".into(),
        account_id: 777,
        plan: post::plan(
            &h2.head1_sha,
            &Answer {
                findings: vec![],
                summary: "Recovered clean".into(),
            },
            &[crate::reviewer::files::File {
                name: "lib.rs".into(),
                right: BTreeSet::from([1]),
                left: BTreeSet::new(),
            }],
        )
        .unwrap(),
        before_review_id: 0,
        before_comment_id: 0,
    };
    let pending_file = pending.write(&h2.cfg.state.join("posting")).unwrap();

    let q_old = QueuedAsk {
        id: "0001".into(),
        repo: "acme/widget".into(),
        pr: 2,
        head: h2.head1_sha.clone(),
        round: 1,
        since: None,
        priority: 2,
        enqueued_ns: 10,
    };
    let q_new = QueuedAsk {
        id: "0002".into(),
        enqueued_ns: 20,
        ..q_old.clone()
    };
    write_private(
        h2.cfg.state.join("queue/0001.json"),
        serde_json::to_vec(&q_old).unwrap(),
    )
    .unwrap();
    write_private(
        h2.cfg.state.join("queue/0002.json"),
        serde_json::to_vec(&q_new).unwrap(),
    )
    .unwrap();

    h2.svc.reconcile().unwrap();
    assert!(
        h2.units_log
            .lock()
            .unwrap()
            .stopped
            .contains(&"stray01".to_string())
    );
    assert!(!h2.cfg.look("straydir").exists());
    assert!(!pending_file.exists());
    assert_eq!(h2.gh_state.lock().unwrap().posts.len(), 1);
    let body = h2.gh_state.lock().unwrap().posts[0].1["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(body.contains(RECEIPT) || body.contains(STATE));
    assert!(!h2.cfg.state.join("queue/0001.json").exists());
    assert!(h2.cfg.state.join("queue/0002.json").exists());
    assert_eq!(h2.svc.queue.lock().unwrap().pending.len(), 1);
    assert_eq!(h2.svc.queue.lock().unwrap().pending[0].id, "0002");
}

fn clean_pending_with_queue(
    head: &str,
    base_sha: &str,
    queue_id: &str,
) -> (PendingPost, QueuedAsk) {
    let pending = PendingPost {
        id: "rec01".into(),
        queue_id: Some(queue_id.into()),
        repo: "acme/widget".into(),
        pr: 1,
        head: head.into(),
        base_sha: base_sha.into(),
        base_ref: "main".into(),
        account_id: 777,
        plan: post::plan(
            head,
            &Answer {
                findings: vec![],
                summary: "Recovered clean".into(),
            },
            &[crate::reviewer::files::File {
                name: "lib.rs".into(),
                right: BTreeSet::from([1]),
                left: BTreeSet::new(),
            }],
        )
        .unwrap(),
        before_review_id: 0,
        before_comment_id: 0,
    };
    let queued = QueuedAsk {
        id: queue_id.into(),
        repo: "acme/widget".into(),
        pr: 1,
        head: head.into(),
        round: 1,
        since: None,
        priority: 2,
        enqueued_ns: 20,
    };
    (pending, queued)
}

#[test]
fn service_reconciles_linked_pending_post_and_queue_file_without_rerunning() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);
    let (pending, q) = clean_pending_with_queue(&h.head1_sha, &h.base_sha, "0002");
    let pending_file = pending.write(&h.cfg.state.join("posting")).unwrap();
    let q_file = h.cfg.state.join("queue/0002.json");
    write_private(&q_file, serde_json::to_vec(&q).unwrap()).unwrap();

    h.svc.reconcile().unwrap();
    assert!(!pending_file.exists());
    assert!(!q_file.exists());
    assert_eq!(h.gh_state.lock().unwrap().posts.len(), 1);
    assert!(h.svc.queue.lock().unwrap().pending.is_empty());
}

#[test]
fn service_retains_queued_work_while_paused_and_resumes_on_unpause() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    h.cfg
        .settings
        .command(&["pause".into(), "acme/widget".into()], "test")
        .unwrap();

    let w = h.svc.spawn_workers();
    thread::sleep(Duration::from_millis(250));
    assert_eq!(fs::read_dir(h.cfg.state.join("queue")).unwrap().count(), 1);
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert!(h.units_log.lock().unwrap().runs.is_empty());

    h.cfg
        .settings
        .command(&["allow".into(), "acme/widget".into()], "test")
        .unwrap();
    wait_posts(&h, 2);
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert_eq!(fs::read_dir(h.cfg.state.join("queue")).unwrap().count(), 0);
}

#[test]
fn service_cancels_in_flight_look_on_pause_retains_queue_and_resumes() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);
    let started = Arc::new(AtomicBool::new(false));
    h.units_log.lock().unwrap().wait_for_cancel = Some(started.clone());
    let w = h.svc.spawn_workers();

    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }

    h.cfg
        .settings
        .command(&["pause".into(), "acme/widget".into()], "test")
        .unwrap();
    while h.units_log.lock().unwrap().runs.is_empty()
        || !h.svc.queue.lock().unwrap().running.is_empty()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }

    assert!(h.units_log.lock().unwrap().runs[0].abandoned);
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(fs::read_dir(h.cfg.state.join("queue")).unwrap().count(), 1);

    h.units_log.lock().unwrap().wait_for_cancel = None;
    h.cfg
        .settings
        .command(&["allow".into(), "acme/widget".into()], "test")
        .unwrap();
    wait_posts(&h, 2);
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert_eq!(fs::read_dir(h.cfg.state.join("queue")).unwrap().count(), 0);
}

#[test]
fn service_reconcile_defers_pending_post_while_paused_until_unpaused() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);
    let (pending, q) = clean_pending_with_queue(&h.head1_sha, &h.base_sha, "0002");
    let pending_file = pending.write(&h.cfg.state.join("posting")).unwrap();
    let q_file = h.cfg.state.join("queue/0002.json");
    write_private(&q_file, serde_json::to_vec(&q).unwrap()).unwrap();

    h.cfg
        .settings
        .command(&["pause".into(), "acme/widget".into()], "test")
        .unwrap();
    h.svc.reconcile().unwrap();
    assert!(pending_file.exists());
    assert!(q_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert!(h.svc.queue.lock().unwrap().pending.is_empty());

    let w = h.svc.spawn_workers();
    thread::sleep(Duration::from_millis(250));
    assert!(pending_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());

    h.cfg
        .settings
        .command(&["allow".into(), "acme/widget".into()], "test")
        .unwrap();
    wait_posts(&h, 1);
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert!(!pending_file.exists());
    assert!(!q_file.exists());
    assert!(h.units_log.lock().unwrap().runs.is_empty());
}

fn sample_pull(h: &Harness) -> github::Pull {
    github::Pull {
        base_sha: h.base_sha.clone(),
        base_ref: "main".into(),
        head_sha: h.head1_sha.clone(),
        title: "PR".into(),
        body: String::new(),
        open: true,
    }
}

#[test]
fn service_skips_publish_when_superseded_during_prepublish_checks() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    // 1. Direct pre-publish check with cancel=true skips posting and writes no PendingPost.
    let cancel = AtomicBool::new(true);
    let ask = QueuedAsk {
        id: "q01".into(),
        repo: "acme/widget".into(),
        pr: 1,
        head: h.head1_sha.clone(),
        round: 1,
        since: None,
        priority: 2,
        enqueued_ns: 1,
    };
    let pull = sample_pull(&h);
    let outcome = h
        .svc
        .publish_look(
            &ask,
            &pull,
            "look01".into(),
            Answer {
                findings: vec![],
                summary: "Should not post".into(),
            },
            &[crate::reviewer::files::File {
                name: "lib.rs".into(),
                right: BTreeSet::from([1]),
                left: BTreeSet::new(),
            }],
            &cancel,
        )
        .unwrap();
    assert!(matches!(outcome, PublishOutcome::Done));
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        0
    );

    // 2. Race window: round 2 supersedes round 1 on the SAME head while round 1
    //    is inside publish_look reading latest_ids -> stale round 1 skips publish
    //    and only round 2 posts.
    let svc_hook = Arc::clone(&h.svc);
    let head = h.head1_sha.clone();
    let settings_hook = h.cfg.settings.clone();
    h.gh_state.lock().unwrap().prepublish_hook = Some((
        "repos/acme/widget/pulls/1/reviews?per_page=100".into(),
        1,
        Box::new(move || {
            settings_hook
                .command(&["role".into(), "review".into(), "claude".into()], "test")
                .unwrap();
            assert!(
                svc_hook
                    .enqueue(AskRequest {
                        repo: "acme/widget".into(),
                        pr: 1,
                        head: head.clone(),
                        round: 2,
                        since: Some(head),
                    })
                    .accepted
            );
        }),
    ));

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    wait_posts(&h, 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.svc.queue.lock().unwrap().running.is_empty()
        || !h.svc.queue.lock().unwrap().pending.is_empty()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }

    let st = h.gh_state.lock().unwrap();
    assert_eq!(st.posts.len(), 1);
    assert!(st.posts[0].0.ends_with("/comments"));
    assert!(
        st.posts[0].1["body"]
            .as_str()
            .unwrap()
            .contains("Clean after fix.")
    );
}

#[test]
fn service_withdraws_when_superseded_during_publish_pending_preflight() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    let svc_hook = Arc::clone(&h.svc);
    let head = h.head1_sha.clone();
    let settings_hook = h.cfg.settings.clone();
    h.gh_state.lock().unwrap().prepublish_hook = Some((
        "repos/acme/widget/pulls/1".into(),
        3,
        Box::new(move || {
            settings_hook
                .command(&["role".into(), "review".into(), "claude".into()], "test")
                .unwrap();
            assert!(
                svc_hook
                    .enqueue(AskRequest {
                        repo: "acme/widget".into(),
                        pr: 1,
                        head: head.clone(),
                        round: 2,
                        since: Some(head),
                    })
                    .accepted
            );
        }),
    ));

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    wait_posts(&h, 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.svc.queue.lock().unwrap().running.is_empty()
        || !h.svc.queue.lock().unwrap().pending.is_empty()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }

    let st = h.gh_state.lock().unwrap();
    assert_eq!(st.posts.len(), 1);
    assert!(st.posts[0].0.ends_with("/comments"));
    assert!(
        st.posts[0].1["body"]
            .as_str()
            .unwrap()
            .contains("Clean after fix.")
    );
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        0
    );
}

#[test]
fn service_defers_when_paused_during_publish_pending_preflight() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    let settings_hook = h.cfg.settings.clone();
    h.gh_state.lock().unwrap().prepublish_hook = Some((
        "repos/acme/widget/pulls/1".into(),
        3,
        Box::new(move || {
            settings_hook
                .command(&["pause".into(), "acme/widget".into()], "test")
                .unwrap();
        }),
    ));

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.svc.has_deferred_posts.load(Ordering::SeqCst)
        || !h.svc.queue.lock().unwrap().running.is_empty()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        1
    );

    h.cfg
        .settings
        .command(&["allow".into(), "acme/widget".into()], "test")
        .unwrap();
    wait_posts(&h, 2);
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        0
    );
    assert_eq!(h.units_log.lock().unwrap().runs.len(), 1);
}

fn write_plugin_script_with(
    path: &Path,
    engine: &str,
    model: Option<&str>,
    effort: Option<&str>,
    ans: &Answer,
) {
    let ans_json = serde_json::to_string(ans).unwrap();
    let resp = serde_json::to_string(&conary_core::plugin::Response {
        contract: conary_core::plugin::CONTRACT.into(),
        by: conary_core::plugin::Identity {
            engine: engine.into(),
            session: Some(format!("{engine}-sess")),
        },
        execution: Some(conary_core::plugin::Executed {
            model: model.map(str::to_owned),
            effort: effort.map(str::to_owned),
            context: conary_core::plugin::Context::Fresh,
        }),
        answer: conary_core::plugin::Answer::Job {
            summary: ans_json,
            next: conary_core::plugin::Next::Done,
        },
    })
    .unwrap();
    let body_file = path.with_extension("custom.resp.json");
    fs::write(&body_file, resp).unwrap();
    executable(
        path,
        format!("#!/bin/sh\ncat >/dev/null\ncat {}\n", body_file.display()),
    );
}

#[test]
fn service_allows_engine_default_model_null() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    h.cfg
        .settings
        .command(&["role".into(), "review".into(), "claude".into()], "test")
        .unwrap();
    h.cfg
        .settings
        .command(
            &[
                "model".into(),
                "review".into(),
                "claude".into(),
                "-".into(),
                "-".into(),
            ],
            "test",
        )
        .unwrap();
    h.cfg
        .settings
        .command(&["offer".into(), "claude".into(), "models".into()], "test")
        .unwrap();
    h.cfg
        .settings
        .command(&["offer".into(), "claude".into(), "efforts".into()], "test")
        .unwrap();

    // Case 1: plugin reports Executed { model: None, effort: None }.
    write_plugin_script_with(
        &h.cfg.engines["claude"].plugin,
        "claude",
        None,
        None,
        &Answer {
            findings: vec![],
            summary: "Default None OK.".into(),
        },
    );

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    wait_posts(&h, 1);

    // Case 2: plugin reports Executed { model: Some("engine-default-v1"), effort: None }.
    write_plugin_script_with(
        &h.cfg.engines["claude"].plugin,
        "claude",
        Some("engine-default-v1"),
        None,
        &Answer {
            findings: vec![],
            summary: "Default Reported OK.".into(),
        },
    );
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 2,
                since: Some(h.head1_sha.clone()),
            })
            .accepted
    );
    wait_posts(&h, 2);

    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }

    let runs = h.units_log.lock().unwrap().runs.clone();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].spec.engine, "claude");
    assert_eq!(runs[0].spec.model, None);
    assert_eq!(runs[1].spec.engine, "claude");
    assert_eq!(runs[1].spec.model, None);
}

fn write_fresh_meter(meters: &Path, engine: &str, used: f64) {
    use burrow_usage_reset::meter::{Snapshot, Window};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    Snapshot {
        windows: BTreeMap::from([(
            "five_hour".into(),
            Window {
                used,
                resets_at: now + 3600.0,
            },
        )]),
        credits: false,
        read_at: now - 5.0,
        requested_at: Some(now - 10.0),
    }
    .record(meters, engine)
    .unwrap();
}

#[test]
fn service_honors_over_route_fallback_on_meter_hold_and_usage_refusal() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    h.cfg
        .settings
        .command(
            &[
                "role".into(),
                "review".into(),
                "antigravity".into(),
                "over".into(),
                "95".into(),
                "claude".into(),
            ],
            "test",
        )
        .unwrap();

    let meters = h.cfg.meters.as_ref().unwrap();
    let holds = h.cfg.usage_holds.as_ref().unwrap();
    fs::create_dir_all(meters).unwrap();
    fs::create_dir_all(holds).unwrap();

    let ask_round = |round: u64, since: Option<&str>| {
        assert!(
            h.svc
                .enqueue(AskRequest {
                    repo: "acme/widget".into(),
                    pr: 1,
                    head: h.head1_sha.clone(),
                    round,
                    since: since.map(str::to_owned),
                })
                .accepted
        );
        wait_posts(&h, round as usize);
    };

    // 1. Proactive failover via meters: antigravity at 96%, claude at 20% -> runs claude.
    write_fresh_meter(meters, "antigravity", 96.0);
    write_fresh_meter(meters, "claude", 20.0);
    let w = h.svc.spawn_workers();
    ask_round(1, None);

    // 2. Proactive failover via .usage-holds.json holding antigravity -> runs claude.
    let _ = fs::remove_file(meters.join("antigravity.json"));
    write_fresh_meter(meters, "claude", 20.0);
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    fs::write(
        holds.join(".usage-holds.json"),
        json!({
            "version": 2,
            "holds": {
                "antigravity": {
                    "owner": false,
                    "until": now_s + 3600,
                    "said": "quota exhausted",
                    "job": "j1",
                    "at": now_s - 20
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    ask_round(2, Some(&h.head1_sha));

    // 3. Reactive failover: clear external holds and meters, antigravity exits 2 -> moves tree to claude.
    let _ = fs::remove_file(holds.join(".usage-holds.json"));
    let _ = fs::remove_file(meters.join("claude.json"));
    executable(
        &h.cfg.engines["antigravity"].plugin,
        "#!/bin/sh\ncat >/dev/null\nexit 2\n",
    );
    ask_round(3, Some(&h.head1_sha));

    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }

    let runs = h.units_log.lock().unwrap().runs.clone();
    let seq: Vec<&str> = runs.iter().map(|r| r.spec.engine.as_str()).collect();
    assert_eq!(seq, vec!["claude", "claude", "antigravity", "claude"]);
    assert_eq!(h.gh_state.lock().unwrap().posts.len(), 3);
}

#[test]
fn service_recovery_sweep_skips_active_look_pending_post() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    let posting_dir = h.cfg.state.join("posting");
    let svc_hook = Arc::clone(&h.svc);
    let head = h.head1_sha.clone();
    let base_sha = h.base_sha.clone();
    h.gh_state.lock().unwrap().prepublish_hook = Some((
        "repos/acme/widget/pulls/1".into(),
        3,
        Box::new(move || {
            let entries: Vec<PathBuf> = fs::read_dir(&posting_dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1);
            let active_path = entries[0].clone();

            let stale = PendingPost {
                id: "stale-look".into(),
                queue_id: Some("stale-ask-id".into()),
                repo: "acme/widget".into(),
                pr: 1,
                head: head.clone(),
                base_sha: base_sha.clone(),
                base_ref: "main".into(),
                account_id: 777,
                plan: post::plan(
                    &head,
                    &Answer {
                        findings: vec![],
                        summary: "Stale".into(),
                    },
                    &[],
                )
                .unwrap(),
                before_review_id: 0,
                before_comment_id: 0,
            };
            let stale_path = stale.write(&posting_dir).unwrap();
            svc_hook.settle_pending_posts().unwrap();

            assert!(active_path.is_file());
            assert!(!stale_path.exists());
            assert!(svc_hook.has_deferred_posts.load(Ordering::SeqCst));
        }),
    ));

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    wait_posts(&h, 2);

    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        0
    );
}

#[test]
fn look_unit_ids_fit_systemd_dynamic_user_limit() {
    let ids: BTreeSet<String> = (0..16).map(|_| run_id()).collect();
    assert_eq!(ids.len(), 16);
    for id in ids {
        assert_eq!(id.len(), 20);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "look id {id:?} must be lowercase ASCII hex"
        );
        assert!(
            "reviewer-".len() + id.len() <= 31,
            "dynamic username reviewer-{id} exceeds systemd's 31-character limit"
        );
    }
}

#[test]
fn service_reconcile_withdraws_superseded_pending_posts() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    let (pending_linked, q_old) = clean_pending_with_queue(&h.head1_sha, &h.base_sha, "0001");
    let linked_file = pending_linked.write(&h.cfg.state.join("posting")).unwrap();
    let old_q_file = h.cfg.state.join("queue/0001.json");
    write_private(
        &old_q_file,
        serde_json::to_vec(&QueuedAsk {
            enqueued_ns: 10,
            ..q_old
        })
        .unwrap(),
    )
    .unwrap();

    let r2 = QueuedAsk {
        id: "0002".into(),
        repo: "acme/widget".into(),
        pr: 1,
        head: h.head1_sha.clone(),
        round: 2,
        since: Some(h.head1_sha.clone()),
        priority: 2,
        enqueued_ns: 20,
    };
    let r2_file = h.cfg.state.join("queue/0002.json");
    write_private(&r2_file, serde_json::to_vec(&r2).unwrap()).unwrap();

    h.svc.reconcile().unwrap();
    assert!(!linked_file.exists());
    assert!(!old_q_file.exists());
    assert!(r2_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(h.svc.queue.lock().unwrap().pending.len(), 1);
    assert_eq!(h.svc.queue.lock().unwrap().pending[0].id, "0002");

    let mut unlinked = pending_linked;
    unlinked.id = "rec02".into();
    unlinked.queue_id = None;
    let unlinked_file = unlinked.write(&h.cfg.state.join("posting")).unwrap();
    h.svc.reconcile().unwrap();
    assert!(!unlinked_file.exists());
    assert!(r2_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(h.svc.queue.lock().unwrap().pending[0].id, "0002");
}

#[test]
fn service_withdraws_superseded_pending_posts_while_paused() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);
    h.cfg
        .settings
        .command(&["pause".into(), "acme/widget".into()], "test")
        .unwrap();

    // 1. Paused reconcile with a newer ask on disk withdraws the older post immediately.
    let (pending, old_q) = clean_pending_with_queue(&h.head1_sha, &h.base_sha, "0001");
    let pending_file = pending.write(&h.cfg.state.join("posting")).unwrap();
    let r2 = QueuedAsk {
        id: "0002".into(),
        repo: "acme/widget".into(),
        pr: 1,
        head: h.head1_sha.clone(),
        round: 2,
        since: Some(h.head1_sha.clone()),
        priority: 2,
        enqueued_ns: 20,
    };
    let r2_file = h.cfg.state.join("queue/0002.json");
    write_private(&r2_file, serde_json::to_vec(&r2).unwrap()).unwrap();

    h.svc.reconcile().unwrap();
    assert!(!pending_file.exists());
    assert!(r2_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(h.svc.queue.lock().unwrap().pending[0].id, "0002");

    // 2. After unpausing, a live superseding enqueue withdraws the paused deferred
    // post before workers settle it.
    let _ = fs::remove_file(&r2_file);
    h.svc.queue.lock().unwrap().pending.clear();
    let deferred_file = pending.write(&h.cfg.state.join("posting")).unwrap();
    let old_q_file = h.cfg.state.join("queue/0001.json");
    write_private(&old_q_file, serde_json::to_vec(&old_q).unwrap()).unwrap();
    h.svc.reconcile().unwrap();
    assert!(deferred_file.exists());
    assert!(old_q_file.exists());
    assert!(h.svc.queue.lock().unwrap().pending.is_empty());

    h.cfg
        .settings
        .command(&["allow".into(), "acme/widget".into()], "test")
        .unwrap();
    h.cfg
        .settings
        .command(&["role".into(), "review".into(), "claude".into()], "test")
        .unwrap();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 2,
                since: Some(h.head1_sha.clone()),
            })
            .accepted
    );
    assert!(!deferred_file.exists());
    assert!(!old_q_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());

    let w = h.svc.spawn_workers();
    wait_posts(&h, 1);
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
    assert_eq!(h.units_log.lock().unwrap().runs.len(), 1);
    assert!(
        h.gh_state.lock().unwrap().posts[0].1["body"]
            .as_str()
            .unwrap()
            .contains("Clean after fix.")
    );
}

#[test]
fn service_resnapshots_when_pr_base_changes_during_look() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    git(&h.work_dir, &["checkout", "-b", "release", &h.base_sha]);
    fs::write(h.work_dir.join("notes.txt"), "release base\n").unwrap();
    git(&h.work_dir, &["add", "notes.txt"]);
    git(&h.work_dir, &["commit", "-m", "release base"]);
    let base2 = git(&h.work_dir, &["rev-parse", "HEAD"]);
    git(&h.work_dir, &["push", "origin", "HEAD:refs/heads/release"]);

    let gh_hook = Arc::clone(&h.gh_state);
    let settings_hook = h.cfg.settings.clone();
    let head = h.head1_sha.clone();
    let base2_hook = base2.clone();
    h.gh_state.lock().unwrap().prepublish_hook = Some((
        "repos/acme/widget/pulls/1".into(),
        1,
        Box::new(move || {
            gh_hook.lock().unwrap().pulls.insert(
                "repos/acme/widget/pulls/1".into(),
                json!({
                    "state": "open", "title": "Change lib.rs", "body": "Updates f()",
                    "base": { "sha": base2_hook, "ref": "release" }, "head": { "sha": head }
                }),
            );
            settings_hook
                .command(&["role".into(), "review".into(), "claude".into()], "test")
                .unwrap();
        }),
    ));

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    wait_posts(&h, 1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.svc.queue.lock().unwrap().running.is_empty()
        || !h.svc.queue.lock().unwrap().pending.is_empty()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }

    assert_eq!(h.units_log.lock().unwrap().runs.len(), 2);
    let st = h.gh_state.lock().unwrap();
    assert_eq!(st.posts.len(), 1);
    assert!(st.posts[0].0.ends_with("/comments"));
    assert!(
        st.posts[0].1["body"]
            .as_str()
            .unwrap()
            .contains("Clean after fix.")
    );
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        0
    );
}

#[test]
fn service_discards_on_repeated_base_change_and_withdraws_stale_pending_post() {
    let uid = rustix::process::getuid().as_raw();
    let h = setup_harness(&["acme/widget"], &[], &[], uid);

    git(&h.work_dir, &["checkout", "-b", "release", &h.base_sha]);
    fs::write(h.work_dir.join("notes.txt"), "release base\n").unwrap();
    git(&h.work_dir, &["add", "notes.txt"]);
    git(&h.work_dir, &["commit", "-m", "release base"]);
    let base2 = git(&h.work_dir, &["rev-parse", "HEAD"]);
    git(&h.work_dir, &["push", "origin", "HEAD:refs/heads/release"]);

    // 1. Two consecutive base changes while looks run exceed MAX_BASE_RETRIES and discard without posting.
    let gh_hook1 = Arc::clone(&h.gh_state);
    let head1 = h.head1_sha.clone();
    let base2_hook = base2.clone();
    let orig_base_hook = h.base_sha.clone();
    h.gh_state.lock().unwrap().prepublish_hook = Some((
        "repos/acme/widget/pulls/1".into(),
        1,
        Box::new(move || {
            let mut st = gh_hook1.lock().unwrap();
            st.pulls.insert(
                "repos/acme/widget/pulls/1".into(),
                json!({
                    "state": "open", "title": "Change lib.rs", "body": "Updates f()",
                    "base": { "sha": base2_hook, "ref": "release" }, "head": { "sha": head1 }
                }),
            );
            let gh_hook2 = Arc::clone(&gh_hook1);
            let head2 = head1.clone();
            let orig_base2 = orig_base_hook.clone();
            st.prepublish_hook = Some((
                "repos/acme/widget/pulls/1".into(),
                3,
                Box::new(move || {
                    gh_hook2.lock().unwrap().pulls.insert(
                        "repos/acme/widget/pulls/1".into(),
                        json!({
                            "state": "open", "title": "Change lib.rs", "body": "Updates f()",
                            "base": { "sha": orig_base2, "ref": "main" }, "head": { "sha": head2 }
                        }),
                    );
                }),
            ));
        }),
    ));

    let w = h.svc.spawn_workers();
    assert!(
        h.svc
            .enqueue(AskRequest {
                repo: "acme/widget".into(),
                pr: 1,
                head: h.head1_sha.clone(),
                round: 1,
                since: None,
            })
            .accepted
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.units_log.lock().unwrap().runs.len() < 2
        || !h.svc.queue.lock().unwrap().running.is_empty()
        || !h.svc.queue.lock().unwrap().pending.is_empty()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.units_log.lock().unwrap().runs.len(), 2);
    assert!(h.gh_state.lock().unwrap().posts.is_empty());
    assert_eq!(
        fs::read_dir(h.cfg.state.join("posting")).unwrap().count(),
        0
    );
    assert_eq!(fs::read_dir(h.cfg.state.join("queue")).unwrap().count(), 0);

    // 2. Crash recovery reconciles and withdraws a persisted PendingPost when the PR base changed.
    let (mut pending, _) = clean_pending_with_queue(&h.head1_sha, &h.base_sha, "stale-q");
    pending.queue_id = None;
    let pending_file = pending.write(&h.cfg.state.join("posting")).unwrap();
    h.gh_state.lock().unwrap().pulls.insert(
        "repos/acme/widget/pulls/1".into(),
        json!({
            "state": "open", "title": "Change lib.rs", "body": "Updates f()",
            "base": { "sha": base2, "ref": "release" }, "head": { "sha": h.head1_sha }
        }),
    );
    h.svc.reconcile().unwrap();
    assert!(!pending_file.exists());
    assert!(h.gh_state.lock().unwrap().posts.is_empty());

    h.svc.stop();
    for t in w {
        t.join().unwrap();
    }
}
