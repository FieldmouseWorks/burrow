//! End-to-end tests for `burrow-flake-check plan` with real Nix, real git
//! flakes, isolated local stores, and a local signed HTTP binary cache
//! (`burrow_test::build_store`), with no GitHub and no workflow YAML.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

fn sha256_hex(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// Real isolated Nix store + signed HTTP binary cache (`burrow_test::build_store`).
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
                "plan-test-1",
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

    fn base_config(&self, state: &Path, log: &Path) -> String {
        format!(
            "experimental-features = nix-command flakes\nstore = local?store={}&state={}&log={}\nsubstituters =\nsubstitute = true\nflake-registry =\nsandbox = false",
            self.store.display(),
            state.display(),
            log.display(),
        )
    }

    fn fresh_state(&self) -> (PathBuf, PathBuf, PathBuf) {
        let n = self.run_counter.get() + 1;
        self.run_counter.set(n);
        let s = self.root.join(format!("state-{n}"));
        let l = self.root.join(format!("log-{n}"));
        let x = self.root.join(format!("xdg-{n}"));
        fs::create_dir_all(&s).unwrap();
        fs::create_dir_all(&l).unwrap();
        fs::create_dir_all(&x).unwrap();
        (s, l, x)
    }

    fn clear_store(&self) {
        make_writable(&self.store);
        fs::remove_dir_all(&self.store).unwrap();
        fs::create_dir_all(&self.store).unwrap();
    }

    fn nix_in(
        &self,
        state: &Path,
        log: &Path,
        xdg: &Path,
        extra_cfg: &str,
        args: &[&str],
    ) -> String {
        let cfg = if extra_cfg.is_empty() {
            self.base_config(state, log)
        } else {
            format!("{}\n{extra_cfg}", self.base_config(state, log))
        };
        let mut c = burrow_test::command(which("nix"));
        c.args(args)
            .env("NIX_CONFIG", &cfg)
            .env("NIX_STORE_DIR", &self.store)
            .env("XDG_CACHE_HOME", xdg)
            .stdin(Stdio::null());
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "nix {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap()
    }

    /// Build `drvs` in the given store state, sign their outputs, copy them to
    /// `self.cache` (served by `self.url`), and optionally record store
    /// provenance metadata `<hash>.provenance.json` for each output.
    fn build_and_publish(
        &self,
        state: &Path,
        log: &Path,
        xdg: &Path,
        drvs: &[String],
        built_by: Option<&str>,
    ) -> Vec<String> {
        if drvs.is_empty() {
            return Vec::new();
        }
        let extra = format!(
            "extra-substituters = {}\nextra-trusted-public-keys = {}",
            self.url, self.pk
        );
        let targets: Vec<String> = drvs.iter().map(|d| format!("{d}^*")).collect();
        let mut build_args = vec!["build", "--no-link", "--print-out-paths"];
        build_args.extend(targets.iter().map(String::as_str));
        let out_stdout = self.nix_in(state, log, xdg, &extra, &build_args);
        let out_paths: Vec<String> = out_stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();

        // Sign and copy full closure (outputs + their runtime references) to cache.
        let mut sign_args = vec![
            "store",
            "sign",
            "-r",
            "--key-file",
            self.sk.to_str().unwrap(),
        ];
        sign_args.extend(out_paths.iter().map(String::as_str));
        self.nix_in(state, log, xdg, &extra, &sign_args);

        let dest = format!("file://{}", self.cache.display());
        let mut copy_args = vec!["copy", "--to", &dest];
        copy_args.extend(out_paths.iter().map(String::as_str));
        self.nix_in(state, log, xdg, &extra, &copy_args);

        if let Some(run) = built_by {
            for p in &out_paths {
                if let Some(base) = p.rsplit('/').next()
                    && let Some((hash, _)) = base.split_once('-')
                {
                    fs::write(
                        self.cache.join(format!("{hash}.provenance.json")),
                        serde_json::json!({ "run": run }).to_string(),
                    )
                    .unwrap();
                }
            }
        }
        out_paths
    }

    fn make_flake(&self, name: &str, body: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("flake.nix"), body).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new(which("git"))
                .arg("-C")
                .arg(&dir)
                .args([
                    "-c",
                    "user.name=plan-test",
                    "-c",
                    "user.email=plan-test@example.org",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                o.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["add", "flake.nix"]);
        git(&["commit", "-qm", "init"]);
        dir
    }

    fn update_flake(&self, dir: &Path, body: &str) {
        fs::write(dir.join("flake.nix"), body).unwrap();
        let o = Command::new(which("git"))
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=plan-test",
                "-c",
                "user.email=plan-test@example.org",
                "commit",
                "-qam",
                "update",
            ])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// Run `burrow-flake-check plan` with no GitHub env vars against the
    /// isolated store + HTTP build store, returning `(parsed_plan, raw_bytes, digest)`.
    fn run_plan(
        &self,
        flake: &Path,
        state: &Path,
        log: &Path,
        xdg: &Path,
        extra_args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> (Value, Vec<u8>, String) {
        let n = self.run_counter.get() + 1;
        self.run_counter.set(n);
        let plan_file = self.root.join(format!("plan-{n}.json"));
        let digest_file = self.root.join(format!("plan-{n}.sha256"));
        let cfg = self.base_config(state, log);
        let mut c = burrow_test::command(burrow_test::program!("burrow-flake-check"));
        c.args([
            "plan",
            "--flake",
            flake.to_str().unwrap(),
            "--build-store",
            &self.url,
            "--build-store-key",
            &self.pk,
            "--out",
            plan_file.to_str().unwrap(),
            "--digest-out",
            digest_file.to_str().unwrap(),
        ]);
        c.args(extra_args);
        c.env("NIX_CONFIG", &cfg)
            .env("NIX_STORE_DIR", &self.store)
            .env("XDG_CACHE_HOME", xdg)
            .env_remove("RUNNER_TEMP")
            .env_remove("GITHUB_OUTPUT")
            .env_remove("GITHUB_STEP_SUMMARY")
            .env_remove("BURROW_MAX_LEGS")
            .env_remove("LEGS")
            .env_remove("SKIP")
            .env_remove("BUILDS")
            .env_remove("BUILDS_SUBSTITUTER");
        for (k, v) in extra_env {
            c.env(k, v);
        }
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "burrow-flake-check plan failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        let bytes = fs::read(&plan_file).unwrap();
        let digest = fs::read_to_string(&digest_file).unwrap().trim().to_owned();
        assert_eq!(
            digest,
            sha256_hex(&bytes),
            "emitted digest must equal SHA-256 of canonical JSON file"
        );
        let stdout = String::from_utf8_lossy(&o.stdout);
        assert!(
            stdout.contains(&format!("plan_digest=sha256:{digest}")),
            "stdout missing digest: {stdout}"
        );
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        (parsed, bytes, digest)
    }
}

impl Drop for RealEnv {
    fn drop(&mut self) {
        make_writable(&self.store);
    }
}

fn assert_first_cold_plan_and_collect(plan1: &Value) -> (String, Vec<String>) {
    assert_eq!(plan1["contract"], "burrow-flake-plan/v1");
    assert_eq!(plan1["summary"]["nothing_to_build"], false);
    assert_eq!(plan1["summary"]["checks_to_build"], 3);
    assert_eq!(plan1["summary"]["leg_count"], 3);
    assert_eq!(plan1["legs"].as_array().unwrap().len(), 3);

    // shared-lib must be in shared_cold (plan job) and in NO leg's cold_drvs.
    let shared_cold = plan1["shared_cold"].as_array().unwrap();
    assert_eq!(
        shared_cold.len(),
        1,
        "expected 1 shared cold drv: {shared_cold:?}"
    );
    let shared_drv = shared_cold[0]["drv"].as_str().unwrap().to_owned();
    assert!(shared_drv.ends_with("-shared-lib.drv"), "{shared_drv}");
    assert_eq!(
        shared_cold[0]["needed_by"],
        serde_json::json!(["crate-a", "crate-b"])
    );

    let mut leg_drvs: Vec<String> = Vec::new();
    let mut seen_cold: BTreeSet<String> = BTreeSet::new();
    for leg in plan1["legs"].as_array().unwrap() {
        for d in leg["drvs"].as_array().unwrap() {
            leg_drvs.push(d.as_str().unwrap().to_owned());
        }
        for d in leg["cold_drvs"].as_array().unwrap() {
            let ds = d.as_str().unwrap().to_owned();
            assert_ne!(
                ds, shared_drv,
                "shared cold dep must not be built by any leg"
            );
            assert!(
                seen_cold.insert(ds.clone()),
                "duplicate cold drv across legs: {ds}"
            );
        }
    }
    assert_eq!(leg_drvs.len(), 3);

    // Per-output and total eval timings are recorded separately from build/queue wait.
    assert!(plan1["timing"]["eval_ms"].is_u64());
    assert!(plan1["timing"]["discovery_ms"].is_u64());
    assert!(plan1["timing"]["store_query_ms"].is_u64());
    assert!(plan1["timing"]["build_ms"].is_null());
    assert!(plan1["timing"]["queue_wait_ms"].is_null());
    for out in plan1["outputs"].as_array().unwrap() {
        assert!(out["eval_ms"].is_u64());
    }
    (shared_drv, leg_drvs)
}

fn assert_all_cached_with_provenance(plan2: &Value, expected_run: &str) {
    assert_eq!(plan2["summary"]["nothing_to_build"], true, "{plan2}");
    assert_eq!(plan2["summary"]["cached_checks"], 3);
    assert_eq!(plan2["summary"]["checks_to_build"], 0);
    assert_eq!(plan2["summary"]["shared_cold_drvs"], 0);
    assert_eq!(plan2["summary"]["leg_count"], 0);
    assert!(plan2["legs"].as_array().unwrap().is_empty());
    assert!(plan2["shared_cold"].as_array().unwrap().is_empty());
    for check in plan2["checks"].as_array().unwrap() {
        assert_eq!(check["status"], "cached");
        assert_eq!(check["cache_source"], "build_store");
        assert_eq!(check["built_by"], expected_run);
    }
}

/// Design test + shared cold dep + provenance + single-crate change:
/// 1. Plan a tree with two checks sharing a cold dependency (`shared-lib`) and
///    one independent check (`solo`): `shared-lib` is assigned only to the
///    plan job (`shared_cold`) and excluded from all legs; legs are disjoint.
/// 2. Build what the first plan asked for (shared cold deps, then legs), upload
///    to the HTTP build store with provenance, clear the local store, and plan
///    the SAME tree a second time -> second plan builds NOTHING and emits 0 legs,
///    recording provenance and per-output/total eval timings.
/// 3. Change only `solo` in the tree -> third plan builds ONLY `solo` in 1 leg
///    while the two unchanged checks stay cached in the build store.
#[test]
fn plan_shared_cold_design_test_and_single_crate_change() {
    let env = RealEnv::new();
    let sys = &env.system;
    let flake_v1 = format!(
        r#"{{
  outputs = {{ self }}:
    let
      shared = derivation {{
        name = "shared-lib";
        system = "{sys}";
        builder = "/bin/sh";
        args = [ "-c" "echo shared-v1 > $out" ];
      }};
    in {{
      checks.{sys} = {{
        crate-a = derivation {{
          name = "crate-a";
          system = "{sys}";
          builder = "/bin/sh";
          args = [ "-c" "echo a-${{shared}} > $out" ];
        }};
        crate-b = derivation {{
          name = "crate-b";
          system = "{sys}";
          builder = "/bin/sh";
          args = [ "-c" "echo b-${{shared}} > $out" ];
        }};
        solo = derivation {{
          name = "solo";
          system = "{sys}";
          builder = "/bin/sh";
          args = [ "-c" "echo solo-v1 > $out" ];
        }};
      }};
    }};
}}
"#
    );
    let flake = env.make_flake("repo", &flake_v1);
    let run_url = "https://github.com/owner/repo/actions/runs/101";

    // --- Plan 1: empty local store + empty HTTP build store ---
    let (s1, l1, x1) = env.fresh_state();
    let (plan1, _bytes1, digest1) = env.run_plan(&flake, &s1, &l1, &x1, &["--max-legs", "40"], &[]);
    let (shared_drv, leg_drvs) = assert_first_cold_plan_and_collect(&plan1);

    // Carry out Plan 1: build shared_cold first, then legs, and publish to HTTP build store.
    env.build_and_publish(&s1, &l1, &x1, &[shared_drv], Some(run_url));
    env.build_and_publish(&s1, &l1, &x1, &leg_drvs, Some(run_url));

    // --- Plan 2 (THE DESIGN TEST): clear local store completely, re-plan same tree ---
    env.clear_store();
    let (s2, l2, x2) = env.fresh_state();
    let (plan2, _bytes2, digest2) = env.run_plan(&flake, &s2, &l2, &x2, &["--max-legs", "40"], &[]);
    assert_all_cached_with_provenance(&plan2, run_url);
    assert_eq!(plan2["tree"]["git_tree"], plan1["tree"]["git_tree"]);
    assert_ne!(digest1, digest2);

    // --- Plan 3: change ONLY `solo`, verify 1 leg is planned ---
    let flake_v2 = flake_v1.replace("echo solo-v1 > $out", "echo solo-v2 > $out");
    env.update_flake(&flake, &flake_v2);
    env.clear_store();
    let (s3, l3, x3) = env.fresh_state();
    let (plan3, _bytes3, digest3) =
        env.run_plan(&flake, &s3, &l3, &x3, &[], &[("BURROW_MAX_LEGS", "36")]);
    assert_eq!(plan3["max_legs"], 36);
    assert_eq!(plan3["summary"]["nothing_to_build"], false);
    assert_eq!(plan3["summary"]["cached_checks"], 2);
    assert_eq!(plan3["summary"]["checks_to_build"], 1);
    assert_eq!(plan3["summary"]["leg_count"], 1);
    assert_eq!(plan3["legs"].as_array().unwrap().len(), 1);
    assert_eq!(plan3["legs"][0]["checks"], serde_json::json!(["solo"]));
    assert_ne!(plan3["tree"]["git_tree"], plan2["tree"]["git_tree"]);
    assert_ne!(digest3, digest2);
}

/// Verify dynamic leg cap (`--max-legs` and `BURROW_MAX_LEGS`) and cost-weighted
/// share-out across real Nix derivations with unequal cold dependency chains.
#[test]
fn plan_respects_dynamic_max_legs_and_cost_weighting() {
    let env = RealEnv::new();
    let sys = &env.system;
    let flake_src = format!(
        r#"{{
  outputs = {{ self }}:
    let
      mk = name: body: derivation {{
        inherit name;
        system = "{sys}";
        builder = "/bin/sh";
        args = [ "-c" body ];
      }};
      h1 = mk "h1" "echo h1 > $out";
      h2 = mk "h2" "echo ${{h1}} > $out";
      h3 = mk "h3" "echo ${{h2}} > $out";
      m1 = mk "m1" "echo m1 > $out";
      m2 = mk "m2" "echo ${{m1}} > $out";
    in {{
      checks.{sys} = {{
        heavy = mk "heavy" "echo ${{h3}} > $out";
        med-a = mk "med-a" "echo ${{m2}} > $out";
        med-b = mk "med-b" "echo med-b > $out";
        light = mk "light" "echo light > $out";
      }};
    }};
}}
"#
    );
    let flake = env.make_flake("weighted", &flake_src);

    // Cap = 2: heavy(4) + light(1) vs med-a(3) + med-b(1) -> balanced 5 vs 4, disjoint.
    let (s1, l1, x1) = env.fresh_state();
    let (plan2, _, _) = env.run_plan(&flake, &s1, &l1, &x1, &["--max-legs", "2"], &[]);
    assert_eq!(plan2["legs"].as_array().unwrap().len(), 2);
    let costs: Vec<u64> = plan2["legs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["cost"].as_u64().unwrap())
        .collect();
    assert_eq!(costs, [5, 4], "expected balanced costs: {plan2}");
    let mut assigned = BTreeSet::new();
    for leg in plan2["legs"].as_array().unwrap() {
        for d in leg["drvs"].as_array().unwrap() {
            assert!(assigned.insert(d.as_str().unwrap().to_owned()));
        }
    }
    assert_eq!(assigned.len(), 4);

    // Cap = 40 via BURROW_MAX_LEGS: emits min(4, 40) = 4 legs.
    let (s2, l2, x2) = env.fresh_state();
    let (plan40, _, _) = env.run_plan(&flake, &s2, &l2, &x2, &[], &[("BURROW_MAX_LEGS", "40")]);
    assert_eq!(plan40["max_legs"], 40);
    assert_eq!(plan40["legs"].as_array().unwrap().len(), 4);

    // Emit to stdout (no --out) produces valid canonical JSON whose SHA-256
    // matches stderr digest even when cgroup limits are unreadable (sandbox).
    let broken_cg = env.root.join("broken-cgroup-proc");
    fs::create_dir_all(&broken_cg).unwrap();
    fs::write(broken_cg.join("cgroup"), "bad-cgroup-line\n").unwrap();
    fs::write(broken_cg.join("mountinfo"), "").unwrap();
    let mut c = burrow_test::command(burrow_test::program!("burrow-flake-check"));
    let cfg = env.base_config(&s2, &l2);
    let out = c
        .args([
            "plan",
            "--flake",
            flake.to_str().unwrap(),
            "--max-legs",
            "2",
        ])
        .env("NIX_CONFIG", &cfg)
        .env("NIX_STORE_DIR", &env.store)
        .env("XDG_CACHE_HOME", &x2)
        .env("CGROUP_PROC", &broken_cg)
        .env_remove("RUNNER_TEMP")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("memory limit is unknown"),
        "expected memory diagnostic on stderr: {stderr}"
    );
    let expected = format!("plan_digest=sha256:{}", sha256_hex(&out.stdout));
    assert!(stderr.contains(&expected), "stderr={stderr}");
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["legs"].as_array().unwrap().len(), 2);
}

/// Verify local-store-only planning (no build store configured), `--skip`
/// handling, and evaluation/timing of non-check outputs (`packages`).
#[test]
fn plan_local_store_only_caches_built_checks_and_records_non_check_outputs() {
    let env = RealEnv::new();
    let sys = &env.system;
    let flake_src = format!(
        r#"{{
  outputs = {{ self }}: {{
    packages.{sys}.tool = derivation {{
      name = "tool-pkg";
      system = "{sys}";
      builder = "/bin/sh";
      args = [ "-c" "echo pkg > $out" ];
    }};
    checks.{sys} = {{
      local-ok = derivation {{
        name = "local-ok";
        system = "{sys}";
        builder = "/bin/sh";
        args = [ "-c" "echo ok > $out" ];
      }};
      skipped-vm = derivation {{
        name = "skipped-vm";
        system = "{sys}";
        builder = "/bin/sh";
        args = [ "-c" "exit 99" ];
      }};
    }};
  }};
}}
"#
    );
    let flake = env.make_flake("local-only", &flake_src);
    let (s1, l1, x1) = env.fresh_state();
    let cfg = env.base_config(&s1, &l1);

    // Build `local-ok` directly into the local store (never uploading anywhere).
    env.nix_in(
        &s1,
        &l1,
        &x1,
        "",
        &[
            "build",
            "--no-link",
            &format!("{}#checks.{sys}.local-ok", flake.display()),
        ],
    );

    let out = burrow_test::command(burrow_test::program!("burrow-flake-check"))
        .args([
            "plan",
            "--flake",
            flake.to_str().unwrap(),
            "--skip",
            "skipped-vm",
        ])
        .env("NIX_CONFIG", &cfg)
        .env("NIX_STORE_DIR", &env.store)
        .env("XDG_CACHE_HOME", &x1)
        .env_remove("RUNNER_TEMP")
        .env_remove("BUILDS")
        .env_remove("BUILDS_SUBSTITUTER")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["summary"]["nothing_to_build"], true);
    assert_eq!(plan["summary"]["cached_checks"], 1);
    assert_eq!(plan["summary"]["skipped_checks"], 1);
    assert_eq!(plan["summary"]["leg_count"], 0);
    assert_eq!(plan["summary"]["total_outputs"], 3);
    let local_check = plan["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "local-ok")
        .unwrap();
    assert_eq!(local_check["status"], "cached");
    assert_eq!(local_check["cache_source"], "local");
    assert!(
        plan["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["what"] == format!("packages.{sys}.tool") && o["eval_ms"].is_u64()),
        "expected non-check package output with eval_ms: {plan}"
    );
}

/// Regression test for Nix 2.36+ where `nix path-info` exits non-zero without
/// JSON whenever any requested store path does not exist: planning a flake
/// with cold checks (both all-cold and mixed cached+cold) must still succeed.
#[test]
fn plan_succeeds_when_nix_path_info_fails_on_absent_paths() {
    let env = RealEnv::new();
    let sys = &env.system;
    let flake_src = format!(
        r#"{{
  outputs = {{ self }}: {{
    checks.{sys} = {{
      cached-one = derivation {{
        name = "cached-one";
        system = "{sys}";
        builder = "/bin/sh";
        args = [ "-c" "echo ok > $out" ];
      }};
      cold-one = derivation {{
        name = "cold-one";
        system = "{sys}";
        builder = "/bin/sh";
        args = [ "-c" "echo cold > $out" ];
      }};
    }};
  }};
}}
"#
    );
    let flake = env.make_flake("strict-path-info", &flake_src);
    let (s1, l1, x1) = env.fresh_state();
    let cfg = env.base_config(&s1, &l1);

    // Wrap real `nix` so `nix path-info` exits 1 with "is not valid" and no
    // stdout if any requested path is absent (Nix 2.36 behavior).
    let real_nix = which("nix");
    let bin = env.root.join("strict-bin");
    fs::create_dir_all(&bin).unwrap();
    let wrapper = format!(
        r#"#!/bin/sh
if [ "${{1:-}}" = "path-info" ]; then
  for arg in "$@"; do
    case "$arg" in
      /*)
        if [ ! -e "$arg" ]; then
          echo "error: path '$arg' is not valid" >&2
          exit 1
        fi
        ;;
    esac
  done
fi
exec "{}" "$@"
"#,
        real_nix.display()
    );
    burrow_test::executable(bin.join("nix"), wrapper);
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let strict_path = format!("{}:{orig_path}", bin.display());

    // 1. All checks cold (normal first-run case): succeeds and plans 2 legs.
    let out1 = burrow_test::command(burrow_test::program!("burrow-flake-check"))
        .args(["plan", "--flake", flake.to_str().unwrap()])
        .env("PATH", &strict_path)
        .env("NIX_CONFIG", &cfg)
        .env("NIX_STORE_DIR", &env.store)
        .env("XDG_CACHE_HOME", &x1)
        .env_remove("RUNNER_TEMP")
        .env_remove("BUILDS")
        .env_remove("BUILDS_SUBSTITUTER")
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "all-cold plan failed under strict nix path-info:\nstderr:\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let plan1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(plan1["summary"]["checks_to_build"], 2);
    assert_eq!(plan1["summary"]["leg_count"], 2);

    // 2. Build one check locally -> mixed cached + cold succeeds and plans 1 leg.
    env.nix_in(
        &s1,
        &l1,
        &x1,
        "",
        &[
            "build",
            "--no-link",
            &format!("{}#checks.{sys}.cached-one", flake.display()),
        ],
    );
    let out2 = burrow_test::command(burrow_test::program!("burrow-flake-check"))
        .args(["plan", "--flake", flake.to_str().unwrap()])
        .env("PATH", &strict_path)
        .env("NIX_CONFIG", &cfg)
        .env("NIX_STORE_DIR", &env.store)
        .env("XDG_CACHE_HOME", &x1)
        .env_remove("RUNNER_TEMP")
        .env_remove("BUILDS")
        .env_remove("BUILDS_SUBSTITUTER")
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "mixed plan failed under strict nix path-info:\nstderr:\n{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let plan2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(plan2["summary"]["cached_checks"], 1);
    assert_eq!(plan2["summary"]["checks_to_build"], 1);
    assert_eq!(plan2["summary"]["leg_count"], 1);
}

/// Regression test: query options on `--build-store` (such as `?trusted=true`)
/// must be preserved when passed to Nix while provenance lookup still strips
/// query options to fetch `<hash>.provenance.json`.
#[test]
fn plan_preserves_build_store_query_options_such_as_trusted() {
    let env = RealEnv::new();
    let sys = &env.system;
    let flake_src = format!(
        r#"{{
  outputs = {{ self }}: {{
    checks.{sys}.unsigned-ok = derivation {{
      name = "unsigned-ok";
      system = "{sys}";
      builder = "/bin/sh";
      args = [ "-c" "echo unsigned > $out" ];
    }};
  }};
}}
"#
    );
    let flake = env.make_flake("trusted-query", &flake_src);
    let (s1, l1, x1) = env.fresh_state();

    // Build and copy UNSIGNED to the HTTP build store (no `nix store sign`).
    let out_path = env
        .nix_in(
            &s1,
            &l1,
            &x1,
            "",
            &[
                "build",
                "--no-link",
                "--print-out-paths",
                &format!("{}#checks.{sys}.unsigned-ok", flake.display()),
            ],
        )
        .trim()
        .to_owned();
    let dest = format!("file://{}", env.cache.display());
    env.nix_in(&s1, &l1, &x1, "", &["copy", "--to", &dest, &out_path]);
    if let Some(base) = out_path.rsplit('/').next()
        && let Some((hash, _)) = base.split_once('-')
    {
        fs::write(
            env.cache.join(format!("{hash}.provenance.json")),
            r#"{"run":"https://github.com/owner/repo/actions/runs/555"}"#,
        )
        .unwrap();
    }

    // Clear the local store and plan against `<url>?trusted=true` with
    // `require-sigs = true` and no signing key: only preserving `?trusted=true`
    // allows Nix to accept the unsigned cache entry.
    env.clear_store();
    let (s2, l2, x2) = env.fresh_state();
    let cfg = format!("{}\nrequire-sigs = true", env.base_config(&s2, &l2));
    let trusted_url = format!("{}?trusted=true", env.url);
    let out = burrow_test::command(burrow_test::program!("burrow-flake-check"))
        .args([
            "plan",
            "--flake",
            flake.to_str().unwrap(),
            "--build-store",
            &trusted_url,
        ])
        .env("NIX_CONFIG", &cfg)
        .env("NIX_STORE_DIR", &env.store)
        .env("XDG_CACHE_HOME", &x2)
        .env_remove("RUNNER_TEMP")
        .env_remove("BUILDS")
        .env_remove("BUILDS_SUBSTITUTER")
        .env_remove("BURROW_BUILDS_PUBLIC_KEY")
        .env_remove("BUILDS_PUBLIC_KEY")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["store"]["build_store"], trusted_url);
    assert_eq!(plan["summary"]["nothing_to_build"], true, "{plan}");
    assert_eq!(plan["summary"]["cached_checks"], 1);
    assert_eq!(plan["summary"]["leg_count"], 0);
    assert_eq!(plan["checks"][0]["status"], "cached");
    assert_eq!(plan["checks"][0]["cache_source"], "build_store");
    assert_eq!(
        plan["checks"][0]["built_by"],
        "https://github.com/owner/repo/actions/runs/555"
    );
}
