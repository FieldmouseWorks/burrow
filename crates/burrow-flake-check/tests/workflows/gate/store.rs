//! End-to-end build store substitution with real Nix and a local signed HTTP
//! binary cache (`burrow_test::build_store`):
//! - a leg substitutes a signed check from the store using `check`'s
//!   `install-nix-action` `extra_nix_config`, without running its failing
//!   builder and with no restore step;
//! - the negative job substitutes a check's signed dependency from the store
//!   using `negative`'s `install-nix-action` `extra_nix_config`, without
//!   running its failing builder and with no restore step;
//! - when the store is down (either skipped after `soft/builds` fails, or
//!   unreachable / serving a corrupt NAR mid-run without global `fallback = true`),
//!   a run drops only the build store and builds cold;
//! - when an upstream cache (like `cache.nixos.org`) fails transiently, Nix
//!   never falls back to building from source (`stage0-posix`); the runner
//!   retries in a fresh Nix process and passes once the cache recovers;
//! - a leg with `BUILDS` set still refuses a flake's own `nixConfig` and
//!   enforces `sandbox = true`.

use std::io::Write as _;
use std::process::Stdio;

use super::*;
use crate::expr::{Ctx, V, value};

/// Render `extra_nix_config` from `job`'s `cachix/install-nix-action` step
/// for the given store variables and `soft/builds` outcome.
fn extra_nix_config(job_name: &str, url: &str, key: &str, probe_outcome: &str) -> String {
    let wf = workflow(".github/workflows/flake-check.yml");
    let job = &wf["jobs"][job_name];
    let install = crate::harness::steps(job)
        .iter()
        .find(|s| {
            s["uses"]
                .as_str()
                .is_some_and(|u| u.starts_with("cachix/install-nix-action@"))
        })
        .expect("install-nix-action");
    let c: Ctx = [
        ("vars.BURROW_BUILDS_URL", V::from(url)),
        ("vars.BURROW_BUILDS_PUBLIC_KEY", V::from(key)),
        ("steps.builds.outcome", V::from(probe_outcome)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    value(text(&install["with"]["extra_nix_config"]), &c).text()
}

/// Real Nix on a non-diverted local store of its own (no `nix build` stub)
/// with a signed HTTP binary cache beside it. Using `local?store=...` rather
/// than a chroot store (`local?root=...`) keeps `realStoreDir == storeDir`,
/// so Nix can build cold derivations inside a Nix build sandbox where nested
/// namespaces are unavailable.
struct RealStore {
    s: Scratch,
    store: PathBuf,
    state: PathBuf,
    log: PathBuf,
    cache: PathBuf,
    sk: PathBuf,
    pk: String,
    system: String,
}

impl RealStore {
    fn new() -> Self {
        let s = Scratch::default();
        let store = s.join("store");
        let state = s.join("state");
        let log = s.join("log");
        let cache = s.join("cache");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&log).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let store = store.canonicalize().unwrap();
        let cfg = format!(
            "experimental-features = nix-command flakes\nstore = local?store={}&state={}&log={}\nsubstituters =\nsubstitute = true\nflake-registry =\nsandbox = false",
            store.display(),
            state.display(),
            log.display(),
        );
        let run = |program: &str, args: &[&str]| {
            let mut c = s.command(which(program));
            c.args(args)
                .env("NIX_CONFIG", &cfg)
                .env("NIX_STORE_DIR", &store)
                .env("XDG_CACHE_HOME", s.join("xdg-cache"))
                .stdin(Stdio::null());
            let o = output(c);
            assert!(
                o.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8(o.stdout).unwrap().trim().to_owned()
        };
        let system = run("nix", &["config", "show", "system"]);
        let (sk, pk_file) = (s.join("sk"), s.join("pk"));
        run(
            "nix-store",
            &[
                "--generate-binary-cache-key",
                "machine-1",
                sk.to_str().unwrap(),
                pk_file.to_str().unwrap(),
            ],
        );
        let pk = read(&pk_file).trim().to_owned();
        write(
            &cache.join("nix-cache-info"),
            &format!("StoreDir: {}\n", store.display()),
        );
        Self {
            s,
            store,
            state,
            log,
            cache,
            sk,
            pk,
            system,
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

    /// Remove every entry from `self.store` so the next isolated run starts
    /// with an empty store directory and its own fresh state/log directories.
    fn clear_store(&self) {
        make_writable(&self.store);
        fs::remove_dir_all(&self.store).unwrap();
        fs::create_dir_all(&self.store).unwrap();
    }

    /// Pre-populate and sign the output of `drv` in `self.cache`, then
    /// delete it from the helper store so only the HTTP build store has it.
    fn populate_signed(&self, drv: &str, contents: &str) -> String {
        self.populate_signed_with(drv, |dst| {
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            write(dst, contents);
        })
    }

    /// Pre-populate and sign a directory output holding `bin/<name>` in
    /// `self.cache`, then delete it from the helper store so only the HTTP
    /// build store has it.
    fn populate_signed_bin(&self, drv: &str, name: &str, script_body: &str) -> String {
        self.populate_signed_with(drv, |dst| {
            fs::create_dir_all(dst.join("bin")).unwrap();
            crate::harness::executable(&dst.join("bin").join(name), script_body);
        })
    }

    fn populate_signed_with(&self, drv: &str, build_output: impl FnOnce(&Path)) -> String {
        let cfg = self.base_config(&self.state, &self.log);
        let run = |program: &str, args: &[&str]| {
            let mut c = self.s.command(which(program));
            c.args(args)
                .env("NIX_CONFIG", &cfg)
                .env("NIX_STORE_DIR", &self.store)
                .env("XDG_CACHE_HOME", self.s.join("xdg-cache"))
                .stdin(Stdio::null());
            let o = output(c);
            assert!(
                o.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8(o.stdout).unwrap().trim().to_owned()
        };
        let out = run("nix-store", &["--query", "--outputs", drv]);
        build_output(Path::new(&out));
        let mut reg = self
            .s
            .command(which("nix-store"))
            .args(["--register-validity", "--reregister"])
            .env("NIX_CONFIG", &cfg)
            .env("NIX_STORE_DIR", &self.store)
            .env("XDG_CACHE_HOME", self.s.join("xdg-cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(reg.stdin.take().unwrap(), "{out}\n\n0").unwrap();
        let reg = reg.wait_with_output().unwrap();
        assert!(
            reg.status.success(),
            "register-validity: {}",
            String::from_utf8_lossy(&reg.stderr)
        );
        run(
            "nix",
            &[
                "store",
                "sign",
                "--key-file",
                self.sk.to_str().unwrap(),
                &out,
            ],
        );
        run(
            "nix",
            &[
                "copy",
                "--to",
                &format!("file://{}", self.cache.display()),
                &out,
            ],
        );
        run("nix", &["store", "delete", &out]);
        out
    }

    fn instantiate(&self, expr: &str) -> String {
        let mut c = self.s.command(which("nix-instantiate"));
        c.args(["--expr", expr])
            .env("NIX_CONFIG", self.base_config(&self.state, &self.log))
            .env("NIX_STORE_DIR", &self.store)
            .env("XDG_CACHE_HOME", self.s.join("xdg-cache"))
            .stdin(Stdio::null());
        let o = output(c);
        assert!(
            o.status.success(),
            "nix-instantiate: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8(o.stdout).unwrap().trim().to_owned()
    }

    /// Stub only `nix build ...#burrow-flake-check` so `run.sh` and
    /// `negative.sh` run the workspace's runner while every other `nix` call
    /// uses REAL `nix`.
    fn stub_runner(&self) {
        let hook = crate::harness::runner_build_hook(&self.s);
        let real_nix = which("nix");
        self.s.stub(
            "nix",
            &format!("{hook}exec {} \"$@\"\n", real_nix.display()),
        );
    }
}

impl Drop for RealStore {
    fn drop(&mut self) {
        make_writable(&self.store);
    }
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

/// Stage 2 `plan` + `leg`: `plan` evaluates once and exports the `.drv`
/// closure, then `leg` starts with a cleared store, imports the `.drv`
/// archive, substitutes `from-store` from the HTTP store via `leg`'s
/// `install-nix-action` `extra_nix_config`, and builds `cold` locally, with
/// no restore step.
fn assert_leg_substitutes_from_store(
    rs: &RealStore,
    wf: &yaml_serde::Value,
    url: &str,
    cached_expr: &str,
    cached_out: &str,
) {
    let system = &rs.system;
    let leg_flake = rs.s.join("leg-flake");
    fs::create_dir_all(&leg_flake).unwrap();
    write(
        &leg_flake.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}:
    let
      dep = {cached_expr};
    in {{
      checks.{system}.cold = derivation {{
        name = "cold";
        system = "{system}";
        builder = "/bin/sh";
        args = [ "-c" "[ -f ${{dep}} ] && echo cold > $out" ];
      }};
    }};
}}
"#
        ),
    );
    rs.s.git(&leg_flake, &["init", "-q"]);
    rs.s.git(&leg_flake, &["add", "flake.nix"]);
    rs.s.git(&leg_flake, &["commit", "-qm", "flake"]);

    rs.clear_store();
    let plan_cfg = format!(
        "{}\n{}",
        rs.base_config(&rs.s.join("plan-state"), &rs.s.join("plan-log")),
        extra_nix_config("plan", url, &rs.pk, "success")
    );
    let plan_temp = rs.s.mkdtemp();
    let planned = rs.s.bash(
        script(step(&wf["jobs"]["plan"], "plan")),
        &leg_flake,
        &[
            ("NIX_CONFIG", &plan_cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            ("XDG_CACHE_HOME", rs.s.join("plan-xdg").to_str().unwrap()),
            ("SKIP", ""),
            ("LEGS", "2"),
            ("BURROW_MAX_LEGS", ""),
            ("TREE_SOURCE", "false"),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", ""),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ("RUNNER_TEMP", plan_temp.to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
        ],
    );
    assert_eq!(planned.code, 0, "plan failed:\n{}", planned.said());
    let plan_outs: std::collections::BTreeMap<&str, &str> = planned
        .outputs
        .lines()
        .filter_map(|l| l.split_once('='))
        .collect();
    assert_eq!(plan_outs["legs"], "[1]", "{plan_outs:?}");

    // Clear the store completely before running the build-only leg to prove
    // `.drv` import + build-store substitution work from an empty VM store.
    rs.clear_store();
    let leg_cfg = format!(
        "{}\n{}",
        rs.base_config(&rs.s.join("leg-state"), &rs.s.join("leg-log")),
        extra_nix_config("leg", url, &rs.pk, "success")
    );
    let leg_temp = rs.s.mkdtemp();
    fs::create_dir_all(leg_temp.join("plan")).unwrap();
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/plan.json"),
        leg_temp.join("plan/plan.json"),
    );
    burrow_test::copy_file(
        plan_temp.join("plan-artifact/drvs.export"),
        leg_temp.join("plan/drvs.export"),
    );
    let ran = rs.s.bash(
        script(step(&wf["jobs"]["leg"], "leg")),
        &leg_flake,
        &[
            ("NIX_CONFIG", &leg_cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            ("XDG_CACHE_HOME", rs.s.join("leg-xdg").to_str().unwrap()),
            ("PLAN_DIGEST", plan_outs["digest"]),
            ("DRVS_DIGEST", plan_outs["drvs-digest"]),
            ("LEG", "1"),
            ("TREE", plan_outs["tree"]),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", ""),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ("RUNNER_TEMP", leg_temp.to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
        ],
    );
    assert_eq!(ran.code, 0, "leg failed to substitute:\n{}", ran.said());
    assert!(
        Path::new(cached_out).is_file(),
        "cached output wasn't substituted into leg store:\n{}",
        ran.said()
    );
}

/// Prepare a base+PR checkout where `checks.<system>.t` depends on
/// `cached_expr` and fails on the base's code when run with the PR's test.
fn prepare_negative_repo(rs: &RealStore, cached_expr: &str) -> (PathBuf, String) {
    let system = &rs.system;
    let origin = rs.s.join("neg-origin");
    fs::create_dir_all(&origin).unwrap();
    write(
        &origin.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}:
    let
      copy = path: builtins.path {{ inherit path; name = baseNameOf path; }};
      dep = {cached_expr};
    in {{
      checks.{system}.t = derivation {{
        name = "t";
        system = "{system}";
        builder = "/bin/sh";
        args = [ "-c" "[ -f ${{dep}} ] && read -r a < ${{copy ./lib.txt}} && read -r b < ${{copy ./tests/want.txt}} && [ \"$a\" = \"$b\" ] && echo ok > $out" ];
      }};
    }};
}}
"#
        ),
    );
    write(&origin.join("lib.txt"), "1\n");
    write(&origin.join("tests/want.txt"), "1\n");
    rs.s.git(&origin, &["init", "-q"]);
    rs.s.git(&origin, &["add", "-A"]);
    rs.s.git(&origin, &["commit", "-qm", "main"]);
    let co = rs.s.join("neg-co");
    rs.s.git(
        rs.s.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            co.to_str().unwrap(),
        ],
    );
    rs.s.git(&origin, &["checkout", "-q", "-b", "pr"]);
    write(&origin.join("lib.txt"), "2\n");
    write(&origin.join("tests/want.txt"), "2\n");
    rs.s.git(&origin, &["add", "-A"]);
    rs.s.git(&origin, &["commit", "-qm", "pr"]);
    let head = rs.s.git(&origin, &["rev-parse", "HEAD"]);
    rs.s.git(
        &co,
        &[
            "fetch",
            "-q",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    rs.s.git(&co, &["checkout", "-q", "--detach", &head]);
    (co, head)
}

/// The negative job substitutes `from-store` as a check dependency from the
/// HTTP build store, with no restore step, while failing the PR's new test on
/// the base's code.
fn assert_negative_substitutes_from_store(
    rs: &RealStore,
    wf: &yaml_serde::Value,
    url: &str,
    cached_expr: &str,
    cached_out: &str,
) {
    let (co, head) = prepare_negative_repo(rs, cached_expr);
    rs.clear_store();
    let neg_cfg = format!(
        "{}\n{}",
        rs.base_config(&rs.s.join("neg-state"), &rs.s.join("neg-log")),
        extra_nix_config("negative", url, &rs.pk, "success")
    );
    let neg_temp = rs.s.mkdtemp();
    let neg_job = &wf["jobs"]["negative"];
    let paths = rs.s.bash(
        script(step(neg_job, "paths")),
        &co,
        &[
            ("NIX_CONFIG", &neg_cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            ("XDG_CACHE_HOME", rs.s.join("neg-xdg").to_str().unwrap()),
            ("RUNNER_TEMP", neg_temp.to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
            ("BASE", "main"),
            ("HEAD_SHA", &head),
            ("SKIP", ""),
            ("PATHS_ONLY", "true"),
        ],
    );
    assert_eq!(paths.code, 0, "{}", paths.said());
    assert!(paths.outputs.contains("needs=true"), "{}", paths.outputs);
    let neg = rs.s.bash(
        script(step(neg_job, "negative")),
        &co,
        &[
            ("NIX_CONFIG", &neg_cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            ("XDG_CACHE_HOME", rs.s.join("neg-xdg").to_str().unwrap()),
            ("RUNNER_TEMP", neg_temp.to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
            ("BASE", "main"),
            ("HEAD_SHA", &head),
            ("SKIP", ""),
            ("PATHS_ONLY", "false"),
        ],
    );
    assert_eq!(
        neg.code,
        0,
        "negative failed to substitute:\n{}",
        neg.said()
    );
    let found: serde_json::Value =
        serde_json::from_str(&read(&neg_temp.join("negative.json"))).unwrap();
    assert_eq!(found["result"], "fail", "{found}");
    assert!(
        Path::new(cached_out).is_file(),
        "dep wasn't substituted into negative store:\n{}",
        neg.said()
    );
}

/// Both a leg (`check`) and the negative (`negative`) substitute signed
/// outputs from the HTTP build store using their job's `install-nix-action`
/// `extra_nix_config`, with no restore step: the pre-populated derivation's
/// builder exits 42 if ever executed, so passing proves substitution.
#[test]
fn a_leg_and_the_negative_substitute_from_the_store_with_no_restore_step() {
    let rs = RealStore::new();
    rs.stub_runner();
    let system = &rs.system;

    // A derivation whose builder fails if executed: only substitution from
    // the signed build store can realise it.
    let cached_expr = format!(
        r#"derivation {{ name = "from-store"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "exit 42" ]; }}"#
    );
    let cached_drv = rs.instantiate(&cached_expr);
    let cached_out = rs.populate_signed(&cached_drv, "substituted from build store\n");
    let url = burrow_test::build_store(&rs.cache);
    let wf = workflow(".github/workflows/flake-check.yml");

    assert_leg_substitutes_from_store(&rs, &wf, &url, &cached_expr, &cached_out);
    assert_negative_substitutes_from_store(&rs, &wf, &url, &cached_expr, &cached_out);
}

/// When the build store is unreachable—both when `soft/builds` fails and
/// omits it from `extra_nix_config`, when the store drops mid-run, and when
/// a narinfo is served but its NAR fails to download—a leg drops only the
/// build store, builds cold without global `fallback = true`, and passes.
#[test]
fn the_store_down_builds_cold() {
    let rs = RealStore::new();
    rs.stub_runner();
    let system = &rs.system;
    // A cold dependency whose signed narinfo is in the build store with a
    // truncated NAR, while the check itself is cold (not in the build store):
    // under Stage 2, a check whose own output is in the build store is cached
    // and skipped, whereas a cold check fetching a corrupt dependency NAR
    // must drop only the build store and retry cold without global fallback.
    let dep_expr = format!(
        r#"derivation {{ name = "dep"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "echo dep-cold > $out" ]; }}"#
    );
    let cold_expr = format!(
        r#"derivation {{ name = "cold"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "read -r x < ${{({dep_expr})}} && echo \"$x\" > $out" ]; }}"#
    );
    let flake = rs.s.join("cold-flake");
    fs::create_dir_all(&flake).unwrap();
    write(
        &flake.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}: {{
    checks.{system}.cold = {cold_expr};
  }};
}}
"#
        ),
    );
    rs.s.git(&flake, &["init", "-q"]);
    rs.s.git(&flake, &["add", "flake.nix"]);
    rs.s.git(&flake, &["commit", "-qm", "flake"]);

    let dep_drv = rs.instantiate(&dep_expr);
    rs.populate_signed(&dep_drv, "from-cache\n");
    for entry in fs::read_dir(rs.cache.join("nar")).unwrap() {
        write(&entry.unwrap().path(), "truncated");
    }
    let broken_nar_url = burrow_test::build_store(&rs.cache);

    let closed = burrow_test::ClosedPort::new();
    let down_url = format!("http://{}/builds", closed.addr());
    let wf = workflow(".github/workflows/flake-check.yml");

    // Case A: probe failed -> extra_nix_config omits the dead store;
    // Case B: probe succeeded earlier, store died mid-run -> builds cold;
    // Case C: narinfo served, NAR download fails -> runner drops build store
    //         and retries cold; soft/builds-fallback flags the degradation.
    for (case, url, probe_outcome, expect_cold_msg) in [
        ("probe-failed", down_url.as_str(), "failure", true),
        ("mid-run-drop", down_url.as_str(), "success", true),
        ("nar-fails", broken_nar_url.as_str(), "success", false),
    ] {
        rs.clear_store();
        let cfg = format!(
            "{}\nconnect-timeout = 2\ndownload-attempts = 1\n{}",
            rs.base_config(
                &rs.s.join(&format!("state-{case}")),
                &rs.s.join(&format!("log-{case}")),
            ),
            extra_nix_config("leg", url, &rs.pk, probe_outcome)
        );
        let builds_sub = if probe_outcome == "success" { url } else { "" };
        let temp = rs.s.mkdtemp();
        let ran = rs.s.bash(
            script(step(&wf["jobs"]["check"], "gate")),
            &flake,
            &[
                ("NIX_CONFIG", &cfg),
                ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
                (
                    "XDG_CACHE_HOME",
                    rs.s.join(&format!("xdg-{case}")).to_str().unwrap(),
                ),
                ("SKIP", ""),
                ("TREE_SOURCE", "false"),
                ("BUILDS", ""),
                ("BUILDS_SUBSTITUTER", builds_sub),
                ("BURROW_BUILDS_PUBLIC_KEY", ""),
                ("RUNNER_TEMP", temp.to_str().unwrap()),
                ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
            ],
        );
        assert_eq!(ran.code, 0, "{case} failed to build cold:\n{}", ran.said());
        if expect_cold_msg {
            assert!(
                ran.said().contains("cold build: 2 derivations"),
                "{case}:\n{}",
                ran.said()
            );
        }
        if case == "nar-fails" {
            let fb = rs.s.bash(
                script(step(&wf["jobs"]["leg"], "builds-fallback")),
                &flake,
                &[
                    ("BUILDS", url),
                    ("LOG", temp.join("flake.log").to_str().unwrap()),
                ],
            );
            assert_ne!(
                fb.code,
                0,
                "nar-fails did not trigger builds-fallback:\n{}",
                read(&temp.join("flake.log"))
            );
        }
    }
}

/// Move signed narinfos and NARs from `src` into `dst`, keeping `nix-cache-info`
/// in both caches so `src` stays a healthy (empty) binary cache.
fn move_cache_entries(src: &Path, dst: &Path) {
    fs::create_dir_all(dst.join("nar")).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            burrow_test::copy_file(&p, dst.join(p.file_name().unwrap()));
            if p.file_name().unwrap() != "nix-cache-info" {
                fs::remove_file(&p).unwrap();
            }
        }
    }
    for entry in fs::read_dir(src.join("nar")).unwrap() {
        let p = entry.unwrap().path();
        burrow_test::copy_file(&p, dst.join("nar").join(p.file_name().unwrap()));
        fs::remove_file(&p).unwrap();
    }
}

/// Serve a binary cache directory over HTTP where the first `fail_nars`
/// `/nar/*` requests return HTTP 503 and subsequent requests succeed.
fn flaky_upstream_store(cache: &Path, fail_nars: usize) -> String {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let root = cache.to_path_buf();
    let remaining = Arc::new(AtomicUsize::new(fail_nars));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req = String::new();
            if reader.read_line(&mut req).unwrap_or(0) == 0 {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let raw_path = req.split_whitespace().nth(1).unwrap_or("/");
            let rel = raw_path
                .split('?')
                .next()
                .unwrap_or("/")
                .trim_start_matches('/');
            if rel.starts_with("nar/")
                && remaining
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
            {
                let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            let file = root.join(rel);
            match fs::read(&file) {
                Ok(body) => {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes());
                    let _ = stream.write_all(&body);
                }
                Err(_) => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        }
    });
    format!("http://{addr}")
}

/// Regression test for #1650: with a healthy build store configured, a
/// transient upstream cache (`cache.nixos.org`-like) NAR failure must NOT
/// fall back to building an unbuildable bootstrap derivation from source
/// (like `stage0-posix`). Instead, the runner retries substitution in a fresh
/// Nix process, passes once the upstream cache recovers, and does NOT raise
/// `degraded/builds-fallback` against the healthy build store.
#[test]
fn transient_upstream_cache_failure_retries_without_bootstrapping_from_source() {
    let rs = RealStore::new();
    rs.stub_runner();
    let system = &rs.system;

    // A bootstrap derivation whose builder always fails (standing in for
    // `stage0-posix`, which cannot be built cold without cache.nixos.org).
    let stage0_expr = format!(
        r#"derivation {{ name = "stage0-posix"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "echo stage0-bootstrap-attempted >&2; exit 42" ]; }}"#
    );
    let stage0_drv = rs.instantiate(&stage0_expr);
    let stage0_out = rs.populate_signed(&stage0_drv, "stage0-from-upstream\n");

    // Copy the signed stage0 output into a separate upstream cache directory,
    // leaving the build store cache empty (healthy, just a miss).
    let upstream_cache = rs.s.join("upstream-cache");
    move_cache_entries(&rs.cache, &upstream_cache);

    // Upstream fails its first NAR download (503), then succeeds on retry.
    let upstream_url = flaky_upstream_store(&upstream_cache, 1);
    let builds_url = burrow_test::build_store(&rs.cache);

    let flake = rs.s.join("upstream-flake");
    fs::create_dir_all(&flake).unwrap();
    write(
        &flake.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}: let
    stage0 = {stage0_expr};
  in {{
    checks.{system}.ok = derivation {{
      name = "uses-stage0";
      system = "{system}";
      builder = "/bin/sh";
      args = [ "-c" "read -r x < ${{stage0}} && echo \"$x\" > $out" ];
    }};
  }};
}}
"#
        ),
    );
    rs.s.git(&flake, &["init", "-q"]);
    rs.s.git(&flake, &["add", "flake.nix"]);
    rs.s.git(&flake, &["commit", "-qm", "flake"]);

    rs.clear_store();
    let wf = workflow(".github/workflows/flake-check.yml");
    let cfg = format!(
        "experimental-features = nix-command flakes\nstore = local?store={}&state={}&log={}\nsubstituters = {upstream_url}\ntrusted-public-keys = {}\nsubstitute = true\nflake-registry =\nsandbox = false\nconnect-timeout = 2\ndownload-attempts = 1\n{}",
        rs.store.display(),
        rs.s.join("state-up").display(),
        rs.s.join("log-up").display(),
        rs.pk,
        extra_nix_config("leg", &builds_url, &rs.pk, "success")
    );
    let temp = rs.s.mkdtemp();
    let ran = rs.s.bash(
        script(step(&wf["jobs"]["check"], "gate")),
        &flake,
        &[
            ("NIX_CONFIG", &cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            ("XDG_CACHE_HOME", rs.s.join("xdg-up").to_str().unwrap()),
            ("SKIP", ""),
            ("TREE_SOURCE", "false"),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", &builds_url),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
        ],
    );
    assert_eq!(
        ran.code,
        0,
        "transient upstream cache failure failed the leg:\n{}",
        ran.said()
    );
    assert!(
        !ran.said().contains("stage0-bootstrap-attempted"),
        "Nix fell back to building stage0 from source:\n{}",
        ran.said()
    );
    assert!(
        ran.said()
            .contains("failed transiently during substitution; retrying"),
        "expected transient upstream retry log:\n{}",
        ran.said()
    );
    assert!(
        Path::new(&stage0_out).is_file(),
        "stage0 was not substituted from upstream:\n{}",
        ran.said()
    );
    // Healthy build store must NOT trigger degraded/builds-fallback.
    let fb = rs.s.bash(
        script(step(&wf["jobs"]["leg"], "builds-fallback")),
        &flake,
        &[
            ("BUILDS", &builds_url),
            ("LOG", temp.join("flake.log").to_str().unwrap()),
        ],
    );
    assert_eq!(
        fb.code,
        0,
        "healthy build store falsely triggered builds-fallback:\n{}",
        fb.said()
    );
}

/// When the build store serves a corrupt NAR while an upstream cache holds an
/// unbuildable dependency (`stage0-posix`-like), the runner drops ONLY the
/// build store, keeps substituting from the upstream cache, builds the check
/// cold, and triggers `degraded/builds-fallback`.
#[test]
fn build_store_nar_failure_drops_only_build_store_and_keeps_upstream_cache() {
    let rs = RealStore::new();
    rs.stub_runner();
    let system = &rs.system;

    let stage0_expr = format!(
        r#"derivation {{ name = "stage0-posix"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "echo stage0-bootstrap-attempted >&2; exit 42" ]; }}"#
    );
    let stage0_drv = rs.instantiate(&stage0_expr);
    rs.populate_signed(&stage0_drv, "stage0-ok\n");

    let upstream_cache = rs.s.join("upstream-cache");
    move_cache_entries(&rs.cache, &upstream_cache);

    // Build store has a signed narinfo for `mid` (a dependency of the check)
    // with a truncated NAR, while the check itself is cold and needs building.
    let mid_expr = format!(
        r#"derivation {{ name = "uses-stage0"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "read -r x < ${{({stage0_expr})}} && echo \"$x\" > $out" ]; }}"#
    );
    let mid_drv = rs.instantiate(&mid_expr);
    rs.populate_signed(&mid_drv, "stale-cache\n");
    for entry in fs::read_dir(rs.cache.join("nar")).unwrap() {
        write(&entry.unwrap().path(), "truncated");
    }
    let check_expr = format!(
        r#"derivation {{ name = "check-ok"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "read -r x < ${{({mid_expr})}} && echo \"$x\" > $out" ]; }}"#
    );

    let upstream_url = flaky_upstream_store(&upstream_cache, 0);
    let broken_builds_url = burrow_test::build_store(&rs.cache);

    let flake = rs.s.join("mixed-flake");
    fs::create_dir_all(&flake).unwrap();
    write(
        &flake.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}: {{
    checks.{system}.ok = {check_expr};
  }};
}}
"#
        ),
    );
    rs.s.git(&flake, &["init", "-q"]);
    rs.s.git(&flake, &["add", "flake.nix"]);
    rs.s.git(&flake, &["commit", "-qm", "flake"]);

    rs.clear_store();
    let wf = workflow(".github/workflows/flake-check.yml");
    let cfg = format!(
        "experimental-features = nix-command flakes\nstore = local?store={}&state={}&log={}\nsubstituters = {upstream_url}\ntrusted-public-keys = {}\nsubstitute = true\nflake-registry =\nsandbox = false\nconnect-timeout = 2\ndownload-attempts = 1\n{}",
        rs.store.display(),
        rs.s.join("state-mix").display(),
        rs.s.join("log-mix").display(),
        rs.pk,
        extra_nix_config("leg", &broken_builds_url, &rs.pk, "success")
    );
    let temp = rs.s.mkdtemp();
    let ran = rs.s.bash(
        script(step(&wf["jobs"]["check"], "gate")),
        &flake,
        &[
            ("NIX_CONFIG", &cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            ("XDG_CACHE_HOME", rs.s.join("xdg-mix").to_str().unwrap()),
            ("SKIP", ""),
            ("TREE_SOURCE", "false"),
            ("BUILDS", ""),
            ("BUILDS_SUBSTITUTER", &broken_builds_url),
            ("BURROW_BUILDS_PUBLIC_KEY", ""),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
        ],
    );
    assert_eq!(ran.code, 0, "mixed store recovery failed:\n{}", ran.said());
    assert!(
        !ran.said().contains("stage0-bootstrap-attempted"),
        "upstream cache was dropped along with build store:\n{}",
        ran.said()
    );
    assert!(
        ran.said().contains("dropping it and retrying without it"),
        "expected build-store drop message:\n{}",
        ran.said()
    );
    let fb = rs.s.bash(
        script(step(&wf["jobs"]["leg"], "builds-fallback")),
        &flake,
        &[
            ("BUILDS", &broken_builds_url),
            ("LOG", temp.join("flake.log").to_str().unwrap()),
        ],
    );
    assert_ne!(
        fb.code,
        0,
        "broken build store did not trigger builds-fallback:\n{}",
        read(&temp.join("flake.log"))
    );
}

/// With a build store named (`BUILDS` set), every build the leg starts
/// refuses a flake's own `nixConfig` and is sandboxed; without one, the
/// runner's config stands.
#[test]
fn a_writing_leg_refuses_flake_config_and_enforces_sandbox() {
    let g = Gate::new();
    let flake = g.flake(r#"{ checks.${system}.a = drv "a"; }"#);
    let runner = format!("{}\naccept-flake-config = true", g.nix_config);

    let ran = g.run(
        &flake,
        Run {
            env: &[
                ("NIX_CONFIG", &runner),
                ("BUILDS", "https://builds.example/builds"),
            ],
            ..Run::default()
        },
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    let built = lines(&g.s.join("nix.log.config"));
    assert!(!built.is_empty(), "{}", ran.out);
    for c in &built {
        assert!(
            c.contains(r#""accept-flake-config":false"#) && c.contains(r#""sandbox":true"#),
            "a writing build took flake config or dropped sandbox: {c}"
        );
    }

    let ran = g.run(
        &flake,
        Run {
            env: &[("NIX_CONFIG", &runner), ("BUILDS", "")],
            ..Run::default()
        },
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    for c in lines(&g.s.join("nix.log.config")) {
        assert!(c.contains(r#""accept-flake-config":true"#), "{c}");
    }
}

fn assert_runner_substituted(
    rs: &RealStore,
    url: &str,
    runner_out: &str,
    caller: &Path,
    tools: &Path,
    (job, cmd_str, expected): (&str, &str, &str),
) {
    rs.clear_store();
    let cfg = format!(
        "{}\n{}",
        rs.base_config(
            &rs.s.join(&format!("runner-state-{job}")),
            &rs.s.join(&format!("runner-log-{job}")),
        ),
        extra_nix_config(job, url, &rs.pk, "success")
    );
    let temp = rs.s.mkdtemp();
    let ran = rs.s.bash(
        cmd_str,
        caller,
        &[
            ("NIX_CONFIG", &cfg),
            ("NIX_STORE_DIR", rs.store.to_str().unwrap()),
            (
                "XDG_CACHE_HOME",
                rs.s.join(&format!("runner-xdg-{job}")).to_str().unwrap(),
            ),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("TOOLS", tools.to_str().unwrap()),
        ],
    );
    assert_eq!(ran.code, 0, "{job}:\n{}", ran.said());
    assert!(
        ran.stdout.lines().any(|l| l == expected),
        "{job}: expected {expected:?}, got:\n{}",
        ran.said()
    );
    assert!(
        Path::new(runner_out).is_dir(),
        "{job}: runner wasn't substituted into store"
    );
    let leftovers: Vec<_> = fs::read_dir(&temp)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("runner."))
        .collect();
    assert!(leftovers.is_empty(), "{job}: leftover {leftovers:?}");
}

/// Real Nix (no `nix` stub at all) substitutes `burrow-flake-check` from the
/// HTTP build store through `.github/flake-check/run.sh` and `negative.sh`
/// using each job's `install-nix-action` `extra_nix_config`: the derivation's
/// builder exits 42 if ever run, so passing proves store delivery without
/// compiling or touching the caller's flake or ambient rustc.
#[test]
fn run_sh_substitutes_burrow_flake_check_from_the_build_store() {
    let rs = RealStore::new();
    let system = &rs.system;
    let runner_expr = format!(
        r#"derivation {{ name = "burrow-flake-check"; system = "{system}"; builder = "/bin/sh"; args = [ "-c" "exit 42" ]; }}"#
    );
    let runner_drv = rs.instantiate(&runner_expr);
    let runner_out = rs.populate_signed_bin(
        &runner_drv,
        "burrow-flake-check",
        "printf 'store-delivered:%s\\n' \"$*\"\n",
    );
    let url = burrow_test::build_store(&rs.cache);

    let wf_repo = rs.s.join("wf-repo");
    fs::create_dir_all(wf_repo.join(".github/flake-check")).unwrap();
    for f in ["run.sh", "negative.sh"] {
        burrow_test::copy_file(
            repo_file(&format!(".github/flake-check/{f}")),
            wf_repo.join(".github/flake-check").join(f),
        );
    }
    write(
        &wf_repo.join("flake.nix"),
        &format!(
            "{{\n  outputs = {{ self }}: {{\n    packages.{system}.burrow-flake-check = {runner_expr};\n  }};\n}}\n"
        ),
    );
    write(
        &wf_repo.join("flake.lock"),
        "{\"nodes\":{\"root\":{}},\"root\":\"root\",\"version\":7}\n",
    );
    rs.s.git(&wf_repo, &["init", "-q"]);
    rs.s.git(&wf_repo, &["add", "-A"]);
    rs.s.git(&wf_repo, &["commit", "-qm", "workflow"]);

    let caller = rs.s.join("caller");
    fs::create_dir_all(&caller).unwrap();
    write(&caller.join("flake.nix"), "throw \"caller flake read\"\n");
    rs.s.stub("rustc", "echo 'rustc must not run' >&2; exit 99\n");
    rs.s.stub("cc", "echo 'cc must not run' >&2; exit 99\n");

    let tools = wf_repo.join(".github/flake-check");
    for case in [
        (
            "reuse",
            "bash \"$TOOLS/run.sh\" reuse",
            "store-delivered:reuse",
        ),
        (
            "plan",
            "bash \"$TOOLS/run.sh\" plan --out /tmp/p.json",
            "store-delivered:plan --out /tmp/p.json",
        ),
        (
            "leg",
            "bash \"$TOOLS/run.sh\" leg --leg 1",
            "store-delivered:leg --leg 1",
        ),
        (
            "gate",
            "bash \"$TOOLS/run.sh\" join --plan /tmp/p.json",
            "store-delivered:join --plan /tmp/p.json",
        ),
        (
            "negative",
            "bash \"$TOOLS/negative.sh\"",
            "store-delivered:negative",
        ),
    ] {
        assert_runner_substituted(&rs, &url, &runner_out, &caller, &tools, case);
    }
}
