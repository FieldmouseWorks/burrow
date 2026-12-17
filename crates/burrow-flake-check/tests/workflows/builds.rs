//! The build store in flake-check.yml (docs/CANON.md, "The CI gate", stage 1): with
//! the caller's Actions variables naming a store (`BURROW_BUILDS_URL` and
//! `BURROW_BUILDS_PUBLIC_KEY`), every job that installs Nix probes it
//! (`soft/builds`, raising `degraded/builds` and building cold if
//! unreachable) and names it as a substituter with its public key from its
//! first step, with no restore step; fork PRs substitute too (the store is
//! public) and write nothing; each same-repo leg uploads what it built in
//! `soft/builds-write`; and the attested predicate's `gate` names the store.
//! Kept builds (`actions/cache`, `flake-kept-`, `keep-builds`) are gone.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

use yaml_serde::Value;

use crate::expr::{Ctx, V, value};
use crate::harness::{Scratch, read, repo_file, script, step, steps, text, workflow, write};

const URL: &str = "https://builds.example/builds";
const KEY: &str = "machine-1:K";
const MAIN: &str = "refs/heads/main";
const PR: &str = "refs/pull/7/merge";

fn wf() -> Value {
    workflow(".github/workflows/flake-check.yml")
}

fn label(s: &Value) -> String {
    s["id"]
        .as_str()
        .or_else(|| s["name"].as_str())
        .or_else(|| s["uses"].as_str().and_then(|u| u.split('@').next()))
        .or_else(|| s["run"].as_str())
        .unwrap_or("?")
        .to_owned()
}

/// The steps that run, as a runner works their `if`s out on `c`: each that
/// runs ends as `outcomes` says, or succeeds.
fn ran(job: &Value, c: &Ctx, outcomes: &BTreeMap<&str, &str>) -> Vec<String> {
    let mut c = c.clone();
    let mut out = Vec::new();
    for s in steps(job) {
        let runs = match &s["if"] {
            Value::Null => true,
            Value::String(cond) if cond.trim_start().starts_with("${{") => value(cond, &c).truthy(),
            Value::String(cond) => value(&format!("${{{{ {cond} }}}}"), &c).truthy(),
            other => panic!("{other:?}"),
        };
        if let Some(id) = s["id"].as_str() {
            let o = if runs {
                outcomes.get(id).copied().unwrap_or("success")
            } else {
                "skipped"
            };
            c.insert(format!("steps.{id}.outcome"), o.into());
        }
        if runs {
            out.push(label(s));
        }
    }
    out
}

/// Every output a step's `if` reads, empty: as when the step said nothing.
fn quiet(job: &Value, c: &mut Ctx) {
    for s in steps(job) {
        let t = serde_json::to_string(&s["if"]).unwrap();
        for part in t.split("steps.").skip(1) {
            let key: String = part
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(*ch))
                .collect();
            if key.contains(".outputs.") {
                c.entry(format!("steps.{key}")).or_insert(V::Null);
            }
        }
    }
}

/// A run's context for any job of flake-check.yml.
fn ctx_for(
    job: &Value,
    event: &str,
    git_ref: &str,
    head: Option<&str>,
    nix: bool,
    url: &str,
    key: &str,
) -> Ctx {
    let mut c: Ctx = [
        ("cancelled()", V::from(false)),
        ("always()", true.into()),
        ("inputs.install-nix", nix.into()),
        ("inputs.legs", V::from(1)),
        ("inputs.gate-reuse", false.into()),
        (
            "inputs.gate-reuse-lookup",
            "https://lookup.example/reuse".into(),
        ),
        ("inputs.flaky", false.into()),
        ("inputs.docs-checks", "guidance".into()),
        ("github.event_name", event.into()),
        ("github.ref", git_ref.into()),
        ("github.repository", "owner/repo".into()),
        ("github.event.repository.default_branch", "main".into()),
        ("github.event.repository.private", false.into()),
        (
            "github.event.pull_request.head.repo.full_name",
            head.map_or(V::Null, V::from),
        ),
        ("needs.reuse.outputs.hit", V::Null),
        ("needs.plan.result", "success".into()),
        ("needs.plan.outputs.artifact", "flake-plan-1".into()),
        ("needs.plan.outputs.has-legs", "true".into()),
        ("vars.BURROW_BUILDS_URL", url.into()),
        ("vars.BURROW_BUILDS_PUBLIC_KEY", key.into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    quiet(job, &mut c);
    c
}

/// Rendered non-empty lines of a job's `cachix/install-nix-action`'s
/// `extra_nix_config`.
fn nix_config_lines(job: &Value, c: &Ctx) -> Vec<String> {
    let install = steps(job)
        .iter()
        .find(|s| {
            s["uses"]
                .as_str()
                .is_some_and(|u| u.starts_with("cachix/install-nix-action@"))
        })
        .expect("install-nix-action step");
    value(text(&install["with"]["extra_nix_config"]), c)
        .text()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Every job that installs Nix (`reuse`, `check`, `docs`, `negative`)
/// probes the store before Nix starts and configures it as a substituter
/// with its public key (never global `fallback = true`, which would turn a
/// transient `cache.nixos.org` timeout into a nixpkgs bootstrap from
/// `stage0-posix`), with no restore step; and with either variable unset
/// (or `install-nix` off), none of it runs.
#[test]
fn every_job_that_installs_nix_substitutes_from_the_store_with_no_restore_step() {
    let wf = wf();
    let nix_jobs: Vec<&str> = wf["jobs"]
        .as_mapping()
        .unwrap()
        .iter()
        .filter(|(_, body)| {
            !body["steps"].is_null()
                && steps(body).iter().any(|s| {
                    s["uses"]
                        .as_str()
                        .is_some_and(|u| u.starts_with("cachix/install-nix-action@"))
                })
        })
        .map(|(name, _)| text(name))
        .collect();
    assert_eq!(
        nix_jobs,
        ["reuse", "plan", "leg", "gate", "docs", "negative"]
    );

    for name in nix_jobs {
        let job = &wf["jobs"][name];
        let all = steps(job);
        let at_probe = all.iter().position(|s| s["id"] == "builds").expect(name);
        let at_degraded = all
            .iter()
            .position(|s| s["name"] == "degraded/builds")
            .expect(name);
        let at_install = all
            .iter()
            .position(|s| {
                s["uses"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("cachix/install-nix-action@"))
            })
            .expect(name);
        assert!(at_probe < at_degraded && at_degraded < at_install, "{name}");

        let mut c = ctx_for(job, "pull_request", PR, Some("owner/repo"), true, URL, KEY);
        let did = ran(job, &c, &BTreeMap::new());
        assert!(did.iter().any(|l| l == "builds"), "{name}: {did:?}");
        assert!(
            !did.iter().any(|l| l == "degraded/builds"),
            "{name}: {did:?}"
        );
        c.insert("steps.builds.outcome".into(), "success".into());
        assert_eq!(
            nix_config_lines(job, &c),
            [
                format!("extra-substituters = {URL}"),
                format!("extra-trusted-public-keys = {KEY}"),
            ],
            "{name}"
        );

        // Either variable empty: no probe, no substituter, no upload.
        for (u, k) in [("", ""), (URL, ""), ("", KEY)] {
            let mut off = ctx_for(job, "pull_request", PR, Some("owner/repo"), true, u, k);
            let did = ran(job, &off, &BTreeMap::new());
            assert!(!did.iter().any(|l| l == "builds"), "{name} {u} {k}");
            assert!(!did.iter().any(|l| l == "builds-write"), "{name} {u} {k}");
            off.insert("steps.builds.outcome".into(), "skipped".into());
            assert!(nix_config_lines(job, &off).is_empty(), "{name} {u} {k}");
        }

        // install-nix off (self-hosted runner): neither probe nor Nix install.
        let no_nix = ctx_for(job, "push", MAIN, None, false, URL, KEY);
        let did = ran(job, &no_nix, &BTreeMap::new());
        assert!(
            !did.iter()
                .any(|l| l == "builds" || l == "cachix/install-nix-action"),
            "{name}: {did:?}"
        );
    }
}

/// A PR from a fork substitutes from the public store (both a leg and the
/// negative) and writes nothing; a same-repo PR, default-branch push, or
/// train candidate uploads after its gate ran (passed or failed) on a
/// runner whose store is its own, never when cancelled or on a self-hosted
/// runner.
#[test]
fn a_pr_from_a_fork_substitutes_too_and_writes_nothing() {
    let wf = wf();
    let plan = &wf["jobs"]["plan"];
    let leg = &wf["jobs"]["leg"];
    let negative = &wf["jobs"]["negative"];

    for head in [Some("someone/repo"), None] {
        for (name, job) in [("plan", plan), ("leg", leg), ("negative", negative)] {
            let mut c = ctx_for(job, "pull_request", PR, head, true, URL, KEY);
            let did = ran(job, &c, &BTreeMap::new());
            assert!(
                did.iter().any(|l| l == "builds"),
                "{name} {head:?}: {did:?}"
            );
            c.insert("steps.builds.outcome".into(), "success".into());
            assert_eq!(
                nix_config_lines(job, &c),
                [
                    format!("extra-substituters = {URL}"),
                    format!("extra-trusted-public-keys = {KEY}"),
                ],
                "{name} {head:?}"
            );
            assert!(
                !did.iter().any(|l| l == "builds-write"),
                "{name} {head:?} wrote to the store: {did:?}"
            );
        }
    }

    // Same-repo runs upload in `plan` (shared cold builds before legs start)
    // and in `leg` (after the leg's builds ran, passed or failed) with
    // install-nix on, never when cancelled or on a self-hosted runner.
    for (event, git_ref, head) in [
        ("push", MAIN, None),
        ("push", "refs/heads/conary/train/1", None),
        ("pull_request", PR, Some("owner/repo")),
    ] {
        for nix in [true, false] {
            let c_leg = ctx_for(leg, event, git_ref, head, nix, URL, KEY);
            for leg_out in ["success", "failure", "cancelled", "skipped"] {
                let ran_leg = leg_out == "success" || leg_out == "failure";
                let outcomes = BTreeMap::from([("leg", leg_out)]);
                let did = ran(leg, &c_leg, &outcomes);
                assert_eq!(
                    did.iter().any(|l| l == "builds-write"),
                    nix && ran_leg,
                    "leg {event} {git_ref} nix={nix} leg={leg_out}: {did:?}"
                );
            }
            let c_plan = ctx_for(plan, event, git_ref, head, nix, URL, KEY);
            for shared_out in ["success", "failure", "skipped"] {
                let outcomes = BTreeMap::from([("shared", shared_out)]);
                let did = ran(plan, &c_plan, &outcomes);
                assert_eq!(
                    did.iter().any(|l| l == "builds-write"),
                    nix,
                    "plan {event} {git_ref} nix={nix} shared={shared_out}: {did:?}"
                );
            }
            let mut cancelled = c_leg.clone();
            cancelled.insert("cancelled()".into(), true.into());
            let did = ran(leg, &cancelled, &BTreeMap::new());
            assert!(
                !did.iter().any(|l| l == "builds-write"),
                "{event} cancelled"
            );
        }
    }

    for (name, job) in [("plan", plan), ("leg", leg)] {
        let write = step(job, "builds-write");
        assert_eq!(write["working-directory"], ".flake-check/crates", "{name}");
        assert_eq!(
            write["env"]["BUILDS"], "${{ vars.BURROW_BUILDS_URL }}",
            "{name}"
        );
        assert!(
            write["continue-on-error"] == true
                && write["timeout-minutes"].as_u64().is_some_and(|m| m <= 60),
            "{name}: {write:?}"
        );
        let body = script(write);
        assert!(
            body.contains("$repo#burrow-builds")
                && body.contains("cargo build --release --locked --quiet -p burrow-builds --bin burrow-keep-upload"),
            "{name}: {body}"
        );
    }
    assert!(repo_file("crates/burrow-builds/src/bin/burrow-keep-upload.rs").is_file());
}

/// `soft/builds-write` prefers the Nix-built `burrow-builds` package (which
/// substitutes from the build store without a cold Cargo build) and falls
/// back to Cargo when Nix is unavailable or fails.
#[test]
fn builds_write_prefers_nix_package_with_cargo_fallback() {
    let wf = wf();
    let write_script = script(step(&wf["jobs"]["plan"], "builds-write"));
    let s = Scratch::default();
    let repo = s.join("wf-repo");
    let crates_dir = repo.join("crates");
    fs::create_dir_all(&crates_dir).unwrap();
    write(&repo.join("flake.nix"), "{}\n");
    let nix_pkg = s.join("nix-burrow-builds");
    fs::create_dir_all(nix_pkg.join("bin")).unwrap();
    let ran_log = s.join("ran.log");
    crate::harness::executable(
        &nix_pkg.join("bin/burrow-keep-upload"),
        &format!("echo \"nix-upload:$1\" >> {}\n", ran_log.display()),
    );
    let temp = s.mkdtemp();
    let target = temp.join("keep-build");
    s.stub(
        "nix",
        &format!(
            r#"while [ "$#" -gt 0 ]; do
  if [ "$1" = --out-link ]; then
    ln -s {} "$2"
    exit 0
  fi
  shift
done
exit 90
"#,
            nix_pkg.display()
        ),
    );
    s.stub("cargo", "echo 'cargo-should-not-run' >&2; exit 99\n");
    let ok = s.bash(
        write_script,
        &crates_dir,
        &[
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("CARGO_TARGET_DIR", target.to_str().unwrap()),
            ("CARGO_BUILD_BUILD_DIR", target.to_str().unwrap()),
            ("BUILDS", URL),
        ],
    );
    assert_eq!(ok.code, 0, "{}", ok.said());
    assert_eq!(read(&ran_log), format!("nix-upload:{URL}\n"));

    // Cargo fallback when `nix build` fails.
    write(&ran_log, "");
    let cargo_bin = s.join("cargo-burrow-keep-upload");
    crate::harness::executable(
        &cargo_bin,
        &format!("echo \"cargo-upload:$1\" >> {}\n", ran_log.display()),
    );
    s.stub("nix", "exit 1\n");
    s.stub(
        "cargo",
        &format!(
            r#"mkdir -p "$CARGO_TARGET_DIR/release"
ln -sf {} "$CARGO_TARGET_DIR/release/burrow-keep-upload"
"#,
            cargo_bin.display()
        ),
    );
    let fb = s.bash(
        write_script,
        &crates_dir,
        &[
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("CARGO_TARGET_DIR", target.to_str().unwrap()),
            ("CARGO_BUILD_BUILD_DIR", target.to_str().unwrap()),
            ("BUILDS", URL),
        ],
    );
    assert_eq!(fb.code, 0, "{}", fb.said());
    assert_eq!(read(&ran_log), format!("cargo-upload:{URL}\n"));
}

/// `plan`'s `shared` cold prebuild step runs only when `builds-write` can
/// upload its outputs (both build-store variables set, `install-nix: true`,
/// not a fork PR, not cancelled, and `shared-count != '0'`), and `plan`
/// passes the same condition in `CAN_SHARE_COLD`.
#[test]
fn shared_cold_prebuild_runs_only_when_build_store_is_writable() {
    let wf = wf();
    let plan = &wf["jobs"]["plan"];
    let plan_step = step(plan, "plan");
    assert_eq!(
        plan_step["env"]["CAN_SHARE_COLD"],
        "${{ vars.BURROW_BUILDS_URL != '' && vars.BURROW_BUILDS_PUBLIC_KEY != '' && inputs.install-nix && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) }}"
    );

    let shared_runs = |event: &str,
                       git_ref: &str,
                       head: Option<&str>,
                       nix: bool,
                       url: &str,
                       key: &str,
                       shared_count: &str,
                       cancelled: bool|
     -> bool {
        let mut c = ctx_for(plan, event, git_ref, head, nix, url, key);
        c.insert(
            "steps.plan.outputs.shared-count".into(),
            shared_count.into(),
        );
        c.insert("cancelled()".into(), cancelled.into());
        ran(plan, &c, &BTreeMap::new())
            .iter()
            .any(|s| s == "shared")
    };

    // Unset build-store vars: shared prebuild is skipped even with shared_count > 0.
    for (u, k) in [("", ""), (URL, ""), ("", KEY)] {
        assert!(
            !shared_runs("push", MAIN, None, true, u, k, "2", false),
            "shared ran without writable build store ({u:?}, {k:?})"
        );
    }

    // Fork PRs: shared prebuild is skipped (matching builds-write).
    for head in [Some("someone/repo"), None] {
        assert!(
            !shared_runs("pull_request", PR, head, true, URL, KEY, "2", false),
            "shared ran on fork PR ({head:?})"
        );
    }

    // Self-hosted multi-leg (`install-nix: false`), cancelled, or zero shared drvs: skipped.
    assert!(!shared_runs(
        "push", MAIN, None, false, URL, KEY, "2", false
    ));
    assert!(!shared_runs("push", MAIN, None, true, URL, KEY, "2", true));
    assert!(!shared_runs("push", MAIN, None, true, URL, KEY, "0", false));

    // Writable build store on same-repo PR, push, or train candidate: runs.
    for (event, git_ref, head) in [
        ("push", MAIN, None),
        ("push", "refs/heads/conary/train/1", None),
        ("pull_request", PR, Some("owner/repo")),
    ] {
        assert!(
            shared_runs(event, git_ref, head, true, URL, KEY, "2", false),
            "shared did not run for writable {event} {git_ref} {head:?}"
        );
    }
}

fn setup_pr_repo(s: &Scratch) -> (std::path::PathBuf, String, String) {
    let (origin, work, ws) = (s.join("origin.git"), s.join("work"), s.join("ws"));
    let orig = origin.to_str().unwrap();
    s.git(s.path(), &["init", "-q", "--bare", orig]);
    s.git(s.path(), &["init", "-q", work.to_str().unwrap()]);
    let main_sha = s.commit(&work, "a", "base\n");
    s.git(&work, &["push", "-q", orig, "main"]);
    s.git(&work, &["checkout", "-qb", "pr-branch"]);
    let pr_sha = s.commit(&work, "b", "pr\n");
    s.git(&work, &["push", "-q", orig, "pr-branch"]);
    s.git(s.path(), &["clone", "-q", orig, ws.to_str().unwrap()]);
    s.git(&ws, &["checkout", "-q", "--detach", &pr_sha]);
    (ws, main_sha, pr_sha)
}

/// Guard local OIDC commit on PRs: a PR whose local workflow commit is not on
/// the default branch passes `--no-shared-cold` so it skips the wasted serial
/// `shared_cold` build, while a commit on the default branch or a workflow
/// from another repo keeps `shared_cold` enabled.
#[test]
fn plan_skips_shared_cold_when_local_pr_workflow_commit_is_off_default_branch() {
    let wf = wf();
    let plan_script = script(step(&wf["jobs"]["plan"], "plan"));
    let s = Scratch::default();
    let (ws, main_sha, pr_sha) = setup_pr_repo(&s);
    let tools = s.join("tools");
    fs::create_dir_all(&tools).unwrap();
    let args_log = s.join("plan-args.log");
    write(
        &tools.join("run.sh"),
        &format!(
            r#"printf '%s\n' "$*" > {}
while [ "$#" -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --digest-out) digest="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '{{"legs":[],"summary":{{"leg_count":0,"shared_cold_drvs":0}}}}\n' > "$out"
printf 'sha256:abc\n' > "$digest"
"#,
            args_log.display()
        ),
    );
    let cases = [
        (
            "local-pr-off-main",
            "pull_request",
            "owner/repo",
            pr_sha.as_str(),
            true,
        ),
        (
            "local-pr-case-variant",
            "pull_request",
            "Owner/Repo",
            pr_sha.as_str(),
            true,
        ),
        (
            "local-pr-pinned-main",
            "pull_request",
            "owner/repo",
            main_sha.as_str(),
            false,
        ),
        (
            "external-workflow-pr",
            "pull_request",
            "FieldmouseWorks/burrow",
            pr_sha.as_str(),
            false,
        ),
        ("push-main", "push", "owner/repo", pr_sha.as_str(), false),
    ];
    for (case, event, wf_repo, wf_sha, expect_no_shared) in cases {
        let temp = s.mkdtemp();
        let ran = s.bash(
            plan_script,
            &ws,
            &[
                ("RUNNER_TEMP", temp.to_str().unwrap()),
                ("CAN_SHARE_COLD", "true"),
                ("EVENT", event),
                ("REPO", "owner/repo"),
                ("DEFAULT_BRANCH", "main"),
                ("WORKFLOW_REPOSITORY", wf_repo),
                ("WORKFLOW_SHA", wf_sha),
                ("TOOLS", tools.to_str().unwrap()),
            ],
        );
        assert_eq!(ran.code, 0, "{case}: {}", ran.said());
        let args = read(&args_log);
        assert_eq!(
            args.contains("--no-shared-cold"),
            expect_no_shared,
            "{case}: args={args:?}"
        );
    }
}

/// When the store is unreachable (or does not answer as a Nix binary cache),
/// `soft/builds` fails, `degraded/builds` reports the degradation in the
/// step summary, and `install-nix-action` omits the dead substituter so the
/// job builds cold.
#[test]
fn the_store_down_raises_degraded_builds_and_omits_the_substituter() {
    let wf = wf();
    let plan = &wf["jobs"]["plan"];
    let probe = step(plan, "builds");
    assert_eq!(probe["continue-on-error"], true);
    assert_eq!(probe["name"], "soft/builds");

    let s = Scratch::default();
    // 1. Healthy binary cache answers nix-cache-info with StoreDir: -> probe succeeds.
    let cache = s.join("cache");
    fs::create_dir_all(&cache).unwrap();
    write(
        &cache.join("nix-cache-info"),
        "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 40\n",
    );
    let healthy_url = burrow_test::build_store(&cache);
    let ok = s.bash(script(probe), s.path(), &[("BUILDS", &healthy_url)]);
    assert_eq!(ok.code, 0, "{}", ok.said());

    // 2. Closed port -> probe fails.
    let closed = burrow_test::ClosedPort::new();
    let down_url = format!("http://{}/builds", closed.addr());
    let down = s.bash(script(probe), s.path(), &[("BUILDS", &down_url)]);
    assert_ne!(down.code, 0, "closed port passed probe: {}", down.said());

    // 3. HTTP 200 error page without StoreDir: -> probe fails.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bogus_url = format!("http://{}/builds", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut r = BufReader::new(conn.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let body = "<html>not a cache</html>\n";
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let bogus = s.bash(script(probe), s.path(), &[("BUILDS", &bogus_url)]);
    assert_ne!(
        bogus.code,
        0,
        "non-cache 200 passed probe: {}",
        bogus.said()
    );

    // When `builds` fails, every Nix-installing job runs `degraded/builds`
    // and omits the dead store from `extra_nix_config`.
    let failed = BTreeMap::from([("builds", "failure")]);
    for name in ["reuse", "plan", "leg", "gate", "docs", "negative"] {
        let job = &wf["jobs"][name];
        let mut c = ctx_for(job, "pull_request", PR, Some("owner/repo"), true, URL, KEY);
        let did = ran(job, &c, &failed);
        assert!(
            did.iter().any(|l| l == "degraded/builds"),
            "{name}: {did:?}"
        );
        c.insert("steps.builds.outcome".into(), "failure".into());
        assert!(
            nix_config_lines(job, &c).is_empty(),
            "{name} kept dead substituter"
        );
    }

    let reporter = steps(plan)
        .iter()
        .find(|s| s["name"] == "degraded/builds")
        .unwrap();
    let summary = s.join("summary");
    let reported = s.bash(
        script(reporter),
        s.path(),
        &[("GITHUB_STEP_SUMMARY", summary.to_str().unwrap())],
    );
    assert_eq!(reported.code, 0, "{}", reported.said());
    assert_eq!(read(&summary), "degraded/builds\n");
}

fn sample_pass_result(tree: &str, sha: &str) -> String {
    serde_json::json!({
        "contract": "burrow-flake-result/v1",
        "result": "pass",
        "tree": {"git_tree": tree, "git_commit": sha, "dirty": false, "flake_subpath": ""},
        "commit": sha,
        "revision": null,
        "plan_digest": "a".repeat(64),
        "system": "x86_64-linux",
        "store": {"store_dir": "/nix/store", "build_store": URL, "build_store_public_key": KEY, "substituters": []},
        "skipped": ["agents"],
        "timing": {"plan": {"discovery_ms": 0, "eval_ms": 0, "eval_outputs_sum_ms": 0, "store_query_ms": 0, "total_ms": 0}, "shared_build_ms": 0, "build_ms": 0, "build_sum_ms": 0, "queue_wait_ms": null, "join_ms": 0},
        "unknown_outputs": [],
        "outputs": [],
        "checks": [],
        "shared_cold": [],
        "jobs": [],
        "flaky_checks": [],
        "degradations": []
    })
    .to_string()
}

/// With a build store configured (even with `gate-reuse` off), `identity`
/// runs in `check` and `gate` (with `tools` in `gate`), and the attested
/// predicate's `gate` field names the store's URL and public key.
#[test]
fn the_predicates_gate_names_the_store() {
    let wf = wf();
    let gate = &wf["jobs"]["gate"];

    // With store variables set and install-nix on (gate-reuse off):
    // identity and tools run in `gate`.
    let mut c = ctx_for(gate, "push", MAIN, None, true, URL, KEY);
    c.insert("inputs.legs".into(), V::from(4));
    let did = ran(gate, &c, &BTreeMap::new());
    assert!(did.iter().any(|l| l == "identity"), "gate: {did:?}");
    assert!(did.iter().any(|l| l == "tools"), "gate: {did:?}");

    // With install-nix off or store unset (and gate-reuse off): no identity.
    for (nix, u, k) in [(false, URL, KEY), (true, "", ""), (true, URL, "")] {
        let mut off = ctx_for(gate, "push", MAIN, None, nix, u, k);
        off.insert("inputs.legs".into(), V::from(4));
        let did = ran(gate, &off, &BTreeMap::new());
        assert!(
            !did.iter().any(|l| l == "identity"),
            "gate nix={nix} {u} {k}: {did:?}"
        );
    }

    // Run the workflow's own `identity` then `subject` steps and verify the
    // attested predicate's `gate.builds` names the store.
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
    let tools = repo.join(".flake-check");
    fs::create_dir_all(&tools).unwrap();
    s.git(&repo, &["init", "-q"]);
    let sha = s.commit(&repo, "a", "a\n");
    let tree = s.git(&repo, &["rev-parse", "HEAD^{tree}"]);
    s.git(&tools, &["init", "-q"]);
    let wf_sha = s.commit(&tools, "flake-check.yml", "v1\n");

    let temp = s.mkdtemp();
    write(&temp.join("flake.log"), "checks passed\n");
    write(&temp.join("result.json"), &sample_pass_result(&tree, &sha));
    let id = s.bash(
        script(step(gate, "identity")),
        &repo,
        &[
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("WORKFLOW_REPOSITORY", "FieldmouseWorks/burrow"),
            ("WORKFLOW_FILE", ".github/workflows/flake-check.yml"),
            ("WORKFLOW_SHA", &wf_sha),
            ("RUNNER_LABEL", "ubuntu-latest"),
            ("INSTALL_NIX", "true"),
            ("LEGS", "1"),
            ("SKIP", "agents"),
            ("FLAKY", "false"),
            ("REUSE", "false"),
            ("BUILDS", URL),
            ("BUILDS_KEY", KEY),
        ],
    );
    assert_eq!(id.code, 0, "{}", id.said());
    let sub = s.bash(
        script(step(gate, "subject")),
        &repo,
        &[
            ("RUNNER_TEMP", temp.to_str().unwrap()),
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_SHA", &sha),
            ("GITHUB_REPOSITORY", "owner/repo"),
            ("OUTCOME", "success"),
            ("FILED", ""),
            ("SKIP", "agents"),
            ("PR_HEAD", ""),
            ("TOOLS", repo_file(".github/flake-check").to_str().unwrap()),
            ("ACTIONS_ID_TOKEN_REQUEST_URL", "https://token.example/?a=1"),
            ("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "t"),
        ],
    );
    assert_eq!(sub.code, 0, "{}", sub.said());
    let attested = read(&temp.join("conary/conary-attestation"));
    let predicate: serde_json::Value =
        serde_json::from_str(attested.lines().nth(2).unwrap()).unwrap();
    assert_eq!(
        predicate["gate"]["builds"],
        serde_json::json!({"url": URL, "public-key": KEY}),
        "{predicate}"
    );
    assert_eq!(predicate["gate"]["source"], "commit", "{predicate}");
    assert!(predicate["gate"]["inputs"].get("keep-builds").is_none());
}

/// Guard test: kept builds (`actions/cache`, `flake-kept-`, `keep-builds`)
/// must never return to the shared workflow or its callers.
#[test]
fn no_actions_cache_or_kept_builds_in_workflows() {
    let wf = wf();
    assert!(
        wf["on"]["workflow_call"]["inputs"]
            .get("keep-builds")
            .is_none(),
        "keep-builds input returned to flake-check.yml"
    );
    let dir = repo_file(".github/workflows");
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let body = read(&path);
        for forbidden in ["actions/cache", "flake-kept-", "keep-builds"] {
            assert!(
                !body.contains(forbidden),
                "{} mentions forbidden {forbidden:?}",
                path.display()
            );
        }
    }
}

fn assert_builds_fallback_passes(s: &Scratch, fallback: &Value, log: &std::path::Path) {
    for (case, line) in [
        (
            "clean-build",
            "building '/nix/store/abc-foo.drv'...\n".to_owned(),
        ),
        (
            "unrelated-falling-back",
            "warning: error: unable to download 'https://cache.nixos.org/abc.narinfo': HTTP error 503\n\
             warning: disabling binary cache 'https://cache.nixos.org' for 60 seconds\n\
             warning: falling back to building '/nix/store/abc-foo'\n"
                .to_owned(),
        ),
        (
            "unrelated-substitution-failed",
            "warning: substitution of '/nix/store/abc-foo' failed\n\
             warning: falling back to building '/nix/store/abc-foo'\n"
                .to_owned(),
        ),
        (
            "healthy-store-with-other-cache-untrusted-and-fallback",
            format!(
                "copying path '/nix/store/aaa-good' from '{URL}'\n\
                 warning: ignoring substitute for '/nix/store/bbb-other' from 'https://cache.nixos.org', as it's not signed\n\
                 warning: falling back to building '/nix/store/bbb-other'\n"
            ),
        ),
        (
            "lookalike-host-prefix",
            format!(
                "error: unable to download '{URL}.other/abc.narinfo': HTTP error 503\n\
                 disabling binary cache '{URL}.other' for 60 seconds\n"
            ),
        ),
    ] {
        write(log, &line);
        let ok = s.bash(
            script(fallback),
            s.path(),
            &[("BUILDS", URL), ("LOG", log.to_str().unwrap())],
        );
        assert_eq!(ok.code, 0, "{case} failed builds-fallback: {}", ok.said());
    }
}

fn assert_builds_fallback_fails(s: &Scratch, fallback: &Value, log: &std::path::Path) {
    for (case, line) in [
        (
            "disabled-cache",
            format!("disabling binary cache '{URL}' for 60 seconds\n"),
        ),
        (
            "disabled-cache-trailing-slash",
            format!("disabling binary cache '{URL}/' for 60 seconds\n"),
        ),
        (
            "substituter-disabled",
            format!("substituter '{URL}' is disabled\n"),
        ),
        (
            "substituter-temporarily-disabled",
            format!("       … substituter '{URL}' is temporarily disabled because of this error\n"),
        ),
        (
            "runner-dropped-build-store",
            format!(
                "substituter '{URL}' failed during substitution; dropping it and retrying without it\n"
            ),
        ),
        (
            "corrupt-nar-paired-path",
            format!(
                "copying path '/nix/store/abc-foo' from '{URL}'...\n\
                 error: input compression not recognized\n\
                 error: path '/nix/store/abc-foo' is required, but there is no substituter that can build it\n"
            ),
        ),
        (
            "not-a-binary-cache",
            format!("warning: '{URL}' does not appear to be a binary cache\n"),
        ),
        (
            "unable-to-download",
            format!("error: unable to download '{URL}/abc.narinfo': HTTP error 503\n"),
        ),
        (
            "incomplete-nar",
            format!("error: NAR for '/nix/store/abc-foo' fetched from '{URL}' is incomplete\n"),
        ),
        (
            "untrusted-substitute",
            format!(
                "warning: ignoring substitute for '/nix/store/abc-foo' from '{URL}', as it's not signed\n"
            ),
        ),
        (
            "untrusted-substituter",
            format!(
                "warning: ignoring untrusted substituter '{URL}', you are not a trusted user.\n"
            ),
        ),
    ] {
        write(log, &line);
        let failed = s.bash(
            script(fallback),
            s.path(),
            &[("BUILDS", URL), ("LOG", log.to_str().unwrap())],
        );
        assert_ne!(failed.code, 0, "{case} passed builds-fallback");
    }

    // Trailing slash on BURROW_BUILDS_URL still matches Nix's normalized URL.
    write(
        log,
        &format!("disabling binary cache '{URL}' for 60 seconds\n"),
    );
    let trailing = s.bash(
        script(fallback),
        s.path(),
        &[
            ("BUILDS", &format!("{URL}/")),
            ("LOG", log.to_str().unwrap()),
        ],
    );
    assert_ne!(
        trailing.code, 0,
        "trailing-slash BUILDS passed builds-fallback"
    );
}

/// When `soft/builds` passed so Nix configured `fallback = true`, a mid-run
/// substituter failure recorded in the job's log fails `soft/builds-fallback`
/// and runs `degraded/builds-fallback`.
#[test]
fn mid_run_substituter_fallback_raises_degraded_builds_fallback() {
    let wf = wf();
    let leg = &wf["jobs"]["leg"];
    let fallback = step(leg, "builds-fallback");
    assert_eq!(fallback["continue-on-error"], true);
    assert_eq!(fallback["name"], "soft/builds-fallback");

    let s = Scratch::default();
    let log = s.join("flake.log");
    assert_builds_fallback_passes(&s, fallback, &log);
    assert_builds_fallback_fails(&s, fallback, &log);

    // Runs in plan, leg, docs, and negative only when soft/builds succeeded
    // and the work step ran; degraded/builds-fallback runs on failure.
    for name in ["plan", "leg", "docs", "negative"] {
        let job = &wf["jobs"][name];
        let mut c = ctx_for(job, "pull_request", PR, Some("owner/repo"), true, URL, KEY);
        if name == "negative" {
            c.insert("steps.paths.outputs.needs".into(), "true".into());
        }
        let did = ran(job, &c, &BTreeMap::from([("builds-fallback", "failure")]));
        assert!(
            did.iter().any(|l| l == "builds-fallback"),
            "{name}: {did:?}"
        );
        assert!(
            did.iter().any(|l| l == "degraded/builds-fallback"),
            "{name}: {did:?}"
        );

        let skipped = ran(job, &c, &BTreeMap::from([("builds", "failure")]));
        assert!(
            !skipped.iter().any(|l| l == "builds-fallback"),
            "{name} ran builds-fallback after probe failed: {skipped:?}"
        );
    }

    let reporter = steps(leg)
        .iter()
        .find(|s| s["name"] == "degraded/builds-fallback")
        .unwrap();
    let summary = s.join("summary");
    let reported = s.bash(
        script(reporter),
        s.path(),
        &[("GITHUB_STEP_SUMMARY", summary.to_str().unwrap())],
    );
    assert_eq!(reported.code, 0, "{}", reported.said());
    assert_eq!(read(&summary), "degraded/builds-fallback\n");
}

/// The `docs` job's `build` step drops `BUILDS_SUBSTITUTER` and retries cold
/// (while preserving `cache.nixos.org`) if the build store fails mid-run,
/// and its `soft/builds-fallback` step flags the degradation.
#[test]
fn docs_build_drops_broken_build_store_and_retries_without_it() {
    let wf = wf();
    let docs = &wf["jobs"]["docs"];
    let s = Scratch::default();
    let calls = s.join("nix-calls");
    let temp = s.mkdtemp();
    s.stub(
        "nix",
        &format!(
            r#"echo "$*" >> {}
if [ "$1 $2 $3" = "config show system" ]; then
  echo x86_64-linux
  exit 0
fi
if [ "$1 $2 $3" = "config show substituters" ]; then
  echo "https://cache.nixos.org/ {URL}"
  exit 0
fi
case "$*" in
  *"--option extra-substituters"*)
    echo "built-cold"
    exit 0
    ;;
  *)
    echo "copying path '/nix/store/aaa-doc' from '{URL}'..." >&2
    echo "error: input compression not recognized" >&2
    echo "error: path '/nix/store/aaa-doc' is required, but there is no substituter that can build it" >&2
    exit 1
    ;;
esac
"#,
            calls.display()
        ),
    );
    let ran = s.bash(
        script(step(docs, "build")),
        s.path(),
        &[
            ("CHECKS", "guidance"),
            ("BUILDS_SUBSTITUTER", URL),
            ("RUNNER_TEMP", temp.to_str().unwrap()),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.said());
    let log = read(&temp.join("docs.log"));
    assert!(log.contains("built-cold"), "{log}");
    let called = read(&calls);
    assert!(
        called
            .contains("--option substituters https://cache.nixos.org/ --option extra-substituters"),
        "{called}"
    );
    let fb = s.bash(
        script(step(docs, "builds-fallback")),
        s.path(),
        &[
            ("BUILDS", URL),
            ("LOG", temp.join("docs.log").to_str().unwrap()),
        ],
    );
    assert_ne!(fb.code, 0, "docs builds-fallback missed drop:\n{log}");
}

/// `run.sh` runner bootstrap retries transient upstream 503s across the `3 10 25`
/// second backoff window.
fn assert_run_sh_retries_upstream() {
    for (fail_count, expect_ok, want_sleeps) in [
        (2usize, true, vec!["3", "10"]),
        (10usize, false, vec!["3", "10", "25"]),
    ] {
        let s = Scratch::default();
        let runner = s.join("fake-runner");
        fs::create_dir_all(runner.join("bin")).unwrap();
        crate::harness::executable(&runner.join("bin/burrow-flake-check"), "exit 0\n");
        let attempts = s.join("attempts");
        let sleeps = s.join("sleeps");
        write(&attempts, "0");
        write(&sleeps, "");
        s.stub("sleep", &format!("echo \"$1\" >> {}\n", sleeps.display()));
        s.stub(
            "nix",
            &format!(
                r#"n=$(cat {a})
n=$((n + 1))
echo "$n" > {a}
if [ "$n" -le {fail_count} ]; then
  echo "disabling binary cache 'https://cache.nixos.org' for 60 seconds" >&2
  echo "error: unable to download 'https://cache.nixos.org/nar/x.nar.zst': HTTP error 503" >&2
  exit 1
fi
while [ "$#" -gt 0 ]; do
  if [ "$1" = --out-link ]; then
    ln -s {r} "$2"
    exit 0
  fi
  shift
done
exit 90
"#,
                a = attempts.display(),
                r = runner.display(),
            ),
        );
        let temp = s.mkdtemp();
        let run_sh = repo_file(".github/flake-check/run.sh");
        let ran = s.bash(
            &format!("bash {} plan", run_sh.display()),
            s.path(),
            &[
                ("RUNNER_TEMP", temp.to_str().unwrap()),
                ("BUILDS_SUBSTITUTER", URL),
            ],
        );
        assert_eq!(
            ran.code,
            if expect_ok { 0 } else { 2 },
            "run.sh fail_count={fail_count}: {}",
            ran.said()
        );
        let got_sleeps: Vec<String> = read(&sleeps).lines().map(str::to_owned).collect();
        assert_eq!(got_sleeps, want_sleeps, "run.sh fail_count={fail_count}");
    }
}

/// The `docs` build step retries transient upstream timeouts across `3 10 25`s,
/// keeps `builds-fallback` green, and stops immediately on a non-substituter failure.
fn assert_docs_retries_upstream(docs: &yaml_serde::Value) {
    for (mode, expect_ok, want_sleeps) in [
        ("recover-on-3", true, vec!["3", "10"]),
        ("always-503", false, vec!["3", "10", "25"]),
        ("check-fails-on-2", false, vec!["3"]),
    ] {
        let s = Scratch::default();
        let attempts = s.join("attempts");
        let sleeps = s.join("sleeps");
        write(&attempts, "0");
        write(&sleeps, "");
        s.stub("sleep", &format!("echo \"$1\" >> {}\n", sleeps.display()));
        s.stub(
            "nix",
            &format!(
                r#"if [ "$1 $2 $3" = "config show system" ]; then echo x86_64-linux; exit 0; fi
n=$(cat {a})
n=$((n + 1))
echo "$n" > {a}
if [ "{mode}" = "recover-on-3" ] && [ "$n" -ge 3 ]; then
  echo "docs-ok"
  exit 0
fi
if [ "{mode}" = "check-fails-on-2" ] && [ "$n" -eq 2 ]; then
  echo "error: builder for '/nix/store/x-guidance.drv' failed with exit code 1" >&2
  exit 1
fi
echo "disabling binary cache 'https://cache.nixos.org' for 60 seconds" >&2
echo "error: unable to download 'https://cache.nixos.org/nar/x.nar.zst': Timeout was reached (28)" >&2
exit 1
"#,
                a = attempts.display(),
            ),
        );
        let temp = s.mkdtemp();
        let ran = s.bash(
            script(step(docs, "build")),
            s.path(),
            &[
                ("CHECKS", "guidance"),
                ("BUILDS_SUBSTITUTER", URL),
                ("RUNNER_TEMP", temp.to_str().unwrap()),
            ],
        );
        assert_eq!(ran.code == 0, expect_ok, "docs mode={mode}: {}", ran.said());
        let got_sleeps: Vec<String> = read(&sleeps).lines().map(str::to_owned).collect();
        assert_eq!(got_sleeps, want_sleeps, "docs mode={mode}");
        let fb = s.bash(
            script(step(docs, "builds-fallback")),
            s.path(),
            &[
                ("BUILDS", URL),
                ("LOG", temp.join("docs.log").to_str().unwrap()),
            ],
        );
        assert_eq!(
            fb.code,
            0,
            "docs mode={mode} falsely triggered builds-fallback: {}",
            fb.said()
        );
    }
}

/// Both `.github/flake-check/run.sh` (runner bootstrap) and the `docs` job's
/// `build` step retry transient upstream substituter failures across the full
/// `3 10 25` second backoff window before failing, and stop immediately on a
/// non-substituter failure.
#[test]
fn bootstrap_and_docs_retry_upstream_through_full_backoff_window() {
    let wf = wf();
    assert_run_sh_retries_upstream();
    assert_docs_retries_upstream(&wf["jobs"]["docs"]);
}

/// Every `cachix/install-nix-action` step pins an explicit Nix release URL and
/// SHA-256 checksum aligned with `flake.lock` (I7), rather than inheriting the
/// action's moving default Nix version.
#[test]
fn install_nix_pins_release_url_and_sha256() {
    let wf = wf();
    for name in ["reuse", "plan", "leg", "gate", "docs", "negative"] {
        let install = steps(&wf["jobs"][name])
            .iter()
            .find(|s| {
                s["uses"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("cachix/install-nix-action@"))
            })
            .expect(name);
        let url = install["with"]["install_url"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: install_url must be pinned"));
        assert!(
            url.starts_with("https://releases.nixos.org/nix/nix-") && url.ends_with("/install"),
            "{name}: unexpected install_url {url:?}"
        );
        let sha = install["with"]["install_sha256"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: install_sha256 must be pinned"));
        assert!(
            sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{name}: install_sha256 must be 64-char lowercase hex, got {sha:?}"
        );
    }
}
