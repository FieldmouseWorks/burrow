//! Single-job combined execution mode (`burrow-flake-check run`):
//! executes `plan` (with `max_legs = 1`), builds any `shared_cold` derivations
//! and leg 1's assigned derivations through the same build-only leg path
//! (skipping builds completely when `nothing_to_build`), and joins everything
//! into the same unified result file (`burrow-flake-result/v1`) for machine
//! runners (`legs: 1`, `install-nix: false`) and local `flake-gate`.
use super::*;
use crate::join::{JoinInputs, join_plan, load_gate_file};
use crate::leg::{LegOptions, SharedColdOptions, run_leg, run_shared_cold};
use crate::planner::PlanOutput;
use crate::result::{
    DiskSpace, GateResult, GateVerdict, LEG_CONTRACT, LegResult, Revision, check_deadline,
    emit_outputs, parse_u64, queue_wait_from_env, write_file_creating_parents,
};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Options for single-job mode (`burrow-flake-check run`).
#[derive(Debug, Clone)]
pub struct SingleOptions {
    pub flake: PathBuf,
    pub system: Option<String>,
    pub skip: Vec<String>,
    pub build_store: Option<String>,
    pub build_store_key: Option<String>,
    pub tree_override: Option<String>,
    pub gate_file: Option<PathBuf>,
    pub commit: Option<String>,
    pub revision: Option<Revision>,
    pub out: Option<PathBuf>,
    pub plan_out: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub log_artifact: Option<String>,
    pub summary_out: Option<PathBuf>,
    pub predicate_out: Option<PathBuf>,
    pub predicate_compact_out: Option<PathBuf>,
    pub subject_out: Option<PathBuf>,
    pub error_out: Option<PathBuf>,
    pub queue_wait_ms: Option<u64>,
    pub max_silent_time: u32,
    pub build_timeout: Option<u32>,
    pub run_timeout: u32,
    pub flaky_expired: Option<PathBuf>,
    pub flaky_report: Option<PathBuf>,
    pub flaky_filed: Option<bool>,
    pub tree_source: bool,
}

fn resolve_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

impl SingleOptions {
    /// Resolve all caller-supplied relative file and directory paths against
    /// `cwd` (including `FLAKY_EXPIRED` / `FLAKY_REPORT` when supplied via
    /// environment variables) so entering a temporary `--tree-source` checkout
    /// never redirects reads or writes into the temporary directory.
    pub(crate) fn resolve_paths(&self, cwd: &Path) -> Self {
        let mut resolved = self.clone();
        resolved.flake = resolve_path(cwd, &self.flake);
        resolved.gate_file = self.gate_file.as_deref().map(|p| resolve_path(cwd, p));
        resolved.out = self.out.as_deref().map(|p| resolve_path(cwd, p));
        resolved.plan_out = self.plan_out.as_deref().map(|p| resolve_path(cwd, p));
        resolved.log = self.log.as_deref().map(|p| resolve_path(cwd, p));
        resolved.summary_out = self.summary_out.as_deref().map(|p| resolve_path(cwd, p));
        resolved.predicate_out = self.predicate_out.as_deref().map(|p| resolve_path(cwd, p));
        resolved.predicate_compact_out = self
            .predicate_compact_out
            .as_deref()
            .map(|p| resolve_path(cwd, p));
        resolved.subject_out = self.subject_out.as_deref().map(|p| resolve_path(cwd, p));
        resolved.error_out = self.error_out.as_deref().map(|p| resolve_path(cwd, p));
        resolved.flaky_expired = self
            .flaky_expired
            .as_deref()
            .map(|p| resolve_path(cwd, p))
            .or_else(|| {
                let v = var("FLAKY_EXPIRED");
                (!v.is_empty()).then(|| resolve_path(cwd, Path::new(&v)))
            });
        resolved.flaky_report = self
            .flaky_report
            .as_deref()
            .map(|p| resolve_path(cwd, p))
            .or_else(|| {
                let v = var("FLAKY_REPORT");
                (!v.is_empty()).then(|| resolve_path(cwd, Path::new(&v)))
            });
        resolved
    }
}

fn temp_base(caller_cwd: &Path) -> PathBuf {
    env::var("RUNNER_TEMP")
        .ok()
        .filter(|v| !v.is_empty())
        .map(|v| resolve_path(caller_cwd, Path::new(&v)))
        .unwrap_or_else(env::temp_dir)
}

struct PlannedBuildOutput {
    shared_build_ms: u64,
    shared_build_status: Option<GateVerdict>,
    shared_build_error: Option<String>,
    degradations: Vec<String>,
    leg_results: Vec<LegResult>,
    leg_logs: BTreeMap<usize, PathBuf>,
    shared_log: Option<PathBuf>,
}

struct PlanFailure {
    verdict: GateVerdict,
    error: Option<String>,
    duration_ms: u64,
}

enum PlanOutcome {
    Planned(Box<PlanOutput>),
    Failed(PlanFailure),
}

/// Run `burrow-flake-check plan` in a watched child process bounded by the
/// shared run `deadline` so a hung evaluation or store query cannot outlive
/// `run --run-timeout`.
fn run_plan_bounded(
    opts: &SingleOptions,
    plan_flake: &Path,
    plan_path: &Path,
    digest_path: &Path,
    roots: &Path,
    plan_log_path: &Path,
    deadline: Instant,
) -> Result<PlanOutcome> {
    let started = Instant::now();
    let mut plan_log = fs::File::create(plan_log_path)
        .map_err(|e| err(format!("couldn't create {}: {e}", plan_log_path.display())))?;
    let mut args = vec![
        "plan".to_owned(),
        "--flake".to_owned(),
        s(plan_flake).to_owned(),
        "--max-legs".to_owned(),
        "1".to_owned(),
        "--out".to_owned(),
        s(plan_path).to_owned(),
        "--digest-out".to_owned(),
        s(digest_path).to_owned(),
        "--roots-dir".to_owned(),
        s(roots).to_owned(),
    ];
    if let Some(sys) = &opts.system {
        args.extend(["--system".to_owned(), sys.clone()]);
    }
    if !opts.skip.is_empty() {
        args.extend(["--skip".to_owned(), opts.skip.join(" ")]);
    }
    if let Some(url) = &opts.build_store {
        args.extend(["--build-store".to_owned(), url.clone()]);
    }
    if let Some(key) = &opts.build_store_key {
        args.extend(["--build-store-key".to_owned(), key.clone()]);
    }
    if let Some(tree) = &opts.tree_override {
        args.extend(["--tree".to_owned(), tree.clone()]);
    }
    if let Some(wait) = opts.queue_wait_ms {
        args.extend(["--queue-wait-ms".to_owned(), wait.to_string()]);
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut c = merged(s(&env::current_exe()?), &refs);
    for key in [
        "SKIP",
        "BURROW_MAX_LEGS",
        "LEGS",
        "TREE_SOURCE",
        "BUILDS_SUBSTITUTER",
        "BUILDS",
        "BURROW_BUILDS_PUBLIC_KEY",
        "BUILDS_PUBLIC_KEY",
        "BURROW_QUEUE_WAIT_MS",
        "QUEUE_WAIT_MS",
    ] {
        c.env_remove(key);
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    let ended = watch_duration(c, rem, &mut plan_log, &mut io::stderr())?;
    drop(plan_log);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if ended.code == 1 {
        return Ok(PlanOutcome::Failed(PlanFailure {
            verdict: GateVerdict::Fail,
            error: None,
            duration_ms,
        }));
    }
    if ended.code != 0 {
        let why = if ended.code == verdict::BROKEN && !ended.last.is_empty() {
            ended.last
        } else if !ended.last.is_empty() {
            format!("plan ended with {}: {}", ended.code, ended.last)
        } else {
            format!("plan exited with {}", ended.code)
        };
        let _ = writeln!(
            io::stdout(),
            "::error title=The gate broke::{}",
            why.replace('%', "%25")
        );
        return Ok(PlanOutcome::Failed(PlanFailure {
            verdict: GateVerdict::Error,
            error: Some(why),
            duration_ms,
        }));
    }
    let canonical_json = fs::read(plan_path)
        .map_err(|e| err(format!("couldn't read {}: {e}", plan_path.display())))?;
    let digest = fs::read_to_string(digest_path)
        .map_err(|e| err(format!("couldn't read {}: {e}", digest_path.display())))?
        .trim()
        .to_owned();
    let plan = planner::verify_plan(&canonical_json, &digest)?;
    Ok(PlanOutcome::Planned(Box::new(PlanOutput {
        plan,
        canonical_json,
        digest,
    })))
}

fn build_planned_work(
    opts: &SingleOptions,
    plan_out: &PlanOutput,
    plan_path: &Path,
    roots: &Path,
    work_dir: &Path,
    deadline: Instant,
) -> Result<PlannedBuildOutput> {
    let shared_log_path = work_dir.join("shared.log");
    let mut degradations = Vec::new();
    if builds::was_dropped() {
        degradations.push(builds::DEGRADED_BUILDS_FALLBACK.to_owned());
    }
    let (shared_build_ms, shared_build_status, shared_build_error) =
        if !plan_out.plan.shared_cold.is_empty() {
            check_deadline(Some(deadline), "shared cold build")?;
            let rem = deadline.saturating_duration_since(Instant::now());
            let outcome = run_shared_cold(&SharedColdOptions {
                plan_path,
                plan_digest: &plan_out.digest,
                log_path: &shared_log_path,
                roots_dir: Some(roots),
                build_store: opts.build_store.as_deref(),
                build_store_key: opts.build_store_key.as_deref(),
                max_silent_time: opts.max_silent_time,
                build_timeout: opts.build_timeout,
                run_timeout: rem,
            })?;
            degradations.extend(outcome.degradations);
            (outcome.duration_ms, Some(outcome.status), outcome.error)
        } else {
            (0, None, None)
        };

    let mut leg_results = Vec::new();
    let mut leg_logs = BTreeMap::new();
    if !plan_out.plan.legs.is_empty() {
        if shared_build_status == Some(GateVerdict::Error) {
            let mut disk = DiskSpace::start(Some(Path::new(&plan_out.plan.store.store_dir)));
            disk.finish();
            leg_results.push(LegResult {
                contract: LEG_CONTRACT.to_owned(),
                leg: 1,
                run_attempt: None,
                plan_digest: plan_out.digest.clone(),
                tree: plan_out.plan.tree.clone(),
                status: GateVerdict::Error,
                error: Some("skipped after shared cold build error".to_owned()),
                checks: Vec::new(),
                duration_ms: 0,
                queue_wait_ms: None,
                disk,
                log_sha256: None,
                log_path: None,
                degradations: Vec::new(),
            });
        } else {
            check_deadline(Some(deadline), "leg 1 build")?;
            let leg_log_path = work_dir.join("leg-1.log");
            let rem = deadline.saturating_duration_since(Instant::now());
            let build_store_dropped = degradations
                .iter()
                .any(|d| d == builds::DEGRADED_BUILDS_FALLBACK);
            let leg_res = run_leg(&LegOptions {
                plan: plan_path.to_path_buf(),
                plan_digest: plan_out.digest.clone(),
                leg: 1,
                run_attempt: None,
                out: None,
                log: Some(leg_log_path.clone()),
                tree: opts.tree_override.clone(),
                build_store: (!build_store_dropped)
                    .then(|| opts.build_store.clone())
                    .flatten(),
                build_store_key: (!build_store_dropped)
                    .then(|| opts.build_store_key.clone())
                    .flatten(),
                queue_wait_ms: None,
                max_silent_time: opts.max_silent_time,
                build_timeout: opts.build_timeout,
                run_timeout: opts.run_timeout,
                run_timeout_duration: Some(rem),
                flaky_expired: opts.flaky_expired.clone(),
                flaky_report: opts.flaky_report.clone(),
                roots_dir: Some(roots.to_path_buf()),
                import_drvs: None,
                drvs_digest: None,
            })?;
            leg_results.push(leg_res);
            leg_logs.insert(1, leg_log_path);
        }
    }

    let shared_log = shared_log_path.is_file().then_some(shared_log_path);
    Ok(PlannedBuildOutput {
        shared_build_ms,
        shared_build_status,
        shared_build_error,
        degradations,
        leg_results,
        leg_logs,
        shared_log,
    })
}

fn single_plan_failure_result(
    opts: &SingleOptions,
    caller_cwd: &Path,
    plan_flake: &Path,
    plan_log_path: &Path,
    failure: PlanFailure,
    deadline: Instant,
) -> Result<GateResult> {
    check_deadline(Some(deadline), "writing plan failure result")?;
    let gate = match &opts.gate_file {
        Some(p) => Some(load_gate_file(p)?),
        None => None,
    };
    let log_out = opts.log.clone().or_else(|| {
        let rt = var("RUNNER_TEMP");
        (!rt.is_empty()).then(|| resolve_path(caller_cwd, &PathBuf::from(rt).join("flake.log")))
    });
    let tree = opts.tree_override.clone().or_else(|| {
        output(cmd(
            "git",
            &["-C", s(plan_flake), "rev-parse", "HEAD^{tree}"],
        ))
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| text_output(o.stdout).ok())
    });
    let commit = opts.commit.clone().or_else(|| {
        output(cmd(
            "git",
            &["-C", s(plan_flake), "rev-parse", "HEAD^{commit}"],
        ))
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| text_output(o.stdout).ok())
    });
    crate::attest::build_plan_failure_result(crate::attest::PlanFailureInputs {
        verdict: failure.verdict,
        error: failure.error,
        tree,
        commit,
        revision: opts.revision.clone(),
        gate,
        skipped: opts.skip.clone(),
        plan_log: Some(plan_log_path),
        log_out: log_out.as_deref(),
        log_artifact: opts.log_artifact.clone(),
        degradations: if builds::was_dropped() {
            vec![builds::DEGRADED_BUILDS_FALLBACK.to_owned()]
        } else {
            Vec::new()
        },
        duration_ms: failure.duration_ms,
    })
}

/// Run single-job mode end-to-end: plan (`max_legs = 1`), build shared cold
/// and leg 1 if needed, and join into the unified [`GateResult`], all under
/// one shared whole-run deadline (`deadline`).
fn run_single(opts: &SingleOptions, deadline: Instant) -> Result<GateResult> {
    let caller_cwd = env::current_dir()?;
    let opts = opts.resolve_paths(&caller_cwd);
    let opts = &opts;

    let (_tree_source, plan_flake) = if opts.tree_source {
        (
            Some(source::TreeSource::enter_in(&opts.flake)?),
            PathBuf::from("."),
        )
    } else {
        (None, opts.flake.clone())
    };

    let work = Work::new_in(&temp_base(&caller_cwd), "flake-run")?;
    let roots = work.0.join("roots");
    fs::create_dir(&roots)?;

    let plan_path = work.0.join("plan.json");
    let digest_path = work.0.join("plan.digest");
    let plan_log_path = work.0.join("plan.log");
    let plan_out = match run_plan_bounded(
        opts,
        &plan_flake,
        &plan_path,
        &digest_path,
        &roots,
        &plan_log_path,
        deadline,
    )? {
        PlanOutcome::Planned(p) => *p,
        PlanOutcome::Failed(failure) => {
            return single_plan_failure_result(
                opts,
                &caller_cwd,
                &plan_flake,
                &plan_log_path,
                failure,
                deadline,
            );
        }
    };

    if let Some(p) = &opts.plan_out {
        check_deadline(Some(deadline), "writing plan output")?;
        write_file_creating_parents(p, &plan_out.canonical_json)?;
    }

    let built = build_planned_work(opts, &plan_out, &plan_path, &roots, &work.0, deadline)?;

    check_deadline(Some(deadline), "join")?;
    let join_disk = DiskSpace::start(Some(Path::new(&plan_out.plan.store.store_dir)));
    let gate = match &opts.gate_file {
        Some(p) => Some(load_gate_file(p)?),
        None => None,
    };
    let skip_override = (!opts.skip.is_empty()).then(|| opts.skip.clone());
    let log_out = opts.log.clone().or_else(|| {
        let rt = var("RUNNER_TEMP");
        (!rt.is_empty()).then(|| resolve_path(&caller_cwd, &PathBuf::from(rt).join("flake.log")))
    });

    join_plan(JoinInputs {
        plan_bytes: plan_out.canonical_json,
        expected_plan_digest: plan_out.digest,
        expected_tree: opts.tree_override.clone(),
        leg_results: built.leg_results,
        leg_logs: built.leg_logs,
        shared_log: built.shared_log,
        log_out,
        log_sha256: None,
        log_artifact: opts.log_artifact.clone(),
        gate,
        commit: opts.commit.clone(),
        revision: opts.revision.clone(),
        skip_override,
        shared_build_ms: built.shared_build_ms,
        shared_build_status: built.shared_build_status,
        shared_build_error: built.shared_build_error,
        plan_queue_wait_ms: opts.queue_wait_ms,
        plan_disk: None,
        join_queue_wait_ms: None,
        join_disk,
        flaky_filed: opts.flaky_filed,
        extra_degradations: built.degradations,
        deadline: Some(deadline),
    })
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

fn parse_revision(raw: &str) -> Result<Revision> {
    let (base, head) = raw
        .split_once(':')
        .ok_or_else(|| err(format!("--revision expects BASE:HEAD, got {raw:?}")))?;
    if base.is_empty() || head.is_empty() {
        return Err(err(format!(
            "--revision expects non-empty BASE:HEAD, got {raw:?}"
        )));
    }
    Ok(Revision {
        base: base.to_owned(),
        head: head.to_owned(),
    })
}

#[derive(Default)]
struct SingleCliFlags {
    flake: PathBuf,
    system: Option<String>,
    skip: Vec<String>,
    skip_seen: bool,
    build_store: Option<String>,
    build_store_key: Option<String>,
    tree_override: Option<String>,
    gate_file: Option<PathBuf>,
    commit: Option<String>,
    revision: Option<Revision>,
    out: Option<PathBuf>,
    plan_out: Option<PathBuf>,
    log: Option<PathBuf>,
    log_artifact: Option<String>,
    summary_out: Option<PathBuf>,
    predicate_out: Option<PathBuf>,
    predicate_compact_out: Option<PathBuf>,
    subject_out: Option<PathBuf>,
    error_out: Option<PathBuf>,
    queue_wait_ms: Option<u64>,
    max_silent_time: Option<u32>,
    build_timeout: Option<u32>,
    run_timeout: Option<u32>,
    flaky_expired: Option<PathBuf>,
    flaky_report: Option<PathBuf>,
    flaky_filed: Option<bool>,
    tree_source: bool,
}

fn parse_single_flags(args: &[String]) -> Result<Option<SingleCliFlags>> {
    let mut f = SingleCliFlags {
        flake: PathBuf::from("."),
        ..SingleCliFlags::default()
    };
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
            "--flake" => f.flake = PathBuf::from(next(&mut i)?),
            "--system" => f.system = Some(next(&mut i)?),
            "--skip" => {
                f.skip_seen = true;
                f.skip.extend(
                    next(&mut i)?
                        .split(' ')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            "--build-store" => {
                let trimmed = next(&mut i)?.trim().to_owned();
                f.build_store = (!builds::normalize_url(&trimmed).is_empty()).then_some(trimmed);
            }
            "--build-store-key" => {
                let trimmed = next(&mut i)?.trim().to_owned();
                f.build_store_key = (!trimmed.is_empty()).then_some(trimmed);
            }
            "--tree" => f.tree_override = Some(next(&mut i)?),
            "--gate-file" => f.gate_file = Some(PathBuf::from(next(&mut i)?)),
            "--commit" => f.commit = Some(next(&mut i)?),
            "--revision" => f.revision = Some(parse_revision(&next(&mut i)?)?),
            "--out" => f.out = Some(PathBuf::from(next(&mut i)?)),
            "--plan-out" => f.plan_out = Some(PathBuf::from(next(&mut i)?)),
            "--log" => f.log = Some(PathBuf::from(next(&mut i)?)),
            "--log-artifact" => f.log_artifact = Some(next(&mut i)?),
            "--summary-out" => f.summary_out = Some(PathBuf::from(next(&mut i)?)),
            "--predicate-out" => f.predicate_out = Some(PathBuf::from(next(&mut i)?)),
            "--predicate-compact-out" => {
                f.predicate_compact_out = Some(PathBuf::from(next(&mut i)?))
            }
            "--subject-out" => f.subject_out = Some(PathBuf::from(next(&mut i)?)),
            "--error-out" => f.error_out = Some(PathBuf::from(next(&mut i)?)),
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
            "--flaky-filed" => {
                let raw = next(&mut i)?;
                f.flaky_filed = match raw.as_str() {
                    "true" | "success" => Some(true),
                    "false" | "failure" => Some(false),
                    _ => return Err(err(format!("--flaky-filed: invalid value {raw:?}"))),
                };
            }
            "--tree-source" => f.tree_source = true,
            other if other.starts_with('-') => return Err(err(format!("unknown flag {other:?}"))),
            positional if f.flake == Path::new(".") => f.flake = PathBuf::from(positional),
            positional => return Err(err(format!("unexpected argument {positional:?}"))),
        }
        i += 1;
    }
    Ok(Some(f))
}

fn parse_args<F>(args: &[String], mut env_var: F) -> Result<Option<SingleOptions>>
where
    F: FnMut(&str) -> Option<String>,
{
    let Some(f) = parse_single_flags(args)? else {
        return Ok(None);
    };
    let non_empty = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    let skip = if f.skip_seen {
        f.skip
    } else if let Some(v) = non_empty(env_var("SKIP")) {
        v.split(' ')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    let build_store = f.build_store.or_else(|| {
        non_empty(env_var("BUILDS_SUBSTITUTER"))
            .or_else(|| non_empty(env_var("BUILDS")))
            .filter(|u| !builds::normalize_url(u).is_empty())
    });
    let build_store_key = f.build_store_key.or_else(|| {
        non_empty(env_var("BURROW_BUILDS_PUBLIC_KEY"))
            .or_else(|| non_empty(env_var("BUILDS_PUBLIC_KEY")))
    });
    let queue_wait_ms = match f.queue_wait_ms {
        Some(ms) => Some(ms),
        None => queue_wait_from_env(&mut env_var)?,
    };
    let build_timeout = match f.build_timeout {
        Some(v) => Some(v),
        None => match non_empty(env_var("BURROW_BUILD_TIMEOUT")) {
            Some(raw) => Some(parse_u32_pos(&raw, "BURROW_BUILD_TIMEOUT")?),
            None => None,
        },
    };
    let tree_source = f.tree_source || env_var("TREE_SOURCE").as_deref() == Some("true");
    Ok(Some(SingleOptions {
        flake: f.flake,
        system: f.system,
        skip,
        build_store,
        build_store_key,
        tree_override: f.tree_override,
        gate_file: f.gate_file,
        commit: f.commit,
        revision: f.revision,
        out: f.out,
        plan_out: f.plan_out,
        log: f.log,
        log_artifact: f.log_artifact,
        summary_out: f.summary_out,
        predicate_out: f.predicate_out,
        predicate_compact_out: f.predicate_compact_out,
        subject_out: f.subject_out,
        error_out: f.error_out,
        queue_wait_ms,
        max_silent_time: f.max_silent_time.unwrap_or(SILENT_SECONDS),
        build_timeout,
        run_timeout: f.run_timeout.unwrap_or(RUN_SECONDS),
        flaky_expired: f.flaky_expired,
        flaky_report: f.flaky_report,
        flaky_filed: f.flaky_filed,
        tree_source,
    }))
}

fn usage() -> &'static str {
    "usage: burrow-flake-check run [OPTIONS] [FLAKE]

Combined single-job mode (plan + build + join) for machine runners (`legs: 1`,
`install-nix: false`) and local `flake-gate`, writing the unified result file.

Options:
  --flake <PATH>                   Flake directory (default: .)
  --system <SYSTEM>                Target Nix system (default: nix config show system)
  --skip <NAMES>                   Space-separated check names to skip (default: SKIP)
  --build-store <URL>              Build store URL (default: BUILDS_SUBSTITUTER or BUILDS)
  --build-store-key <KEY>          Build store public key (default: BURROW_BUILDS_PUBLIC_KEY)
  --tree <OID>                     Explicit tree identity override
  --gate-file <PATH>               Gate identity JSON (`gate.json`)
  --commit <SHA>                   Commit SHA for commit subject
  --revision <BASE:HEAD>           Revision base:head for PR subject
  --out <PATH>                     Write unified result JSON (`burrow-flake-result/v1`) to PATH
  --plan-out <PATH>                Also write canonical plan JSON to PATH
  --log <PATH>                     Write combined build log to PATH
  --log-artifact <NAME>            Log artifact name for attestation predicate
  --summary-out <PATH>             Write GitHub step summary Markdown to PATH
  --predicate-out <PATH>           Write pretty Conary predicate JSON to PATH
  --predicate-compact-out <PATH>   Write compact Conary predicate JSON to PATH
  --subject-out <PATH>             Write Conary subject file to PATH
  --error-out <PATH>               Write infrastructure error message to PATH on failure
  --queue-wait-ms <MS>             Runner queue wait in milliseconds
  --max-silent-time <SECS>         Per-build silence timeout (default: 3600)
  --build-timeout <SECS>           Per-build hard deadline in seconds
  --run-timeout <SECS>             Whole-run wall-clock deadline (default: 10800)
  --flaky-expired <PATH>           Path to expired flaky checks list (default: FLAKY_EXPIRED)
  --flaky-report <PATH>            Path to flaky JSONL report (default: FLAKY_REPORT)
  --flaky-filed <true|false>       Whether flaky check reports were filed
  --tree-source                    Evaluate from a private commit of the tree alone"
}

/// CLI entrypoint for `burrow-flake-check run`.
pub fn cli(args: &[String]) -> Result<bool> {
    let Some(opts) = parse_args(args, |k| env::var(k).ok())? else {
        println!("{}", usage());
        return Ok(true);
    };
    let deadline = Instant::now() + Duration::from_secs(u64::from(opts.run_timeout));
    let opts = opts.resolve_paths(&env::current_dir()?);
    let outcome = (|| -> Result<bool> {
        let result = run_single(&opts, deadline)?;
        emit_outputs(
            &result,
            opts.out.as_deref(),
            opts.summary_out.as_deref(),
            opts.predicate_out.as_deref(),
            opts.predicate_compact_out.as_deref(),
            opts.subject_out.as_deref(),
            Some(deadline),
        )?;
        Ok(result.result == GateVerdict::Pass)
    })();
    if let Err(e) = &outcome {
        let msg = e.to_string();
        verdict::note(&msg);
        if let Some(err_path) = &opts.error_out {
            let line = msg.replace(['\r', '\n'], " ");
            let _ = write_file_creating_parents(err_path, format!("{line}\n"));
        }
    }
    outcome
}
