//! End-to-end tests for `burrow-flake-check leg`, `join`, `summary`,
//! `predicate`, and single-job `run` mode using real Nix, real git flakes,
//! isolated local stores, and a signed HTTP build store (`burrow_test::build_store`).
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("no {name} on PATH"))
}

fn make_writable(p: &Path) {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    burrow_test::permissions(p, 0o700);
    if let Ok(entries) = fs::read_dir(p) {
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
}

struct NixState {
    state: PathBuf,
    log: PathBuf,
    xdg: PathBuf,
}

struct RealEnv {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: PathBuf,
    cache: PathBuf,
    sk: PathBuf,
    pk: String,
    url: String,
    system: String,
    run_counter: std::cell::Cell<usize>,
}

impl RealEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = root.join("store");
        let state = root.join("state");
        let log = root.join("log");
        let cache = root.join("cache");
        for d in [&store, &state, &log, &cache] {
            fs::create_dir_all(d).unwrap();
        }
        let cfg = format!(
            "experimental-features = nix-command flakes\nstore = local?store={}&state={}&log={}\nsubstituters =\nsubstitute = true\nflake-registry =\nsandbox = false",
            store.display(),
            state.display(),
            log.display(),
        );
        let run = |program: &str, args: &[&str]| {
            let mut c = burrow_test::command(which(program));
            c.args(args)
                .env("NIX_CONFIG", &cfg)
                .env("NIX_STORE_DIR", &store)
                .env("XDG_CACHE_HOME", root.join("xdg-cache"))
                .stdin(Stdio::null());
            let o = c.output().unwrap();
            assert!(
                o.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8(o.stdout).unwrap().trim().to_owned()
        };
        let system = run("nix", &["config", "show", "system"]);
        let (sk, pk_file) = (root.join("sk"), root.join("pk"));
        run(
            "nix-store",
            &[
                "--generate-binary-cache-key",
                "leg-join-test-1",
                sk.to_str().unwrap(),
                pk_file.to_str().unwrap(),
            ],
        );
        let pk = fs::read_to_string(&pk_file).unwrap().trim().to_owned();
        fs::write(
            cache.join("nix-cache-info"),
            format!(
                "StoreDir: {}\nWantMassQuery: 1\nPriority: 40\n",
                store.display()
            ),
        )
        .unwrap();
        let url = burrow_test::build_store(&cache);
        Self {
            _dir: dir,
            root,
            store,
            cache,
            sk,
            pk,
            url,
            system,
            run_counter: std::cell::Cell::new(0),
        }
    }

    fn base_config(&self, ns: &NixState) -> String {
        format!(
            "experimental-features = nix-command flakes\nstore = local?store={}&state={}&log={}\nsubstituters =\nsubstitute = true\nflake-registry =\nsandbox = false",
            self.store.display(),
            ns.state.display(),
            ns.log.display(),
        )
    }

    fn fresh_state(&self) -> NixState {
        let n = self.run_counter.get() + 1;
        self.run_counter.set(n);
        let state = self.root.join(format!("state-{n}"));
        let log = self.root.join(format!("log-{n}"));
        let xdg = self.root.join(format!("xdg-{n}"));
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&log).unwrap();
        fs::create_dir_all(&xdg).unwrap();
        NixState { state, log, xdg }
    }

    fn clear_store(&self) {
        make_writable(&self.store);
        fs::remove_dir_all(&self.store).unwrap();
        fs::create_dir_all(&self.store).unwrap();
    }

    fn bin(
        &self,
        cwd: &Path,
        ns: &NixState,
        extra_cfg: &str,
        extra_env: &[(&str, &str)],
        args: &[&str],
    ) -> Output {
        let cfg = if extra_cfg.is_empty() {
            self.base_config(ns)
        } else {
            format!("{}\n{extra_cfg}", self.base_config(ns))
        };
        let mut c = burrow_test::command(burrow_test::program!("burrow-flake-check"));
        c.current_dir(cwd)
            .args(args)
            .env("NIX_CONFIG", &cfg)
            .env("NIX_STORE_DIR", &self.store)
            .env("XDG_CACHE_HOME", &ns.xdg)
            .env_remove("BUILDS")
            .env_remove("BUILDS_DROPPED")
            .env_remove("BUILDS_SUBSTITUTER")
            .env_remove("BURROW_BUILDS_PUBLIC_KEY")
            .env_remove("BUILDS_PUBLIC_KEY")
            .env_remove("BURROW_MAX_LEGS")
            .env_remove("BURROW_QUEUE_WAIT_MS")
            .env_remove("QUEUE_WAIT_MS")
            .env_remove("LEGS")
            .env_remove("LEG")
            .env_remove("SKIP")
            .env_remove("FLAKY_EXPIRED")
            .env_remove("FLAKY_REPORT")
            .env_remove("GITHUB_RUN_ATTEMPT")
            .env_remove("GITHUB_STEP_SUMMARY")
            .stdin(Stdio::null());
        for (k, v) in extra_env {
            c.env(k, v);
        }
        c.output().unwrap()
    }

    fn copy_to_build_store(&self, ns: &NixState, paths: &[String], built_by: Option<&str>) {
        let cfg = self.base_config(ns);
        let dst = format!(
            "file://{}?secret-key={}",
            self.cache.display(),
            self.sk.display()
        );
        let mut c = burrow_test::command(which("nix"));
        c.args(["copy", "--to", &dst])
            .args(paths)
            .env("NIX_CONFIG", &cfg)
            .env("NIX_STORE_DIR", &self.store)
            .env("XDG_CACHE_HOME", &ns.xdg)
            .stdin(Stdio::null());
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "nix copy failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        if let Some(run_url) = built_by {
            for p in paths {
                let base = p.rsplit('/').next().unwrap();
                let hash = base.split_once('-').unwrap().0;
                fs::write(
                    self.cache.join(format!("{hash}.provenance.json")),
                    serde_json::json!({ "run": run_url }).to_string(),
                )
                .unwrap();
            }
        }
    }

    fn make_flake(&self, name: &str, flake_nix: &str) -> PathBuf {
        let repo = self.root.join(name);
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("flake.nix"), flake_nix).unwrap();
        let git = |args: &[&str]| {
            let mut c = Command::new(which("git"));
            c.current_dir(&repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example");
            let o = c.output().unwrap();
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["add", "flake.nix"]);
        git(&["commit", "-q", "--no-gpg-sign", "-m", "init"]);
        repo
    }
}

impl Drop for RealEnv {
    fn drop(&mut self) {
        make_writable(&self.store);
    }
}

fn sh_path() -> String {
    which("sh").to_string_lossy().into_owned()
}

fn standard_flake_nix(system: &str, sh: &str) -> String {
    format!(
        r#"{{
  outputs = {{ self }}: let
    mk = name: body: derivation {{
      inherit name;
      system = "{system}";
      builder = "{sh}";
      args = [ "-c" body ];
    }};
    sharedDep = mk "shared-dep" "echo shared > \"$out\"";
  in {{
    checks."{system}" = {{
      alpha = mk "check-alpha" "cat ${{sharedDep}} > \"$out\"; echo alpha >> \"$out\"";
      beta = mk "check-beta" "cat ${{sharedDep}} > \"$out\"; echo beta >> \"$out\"";
      solo = mk "check-solo" "echo solo > \"$out\"";
      agents = mk "check-agents" "echo agents > \"$out\"";
    }};
    packages."{system}" = {{
      pkg = mk "pkg-one" "echo pkg > \"$out\"";
    }};
  }};
}}"#
    )
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn assert_ok(label: &str, o: &Output) {
    assert!(
        o.status.success(),
        "{label} failed:\n{}\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

fn plan_two_legs(env: &RealEnv, repo: &Path, ns: &NixState, out_dir: &Path) -> (PathBuf, String) {
    let plan_path = out_dir.join("plan.json");
    let digest_path = out_dir.join("plan.digest");
    let roots_dir = out_dir.join("roots");
    let o = env.bin(
        repo,
        ns,
        "",
        &[],
        &[
            "plan",
            "--max-legs",
            "2",
            "--skip",
            "agents",
            "--queue-wait-ms",
            "700",
            "--out",
            plan_path.to_str().unwrap(),
            "--digest-out",
            digest_path.to_str().unwrap(),
            "--roots-dir",
            roots_dir.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    assert_ok("plan", &o);
    let digest = fs::read_to_string(&digest_path).unwrap().trim().to_owned();
    assert_eq!(read_json(&plan_path)["summary"]["leg_count"], 2);
    (plan_path, digest)
}

struct TwoLegRun {
    plan_path: PathBuf,
    digest: String,
    leg1_json: PathBuf,
    leg1_log: PathBuf,
    leg2_json: PathBuf,
    leg2_log: PathBuf,
}

fn run_two_legs(
    env: &RealEnv,
    empty_cwd: &Path,
    ns: &NixState,
    out_dir: &Path,
    plan_path: PathBuf,
    digest: String,
) -> TwoLegRun {
    let bad_leg = env.bin(
        empty_cwd,
        ns,
        "",
        &[],
        &[
            "leg",
            "--plan",
            plan_path.to_str().unwrap(),
            "--plan-digest",
            &"0".repeat(64),
            "--leg",
            "1",
        ],
    );
    assert!(!bad_leg.status.success());
    assert!(String::from_utf8_lossy(&bad_leg.stderr).contains("plan digest mismatch"));

    let (leg1_json, leg1_log) = (out_dir.join("leg-1.json"), out_dir.join("leg-1.log"));
    let (leg2_json, leg2_log) = (out_dir.join("leg-2.json"), out_dir.join("leg-2.log"));
    for (k, json_p, log_p, wait) in [
        ("1", &leg1_json, &leg1_log, "1200"),
        ("2", &leg2_json, &leg2_log, "900"),
    ] {
        let o = env.bin(
            empty_cwd,
            ns,
            "",
            &[],
            &[
                "leg",
                "--plan",
                plan_path.to_str().unwrap(),
                "--plan-digest",
                &digest,
                "--leg",
                k,
                "--queue-wait-ms",
                wait,
                "--out",
                json_p.to_str().unwrap(),
                "--log",
                log_p.to_str().unwrap(),
            ],
        );
        assert_ok(&format!("leg {k}"), &o);
        let lr = read_json(json_p);
        assert_eq!(lr["contract"], "burrow-flake-leg/v1");
        assert_eq!(lr["status"], "pass");
        assert!(lr["disk"]["start_free_bytes"].is_u64());
        assert!(lr["disk"]["end_free_bytes"].is_u64());
    }
    TwoLegRun {
        plan_path,
        digest,
        leg1_json,
        leg1_log,
        leg2_json,
        leg2_log,
    }
}

fn assert_join_rejections(
    env: &RealEnv,
    cwd: &Path,
    ns: &NixState,
    run: &TwoLegRun,
    out_dir: &Path,
) {
    let missing = env.bin(
        cwd,
        ns,
        "",
        &[],
        &[
            "join",
            "--plan",
            run.plan_path.to_str().unwrap(),
            "--plan-digest",
            &run.digest,
            "--leg-result",
            run.leg1_json.to_str().unwrap(),
        ],
    );
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("missing result for planned leg 2"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );

    let mut wrong_tree = read_json(&run.leg2_json);
    wrong_tree["tree"]["git_tree"] = Value::String("f".repeat(40));
    let wrong_tree_path = out_dir.join("leg-2-wrong-tree.json");
    fs::write(&wrong_tree_path, serde_json::to_vec(&wrong_tree).unwrap()).unwrap();
    let bad_tree = env.bin(
        cwd,
        ns,
        "",
        &[],
        &[
            "join",
            "--plan",
            run.plan_path.to_str().unwrap(),
            "--plan-digest",
            &run.digest,
            "--leg-result",
            run.leg1_json.to_str().unwrap(),
            "--leg-result",
            wrong_tree_path.to_str().unwrap(),
        ],
    );
    assert!(!bad_tree.status.success());
    assert!(
        String::from_utf8_lossy(&bad_tree.stderr).contains("ran a different tree"),
        "{}",
        String::from_utf8_lossy(&bad_tree.stderr)
    );
}

#[test]
fn multi_leg_plan_leg_join_summary_and_predicate_end_to_end() {
    let env = RealEnv::new();
    let repo = env.make_flake("multi-leg", &standard_flake_nix(&env.system, &sh_path()));
    let ns = env.fresh_state();
    let out_dir = env.root.join("multi-out");
    fs::create_dir_all(&out_dir).unwrap();
    let (plan_path, digest) = plan_two_legs(&env, &repo, &ns, &out_dir);

    // Empty cwd proves `leg` evaluates nothing from any flake checkout.
    let empty_cwd = env.root.join("empty-cwd");
    fs::create_dir_all(&empty_cwd).unwrap();
    let run = run_two_legs(&env, &empty_cwd, &ns, &out_dir, plan_path, digest);
    assert_join_rejections(&env, &empty_cwd, &ns, &run, &out_dir);

    let gate_file = out_dir.join("gate.json");
    fs::write(
        &gate_file,
        r#"{"inputs":{"build-skip":["agents"],"eval-apart":true,"flaky":false,"install-nix":true,"legs":2,"runner":"ubuntu-latest"},"source":"commit","workflow":{"commit":"1111111111111111111111111111111111111111","file":".github/workflows/flake-check.yml","repository":"FieldmouseWorks/burrow","tree":"2222222222222222222222222222222222222222"}}"#,
    )
    .unwrap();
    let result_path = out_dir.join("result.json");
    let summary_path = out_dir.join("summary.md");
    let pred_path = out_dir.join("predicate.json");
    let join_out = env.bin(
        &empty_cwd,
        &ns,
        "",
        &[],
        &[
            "join",
            "--plan",
            run.plan_path.to_str().unwrap(),
            "--plan-digest",
            &run.digest,
            "--leg-result",
            run.leg1_json.to_str().unwrap(),
            "--leg-result",
            run.leg2_json.to_str().unwrap(),
            "--leg-log",
            &format!("1={}", run.leg1_log.display()),
            "--leg-log",
            &format!("2={}", run.leg2_log.display()),
            "--log-out",
            out_dir.join("combined.log").to_str().unwrap(),
            "--log-artifact",
            "flake-log-test-uuid",
            "--gate-file",
            gate_file.to_str().unwrap(),
            "--queue-wait-ms",
            "300",
            "--out",
            result_path.to_str().unwrap(),
            "--summary-out",
            summary_path.to_str().unwrap(),
            "--predicate-out",
            pred_path.to_str().unwrap(),
            "--subject-out",
            out_dir.join("subject.txt").to_str().unwrap(),
        ],
    );
    assert_ok("join", &join_out);

    let res_val = read_json(&result_path);
    assert_eq!(res_val["contract"], "burrow-flake-result/v1");
    assert_eq!(res_val["result"], "pass");
    assert_eq!(res_val["timing"]["queue_wait_ms"], 700 + 1200 + 300);
    assert_eq!(res_val["jobs"].as_array().unwrap().len(), 4);

    let sum_cmd = env.bin(
        &empty_cwd,
        &ns,
        "",
        &[],
        &["summary", "--result", result_path.to_str().unwrap()],
    );
    assert_ok("summary", &sum_cmd);
    assert_eq!(
        String::from_utf8(sum_cmd.stdout).unwrap(),
        fs::read_to_string(&summary_path).unwrap()
    );

    let pred_cmd = env.bin(
        &empty_cwd,
        &ns,
        "",
        &[],
        &["predicate", "--result", result_path.to_str().unwrap()],
    );
    assert_ok("predicate", &pred_cmd);
    assert_eq!(
        String::from_utf8(pred_cmd.stdout).unwrap(),
        fs::read_to_string(&pred_path).unwrap()
    );
    assert_eq!(
        read_json(&pred_path)["checks"],
        serde_json::json!(["agents", "alpha", "beta", "solo"])
    );
}

fn assert_all_cached(plan: &Value, res: &Value, source: &str, built_by: Option<&str>) {
    assert_eq!(plan["summary"]["checks_to_build"], 0, "{plan}");
    assert_eq!(plan["summary"]["leg_count"], 0, "{plan}");
    assert_eq!(plan["summary"]["nothing_to_build"], true, "{plan}");
    assert_eq!(res["result"], "pass");
    assert_eq!(res["timing"]["build_ms"], 0);
    for c in res["checks"].as_array().unwrap() {
        if c["name"] == "agents" {
            assert_eq!(c["outcome"], "skipped");
        } else {
            assert_eq!(c["outcome"], "cached", "{c}");
            assert_eq!(c["cache_source"], source, "{c}");
            if let Some(run_url) = built_by {
                assert_eq!(c["built_by"], run_url, "{c}");
            }
        }
    }
}

fn run_single_build_store_reuse(
    env: &RealEnv,
    repo: &Path,
    ns1: &NixState,
    plan1: &Value,
    out_dir: &Path,
) {
    let out_paths: Vec<String> = plan1["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "build")
        .flat_map(|c| {
            c["outputs"]
                .as_object()
                .unwrap()
                .values()
                .map(|v| v.as_str().unwrap().to_owned())
        })
        .collect();
    let built_by = "https://github.com/FieldmouseWorks/burrow/actions/runs/999";
    env.copy_to_build_store(ns1, &out_paths, Some(built_by));
    env.clear_store();

    let ns3 = env.fresh_state();
    let (plan3_p, res3_p, sum3_p) = (
        out_dir.join("plan3.json"),
        out_dir.join("result3.json"),
        out_dir.join("summary3.md"),
    );
    let run3 = env.bin(
        repo,
        &ns3,
        "",
        &[],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--build-store",
            &env.url,
            "--build-store-key",
            &env.pk,
            "--plan-out",
            plan3_p.to_str().unwrap(),
            "--out",
            res3_p.to_str().unwrap(),
            "--summary-out",
            sum3_p.to_str().unwrap(),
        ],
    );
    assert_ok("run 3 (build-store reuse)", &run3);
    assert_all_cached(
        &read_json(&plan3_p),
        &read_json(&res3_p),
        "build_store",
        Some(built_by),
    );
    assert!(fs::read_to_string(&sum3_p).unwrap().contains(built_by));
}

#[test]
fn single_job_mode_runs_end_to_end_and_second_run_plans_zero_builds() {
    let env = RealEnv::new();
    let repo = env.make_flake("single-job", &standard_flake_nix(&env.system, &sh_path()));
    let ns1 = env.fresh_state();
    let out_dir = env.root.join("single-out");
    fs::create_dir_all(&out_dir).unwrap();

    let (plan1_p, res1_p) = (out_dir.join("plan1.json"), out_dir.join("result1.json"));
    let run1 = env.bin(
        &repo,
        &ns1,
        "",
        &[],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--build-store",
            &env.url,
            "--build-store-key",
            &env.pk,
            "--queue-wait-ms",
            "1500",
            "--plan-out",
            plan1_p.to_str().unwrap(),
            "--out",
            res1_p.to_str().unwrap(),
            "--log",
            out_dir.join("run1.log").to_str().unwrap(),
            "--log-artifact",
            "flake-log-single-1",
            "--summary-out",
            out_dir.join("summary1.md").to_str().unwrap(),
            "--predicate-out",
            out_dir.join("pred1.json").to_str().unwrap(),
        ],
    );
    assert_ok("run 1", &run1);

    let (plan1, res1) = (read_json(&plan1_p), read_json(&res1_p));
    assert_eq!(plan1["summary"]["nothing_to_build"], false);
    assert_eq!(plan1["summary"]["leg_count"], 1);
    assert_eq!(res1["result"], "pass");
    assert_eq!(res1["timing"]["queue_wait_ms"], 1500);
    for c in res1["checks"].as_array().unwrap() {
        if c["name"] == "agents" {
            assert_eq!(c["outcome"], "skipped");
        } else {
            assert_eq!(c["outcome"], "built", "{c}");
            assert!(!c["cold_drvs"].as_array().unwrap().is_empty(), "{c}");
        }
    }

    // Second run against the SAME local store: plans zero builds.
    let (plan2_p, res2_p) = (out_dir.join("plan2.json"), out_dir.join("result2.json"));
    let run2 = env.bin(
        &repo,
        &ns1,
        "",
        &[],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--plan-out",
            plan2_p.to_str().unwrap(),
            "--out",
            res2_p.to_str().unwrap(),
        ],
    );
    assert_ok("run 2 (local reuse)", &run2);
    assert_all_cached(&read_json(&plan2_p), &read_json(&res2_p), "local", None);

    run_single_build_store_reuse(&env, &repo, &ns1, &plan1, &out_dir);
}

/// A heavy on PATH that runs what's after its words, as the gate gives
/// them (a slot with `HEAVY_TIMEOUT=0` and `--`), and refuses any others;
/// with `stops_once`, its first run is stopped at its ceiling, as heavy
/// does (exit 124, running nothing).
fn setup_heavy_shim(out_dir: &Path, sh: &str) -> (PathBuf, PathBuf) {
    heavy_shim(out_dir, sh, false)
}

fn heavy_shim(out_dir: &Path, sh: &str, stops_once: bool) -> (PathBuf, PathBuf) {
    let heavy_marker = out_dir.join("heavy-called.marker");
    let fake_bin = out_dir.join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let heavy_shim = fake_bin.join("heavy");
    let stop = if stops_once {
        format!(
            "if [ ! -e \"{m}.stopped\" ]; then echo stopped > \"{m}.stopped\"; echo 'heavy: timed out after 3600s, stopping command' >&2; exit 124; fi\n",
            m = heavy_marker.display()
        )
    } else {
        String::new()
    };
    burrow_test::executable(
        &heavy_shim,
        format!(
            "#!{sh}\n[ \"$1\" = \"--\" ] && [ \"${{HEAVY_TIMEOUT:-}}\" = \"0\" ] || {{ echo \"heavy shim: args=[$*] HEAVY_TIMEOUT=${{HEAVY_TIMEOUT:-unset}}\" >&2; exit 9; }}\necho called > \"{}\"\n{stop}shift 1\nexec \"$@\"\n",
            heavy_marker.display()
        ),
    );
    (fake_bin, heavy_marker)
}

fn path_prepended(dir: &Path) -> String {
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn single_vm_flake(env: &RealEnv, name: &str, sh: &str, body: &str) -> (PathBuf, NixState) {
    let flake_nix = format!(
        r#"{{
  outputs = {{ self }}: {{
    checks."{sys}".vm_check = derivation {{
      name = "check-{name}";
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" "{body}" ];
      requiredSystemFeatures = [ "kvm" ];
    }};
  }};
}}"#,
        sys = env.system,
    );
    (env.make_flake(name, &flake_nix), env.fresh_state())
}

fn run_leg_with_heavy(
    env: &RealEnv,
    out_dir: &Path,
    ns: &NixState,
    extra_cfg: &str,
    path_with_heavy: &str,
    plan_p: &Path,
    digest: &str,
) -> (Output, PathBuf, PathBuf) {
    let expired = out_dir.join("expired");
    fs::write(&expired, "").unwrap();
    let report = out_dir.join("report.jsonl");
    let leg_out_p = out_dir.join("leg.json");
    let leg = env.bin(
        out_dir,
        ns,
        extra_cfg,
        &[("PATH", path_with_heavy)],
        &[
            "leg",
            "--plan",
            plan_p.to_str().unwrap(),
            "--plan-digest",
            digest,
            "--leg",
            "1",
            "--flaky-expired",
            expired.to_str().unwrap(),
            "--flaky-report",
            report.to_str().unwrap(),
            "--out",
            leg_out_p.to_str().unwrap(),
            "--log",
            out_dir.join("leg.log").to_str().unwrap(),
        ],
    );
    (leg, leg_out_p, report)
}

fn plan_single_leg(
    env: &RealEnv,
    repo: &Path,
    ns: &NixState,
    extra_cfg: &str,
    out_dir: &Path,
) -> (PathBuf, String) {
    let (plan_p, digest_p, roots_p) = (
        out_dir.join("plan.json"),
        out_dir.join("plan.digest"),
        out_dir.join("roots"),
    );
    assert_ok(
        "plan",
        &env.bin(
            repo,
            ns,
            extra_cfg,
            &[],
            &[
                "plan",
                "--max-legs",
                "1",
                "--out",
                plan_p.to_str().unwrap(),
                "--digest-out",
                digest_p.to_str().unwrap(),
                "--roots-dir",
                roots_p.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        ),
    );
    let digest = fs::read_to_string(&digest_p).unwrap().trim().to_owned();
    (plan_p, digest)
}

#[test]
fn leg_preserves_flaky_retry_and_heavy_slots() {
    let env = RealEnv::new();
    let sh = sh_path();
    let out_dir = env.root.join("leg-flaky-heavy");
    fs::create_dir_all(&out_dir).unwrap();

    let marker = out_dir.join("flaky-once.marker");
    let (fake_bin, heavy_marker) = setup_heavy_shim(&out_dir, &sh);
    let flake_nix = format!(
        r#"{{
  outputs = {{ self }}: let
    mk = name: body: extra: derivation ({{
      inherit name;
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" body ];
    }} // extra);
  in {{
    checks."{sys}" = {{
      flaky_one = mk "check-flaky" "if [ ! -f '{marker}' ]; then echo first > '{marker}'; echo flaky boom >&2; exit 1; fi; echo ok > \"$out\"" {{}};
      vm_check = mk "check-vm" "echo vm-ok > \"$out\"" {{ requiredSystemFeatures = [ "kvm" ]; }};
    }};
  }};
}}"#,
        sys = env.system,
        marker = marker.display(),
    );
    let repo = env.make_flake("flaky-heavy", &flake_nix);
    let ns = env.fresh_state();
    let extra_cfg = "system-features = kvm nixos-test";
    let (plan_p, digest) = plan_single_leg(&env, &repo, &ns, extra_cfg, &out_dir);

    let expired = out_dir.join("expired");
    fs::write(&expired, "").unwrap();
    let report = out_dir.join("report.jsonl");
    let leg_out_p = out_dir.join("leg.json");
    let path_with_heavy = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    assert_ok(
        "leg flaky/heavy",
        &env.bin(
            &out_dir,
            &ns,
            extra_cfg,
            &[("PATH", &path_with_heavy)],
            &[
                "leg",
                "--plan",
                plan_p.to_str().unwrap(),
                "--plan-digest",
                &digest,
                "--leg",
                "1",
                "--flaky-expired",
                expired.to_str().unwrap(),
                "--flaky-report",
                report.to_str().unwrap(),
                "--out",
                leg_out_p.to_str().unwrap(),
                "--log",
                out_dir.join("leg.log").to_str().unwrap(),
            ],
        ),
    );
    assert!(
        heavy_marker.is_file(),
        "heavy shim must be invoked for VM check"
    );
    let lr = read_json(&leg_out_p);
    assert_eq!(lr["status"], "pass");
    let flaky_rec = lr["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "flaky_one")
        .unwrap();
    assert_eq!(flaky_rec["outcome"], "flaked", "{flaky_rec}");
    assert_eq!(flaky_rec["attempts"], 2);
    assert_eq!(flaky_rec["flaky_reported"], true);
    assert!(
        fs::read_to_string(&report)
            .unwrap()
            .contains("\"test\":\"flaky_one\"")
    );
}

#[test]
fn leg_with_a_vm_check_heavy_stopped_is_an_error_and_no_flake() {
    let env = RealEnv::new();
    let sh = sh_path();
    let out_dir = env.root.join("leg-heavy-stopped");
    fs::create_dir_all(&out_dir).unwrap();
    // heavy stops the VM check's first build at its slot's ceiling; built
    // again it would pass, and be reported as a flake that never was.
    let (fake_bin, heavy_marker) = heavy_shim(&out_dir, &sh, true);
    let flake_nix = format!(
        r#"{{
  outputs = {{ self }}: {{
    checks."{sys}".vm_check = derivation {{
      name = "check-vm";
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" "echo vm-ok > \"$out\"" ];
      requiredSystemFeatures = [ "kvm" ];
    }};
  }};
}}"#,
        sys = env.system,
    );
    let repo = env.make_flake("heavy-stopped", &flake_nix);
    let ns = env.fresh_state();
    let extra_cfg = "system-features = kvm nixos-test";
    let (plan_p, digest) = plan_single_leg(&env, &repo, &ns, extra_cfg, &out_dir);

    let expired = out_dir.join("expired");
    fs::write(&expired, "").unwrap();
    let report = out_dir.join("report.jsonl");
    let leg_out_p = out_dir.join("leg.json");
    let path_with_heavy = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let leg = env.bin(
        &out_dir,
        &ns,
        extra_cfg,
        &[("PATH", &path_with_heavy)],
        &[
            "leg",
            "--plan",
            plan_p.to_str().unwrap(),
            "--plan-digest",
            &digest,
            "--leg",
            "1",
            "--flaky-expired",
            expired.to_str().unwrap(),
            "--flaky-report",
            report.to_str().unwrap(),
            "--out",
            leg_out_p.to_str().unwrap(),
            "--log",
            out_dir.join("leg.log").to_str().unwrap(),
        ],
    );
    assert!(
        heavy_marker.is_file(),
        "the VM check must take a heavy slot"
    );
    assert!(!leg.status.success(), "a stopped leg must not pass");
    let lr = read_json(&leg_out_p);
    assert_eq!(lr["status"], "error", "{lr}");
    assert!(
        lr["error"]
            .as_str()
            .unwrap_or("")
            .contains("heavy stopped it at its slot's time limit"),
        "{lr}"
    );
    assert_eq!(
        fs::read_to_string(&report).unwrap_or_default(),
        "",
        "a stopped build is no flake"
    );
}

#[test]
fn leg_and_build_child_work_with_pre_timeout_heavy() {
    let env = RealEnv::new();
    let sh = sh_path();
    let setsid = which("setsid");
    let extra_cfg = "system-features = kvm nixos-test";

    // Pre-`--timeout` host `heavy` ignores HEAVY_TIMEOUT and, when handed an
    // unknown flag like `--timeout`, passes it straight to setsid (exiting 1).
    // Both `leg` (with a flaky VM retry) and `--build` must pass.
    let part_a = env.root.join("part-a");
    fs::create_dir_all(&part_a).unwrap();
    let bin_a = part_a.join("bin");
    fs::create_dir_all(&bin_a).unwrap();
    let timeout_seen = part_a.join("heavy-timeout.seen");
    burrow_test::executable(
        bin_a.join("heavy"),
        format!(
            "#!{sh}\necho \"${{HEAVY_TIMEOUT:-unset}}\" >> \"{}\"\ncase \"${{1:-}}\" in\n  --) shift 1; exec \"$@\" ;;\n  *) exec \"{}\" \"$@\" ;;\nesac\n",
            timeout_seen.display(),
            setsid.display(),
        ),
    );
    let path_a = path_prepended(&bin_a);

    let flaky_marker = part_a.join("retry.marker");
    let (repo_retry, ns_retry) = single_vm_flake(
        &env,
        "pre-timeout-retry",
        &sh,
        &format!(
            "if [ ! -f '{m}' ]; then echo first > '{m}'; exit 1; fi; echo retry-ok > \\\"$out\\\"",
            m = flaky_marker.display()
        ),
    );
    let (plan_retry, digest_retry) =
        plan_single_leg(&env, &repo_retry, &ns_retry, extra_cfg, &part_a);
    let (leg_a, leg_a_json, report_a) = run_leg_with_heavy(
        &env,
        &part_a,
        &ns_retry,
        extra_cfg,
        &path_a,
        &plan_retry,
        &digest_retry,
    );
    assert_ok("leg against pre-timeout heavy", &leg_a);
    let lr_a = read_json(&leg_a_json);
    assert_eq!(lr_a["status"], "pass", "{lr_a}");
    assert_eq!(lr_a["checks"][0]["outcome"], "flaked", "{lr_a}");
    assert!(
        fs::read_to_string(&report_a)
            .unwrap()
            .contains("\"test\":\"vm_check\"")
    );

    let alone_dir = part_a.join("alone");
    fs::create_dir_all(&alone_dir).unwrap();
    let (repo_alone, ns_alone) = single_vm_flake(
        &env,
        "pre-timeout-alone",
        &sh,
        r#"echo alone-ok > \"$out\""#,
    );
    let (plan_alone_p, _) = plan_single_leg(&env, &repo_alone, &ns_alone, extra_cfg, &alone_dir);
    let alone_drv = read_json(&plan_alone_p)["checks"][0]["drv"]
        .as_str()
        .unwrap()
        .to_owned();
    let build_a = env.bin(
        &alone_dir,
        &ns_alone,
        extra_cfg,
        &[("PATH", &path_a)],
        &[
            "--build",
            part_a.join("roots").to_str().unwrap(),
            &alone_drv,
        ],
    );
    assert_ok("--build against pre-timeout heavy", &build_a);
    let seen = fs::read_to_string(&timeout_seen).unwrap();
    let lines: Vec<&str> = seen.lines().collect();
    assert!(
        lines.len() >= 3 && lines.iter().all(|l| *l == "0"),
        "all heavy calls must set HEAVY_TIMEOUT=0: {seen:?}"
    );
}

#[test]
fn leg_and_build_child_treat_heavy_usage_refusal_as_broken() {
    let env = RealEnv::new();
    let sh = sh_path();
    let extra_cfg = "system-features = kvm nixos-test";

    // A `heavy` that exits USAGE (2) must break the gate cleanly across
    // `leg` (no flaky retry) and `--build` (exit BROKEN=3, not 1).
    let part_b = env.root.join("part-b");
    fs::create_dir_all(&part_b).unwrap();
    let bin_b = part_b.join("bin");
    fs::create_dir_all(&bin_b).unwrap();
    burrow_test::executable(
        bin_b.join("heavy"),
        format!("#!{sh}\necho 'usage: heavy -- COMMAND...' >&2\nexit 2\n"),
    );
    let path_b = path_prepended(&bin_b);
    let (repo_b, ns_b) = single_vm_flake(&env, "usage-heavy", &sh, r#"echo ok > \"$out\""#);
    let (plan_b_p, digest_b) = plan_single_leg(&env, &repo_b, &ns_b, extra_cfg, &part_b);
    let (leg_b, leg_b_json, report_b) = run_leg_with_heavy(
        &env, &part_b, &ns_b, extra_cfg, &path_b, &plan_b_p, &digest_b,
    );
    assert!(!leg_b.status.success(), "USAGE heavy must fail leg");
    let lr_b = read_json(&leg_b_json);
    assert_eq!(lr_b["status"], "error", "{lr_b}");
    assert!(
        lr_b["error"]
            .as_str()
            .unwrap_or("")
            .contains("heavy couldn't read its arguments"),
        "{lr_b}"
    );
    assert_eq!(fs::read_to_string(&report_b).unwrap_or_default(), "");

    let usage_drv = read_json(&plan_b_p)["checks"][0]["drv"]
        .as_str()
        .unwrap()
        .to_owned();
    let build_b = env.bin(
        &part_b,
        &ns_b,
        extra_cfg,
        &[("PATH", &path_b)],
        &[
            "--build",
            part_b.join("roots").to_str().unwrap(),
            &usage_drv,
        ],
    );
    assert_eq!(
        build_b.status.code(),
        Some(3),
        "--build must exit BROKEN (3) on heavy USAGE: {}",
        String::from_utf8_lossy(&build_b.stderr)
    );
}

#[test]
fn leg_enforces_run_deadline_and_records_error() {
    let env = RealEnv::new();
    let sh = sh_path();
    let out_dir = env.root.join("leg-deadline");
    fs::create_dir_all(&out_dir).unwrap();
    let hang_flake = format!(
        r#"{{
  outputs = {{ self }}: {{
    checks."{sys}".hang = derivation {{
      name = "check-hang";
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" "{sleep} 60; echo done > \"$out\"" ];
    }};
  }};
}}"#,
        sys = env.system,
        sleep = which("sleep").display(),
    );
    let repo = env.make_flake("hang-flake", &hang_flake);
    let ns = env.fresh_state();
    let (hplan, hdigest, hroots) = (
        out_dir.join("plan.json"),
        out_dir.join("plan.digest"),
        out_dir.join("roots"),
    );
    assert_ok(
        "plan hang",
        &env.bin(
            &repo,
            &ns,
            "",
            &[],
            &[
                "plan",
                "--max-legs",
                "1",
                "--out",
                hplan.to_str().unwrap(),
                "--digest-out",
                hdigest.to_str().unwrap(),
                "--roots-dir",
                hroots.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        ),
    );
    let dig = fs::read_to_string(&hdigest).unwrap().trim().to_owned();
    let hres_p = out_dir.join("hang-leg.json");
    let started = std::time::Instant::now();
    let hl = env.bin(
        &out_dir,
        &ns,
        "",
        &[],
        &[
            "leg",
            "--plan",
            hplan.to_str().unwrap(),
            "--plan-digest",
            &dig,
            "--leg",
            "1",
            "--run-timeout",
            "2",
            "--out",
            hres_p.to_str().unwrap(),
            "--log",
            out_dir.join("hang-leg.log").to_str().unwrap(),
        ],
    );
    assert!(!hl.status.success(), "timed-out leg must exit non-zero");
    assert!(started.elapsed().as_secs() < 30);
    let hlr = read_json(&hres_p);
    assert_eq!(hlr["status"], "error", "{hlr}");
    assert!(hlr["error"].as_str().unwrap_or("").contains("ran past its"));
}

#[test]
fn single_job_preserves_shared_cold_broken_as_error() {
    let env = RealEnv::new();
    let sh = sh_path();
    let repo = env.make_flake("shared-broken", &standard_flake_nix(&env.system, &sh));
    let ns = env.fresh_state();
    let out_dir = env.root.join("shared-broken-out");
    fs::create_dir_all(&out_dir).unwrap();

    // Wrap `nix` so the real `nix build` of the shared cold derivation exits
    // 137 (>= verdict::STOPPED -> verdict::BROKEN) instead of a build failure.
    let real_nix = which("nix");
    let fake_bin = out_dir.join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let nix_shim = fake_bin.join("nix");
    burrow_test::executable(
        &nix_shim,
        format!(
            "#!{sh}\nif [ \"${{1:-}}\" = \"build\" ]; then\n  for a in \"$@\"; do\n    case \"$a\" in\n      *shared-dep.drv*) exit 137 ;;\n    esac\n  done\nfi\nexec \"{}\" \"$@\"\n",
            real_nix.display()
        ),
    );

    let path_with_shim = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let res_p = out_dir.join("result.json");
    let run = env.bin(
        &repo,
        &ns,
        "",
        &[("PATH", &path_with_shim)],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--out",
            res_p.to_str().unwrap(),
            "--log",
            out_dir.join("run.log").to_str().unwrap(),
        ],
    );
    assert!(!run.status.success(), "broken shared build must fail run");
    let res = read_json(&res_p);
    assert_eq!(res["result"], "error", "{res}");
    let err_text = res["error"].as_str().unwrap_or("");
    assert!(
        err_text.contains("shared cold build:") && err_text.contains("137"),
        "expected shared cold build infra error, got: {err_text}"
    );
    assert_eq!(res["jobs"][0]["job"], "plan");
    assert_eq!(res["jobs"][0]["status"], "error");
    for c in res["checks"].as_array().unwrap() {
        if c["name"] == "agents" {
            assert_eq!(c["outcome"], "skipped", "{c}");
        } else {
            assert_eq!(c["outcome"], "unrun", "{c}");
            assert_eq!(c["attempts"], 0, "{c}");
        }
    }
    let sum = env.bin(
        &repo,
        &ns,
        "",
        &[],
        &["summary", "--result", res_p.to_str().unwrap()],
    );
    assert_ok("summary", &sum);
    let summary_md = String::from_utf8(sum.stdout).unwrap();
    assert!(summary_md.contains("| unrun |"), "{summary_md}");
    assert!(!summary_md.contains("| failed |"), "{summary_md}");
}

#[test]
fn single_job_bounds_hung_plan_by_run_timeout() {
    let env = RealEnv::new();
    let sh = sh_path();
    let sleep = which("sleep");
    let out_dir = env.root.join("plan-deadline-out");
    fs::create_dir_all(&out_dir).unwrap();

    let repo = env.make_flake("plan-hang", &standard_flake_nix(&env.system, &sh));
    let ns = env.fresh_state();
    let real_nix = which("nix");
    let hang_bin = out_dir.join("hang-bin");
    fs::create_dir_all(&hang_bin).unwrap();
    let hang_nix = hang_bin.join("nix");
    burrow_test::executable(
        &hang_nix,
        format!(
            "#!{sh}\nif [ \"${{1:-}}\" = \"eval\" ]; then\n  \"{}\" 30\nfi\nexec \"{}\" \"$@\"\n",
            sleep.display(),
            real_nix.display()
        ),
    );
    let hang_path = format!(
        "{}:{}",
        hang_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let plan_started = std::time::Instant::now();
    let plan_run = env.bin(
        &repo,
        &ns,
        "",
        &[("PATH", &hang_path)],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--run-timeout",
            "2",
            "--out",
            out_dir.join("plan-hang-result.json").to_str().unwrap(),
        ],
    );
    assert!(
        !plan_run.status.success(),
        "hung plan must fail under --run-timeout"
    );
    assert!(
        plan_started.elapsed().as_secs() < 15,
        "hung plan was not bounded: {:?}",
        plan_started.elapsed()
    );
    let stderr = String::from_utf8_lossy(&plan_run.stderr);
    assert!(stderr.contains("ran past its"), "stderr: {stderr}");
}

#[test]
fn single_job_shares_one_deadline_across_shared_and_leg_builds() {
    let env = RealEnv::new();
    let sh = sh_path();
    let sleep = which("sleep");
    let out_dir = env.root.join("shared-deadline-out");
    fs::create_dir_all(&out_dir).unwrap();

    // Shared cold build (3s) + leg build (4s) share ONE 5s deadline rather
    // than each stage getting a fresh 5s timeout (which would let both pass).
    let slow_flake = format!(
        r#"{{
  outputs = {{ self }}: let
    mk = name: body: derivation {{
      inherit name;
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" body ];
    }};
    sharedDep = mk "shared-dep" "{sleep} 3; echo shared > \"$out\"";
  in {{
    checks."{sys}" = {{
      alpha = mk "check-alpha" "{sleep} 4; cat ${{sharedDep}} > \"$out\"";
      beta = mk "check-beta" "cat ${{sharedDep}} > \"$out\"";
    }};
  }};
}}"#,
        sys = env.system,
        sleep = sleep.display(),
    );
    let slow_repo = env.make_flake("slow-multi-stage", &slow_flake);
    let ns = env.fresh_state();
    let res_p = out_dir.join("slow-result.json");
    let run_started = std::time::Instant::now();
    let slow_run = env.bin(
        &slow_repo,
        &ns,
        "",
        &[],
        &[
            "run",
            "--flake",
            slow_repo.to_str().unwrap(),
            "--run-timeout",
            "5",
            "--out",
            res_p.to_str().unwrap(),
            "--log",
            out_dir.join("slow.log").to_str().unwrap(),
        ],
    );
    assert!(
        !slow_run.status.success(),
        "combined shared (3s) + leg (4s) must exceed one 5s deadline"
    );
    assert!(
        run_started.elapsed().as_secs() < 15,
        "shared deadline took too long: {:?}",
        run_started.elapsed()
    );
    let stderr = String::from_utf8_lossy(&slow_run.stderr);
    assert!(
        stderr.contains("ran past its"),
        "expected whole-run deadline timeout on stderr, got: {stderr}"
    );
    assert!(
        !res_p.exists(),
        "join/output phase must not write {} past the run deadline",
        res_p.display()
    );
}

#[test]
fn single_job_propagates_shared_cold_build_store_fallback() {
    let env = RealEnv::new();
    let sh = sh_path();
    let repo = env.make_flake("shared-fallback", &standard_flake_nix(&env.system, &sh));
    let ns = env.fresh_state();
    let out_dir = env.root.join("shared-fallback-out");
    fs::create_dir_all(&out_dir).unwrap();

    // Shim `nix` so ONLY the first build attempt of `shared-dep.drv` hits a
    // build-store substitution failure (before `builds::drop_override` appends
    // `extra-substituters =`), causing `shared_worker_cli` to drop
    // `http://builds.invalid` and succeed cold while leg 1 sees no fallback.
    let real_nix = which("nix");
    let fake_bin = out_dir.join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    burrow_test::executable(
        fake_bin.join("nix"),
        format!(
            r#"#!{sh}
if [ "${{1:-}}" = "config" ] && [ "${{2:-}}" = "show" ] && [ "${{3:-}}" = "substituters" ]; then
  if printf '%s\n' "${{NIX_CONFIG:-}}" | grep -q '^extra-substituters =$'; then
    echo "https://cache.nixos.org"
  else
    echo "https://cache.nixos.org http://builds.invalid"
  fi
  exit 0
fi
if [ "${{1:-}}" = "build" ]; then
  for a in "$@"; do
    case "$a" in
      *shared-dep.drv*)
        if ! printf '%s\n' "${{NIX_CONFIG:-}}" | grep -q '^extra-substituters =$'; then
          echo "warning: disabling binary cache 'http://builds.invalid'" >&2
          echo "error: some substitutes for the outputs of derivation '$a' failed" >&2
          exit 1
        fi
        ;;
    esac
  done
fi
exec "{}" "$@"
"#,
            real_nix.display()
        ),
    );

    let path_with_shim = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let res_p = out_dir.join("result-shared-fallback.json");
    let sum_p = out_dir.join("summary-shared-fallback.md");
    let run = env.bin(
        &repo,
        &ns,
        "",
        &[
            ("PATH", &path_with_shim),
            ("BUILDS_SUBSTITUTER", "http://builds.invalid"),
        ],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--out",
            res_p.to_str().unwrap(),
            "--summary-out",
            sum_p.to_str().unwrap(),
            "--log",
            out_dir.join("run.log").to_str().unwrap(),
        ],
    );
    assert_ok("run (shared-cold fallback)", &run);
    let res = read_json(&res_p);
    assert_eq!(res["result"], "pass", "{res}");
    assert_eq!(
        res["degradations"],
        serde_json::json!(["degraded/builds-fallback"]),
        "{res}"
    );
    assert!(
        fs::read_to_string(&sum_p)
            .unwrap()
            .contains("degraded/builds-fallback")
    );
}

#[test]
fn single_job_propagates_bootstrap_build_store_fallback() {
    let env = RealEnv::new();
    let sh = sh_path();
    let repo = env.make_flake("bootstrap-fallback", &standard_flake_nix(&env.system, &sh));
    let ns = env.fresh_state();
    let out_dir = env.root.join("bootstrap-fallback-out");
    fs::create_dir_all(&out_dir).unwrap();

    // Warm the local store first, then run with `BUILDS_DROPPED=1` (bootstrap
    // fallback) when nothing needs building (0 shared builds, 0 legs).
    let warm_p = out_dir.join("warm.json");
    assert_ok(
        "warm run",
        &env.bin(
            &repo,
            &ns,
            "",
            &[],
            &[
                "run",
                "--flake",
                repo.to_str().unwrap(),
                "--skip",
                "agents",
                "--out",
                warm_p.to_str().unwrap(),
            ],
        ),
    );
    let res_p = out_dir.join("result-bootstrap-fallback.json");
    let run = env.bin(
        &repo,
        &ns,
        "",
        &[
            ("BUILDS_DROPPED", "1"),
            ("BUILDS_SUBSTITUTER", "http://builds.invalid"),
        ],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--out",
            res_p.to_str().unwrap(),
        ],
    );
    assert_ok("run (bootstrap fallback)", &run);
    let res = read_json(&res_p);
    assert_eq!(res["result"], "pass", "{res}");
    assert_eq!(
        res["degradations"],
        serde_json::json!(["degraded/builds-fallback"]),
        "{res}"
    );
}

fn setup_seeded_read_store_flake(env: &RealEnv, out_dir: &Path, sh: &str) -> PathBuf {
    let allow_seed = out_dir.join("allow-seed");
    fs::write(&allow_seed, "1").unwrap();
    let flake_nix = format!(
        r#"{{
  outputs = {{ self }}: let
    mk = name: body: derivation {{
      inherit name;
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" body ];
    }};
    cachedSharedIn = mk "cached-shared-in" "if [ ! -f '{allow}' ]; then echo 'must substitute cached-shared-in' >&2; exit 1; fi; echo cached-shared > \"$out\"";
    cachedLegIn = mk "cached-leg-in" "if [ ! -f '{allow}' ]; then echo 'must substitute cached-leg-in' >&2; exit 1; fi; echo cached-leg > \"$out\"";
    sharedDep = mk "shared-dep" "cat ${{cachedSharedIn}} > \"$out\"; echo shared >> \"$out\"";
  in {{
    checks."{sys}" = {{
      alpha = mk "check-alpha" "cat ${{sharedDep}} ${{cachedLegIn}} > \"$out\"; echo alpha >> \"$out\"";
      beta = mk "check-beta" "cat ${{sharedDep}} > \"$out\"; echo beta >> \"$out\"";
    }};
    packages."{sys}" = {{
      seed_shared = cachedSharedIn;
      seed_leg = cachedLegIn;
    }};
  }};
}}"#,
        sys = env.system,
        allow = allow_seed.display(),
    );
    let repo = env.make_flake("read-store-flake", &flake_nix);

    let ns_seed = env.fresh_state();
    let seed_cfg = env.base_config(&ns_seed);
    let build_seed = |attr: &str| -> String {
        let mut c = burrow_test::command(which("nix"));
        c.current_dir(&repo)
            .args([
                "build",
                "--no-link",
                "--print-out-paths",
                &format!(".#packages.{}.{attr}", env.system),
            ])
            .env("NIX_CONFIG", &seed_cfg)
            .env("NIX_STORE_DIR", &env.store)
            .env("XDG_CACHE_HOME", &ns_seed.xdg)
            .stdin(Stdio::null());
        let o = c.output().unwrap();
        assert_ok(&format!("seed {attr}"), &o);
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    };
    let seed_shared_out = build_seed("seed_shared");
    let seed_leg_out = build_seed("seed_leg");
    env.copy_to_build_store(&ns_seed, &[seed_shared_out, seed_leg_out], None);

    // Forbid cold rebuilds of the two seed inputs and wipe the local store.
    fs::remove_file(&allow_seed).unwrap();
    env.clear_store();
    repo
}

fn setup_recording_nix_shim(out_dir: &Path, sh: &str) -> (PathBuf, PathBuf) {
    let real_nix = which("nix");
    let fake_bin = out_dir.join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let env_log = out_dir.join("worker-nix-env.log");
    burrow_test::executable(
        fake_bin.join("nix"),
        format!(
            r#"#!{sh}
if [ "${{1:-}}" = "build" ]; then
  {{
    printf '===BUILD===\n'
    printf 'ARGS=%s\n' "$*"
    if [ "${{BUILDS+x}}" = "x" ]; then
      printf 'BUILDS=SET:%s\n' "$BUILDS"
    else
      printf 'BUILDS=UNSET\n'
    fi
    if [ "${{BUILDS_SUBSTITUTER+x}}" = "x" ]; then
      printf 'BUILDS_SUBSTITUTER=SET:%s\n' "$BUILDS_SUBSTITUTER"
    else
      printf 'BUILDS_SUBSTITUTER=UNSET\n'
    fi
    printf 'NIX_CONFIG_BEGIN\n%s\nNIX_CONFIG_END\n' "${{NIX_CONFIG:-}}"
  }} >> "{log}"
fi
exec "{nix}" "$@"
"#,
            log = env_log.display(),
            nix = real_nix.display(),
        ),
    );
    (fake_bin, env_log)
}

#[test]
fn single_job_forwards_read_only_build_store_to_shared_and_leg_workers() {
    let env = RealEnv::new();
    let sh = sh_path();
    let out_dir = env.root.join("read-store-forward");
    fs::create_dir_all(&out_dir).unwrap();

    // Seed two remote-only signed inputs (`cached-shared-in` and
    // `cached-leg-in`), forbid cold rebuilds, and wipe the local store so
    // `run_shared_cold` and `run_leg` must substitute them from `--build-store`.
    let repo = setup_seeded_read_store_flake(&env, &out_dir, &sh);
    let (fake_bin, env_log) = setup_recording_nix_shim(&out_dir, &sh);

    let ns_run = env.fresh_state();
    let path_with_shim = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let res_p = out_dir.join("result.json");
    let log_p = out_dir.join("run.log");
    let run = env.bin(
        &repo,
        &ns_run,
        "",
        &[("PATH", &path_with_shim)],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--build-store",
            &env.url,
            "--build-store-key",
            &env.pk,
            "--out",
            res_p.to_str().unwrap(),
            "--log",
            log_p.to_str().unwrap(),
        ],
    );
    assert_ok("run --build-store --build-store-key", &run);
    let res = read_json(&res_p);
    assert_eq!(res["result"], "pass", "{res}");

    let recorded = fs::read_to_string(&env_log).expect("worker nix build log must exist");
    let blocks: Vec<&str> = recorded
        .split("===BUILD===\n")
        .filter(|b| !b.is_empty() && !b.contains("--dry-run"))
        .collect();
    let shared_block = blocks
        .iter()
        .find(|b| b.contains("shared-dep.drv"))
        .copied()
        .unwrap_or_else(|| panic!("expected shared-dep.drv build record in:\n{recorded}"));
    let leg_block = blocks
        .iter()
        .find(|b| b.contains("check-alpha.drv"))
        .copied()
        .unwrap_or_else(|| panic!("expected check-alpha.drv build record in:\n{recorded}"));

    let want_sub = format!("extra-substituters = {}", env.url);
    let want_key = format!("extra-trusted-public-keys = {}", env.pk);
    let want_env_sub = format!("BUILDS_SUBSTITUTER=SET:{}", env.url);
    for (label, block) in [("run_shared_cold", shared_block), ("run_leg", leg_block)] {
        assert!(
            block.contains("BUILDS=UNSET\n"),
            "{label} must keep BUILDS unset:\n{block}"
        );
        assert!(
            block.contains(&want_env_sub),
            "{label} must set BUILDS_SUBSTITUTER to --build-store URL:\n{block}"
        );
        assert!(
            block.contains(&want_sub),
            "{label} must include extra-substituters in NIX_CONFIG:\n{block}"
        );
        assert!(
            block.contains(&want_key),
            "{label} must include extra-trusted-public-keys in NIX_CONFIG:\n{block}"
        );
        assert!(
            !block.contains("accept-flake-config = false"),
            "{label} must not enable store-writer NIX_CONFIG when BUILDS is unset:\n{block}"
        );
    }
}

#[test]
fn single_job_tree_source_writes_relative_outputs_in_caller_cwd() {
    let env = RealEnv::new();
    let sh = sh_path();
    let repo = env.make_flake("tree-source-repo", &standard_flake_nix(&env.system, &sh));
    let caller_dir = env.root.join("tree-source-caller");
    let runner_temp = env.root.join("tree-source-runner-temp");
    fs::create_dir_all(&caller_dir).unwrap();
    fs::create_dir_all(&runner_temp).unwrap();
    fs::write(
        caller_dir.join("gate.json"),
        r#"{"workflow":"flake-check.yml","job":"flake-check","run":"https://example.invalid/runs/42"}"#,
    )
    .unwrap();

    let ns = env.fresh_state();
    let rel_flake = format!("../{}", repo.file_name().unwrap().to_str().unwrap());
    let run = env.bin(
        &caller_dir,
        &ns,
        "",
        &[("RUNNER_TEMP", runner_temp.to_str().unwrap())],
        &[
            "run",
            "--tree-source",
            "--flake",
            &rel_flake,
            "--skip",
            "agents",
            "--gate-file",
            "gate.json",
            "--commit",
            "0123456789abcdef0123456789abcdef01234567",
            "--plan-out",
            "rel/plan.json",
            "--log",
            "rel/run.log",
            "--log-artifact",
            "flake-log",
            "--out",
            "rel/result.json",
            "--summary-out",
            "rel/summary.md",
            "--predicate-out",
            "rel/predicate.json",
            "--predicate-compact-out",
            "rel/predicate.compact.json",
            "--subject-out",
            "rel/subject.txt",
        ],
    );
    assert_ok("run --tree-source with relative outputs", &run);

    for rel in [
        "rel/plan.json",
        "rel/run.log",
        "rel/result.json",
        "rel/summary.md",
        "rel/predicate.json",
        "rel/predicate.compact.json",
        "rel/subject.txt",
    ] {
        let p = caller_dir.join(rel);
        assert!(p.is_file(), "expected {rel} at {}", p.display());
    }

    let plan = read_json(&caller_dir.join("rel/plan.json"));
    assert_eq!(plan["contract"], "burrow-flake-plan/v1", "{plan}");
    assert_eq!(plan["summary"]["checks_to_build"], 3, "{plan}");

    let log_text = fs::read_to_string(caller_dir.join("rel/run.log")).unwrap();
    assert!(
        log_text.contains("shared cold builds:") && log_text.contains("leg 1: building 3 check(s)"),
        "expected combined build log contents, got:\n{log_text}"
    );

    let res = read_json(&caller_dir.join("rel/result.json"));
    assert_eq!(res["contract"], "burrow-flake-result/v1", "{res}");
    assert_eq!(res["result"], "pass", "{res}");
    assert_eq!(res["gate"]["workflow"], "flake-check.yml", "{res}");
    assert!(
        res["log"]["sha256"].as_str().is_some_and(|s| s.len() == 64),
        "{res}"
    );

    let summary = fs::read_to_string(caller_dir.join("rel/summary.md")).unwrap();
    assert!(
        summary.contains("alpha") && summary.contains("beta"),
        "{summary}"
    );

    let pred = read_json(&caller_dir.join("rel/predicate.json"));
    assert_eq!(pred["result"], "pass", "{pred}");
    assert!(
        !fs::read_to_string(caller_dir.join("rel/predicate.compact.json"))
            .unwrap()
            .trim()
            .is_empty()
    );
    assert!(
        !fs::read_to_string(caller_dir.join("rel/subject.txt"))
            .unwrap()
            .trim()
            .is_empty()
    );
}

#[test]
fn shared_worker_exits_broken_when_report_path_is_unwritable() {
    let env = RealEnv::new();
    let sh = sh_path();
    let repo = env.make_flake("shared-report-err", &standard_flake_nix(&env.system, &sh));
    let ns = env.fresh_state();
    let out_dir = env.root.join("shared-report-err-out");
    fs::create_dir_all(&out_dir).unwrap();
    let (plan_p, digest) = plan_single_leg(&env, &repo, &ns, "", &out_dir);

    // Point `--worker-report` at an existing directory so writing the report
    // fails deterministically (EISDIR) even when the shared build succeeds.
    let unwritable_report = out_dir.join("report-is-a-dir");
    fs::create_dir_all(&unwritable_report).unwrap();
    let worker = env.bin(
        &out_dir,
        &ns,
        "",
        &[],
        &[
            "--worker",
            "shared",
            "--plan",
            plan_p.to_str().unwrap(),
            "--plan-digest",
            &digest,
            "--worker-report",
            unwritable_report.to_str().unwrap(),
        ],
    );
    assert_eq!(
        worker.status.code(),
        Some(3),
        "unwritable shared worker report must exit BROKEN (3), stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&worker.stdout),
        String::from_utf8_lossy(&worker.stderr)
    );
    let stderr = String::from_utf8_lossy(&worker.stderr);
    assert!(
        stderr.contains("couldn't write shared worker report"),
        "expected shared worker report write error on stderr, got:\n{stderr}"
    );
}

fn setup_marker_stat_shim(out_dir: &Path, sh: &str, marker: &Path) -> PathBuf {
    let real_stat = which("stat");
    let fake_bin = out_dir.join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    burrow_test::executable(
        fake_bin.join("stat"),
        format!(
            r#"#!{sh}
if [ "${{1:-}}" = "-f" ]; then
  if [ -f "{marker}" ]; then
    echo "50000 4096"
  else
    echo "100000 4096"
  fi
  exit 0
fi
exec "{stat}" "$@"
"#,
            marker = marker.display(),
            stat = real_stat.display(),
        ),
    );
    fake_bin
}

#[test]
fn single_job_samples_join_disk_after_builds_and_keeps_batch_check_durations_none() {
    let env = RealEnv::new();
    let sh = sh_path();
    let out_dir = env.root.join("join-disk-and-batch");
    fs::create_dir_all(&out_dir).unwrap();

    // Marker written by a check build; our `stat` shim drops reported free
    // disk space once this marker exists so sampling before builds yields
    // 409_600_000 while sampling immediately before join yields 204_800_000.
    let build_marker = out_dir.join("build-ran.marker");
    let flake_nix = format!(
        r#"{{
  outputs = {{ self }}: let
    mk = name: body: derivation {{
      inherit name;
      system = "{sys}";
      builder = "{sh}";
      args = [ "-c" body ];
    }};
  in {{
    checks."{sys}" = {{
      alpha = mk "check-alpha" "echo ran > '{marker}'; echo alpha > \"$out\"";
      beta = mk "check-beta" "echo beta > \"$out\"";
      agents = mk "check-agents" "echo agents > \"$out\"";
    }};
  }};
}}"#,
        sys = env.system,
        marker = build_marker.display(),
    );
    let repo = env.make_flake("join-disk-repo", &flake_nix);
    let ns = env.fresh_state();
    let fake_bin = setup_marker_stat_shim(&out_dir, &sh, &build_marker);
    let path_with_shim = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let res_p = out_dir.join("result.json");
    let sum_p = out_dir.join("summary.md");
    let run = env.bin(
        &repo,
        &ns,
        "",
        &[("PATH", &path_with_shim)],
        &[
            "run",
            "--flake",
            repo.to_str().unwrap(),
            "--skip",
            "agents",
            "--out",
            res_p.to_str().unwrap(),
            "--summary-out",
            sum_p.to_str().unwrap(),
            "--log",
            out_dir.join("run.log").to_str().unwrap(),
        ],
    );
    assert_ok("run (join disk + batch durations)", &run);
    assert!(
        build_marker.is_file(),
        "expected build marker to be written"
    );

    let res = read_json(&res_p);
    assert_eq!(res["result"], "pass", "{res}");

    // Join disk start sample must be taken after builds (not before planning/builds).
    let join_job = res["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job"] == "join")
        .unwrap();
    assert_eq!(
        join_job["disk"]["start_free_bytes"], 204_800_000,
        "join start_free_bytes must be sampled right before join, not before builds: {join_job}"
    );
    assert_eq!(
        join_job["disk"]["end_free_bytes"], 204_800_000,
        "{join_job}"
    );

    // Multi-check batch (`alpha`, `beta`) must omit per-check `duration_ms`
    // while keeping batch duration on the leg job and rendering `batch` / `-`.
    for name in ["alpha", "beta", "agents"] {
        let chk = res["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        assert!(
            chk.get("duration_ms").is_none() || chk["duration_ms"].is_null(),
            "batch/skipped check {name} must not carry a per-check duration_ms: {chk}"
        );
    }
    let summary = fs::read_to_string(&sum_p).unwrap();
    assert!(summary.contains("| `alpha` | built |"), "{summary}");
    assert!(summary.contains("| batch |"), "{summary}");
    assert!(summary.contains("| `agents` | skipped |"), "{summary}");
    assert!(summary.contains("| - |"), "{summary}");
}

fn run_stage2_exported_legs(
    env: &RealEnv,
    out_dir: &Path,
    plan_p: &Path,
    plan_digest: &str,
    drvs_p: &Path,
    drvs_digest: &str,
    plan_val: &serde_json::Value,
) -> Vec<String> {
    // Wipe local store and confirm tampered `--drvs-digest` is rejected.
    env.clear_store();
    let bad_ns = env.fresh_state();
    let bad_leg = env.bin(
        out_dir,
        &bad_ns,
        "",
        &[],
        &[
            "leg",
            "--plan",
            plan_p.to_str().unwrap(),
            "--plan-digest",
            plan_digest,
            "--leg",
            "1",
            "--import-drvs",
            drvs_p.to_str().unwrap(),
            "--drvs-digest",
            "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            "--out",
            out_dir.join("bad-leg.json").to_str().unwrap(),
            "--log",
            out_dir.join("bad-leg.log").to_str().unwrap(),
        ],
    );
    assert!(!bad_leg.status.success(), "tampered drvs digest must fail");

    let mut leg_args = Vec::new();
    for leg in plan_val["legs"].as_array().unwrap() {
        let k = leg["leg"].as_u64().unwrap();
        env.clear_store();
        let ns_leg = env.fresh_state();
        let (lr_p, ll_p) = (
            out_dir.join(format!("leg-{k}.json")),
            out_dir.join(format!("leg-{k}.log")),
        );
        assert_ok(
            &format!("leg {k}"),
            &env.bin(
                out_dir,
                &ns_leg,
                "",
                &[],
                &[
                    "leg",
                    "--plan",
                    plan_p.to_str().unwrap(),
                    "--plan-digest",
                    plan_digest,
                    "--leg",
                    &k.to_string(),
                    "--build-store",
                    &env.url,
                    "--build-store-key",
                    &env.pk,
                    "--import-drvs",
                    drvs_p.to_str().unwrap(),
                    "--drvs-digest",
                    drvs_digest,
                    "--out",
                    lr_p.to_str().unwrap(),
                    "--log",
                    ll_p.to_str().unwrap(),
                ],
            ),
        );
        leg_args.extend([
            "--leg-result".into(),
            lr_p.to_str().unwrap().into(),
            "--leg-log".into(),
            format!("{k}={}", ll_p.display()),
        ]);
    }
    leg_args
}

fn assert_stage2_join_and_predicate(
    env: &RealEnv,
    out_dir: &Path,
    plan_p: &Path,
    plan_digest: &str,
    shared_out_p: &Path,
    shared_log_p: &Path,
    leg_args: Vec<String>,
) {
    let mut join_args: Vec<String> = vec![
        "join".into(),
        "--plan".into(),
        plan_p.to_str().unwrap().into(),
        "--plan-digest".into(),
        plan_digest.to_owned(),
        "--shared-result".into(),
        shared_out_p.to_str().unwrap().into(),
        "--shared-log".into(),
        shared_log_p.to_str().unwrap().into(),
        "--skip".into(),
        "agents".into(),
        "--out".into(),
        out_dir.join("result.json").to_str().unwrap().into(),
        "--log-out".into(),
        out_dir.join("flake.log").to_str().unwrap().into(),
    ];
    join_args.extend(leg_args);

    let ns_join = env.fresh_state();
    let join_refs: Vec<&str> = join_args.iter().map(String::as_str).collect();
    assert_ok("join", &env.bin(out_dir, &ns_join, "", &[], &join_refs));

    let pred_p = out_dir.join("pred.json");
    assert_ok(
        "predicate pass",
        &env.bin(
            out_dir,
            &ns_join,
            "",
            &[],
            &[
                "predicate",
                "--result",
                out_dir.join("result.json").to_str().unwrap(),
                "--log",
                out_dir.join("flake.log").to_str().unwrap(),
                "--log-artifact",
                "flake-log-e2e",
                "--commit",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--out",
                pred_p.to_str().unwrap(),
            ],
        ),
    );
    let pred = read_json(&pred_p);
    assert_eq!(pred["result"], "pass", "{pred}");
    assert_eq!(
        pred["checks"],
        serde_json::json!(["agents", "alpha", "beta", "solo"])
    );

    let flaky_pred_p = out_dir.join("pred-flaky.json");
    assert_ok(
        "predicate flaky unfiled",
        &env.bin(
            out_dir,
            &ns_join,
            "",
            &[],
            &[
                "predicate",
                "--result",
                out_dir.join("result.json").to_str().unwrap(),
                "--log",
                out_dir.join("flake.log").to_str().unwrap(),
                "--log-artifact",
                "flake-log-e2e",
                "--commit",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "--flaky-filed",
                "false",
                "--out",
                flaky_pred_p.to_str().unwrap(),
            ],
        ),
    );
    assert_eq!(read_json(&flaky_pred_p)["result"], "error");
}

fn run_stage2_plan_and_shared(
    env: &RealEnv,
    repo: &Path,
    out_dir: &Path,
) -> (PathBuf, String, PathBuf, String, PathBuf, PathBuf) {
    let ns_plan = env.fresh_state();
    let (plan_p, digest_p, drvs_p, drvs_digest_p, roots_p) = (
        out_dir.join("plan.json"),
        out_dir.join("plan.digest"),
        out_dir.join("drvs.export"),
        out_dir.join("drvs.digest"),
        out_dir.join("roots"),
    );
    assert_ok(
        "plan --export-drvs",
        &env.bin(
            repo,
            &ns_plan,
            "",
            &[],
            &[
                "plan",
                "--max-legs",
                "2",
                "--skip",
                "agents",
                "--out",
                plan_p.to_str().unwrap(),
                "--digest-out",
                digest_p.to_str().unwrap(),
                "--export-drvs",
                drvs_p.to_str().unwrap(),
                "--drvs-digest-out",
                drvs_digest_p.to_str().unwrap(),
                "--roots-dir",
                roots_p.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        ),
    );
    let plan_digest = fs::read_to_string(&digest_p).unwrap().trim().to_owned();
    let drvs_digest = fs::read_to_string(&drvs_digest_p)
        .unwrap()
        .trim()
        .to_owned();
    assert!(
        drvs_digest.len() == 64 && drvs_digest.bytes().all(|b| b.is_ascii_hexdigit()),
        "{drvs_digest}"
    );
    let (shared_out_p, shared_log_p) = (
        out_dir.join("shared-result.json"),
        out_dir.join("shared.log"),
    );
    assert_ok(
        "shared",
        &env.bin(
            out_dir,
            &ns_plan,
            "",
            &[],
            &[
                "shared",
                "--plan",
                plan_p.to_str().unwrap(),
                "--plan-digest",
                &plan_digest,
                "--roots-dir",
                roots_p.to_str().unwrap(),
                "--log",
                shared_log_p.to_str().unwrap(),
                "--out",
                shared_out_p.to_str().unwrap(),
            ],
        ),
    );
    let plan_val = read_json(&plan_p);
    let shared_paths: Vec<String> = plan_val["shared_cold"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["outputs"].as_object().unwrap().values())
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    env.copy_to_build_store(&ns_plan, &shared_paths, None);
    (
        plan_p,
        plan_digest,
        drvs_p,
        drvs_digest,
        shared_out_p,
        shared_log_p,
    )
}

#[test]
fn stage2_export_drvs_shared_leg_join_and_predicate_roundtrip() {
    let env = RealEnv::new();
    let sh = sh_path();
    let repo = env.make_flake("stage2-e2e", &standard_flake_nix(&env.system, &sh));
    let out_dir = env.root.join("stage2-e2e-out");
    fs::create_dir_all(&out_dir).unwrap();

    let (plan_p, plan_digest, drvs_p, drvs_digest, shared_out_p, shared_log_p) =
        run_stage2_plan_and_shared(&env, &repo, &out_dir);
    let plan_val = read_json(&plan_p);
    let leg_args = run_stage2_exported_legs(
        &env,
        &out_dir,
        &plan_p,
        &plan_digest,
        &drvs_p,
        &drvs_digest,
        &plan_val,
    );
    assert_stage2_join_and_predicate(
        &env,
        &out_dir,
        &plan_p,
        &plan_digest,
        &shared_out_p,
        &shared_log_p,
        leg_args,
    );
}
