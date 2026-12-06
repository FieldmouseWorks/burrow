//! Build-only leg runner (`burrow-flake-check leg`):
//! verifies the plan file against its expected SHA-256 digest, evaluates
//! nothing, builds only this leg's assigned derivations (preserving `heavy`
//! slots, `flaky` retries/reporting, `max-silent-time`, and deadlines), and
//! writes a leg result record (`burrow-flake-leg/v1`) and leg log.
use super::*;
use crate::planner::{CheckStatus, GatePlan, PlannedCheck, PlannedLeg};
use crate::result::{
    DiskSpace, GateVerdict, LEG_CONTRACT, LegCheckOutcome, LegCheckResult, LegResult, parse_u64,
    queue_wait_from_env, sha256_file, write_file_creating_parents,
};
use crate::retry::{Check, CheckBuildOutcome, Flaky};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// CLI/programmatic options for `burrow-flake-check leg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegOptions {
    pub plan: PathBuf,
    pub plan_digest: String,
    pub leg: usize,
    pub run_attempt: Option<u32>,
    pub out: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub tree: Option<String>,
    pub build_store: Option<String>,
    pub build_store_key: Option<String>,
    pub queue_wait_ms: Option<u64>,
    pub max_silent_time: u32,
    pub build_timeout: Option<u32>,
    pub run_timeout: u32,
    pub run_timeout_duration: Option<Duration>,
    pub flaky_expired: Option<PathBuf>,
    pub flaky_report: Option<PathBuf>,
    pub roots_dir: Option<PathBuf>,
    pub import_drvs: Option<PathBuf>,
    pub drvs_digest: Option<String>,
}

/// Options for building `plan.shared_cold` derivations via [`run_shared_cold`].
#[derive(Debug, Clone)]
pub struct SharedColdOptions<'a> {
    pub plan_path: &'a Path,
    pub plan_digest: &'a str,
    pub log_path: &'a Path,
    pub roots_dir: Option<&'a Path>,
    pub build_store: Option<&'a str>,
    pub build_store_key: Option<&'a str>,
    pub max_silent_time: u32,
    pub build_timeout: Option<u32>,
    pub run_timeout: Duration,
}

/// Outcome of building `plan.shared_cold` derivations, preserving the
/// distinction between a build failure (`Fail`) and an infrastructure or
/// deadline error (`Error`), plus any degradations observed by the worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedBuildOutcome {
    pub status: GateVerdict,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub degradations: Vec<String>,
}

/// Verified leg slice extracted from a digest-verified [`GatePlan`].
#[derive(Debug, Clone)]
pub struct VerifiedLeg {
    pub plan: GatePlan,
    pub plan_digest: String,
    pub planned_leg: PlannedLeg,
    pub checks: Vec<PlannedCheck>,
}

/// Worker-to-parent payload written inside the watched leg build.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerReport {
    checks: Vec<LegCheckResult>,
    degradations: Vec<String>,
}

/// Worker-to-parent payload written inside the watched shared-cold build.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SharedWorkerReport {
    degradations: Vec<String>,
}

fn current_degradations() -> Vec<String> {
    let mut degradations = Vec::new();
    if builds::was_dropped() {
        degradations.push(builds::DEGRADED_BUILDS_FALLBACK.to_owned());
    }
    degradations
}

fn merge_degradations(mut degradations: Vec<String>) -> Vec<String> {
    let mut set: BTreeSet<String> = degradations.drain(..).collect();
    set.extend(current_degradations());
    set.into_iter().collect()
}

/// Verify canonical plan bytes against `expected_digest`, optionally check
/// `expected_tree`, and validate that `leg_num`'s assigned checks and
/// derivations are internally consistent with `plan.checks`.
pub fn verify_leg_plan_bytes(
    bytes: &[u8],
    expected_digest: &str,
    leg_num: usize,
    expected_tree: Option<&str>,
) -> Result<VerifiedLeg> {
    if leg_num == 0 {
        return Err(err("leg number must be at least 1"));
    }
    let plan = planner::verify_plan(bytes, expected_digest)?;
    let plan_digest = planner::plan_digest(bytes);
    if let Some(want_tree) = expected_tree {
        let got = plan.tree.git_tree.as_deref().unwrap_or("");
        if got != want_tree {
            return Err(err(format!(
                "plan tree mismatch: expected {want_tree}, plan has {got:?}"
            )));
        }
    }
    let planned_leg = plan
        .legs
        .iter()
        .find(|l| l.leg == leg_num)
        .cloned()
        .ok_or_else(|| {
            err(format!(
                "leg {leg_num} is not in plan (plan has {} legs)",
                plan.legs.len()
            ))
        })?;

    let checks_by_name: BTreeMap<&str, &PlannedCheck> =
        plan.checks.iter().map(|c| (c.name.as_str(), c)).collect();
    let mut seen_checks = BTreeSet::new();
    let mut expected_drvs = BTreeSet::new();
    let mut checks = Vec::with_capacity(planned_leg.checks.len());
    for name in &planned_leg.checks {
        if !seen_checks.insert(name.as_str()) {
            return Err(err(format!(
                "leg {leg_num} lists duplicate check {name:?} in plan"
            )));
        }
        let check = checks_by_name.get(name.as_str()).ok_or_else(|| {
            err(format!(
                "leg {leg_num} references check {name:?} which is absent from plan.checks"
            ))
        })?;
        if check.status != CheckStatus::Build {
            return Err(err(format!(
                "leg {leg_num} check {name:?} has status {:?}, expected build",
                check.status
            )));
        }
        if check.assigned_leg != Some(leg_num) {
            return Err(err(format!(
                "leg {leg_num} check {name:?} is assigned to {:?} in plan.checks",
                check.assigned_leg
            )));
        }
        if !check.drv.starts_with('/') || !check.drv.ends_with(".drv") {
            return Err(err(format!(
                "leg {leg_num} check {name:?} has invalid derivation path {:?}",
                check.drv
            )));
        }
        expected_drvs.insert(check.drv.clone());
        checks.push((*check).clone());
    }
    let listed_drvs: BTreeSet<String> = planned_leg.drvs.iter().cloned().collect();
    if listed_drvs != expected_drvs {
        return Err(err(format!(
            "leg {leg_num} derivations do not match its assigned checks in plan"
        )));
    }
    Ok(VerifiedLeg {
        plan,
        plan_digest,
        planned_leg,
        checks,
    })
}

/// Read `plan_path` from disk and verify it with [`verify_leg_plan_bytes`].
pub fn verify_leg_plan(
    plan_path: &Path,
    expected_digest: &str,
    leg_num: usize,
    expected_tree: Option<&str>,
) -> Result<VerifiedLeg> {
    let bytes = fs::read(plan_path)
        .map_err(|e| err(format!("couldn't read plan {}: {e}", plan_path.display())))?;
    verify_leg_plan_bytes(&bytes, expected_digest, leg_num, expected_tree)
}

/// Construct the `NIX_CONFIG` applied to leg and shared-cold builds: caller's
/// config first, then `max-silent-time`, optional per-build `timeout`, and
/// store-writer protections (`accept-flake-config = false`, `sandbox = true`).
pub(crate) fn leg_nix_config(
    caller: &str,
    max_silent_time: u32,
    build_timeout: Option<u32>,
    writes: bool,
) -> String {
    let mut cfg = if caller.is_empty() {
        format!("max-silent-time = {max_silent_time}")
    } else {
        format!("{caller}\nmax-silent-time = {max_silent_time}")
    };
    if let Some(secs) = build_timeout {
        cfg.push_str(&format!("\ntimeout = {secs}"));
    }
    if writes {
        cfg.push('\n');
        cfg.push_str(builds::NIX_CONFIG);
    }
    cfg
}

/// Classify a watched shared-cold worker exit, preserving `verdict::BROKEN`,
/// unexpected exit codes, missing/unreadable worker reports, and watch/deadline
/// errors as `GateVerdict::Error` rather than collapsing them into a check
/// failure or silently omitting degradations.
pub(crate) fn settle_shared_status(
    watched: Result<Ended>,
    has_report: bool,
) -> (GateVerdict, Option<String>) {
    match watched {
        Ok(Ended { code: 0, .. }) if has_report => (GateVerdict::Pass, None),
        Ok(Ended { code: 1, .. }) if has_report => (GateVerdict::Fail, None),
        Ok(Ended { code: 0 | 1, .. }) => (
            GateVerdict::Error,
            Some("shared cold build ended without writing a readable result report".to_owned()),
        ),
        Ok(Ended {
            code: verdict::BROKEN,
            last,
        }) => (
            GateVerdict::Error,
            Some(if last.is_empty() {
                "shared cold build broke without saying why".to_owned()
            } else {
                last
            }),
        ),
        Ok(Ended { code, .. }) => (
            GateVerdict::Error,
            Some(format!("shared cold build's worker ended with {code}")),
        ),
        Err(e) => (GateVerdict::Error, Some(e.to_string())),
    }
}

/// Apply build worker `NIX_CONFIG` and optional read-only build-store
/// substituter settings to a spawned `--worker shared` or `--worker leg`
/// process. Write authorization stays strictly tied to `BUILDS` (never
/// populated from `build_store`).
fn apply_worker_build_env(
    c: &mut Command,
    build_store: Option<&str>,
    build_store_key: Option<&str>,
    max_silent_time: u32,
    build_timeout: Option<u32>,
) {
    let base_cfg =
        builds::nix_config_with_read_store(&var("NIX_CONFIG"), build_store, build_store_key);
    c.env(
        "NIX_CONFIG",
        leg_nix_config(&base_cfg, max_silent_time, build_timeout, builds::writes()),
    );
    if !builds::was_dropped()
        && let Some(url) = build_store
            .map(str::trim)
            .filter(|u| !builds::normalize_url(u).is_empty())
    {
        c.env("BUILDS_SUBSTITUTER", url);
    }
}

/// Build `plan.shared_cold` derivations once (in the plan job or single-job
/// mode) without evaluating anything, preserving `heavy` slots, `max-silent-time`,
/// deadlines, and substituter fallback rules.
pub fn run_shared_cold(opts: &SharedColdOptions<'_>) -> Result<SharedBuildOutcome> {
    let bytes = fs::read(opts.plan_path).map_err(|e| {
        err(format!(
            "couldn't read plan {}: {e}",
            opts.plan_path.display()
        ))
    })?;
    let plan = planner::verify_plan(&bytes, opts.plan_digest)?;
    if plan.shared_cold.is_empty() {
        return Ok(SharedBuildOutcome {
            status: GateVerdict::Pass,
            error: None,
            duration_ms: 0,
            degradations: current_degradations(),
        });
    }
    if let Some(parent) = opts.log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let work = Work::new_in(&temp_base(), "flake-shared")?;
    let report_path = work.0.join("shared-report.json");
    let mut log_file = fs::File::create(opts.log_path)
        .map_err(|e| err(format!("couldn't create {}: {e}", opts.log_path.display())))?;
    let mut worker_args = vec![
        "--worker".to_owned(),
        "shared".to_owned(),
        "--plan".to_owned(),
        s(opts.plan_path).to_owned(),
        "--plan-digest".to_owned(),
        planner::plan_digest(&bytes),
        "--worker-report".to_owned(),
        s(&report_path).to_owned(),
    ];
    if let Some(r) = opts.roots_dir {
        worker_args.extend(["--roots-dir".to_owned(), s(r).to_owned()]);
    }
    let refs: Vec<&str> = worker_args.iter().map(String::as_str).collect();
    let mut c = merged(s(&env::current_exe()?), &refs);
    apply_worker_build_env(
        &mut c,
        opts.build_store,
        opts.build_store_key,
        opts.max_silent_time,
        opts.build_timeout,
    );
    let started = Instant::now();
    let watched = watch_duration(c, opts.run_timeout, &mut log_file, &mut io::stdout());
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let report: Option<SharedWorkerReport> = fs::read(&report_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let (status, error) = settle_shared_status(watched, report.is_some());
    let degradations = merge_degradations(report.map(|r| r.degradations).unwrap_or_default());
    Ok(SharedBuildOutcome {
        status,
        error,
        duration_ms,
        degradations,
    })
}

/// Internal `--worker shared` entrypoint invoked by [`run_shared_cold`].
pub fn shared_worker_cli(args: &[String]) -> i32 {
    let result = (|| -> Result<bool> {
        let mut plan: Option<PathBuf> = None;
        let mut plan_digest: Option<String> = None;
        let mut roots_dir: Option<PathBuf> = None;
        let mut report_path: Option<PathBuf> = None;
        let mut i = 0;
        while i < args.len() {
            let flag = args[i].as_str();
            let next = |i: &mut usize| -> Result<String> {
                *i += 1;
                args.get(*i)
                    .cloned()
                    .ok_or_else(|| err(format!("{flag} requires a value")))
            };
            match flag {
                "--plan" => plan = Some(PathBuf::from(next(&mut i)?)),
                "--plan-digest" => plan_digest = Some(next(&mut i)?),
                "--roots-dir" => roots_dir = Some(PathBuf::from(next(&mut i)?)),
                "--worker-report" => report_path = Some(PathBuf::from(next(&mut i)?)),
                other => return Err(err(format!("unknown shared worker flag {other:?}"))),
            }
            i += 1;
        }
        let plan_path = plan.ok_or_else(|| err("shared worker missing --plan"))?;
        let digest = plan_digest.ok_or_else(|| err("shared worker missing --plan-digest"))?;
        let bytes = fs::read(&plan_path)?;
        let plan = planner::verify_plan(&bytes, &digest)?;
        let work = Work::new_in(&temp_base(), "shared-roots")?;
        let roots = match roots_dir {
            Some(dir) => {
                fs::create_dir_all(&dir)?;
                dir
            }
            None => work.0.clone(),
        };
        builds::announce_bootstrap_drop();
        let targets: Vec<String> = plan
            .shared_cold
            .iter()
            .map(|d| format!("{}^*", d.drv))
            .collect();
        println!(
            "building {} shared cold derivation(s) from plan sha256:{}",
            targets.len(),
            planner::plan_digest(&bytes),
        );
        let built = build::checks(None, &targets, &roots);
        if let Some(p) = &report_path {
            let report = SharedWorkerReport {
                degradations: current_degradations(),
            };
            let write_res =
                write_file_creating_parents(p, serde_json::to_vec(&report)?).map_err(|e| {
                    err(format!(
                        "couldn't write shared worker report {}: {e}",
                        p.display()
                    ))
                });
            if built.is_ok() {
                write_res?;
            }
        }
        built
    })();
    verdict::worker(result)
}

fn temp_base() -> PathBuf {
    env::var("RUNNER_TEMP")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
}

fn load_flaky(expired: Option<&Path>, report: Option<&Path>) -> Option<Flaky> {
    match (expired, report) {
        (Some(e), Some(r)) => Flaky::new(s(e), s(r)),
        (Some(e), None) => Flaky::new(s(e), &var("FLAKY_REPORT")),
        (None, Some(r)) => Flaky::new(&var("FLAKY_EXPIRED"), s(r)),
        (None, None) => Flaky::from_env(),
    }
}

/// Execute the build-only leg worker inside the watched process. Evaluates
/// nothing: builds only the verified leg's `.drv^*` targets.
fn run_worker_body(
    verified: &VerifiedLeg,
    flaky: Option<&Flaky>,
    roots: &Path,
    report_path: &Path,
) -> Result<bool> {
    builds::announce_bootstrap_drop();
    println!(
        "leg {}: building {} check(s) ({} derivation(s)) from plan sha256:{}",
        verified.planned_leg.leg,
        verified.checks.len(),
        verified.planned_leg.drvs.len(),
        verified.plan_digest,
    );
    let targets: Vec<Check> = verified
        .checks
        .iter()
        .map(|c| Check {
            name: Some(c.name.clone()),
            target: format!("{}^*", c.drv),
        })
        .collect();
    let (ok, records) = build::gated_detailed(flaky, None, &targets, roots)?;
    let mut leg_checks = Vec::with_capacity(verified.checks.len());
    for (planned, rec) in verified.checks.iter().zip(records) {
        let outcome = match rec.outcome {
            CheckBuildOutcome::Built => LegCheckOutcome::Built,
            CheckBuildOutcome::Failed => LegCheckOutcome::Failed,
            CheckBuildOutcome::Flaked => LegCheckOutcome::Flaked,
        };
        let cold = if planned.leg_cold_drvs.is_empty() {
            planned.cold_drvs.clone()
        } else {
            planned.leg_cold_drvs.clone()
        };
        leg_checks.push(LegCheckResult {
            name: planned.name.clone(),
            drv: planned.drv.clone(),
            outcome,
            duration_ms: rec.duration_ms,
            cold_drvs: cold,
            attempts: rec.attempts,
            flaky_reported: rec.flaky_reported,
        });
    }
    let report = WorkerReport {
        checks: leg_checks,
        degradations: current_degradations(),
    };
    write_file_creating_parents(report_path, serde_json::to_vec(&report)?)?;
    Ok(ok)
}

/// Internal `--worker leg` entrypoint invoked by [`run_leg`] under `watch()`.
pub fn worker_cli(args: &[String]) -> i32 {
    let result = (|| -> Result<bool> {
        let mut plan: Option<PathBuf> = None;
        let mut plan_digest: Option<String> = None;
        let mut leg_num: Option<usize> = None;
        let mut report_path: Option<PathBuf> = None;
        let mut flaky_expired: Option<PathBuf> = None;
        let mut flaky_report: Option<PathBuf> = None;
        let mut roots_dir: Option<PathBuf> = None;
        let mut tree: Option<String> = None;
        let mut i = 0;
        while i < args.len() {
            let flag = args[i].as_str();
            let next = |i: &mut usize| -> Result<String> {
                *i += 1;
                args.get(*i)
                    .cloned()
                    .ok_or_else(|| err(format!("{flag} requires a value")))
            };
            match flag {
                "--plan" => plan = Some(PathBuf::from(next(&mut i)?)),
                "--plan-digest" => plan_digest = Some(next(&mut i)?),
                "--leg" => leg_num = Some(planner::parse_max_legs(&next(&mut i)?, "--leg")?),
                "--worker-report" => report_path = Some(PathBuf::from(next(&mut i)?)),
                "--flaky-expired" => flaky_expired = Some(PathBuf::from(next(&mut i)?)),
                "--flaky-report" => flaky_report = Some(PathBuf::from(next(&mut i)?)),
                "--roots-dir" => roots_dir = Some(PathBuf::from(next(&mut i)?)),
                "--tree" => tree = Some(next(&mut i)?),
                other => return Err(err(format!("unknown leg worker flag {other:?}"))),
            }
            i += 1;
        }
        let plan = plan.ok_or_else(|| err("leg worker missing --plan"))?;
        let plan_digest = plan_digest.ok_or_else(|| err("leg worker missing --plan-digest"))?;
        let leg_num = leg_num.ok_or_else(|| err("leg worker missing --leg"))?;
        let report_path = report_path.ok_or_else(|| err("leg worker missing --worker-report"))?;
        let verified = verify_leg_plan(&plan, &plan_digest, leg_num, tree.as_deref())?;
        let work = Work::new_in(&temp_base(), "leg-roots")?;
        let roots = match roots_dir {
            Some(dir) => {
                fs::create_dir_all(&dir)?;
                dir
            }
            None => work.0.clone(),
        };
        let flaky = load_flaky(flaky_expired.as_deref(), flaky_report.as_deref());
        run_worker_body(&verified, flaky.as_ref(), &roots, &report_path)
    })();
    verdict::worker(result)
}

fn leg_worker_args(opts: &LegOptions, plan_digest: &str, report_path: &Path) -> Vec<String> {
    let mut args = vec![
        "--worker".to_owned(),
        "leg".to_owned(),
        "--plan".to_owned(),
        s(&opts.plan).to_owned(),
        "--plan-digest".to_owned(),
        plan_digest.to_owned(),
        "--leg".to_owned(),
        opts.leg.to_string(),
        "--worker-report".to_owned(),
        s(report_path).to_owned(),
    ];
    if let Some(t) = &opts.tree {
        args.extend(["--tree".to_owned(), t.clone()]);
    }
    if let Some(p) = &opts.flaky_expired {
        args.extend(["--flaky-expired".to_owned(), s(p).to_owned()]);
    }
    if let Some(p) = &opts.flaky_report {
        args.extend(["--flaky-report".to_owned(), s(p).to_owned()]);
    }
    if let Some(p) = &opts.roots_dir {
        args.extend(["--roots-dir".to_owned(), s(p).to_owned()]);
    }
    args
}

/// Execute a verified build-only leg under `watch()` with deadline enforcement,
/// capturing the leg log, free disk at start/end, queue wait, and per-check
/// results, and writing the [`LegResult`] JSON when `opts.out` is set.
pub fn run_leg(opts: &LegOptions) -> Result<LegResult> {
    // Verify plan digest and leg consistency immediately before doing any work.
    let verified = verify_leg_plan(
        &opts.plan,
        &opts.plan_digest,
        opts.leg,
        opts.tree.as_deref(),
    )?;
    if let Some(archive) = &opts.import_drvs {
        let digest = opts
            .drvs_digest
            .as_deref()
            .ok_or_else(|| err("--import-drvs requires --drvs-digest <DIGEST> (or DRVS_DIGEST)"))?;
        crate::drvs::import_drvs(archive, digest, &verified.planned_leg.drvs)?;
    }

    let mut disk = DiskSpace::start(Some(Path::new(&verified.plan.store.store_dir)));
    let started = Instant::now();

    let work = Work::new_in(&temp_base(), "flake-leg")?;
    let report_path = work.0.join("worker-report.json");
    let log_path = match &opts.log {
        Some(p) => {
            if let Some(parent) = p.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            p.clone()
        }
        None => {
            let runner_temp = var("RUNNER_TEMP");
            if !runner_temp.is_empty() {
                PathBuf::from(runner_temp).join(format!("leg-{}.log", opts.leg))
            } else {
                work.0.join(format!("leg-{}.log", opts.leg))
            }
        }
    };
    let mut log_file = fs::File::create(&log_path)
        .map_err(|e| err(format!("couldn't create {}: {e}", log_path.display())))?;

    let worker_args = leg_worker_args(opts, &verified.plan_digest, &report_path);
    let refs: Vec<&str> = worker_args.iter().map(String::as_str).collect();
    let mut c = merged(s(&env::current_exe()?), &refs);
    apply_worker_build_env(
        &mut c,
        opts.build_store.as_deref(),
        opts.build_store_key.as_deref(),
        opts.max_silent_time,
        opts.build_timeout,
    );
    let limit = opts
        .run_timeout_duration
        .unwrap_or_else(|| Duration::from_secs(u64::from(opts.run_timeout)));
    let watched = watch_duration(c, limit, &mut log_file, &mut io::stdout());
    drop(log_file);

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    disk.finish();

    let report: Option<WorkerReport> = fs::read(&report_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let (status, error_msg) = settle_leg_status(opts.leg, watched, report.is_some());
    let log_sha256 = sha256_file(&log_path).ok();
    let (checks, degradations) = match report {
        Some(r) => (r.checks, merge_degradations(r.degradations)),
        None => (Vec::new(), current_degradations()),
    };

    let result = LegResult {
        contract: LEG_CONTRACT.to_owned(),
        leg: opts.leg,
        run_attempt: opts.run_attempt,
        plan_digest: verified.plan_digest,
        tree: verified.plan.tree,
        status,
        error: error_msg,
        checks,
        duration_ms,
        queue_wait_ms: opts.queue_wait_ms,
        disk,
        log_sha256,
        log_path: opts.log.as_ref().map(|p| p.to_string_lossy().into_owned()),
        degradations,
    };

    if let Some(out) = &opts.out {
        write_file_creating_parents(out, serde_json::to_vec_pretty(&result)?)?;
    }
    Ok(result)
}

fn settle_leg_status(
    leg_num: usize,
    watched: Result<Ended>,
    has_report: bool,
) -> (GateVerdict, Option<String>) {
    match watched {
        Ok(Ended { code: 0, .. }) if has_report => (GateVerdict::Pass, None),
        Ok(Ended { code: 1, .. }) if has_report => (GateVerdict::Fail, None),
        Ok(Ended { code: 0 | 1, .. }) => (
            GateVerdict::Error,
            Some(format!(
                "leg {leg_num} ended without writing its result report"
            )),
        ),
        Ok(Ended {
            code: verdict::BROKEN,
            last,
        }) => (
            GateVerdict::Error,
            Some(if last.is_empty() {
                format!("leg {leg_num} broke without saying why")
            } else {
                last
            }),
        ),
        Ok(Ended { code, .. }) => (
            GateVerdict::Error,
            Some(format!("leg {leg_num}'s worker ended with {code}")),
        ),
        Err(e) => (GateVerdict::Error, Some(e.to_string())),
    }
}

fn parse_u32_pos(raw: &str, name: &str) -> Result<u32> {
    let v = raw
        .trim()
        .parse::<u32>()
        .map_err(|_| err(format!("{name}: {raw:?} is not a positive integer")))?;
    if v == 0 {
        return Err(err(format!("{name} must be at least 1")));
    }
    Ok(v)
}

#[derive(Default)]
struct LegCliFlags {
    plan: Option<PathBuf>,
    plan_digest: Option<String>,
    leg: Option<usize>,
    run_attempt: Option<u32>,
    out: Option<PathBuf>,
    log: Option<PathBuf>,
    tree: Option<String>,
    build_store: Option<String>,
    build_store_key: Option<String>,
    queue_wait_ms: Option<u64>,
    max_silent_time: Option<u32>,
    build_timeout: Option<u32>,
    run_timeout: Option<u32>,
    flaky_expired: Option<PathBuf>,
    flaky_report: Option<PathBuf>,
    roots_dir: Option<PathBuf>,
    import_drvs: Option<PathBuf>,
    drvs_digest: Option<String>,
}

fn parse_leg_flags(args: &[String]) -> Result<Option<LegCliFlags>> {
    let mut f = LegCliFlags::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = |i: &mut usize| -> Result<String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| err(format!("{flag} requires a value")))
        };
        match flag {
            "-h" | "--help" => return Ok(None),
            "--plan" => f.plan = Some(PathBuf::from(next(&mut i)?)),
            "--plan-digest" => f.plan_digest = Some(next(&mut i)?),
            "--leg" => f.leg = Some(planner::parse_max_legs(&next(&mut i)?, "--leg")?),
            "--run-attempt" => {
                f.run_attempt = Some(parse_u32_pos(&next(&mut i)?, "--run-attempt")?)
            }
            "--out" => f.out = Some(PathBuf::from(next(&mut i)?)),
            "--log" => f.log = Some(PathBuf::from(next(&mut i)?)),
            "--tree" => f.tree = Some(next(&mut i)?),
            "--build-store" => {
                let trimmed = next(&mut i)?.trim().to_owned();
                f.build_store = (!builds::normalize_url(&trimmed).is_empty()).then_some(trimmed);
            }
            "--build-store-key" => {
                let trimmed = next(&mut i)?.trim().to_owned();
                f.build_store_key = (!trimmed.is_empty()).then_some(trimmed);
            }
            "--queue-wait-ms" => {
                f.queue_wait_ms = Some(parse_u64(&next(&mut i)?, "--queue-wait-ms")?)
            }
            "--max-silent-time" => {
                f.max_silent_time = Some(parse_u32_pos(&next(&mut i)?, "--max-silent-time")?)
            }
            "--build-timeout" => {
                f.build_timeout = Some(parse_u32_pos(&next(&mut i)?, "--build-timeout")?)
            }
            "--run-timeout" => {
                f.run_timeout = Some(parse_u32_pos(&next(&mut i)?, "--run-timeout")?)
            }
            "--flaky-expired" => f.flaky_expired = Some(PathBuf::from(next(&mut i)?)),
            "--flaky-report" => f.flaky_report = Some(PathBuf::from(next(&mut i)?)),
            "--roots-dir" => f.roots_dir = Some(PathBuf::from(next(&mut i)?)),
            "--import-drvs" => f.import_drvs = Some(PathBuf::from(next(&mut i)?)),
            "--drvs-digest" => f.drvs_digest = Some(next(&mut i)?),
            other => return Err(err(format!("unknown flag {other:?}"))),
        }
        i += 1;
    }
    Ok(Some(f))
}

pub(crate) fn parse_args<F>(args: &[String], mut env_var: F) -> Result<Option<LegOptions>>
where
    F: FnMut(&str) -> Option<String>,
{
    let Some(f) = parse_leg_flags(args)? else {
        return Ok(None);
    };
    let non_empty = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    let plan = f.plan.ok_or_else(|| err("leg requires --plan <PATH>"))?;
    let plan_digest = f
        .plan_digest
        .or_else(|| non_empty(env_var("PLAN_DIGEST")))
        .ok_or_else(|| err("leg requires --plan-digest <DIGEST> (or PLAN_DIGEST)"))?;
    let leg = match f.leg {
        Some(n) => n,
        None => {
            let raw =
                non_empty(env_var("LEG")).ok_or_else(|| err("leg requires --leg <N> (or LEG)"))?;
            planner::parse_max_legs(&raw, "LEG")?
        }
    };
    let queue_wait_ms = match f.queue_wait_ms {
        Some(ms) => Some(ms),
        None => queue_wait_from_env(&mut env_var)?,
    };
    let run_attempt = match f.run_attempt {
        Some(v) => Some(v),
        None => match non_empty(env_var("GITHUB_RUN_ATTEMPT")) {
            Some(raw) => Some(parse_u32_pos(&raw, "GITHUB_RUN_ATTEMPT")?),
            None => None,
        },
    };
    let build_timeout = match f.build_timeout {
        Some(v) => Some(v),
        None => match non_empty(env_var("BURROW_BUILD_TIMEOUT")) {
            Some(raw) => Some(parse_u32_pos(&raw, "BURROW_BUILD_TIMEOUT")?),
            None => None,
        },
    };
    Ok(Some(LegOptions {
        plan,
        plan_digest,
        leg,
        run_attempt,
        out: f.out,
        log: f.log,
        tree: f.tree,
        build_store: f.build_store,
        build_store_key: f.build_store_key,
        queue_wait_ms,
        max_silent_time: f.max_silent_time.unwrap_or(SILENT_SECONDS),
        build_timeout,
        run_timeout: f.run_timeout.unwrap_or(RUN_SECONDS),
        run_timeout_duration: None,
        flaky_expired: f.flaky_expired,
        flaky_report: f.flaky_report,
        roots_dir: f.roots_dir,
        import_drvs: f.import_drvs,
        drvs_digest: f.drvs_digest.or_else(|| non_empty(env_var("DRVS_DIGEST"))),
    }))
}

fn usage() -> &'static str {
    "usage: burrow-flake-check leg --plan <PATH> --plan-digest <DIGEST> --leg <N> [OPTIONS]

Options:
  --plan <PATH>             Canonical plan JSON emitted by `plan`
  --plan-digest <DIGEST>    Expected SHA-256 digest of --plan (default: PLAN_DIGEST)
  --leg <N>                 1-based leg number to build (default: LEG)
  --run-attempt <N>         Workflow run attempt number (default: GITHUB_RUN_ATTEMPT)
  --out <PATH>              Write leg result JSON (`burrow-flake-leg/v1`) to PATH
  --log <PATH>              Write leg build log to PATH
  --tree <OID>              Expected git tree OID to verify against plan
  --build-store <URL>       Read-only build store substituter URL
  --build-store-key <KEY>   Public key for --build-store
  --queue-wait-ms <MS>      Runner queue wait in milliseconds (default: BURROW_QUEUE_WAIT_MS)
  --max-silent-time <SECS>  Per-build silence timeout (default: 3600)
  --build-timeout <SECS>    Per-build hard deadline in seconds (default: BURROW_BUILD_TIMEOUT)
  --run-timeout <SECS>      Whole-leg wall-clock deadline (default: 10800)
  --flaky-expired <PATH>    Path to expired flaky checks list (default: FLAKY_EXPIRED)
  --flaky-report <PATH>     Path to flaky JSONL report (default: FLAKY_REPORT)
  --roots-dir <PATH>        Directory for temporary GC roots
  --import-drvs <PATH>      Derivation closure archive exported by `plan`
  --drvs-digest <DIGEST>    Expected SHA-256 digest of `--import-drvs` (default: DRVS_DIGEST)"
}

/// CLI entrypoint for `burrow-flake-check leg`. Returns `Ok(true)` if the leg
/// passed, `Ok(false)` if checks failed or the leg errored (after writing the
/// leg result record), or `Err` on immediate verification/argument failure.
pub fn cli(args: &[String]) -> Result<bool> {
    let Some(opts) = parse_args(args, |k| env::var(k).ok())? else {
        println!("{}", usage());
        return Ok(true);
    };
    let res = run_leg(&opts)?;
    if opts.out.is_none() {
        io::stdout().write_all(&serde_json::to_vec_pretty(&res)?)?;
        io::stdout().write_all(b"\n")?;
    }
    Ok(res.status == GateVerdict::Pass)
}
