//! Gate joiner (`burrow-flake-check join`):
//! verifies the plan digest, confirms every build the plan asked for has a
//! result on the plan's tree (failing if any planned build is missing or any
//! leg ran a different tree or plan), and writes the run's single unified
//! result file (`burrow-flake-result/v1`), optionally rendering the step
//! summary and Conary attestation predicate directly from it.
use super::*;
use crate::planner::{CheckStatus, GatePlan, PlannedLeg};
use crate::result::{
    CheckOutcome, CheckResult, DiskSpace, GateResult, GateVerdict, JobRecord, LEG_CONTRACT,
    LOG_STREAM_BUF_BYTES, LegCheckOutcome, LegCheckResult, LegResult, LogRef, PlanEvalTiming,
    RESULT_CONTRACT, Revision, RunTiming, parse_u64, queue_wait_from_env, sha256_file,
    write_file_creating_parents,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::time::Instant;

/// Inputs for pure plan + leg joining.
#[derive(Debug, Clone)]
pub struct JoinInputs {
    pub plan_bytes: Vec<u8>,
    pub expected_plan_digest: String,
    pub expected_tree: Option<String>,
    pub leg_results: Vec<LegResult>,
    pub leg_logs: BTreeMap<usize, PathBuf>,
    pub shared_log: Option<PathBuf>,
    pub log_out: Option<PathBuf>,
    pub log_sha256: Option<String>,
    pub log_artifact: Option<String>,
    pub gate: Option<serde_json::Value>,
    pub commit: Option<String>,
    pub revision: Option<Revision>,
    pub skip_override: Option<Vec<String>>,
    pub shared_build_ms: u64,
    pub shared_build_status: Option<GateVerdict>,
    pub shared_build_error: Option<String>,
    pub plan_queue_wait_ms: Option<u64>,
    pub plan_disk: Option<DiskSpace>,
    pub join_queue_wait_ms: Option<u64>,
    pub join_disk: DiskSpace,
    pub flaky_filed: Option<bool>,
    pub extra_degradations: Vec<String>,
}

/// Validate every leg result against the verified plan digest, tree identity,
/// planned leg list, and optional leg log digests.
fn validate_legs(
    plan: &GatePlan,
    plan_digest: &str,
    leg_results: &[LegResult],
    leg_logs: &BTreeMap<usize, PathBuf>,
) -> Result<BTreeMap<usize, LegResult>> {
    let planned_legs: BTreeMap<usize, &PlannedLeg> = plan.legs.iter().map(|l| (l.leg, l)).collect();
    let mut by_leg: BTreeMap<usize, LegResult> = BTreeMap::new();
    for lr in leg_results {
        if lr.contract != LEG_CONTRACT {
            return Err(err(format!(
                "leg {} has unexpected contract {:?}, expected {LEG_CONTRACT:?}",
                lr.leg, lr.contract
            )));
        }
        let leg_digest = lr
            .plan_digest
            .trim()
            .strip_prefix("sha256:")
            .unwrap_or(lr.plan_digest.trim());
        if leg_digest != plan_digest {
            return Err(err(format!(
                "leg {} ran a different plan: sha256:{leg_digest}, expected sha256:{plan_digest}",
                lr.leg
            )));
        }
        if lr.tree != plan.tree {
            return Err(err(format!(
                "leg {} ran a different tree than the plan: {:?} vs {:?}",
                lr.leg, lr.tree, plan.tree
            )));
        }
        if !planned_legs.contains_key(&lr.leg) {
            return Err(err(format!(
                "leg {} is not in the plan (plan expects {} leg(s))",
                lr.leg,
                plan.legs.len()
            )));
        }
        if by_leg.contains_key(&lr.leg) {
            return Err(err(format!("duplicate result for leg {}", lr.leg)));
        }
        if let Some(log_path) = leg_logs.get(&lr.leg)
            && let Some(expected_sha) = &lr.log_sha256
        {
            let actual_sha = sha256_file(log_path)?;
            if actual_sha != *expected_sha {
                return Err(err(format!(
                    "leg {} log digest mismatch: expected {expected_sha}, got {actual_sha}",
                    lr.leg
                )));
            }
        }
        by_leg.insert(lr.leg, lr.clone());
    }
    for &k in leg_logs.keys() {
        if !planned_legs.contains_key(&k) {
            return Err(err(format!(
                "unexpected log for leg {k} which is not in the plan"
            )));
        }
    }
    for &k in planned_legs.keys() {
        if !by_leg.contains_key(&k) {
            return Err(err(format!(
                "missing result for planned leg {k} of {}",
                planned_legs.len()
            )));
        }
    }
    Ok(by_leg)
}

/// Confirm every planned build check has an exact result in its assigned leg
/// (by check name and derivation path), with no unexpected or duplicate checks.
fn collect_leg_checks(
    plan: &GatePlan,
    by_leg: &BTreeMap<usize, LegResult>,
    shared_build_status: Option<GateVerdict>,
) -> Result<BTreeMap<String, (usize, LegCheckResult)>> {
    let planned_by_leg: BTreeMap<usize, BTreeSet<&str>> = plan
        .legs
        .iter()
        .map(|l| (l.leg, l.checks.iter().map(String::as_str).collect()))
        .collect();
    let shared_drvs: BTreeSet<&str> = plan.shared_cold.iter().map(|s| s.drv.as_str()).collect();

    let mut by_check: BTreeMap<String, (usize, LegCheckResult)> = BTreeMap::new();
    for (&leg_num, lr) in by_leg {
        let allowed = planned_by_leg
            .get(&leg_num)
            .ok_or_else(|| err(format!("unexpected leg {leg_num}")))?;
        let mut seen = BTreeSet::new();
        for c in &lr.checks {
            if !seen.insert(c.name.as_str()) {
                return Err(err(format!(
                    "leg {leg_num} reported duplicate check {:?}",
                    c.name
                )));
            }
            if !allowed.contains(c.name.as_str()) {
                return Err(err(format!(
                    "leg {leg_num} reported check {:?} which was not assigned to it",
                    c.name
                )));
            }
            if by_check
                .insert(c.name.clone(), (leg_num, c.clone()))
                .is_some()
            {
                return Err(err(format!(
                    "check {:?} was reported by more than one leg",
                    c.name
                )));
            }
        }
    }

    for pc in &plan.checks {
        if pc.status != CheckStatus::Build {
            continue;
        }
        let Some(assigned) = pc.assigned_leg else {
            if shared_drvs.contains(pc.drv.as_str()) {
                if shared_build_status.is_none() {
                    return Err(err(format!(
                        "planned build {:?} (shared_cold) has no result",
                        pc.name
                    )));
                }
                continue;
            }
            return Err(err(format!(
                "planned build {:?} has no assigned_leg in plan",
                pc.name
            )));
        };
        let leg_res = by_leg.get(&assigned).ok_or_else(|| {
            err(format!(
                "missing leg {assigned} for planned build {:?}",
                pc.name
            ))
        })?;
        match by_check.get(&pc.name) {
            Some((got_leg, got)) => {
                if *got_leg != assigned {
                    return Err(err(format!(
                        "planned build {:?} was reported by leg {got_leg}, expected leg {assigned}",
                        pc.name
                    )));
                }
                if got.drv != pc.drv {
                    return Err(err(format!(
                        "planned build {:?} built derivation {:?}, expected {:?}",
                        pc.name, got.drv, pc.drv
                    )));
                }
            }
            None if leg_res.status == GateVerdict::Error => {
                // Leg errored before finishing its report; handled as GateVerdict::Error below.
            }
            None => {
                return Err(err(format!(
                    "planned build {:?} (leg {assigned}) has no result",
                    pc.name
                )));
            }
        }
    }
    Ok(by_check)
}

struct StreamingLogWriter {
    writer: io::BufWriter<fs::File>,
    hasher: Sha256,
    buf: [u8; LOG_STREAM_BUF_BYTES],
}

impl StreamingLogWriter {
    fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let file = fs::File::create(path)
            .map_err(|e| err(format!("couldn't create {}: {e}", path.display())))?;
        Ok(Self {
            writer: io::BufWriter::new(file),
            hasher: Sha256::new(),
            buf: [0u8; LOG_STREAM_BUF_BYTES],
        })
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        self.hasher.update(bytes);
        self.writer
            .write_all(bytes)
            .map_err(|e| err(format!("couldn't write combined log: {e}")))
    }

    fn stream_file(
        &mut self,
        path: &Path,
        label: &str,
        prefix_if_nonempty: Option<&[u8]>,
    ) -> Result<()> {
        let mut reader = io::BufReader::new(
            fs::File::open(path)
                .map_err(|e| err(format!("couldn't read {label} {}: {e}", path.display())))?,
        );
        let mut prefix = prefix_if_nonempty;
        loop {
            let n = reader
                .read(&mut self.buf)
                .map_err(|e| err(format!("couldn't read {label} {}: {e}", path.display())))?;
            if n == 0 {
                break;
            }
            if let Some(p) = prefix.take() {
                self.hasher.update(p);
                self.writer
                    .write_all(p)
                    .map_err(|e| err(format!("couldn't write combined log: {e}")))?;
            }
            self.hasher.update(&self.buf[..n]);
            self.writer
                .write_all(&self.buf[..n])
                .map_err(|e| err(format!("couldn't write combined log: {e}")))?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<String> {
        self.writer
            .flush()
            .map_err(|e| err(format!("couldn't flush combined log: {e}")))?;
        Ok(self
            .hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    }
}

pub(crate) fn combine_logs(
    plan_legs: usize,
    shared_log: Option<&Path>,
    leg_logs: &BTreeMap<usize, PathBuf>,
    log_out: &Path,
    verdict: GateVerdict,
    error_msg: Option<&str>,
) -> Result<String> {
    let mut out = StreamingLogWriter::create(log_out)?;
    if let Some(shared) = shared_log
        && shared.is_file()
    {
        out.stream_file(shared, "shared log", Some(b"shared cold builds:\n"))?;
    }
    for (&k, path) in leg_logs {
        if plan_legs > 1 {
            out.write_bytes(format!("leg {k} of {plan_legs}:\n").as_bytes())?;
        }
        out.stream_file(path, &format!("leg {k} log"), None)?;
    }
    if verdict == GateVerdict::Error
        && let Some(why) = error_msg
        && !why.is_empty()
    {
        out.write_bytes(format!("\nflake-check: error: {why}\n").as_bytes())?;
    }
    out.finish()
}

fn assemble_checks(
    plan: &GatePlan,
    by_check: &BTreeMap<String, (usize, LegCheckResult)>,
    shared_build_status: Option<GateVerdict>,
    shared_build_ms: u64,
) -> Vec<CheckResult> {
    let shared_drvs: BTreeSet<&str> = plan.shared_cold.iter().map(|s| s.drv.as_str()).collect();
    plan.checks
        .iter()
        .map(|pc| match pc.status {
            CheckStatus::Cached => CheckResult {
                name: pc.name.clone(),
                what: pc.what.clone(),
                drv: pc.drv.clone(),
                eval_ms: pc.eval_ms,
                outcome: CheckOutcome::Cached,
                cache_source: pc.cache_source,
                built_by: pc.built_by.clone(),
                duration_ms: 0,
                cold_drvs: Vec::new(),
                leg: None,
                attempts: 0,
            },
            CheckStatus::Skipped => CheckResult {
                name: pc.name.clone(),
                what: pc.what.clone(),
                drv: pc.drv.clone(),
                eval_ms: pc.eval_ms,
                outcome: CheckOutcome::Skipped,
                cache_source: None,
                built_by: None,
                duration_ms: 0,
                cold_drvs: Vec::new(),
                leg: None,
                attempts: 0,
            },
            CheckStatus::Build => match by_check.get(&pc.name) {
                Some((leg_num, res)) => {
                    let outcome = match res.outcome {
                        LegCheckOutcome::Built => CheckOutcome::Built,
                        LegCheckOutcome::Failed => CheckOutcome::Failed,
                        LegCheckOutcome::Flaked => CheckOutcome::Flaked,
                    };
                    let cold = if !pc.cold_drvs.is_empty() {
                        pc.cold_drvs.clone()
                    } else {
                        res.cold_drvs.clone()
                    };
                    CheckResult {
                        name: pc.name.clone(),
                        what: pc.what.clone(),
                        drv: pc.drv.clone(),
                        eval_ms: pc.eval_ms,
                        outcome,
                        cache_source: None,
                        built_by: None,
                        duration_ms: res.duration_ms,
                        cold_drvs: cold,
                        leg: Some(*leg_num),
                        attempts: res.attempts,
                    }
                }
                None if pc.assigned_leg.is_none() && shared_drvs.contains(pc.drv.as_str()) => {
                    let (outcome, attempts, duration_ms) = match shared_build_status {
                        Some(GateVerdict::Pass) => (CheckOutcome::Built, 1, shared_build_ms),
                        Some(GateVerdict::Fail) => (CheckOutcome::Failed, 1, shared_build_ms),
                        Some(GateVerdict::Error) | None => (CheckOutcome::Unrun, 0, 0),
                    };
                    CheckResult {
                        name: pc.name.clone(),
                        what: pc.what.clone(),
                        drv: pc.drv.clone(),
                        eval_ms: pc.eval_ms,
                        outcome,
                        cache_source: None,
                        built_by: None,
                        duration_ms,
                        cold_drvs: pc.cold_drvs.clone(),
                        leg: None,
                        attempts,
                    }
                }
                None => CheckResult {
                    name: pc.name.clone(),
                    what: pc.what.clone(),
                    drv: pc.drv.clone(),
                    eval_ms: pc.eval_ms,
                    outcome: CheckOutcome::Unrun,
                    cache_source: None,
                    built_by: None,
                    duration_ms: 0,
                    cold_drvs: pc.cold_drvs.clone(),
                    leg: pc.assigned_leg,
                    attempts: 0,
                },
            },
        })
        .collect()
}

fn determine_verdict(
    by_leg: &BTreeMap<usize, LegResult>,
    checks: &[CheckResult],
    shared_build_status: Option<GateVerdict>,
    shared_build_error: Option<&str>,
    flaky_filed: Option<bool>,
) -> (GateVerdict, Option<String>) {
    if shared_build_status == Some(GateVerdict::Error) {
        let reason = shared_build_error
            .filter(|s| !s.is_empty())
            .unwrap_or("shared cold build broke without saying why");
        return (
            GateVerdict::Error,
            Some(format!("shared cold build: {reason}")),
        );
    }
    let first_leg_error = by_leg.values().find_map(|lr| {
        (lr.status == GateVerdict::Error).then(|| {
            let reason = lr
                .error
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("leg broke without saying why");
            format!("leg {}: {reason}", lr.leg)
        })
    });
    if let Some(why) = first_leg_error {
        return (GateVerdict::Error, Some(why));
    }
    if shared_build_status == Some(GateVerdict::Fail)
        || checks.iter().any(|c| c.outcome == CheckOutcome::Failed)
        || by_leg.values().any(|lr| lr.status == GateVerdict::Fail)
    {
        return (GateVerdict::Fail, None);
    }
    if flaky_filed == Some(false) {
        return (
            GateVerdict::Error,
            Some(
                "its flaky checks' report couldn't be filed (docs/CANON.md#flaky-tests)".to_owned(),
            ),
        );
    }
    if checks.iter().any(|c| c.outcome == CheckOutcome::Unrun) {
        return (
            GateVerdict::Error,
            Some("one or more checks ended without a result".to_owned()),
        );
    }
    (GateVerdict::Pass, None)
}

fn build_timing_and_jobs(
    plan: &GatePlan,
    by_leg: &BTreeMap<usize, LegResult>,
    inputs: &JoinInputs,
    verdict: GateVerdict,
    error_msg: &Option<String>,
    join_ms: u64,
    join_disk: DiskSpace,
) -> (RunTiming, Vec<JobRecord>) {
    let max_leg_ms = by_leg.values().map(|l| l.duration_ms).max().unwrap_or(0);
    let sum_leg_ms: u64 = by_leg.values().map(|l| l.duration_ms).sum();
    let plan_wait = inputs.plan_queue_wait_ms.or(plan.timing.queue_wait_ms);
    let legs_wait = by_leg.values().filter_map(|l| l.queue_wait_ms).max();
    let join_wait = inputs.join_queue_wait_ms;
    let queue_wait_ms = if plan_wait.is_some() || legs_wait.is_some() || join_wait.is_some() {
        Some(
            plan_wait
                .unwrap_or(0)
                .saturating_add(legs_wait.unwrap_or(0))
                .saturating_add(join_wait.unwrap_or(0)),
        )
    } else {
        None
    };

    let (plan_status, plan_error) = match inputs.shared_build_status {
        Some(GateVerdict::Error) => (
            GateVerdict::Error,
            Some(
                inputs
                    .shared_build_error
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("shared cold build broke without saying why")
                    .to_owned(),
            ),
        ),
        Some(GateVerdict::Fail) => (GateVerdict::Fail, None),
        Some(GateVerdict::Pass) | None => (GateVerdict::Pass, None),
    };
    let mut jobs = Vec::with_capacity(by_leg.len() + 2);
    jobs.push(JobRecord {
        job: "plan".to_owned(),
        status: plan_status,
        duration_ms: plan.timing.total_ms.saturating_add(inputs.shared_build_ms),
        queue_wait_ms: plan_wait,
        disk: inputs
            .plan_disk
            .clone()
            .or_else(|| plan.disk.clone())
            .unwrap_or_default(),
        error: plan_error,
    });
    for (&k, lr) in by_leg {
        jobs.push(JobRecord {
            job: format!("leg-{k}"),
            status: lr.status,
            duration_ms: lr.duration_ms,
            queue_wait_ms: lr.queue_wait_ms,
            disk: lr.disk.clone(),
            error: lr.error.clone(),
        });
    }
    jobs.push(JobRecord {
        job: "join".to_owned(),
        status: verdict,
        duration_ms: join_ms,
        queue_wait_ms: join_wait,
        disk: join_disk,
        error: error_msg.clone(),
    });

    let timing = RunTiming {
        plan: PlanEvalTiming {
            discovery_ms: plan.timing.discovery_ms,
            eval_ms: plan.timing.eval_ms,
            eval_outputs_sum_ms: plan.timing.eval_outputs_sum_ms,
            store_query_ms: plan.timing.store_query_ms,
            total_ms: plan.timing.total_ms,
        },
        shared_build_ms: inputs.shared_build_ms,
        build_ms: inputs.shared_build_ms.saturating_add(max_leg_ms),
        build_sum_ms: inputs.shared_build_ms.saturating_add(sum_leg_ms),
        queue_wait_ms,
        join_ms,
    };
    (timing, jobs)
}

/// Join a digest-verified [`GatePlan`] and its [`LegResult`]s into the run's
/// single unified [`GateResult`].
pub fn join_plan(mut inputs: JoinInputs) -> Result<GateResult> {
    let started = Instant::now();
    let plan = planner::verify_plan(&inputs.plan_bytes, &inputs.expected_plan_digest)?;
    let plan_digest = planner::plan_digest(&inputs.plan_bytes);

    if let Some(want_tree) = &inputs.expected_tree {
        let got = plan.tree.git_tree.as_deref().unwrap_or("");
        if got != want_tree {
            return Err(err(format!(
                "plan tree mismatch: expected {want_tree}, plan has {got:?}"
            )));
        }
    }

    let by_leg = validate_legs(&plan, &plan_digest, &inputs.leg_results, &inputs.leg_logs)?;
    let by_check = collect_leg_checks(&plan, &by_leg, inputs.shared_build_status)?;
    let checks = assemble_checks(
        &plan,
        &by_check,
        inputs.shared_build_status,
        inputs.shared_build_ms,
    );
    let (verdict, error_msg) = determine_verdict(
        &by_leg,
        &checks,
        inputs.shared_build_status,
        inputs.shared_build_error.as_deref(),
        inputs.flaky_filed,
    );

    let log_sha = if let Some(log_out) = &inputs.log_out {
        Some(combine_logs(
            plan.legs.len(),
            inputs.shared_log.as_deref(),
            &inputs.leg_logs,
            log_out,
            verdict,
            error_msg.as_deref(),
        )?)
    } else {
        inputs.log_sha256.clone()
    };
    let log = match (log_sha, inputs.log_artifact.clone()) {
        (Some(sha256), Some(artifact)) => Some(LogRef { sha256, artifact }),
        _ => None,
    };

    let skipped = match inputs.skip_override.clone() {
        Some(list) => list,
        None => plan
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Skipped)
            .map(|c| c.name.clone())
            .collect(),
    };

    let join_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    inputs.join_disk.finish();
    let join_disk = inputs.join_disk.clone();
    let (timing, jobs) = build_timing_and_jobs(
        &plan, &by_leg, &inputs, verdict, &error_msg, join_ms, join_disk,
    );

    let flaky_checks: Vec<String> = checks
        .iter()
        .filter(|c| c.outcome == CheckOutcome::Flaked)
        .map(|c| c.name.clone())
        .collect();
    let degradations: Vec<String> = inputs
        .extra_degradations
        .into_iter()
        .chain(
            by_leg
                .values()
                .flat_map(|lr| lr.degradations.iter().cloned()),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let commit = inputs.commit.or_else(|| plan.tree.git_commit.clone());

    Ok(GateResult {
        contract: RESULT_CONTRACT.to_owned(),
        result: verdict,
        error: error_msg,
        tree: plan.tree,
        commit,
        revision: inputs.revision,
        gate: inputs.gate,
        plan_digest,
        system: plan.system,
        store: plan.store,
        skipped,
        log,
        timing,
        unknown_outputs: plan.unknown_outputs,
        outputs: plan.outputs,
        checks,
        shared_cold: plan.shared_cold,
        jobs,
        flaky_checks,
        degradations,
    })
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

fn parse_leg_log_arg(raw: &str) -> Result<(usize, PathBuf)> {
    let (k, p) = raw
        .split_once('=')
        .ok_or_else(|| err(format!("--leg-log expects LEG=PATH, got {raw:?}")))?;
    let leg = planner::parse_max_legs(k, "--leg-log")?;
    Ok((leg, PathBuf::from(p)))
}

#[derive(Default)]
struct JoinCliFlags {
    plan: Option<PathBuf>,
    plan_digest: Option<String>,
    tree: Option<String>,
    leg_results: Vec<PathBuf>,
    leg_logs: BTreeMap<usize, PathBuf>,
    shared_log: Option<PathBuf>,
    log_out: Option<PathBuf>,
    log_sha256: Option<String>,
    log_artifact: Option<String>,
    gate_file: Option<PathBuf>,
    commit: Option<String>,
    revision: Option<Revision>,
    skip: Option<String>,
    shared_build_ms: u64,
    shared_build_status: Option<GateVerdict>,
    shared_build_error: Option<String>,
    plan_queue_wait_ms: Option<u64>,
    queue_wait_ms: Option<u64>,
    flaky_filed: Option<bool>,
    degradations: Vec<String>,
    out: Option<PathBuf>,
    summary_out: Option<PathBuf>,
    predicate_out: Option<PathBuf>,
    predicate_compact_out: Option<PathBuf>,
    subject_out: Option<PathBuf>,
}

fn parse_join_flags(args: &[String]) -> Result<Option<JoinCliFlags>> {
    let mut f = JoinCliFlags::default();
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
            "--tree" => f.tree = Some(next(&mut i)?),
            "--leg-result" => f.leg_results.push(PathBuf::from(next(&mut i)?)),
            "--leg-log" => {
                let (k, p) = parse_leg_log_arg(&next(&mut i)?)?;
                f.leg_logs.insert(k, p);
            }
            "--shared-log" => f.shared_log = Some(PathBuf::from(next(&mut i)?)),
            "--log-out" => f.log_out = Some(PathBuf::from(next(&mut i)?)),
            "--log-sha256" => f.log_sha256 = Some(next(&mut i)?),
            "--log-artifact" => f.log_artifact = Some(next(&mut i)?),
            "--gate-file" => f.gate_file = Some(PathBuf::from(next(&mut i)?)),
            "--commit" => f.commit = Some(next(&mut i)?),
            "--revision" => f.revision = Some(parse_revision(&next(&mut i)?)?),
            "--skip" => f.skip = Some(next(&mut i)?),
            "--shared-build-ms" => {
                f.shared_build_ms = parse_u64(&next(&mut i)?, "--shared-build-ms")?;
            }
            "--shared-build-status" => {
                let raw = next(&mut i)?;
                f.shared_build_status = match raw.as_str() {
                    "pass" | "true" | "success" => Some(GateVerdict::Pass),
                    "fail" | "false" | "failure" => Some(GateVerdict::Fail),
                    "error" => Some(GateVerdict::Error),
                    _ => {
                        return Err(err(format!("--shared-build-status: invalid value {raw:?}")));
                    }
                };
            }
            "--shared-build-error" => f.shared_build_error = Some(next(&mut i)?),
            "--plan-queue-wait-ms" => {
                f.plan_queue_wait_ms = Some(parse_u64(&next(&mut i)?, "--plan-queue-wait-ms")?);
            }
            "--queue-wait-ms" => {
                f.queue_wait_ms = Some(parse_u64(&next(&mut i)?, "--queue-wait-ms")?);
            }
            "--flaky-filed" => {
                let raw = next(&mut i)?;
                f.flaky_filed = match raw.as_str() {
                    "true" | "success" => Some(true),
                    "false" | "failure" => Some(false),
                    _ => return Err(err(format!("--flaky-filed: invalid value {raw:?}"))),
                };
            }
            "--degradation" => f.degradations.push(next(&mut i)?),
            "--out" => f.out = Some(PathBuf::from(next(&mut i)?)),
            "--summary-out" => f.summary_out = Some(PathBuf::from(next(&mut i)?)),
            "--predicate-out" => f.predicate_out = Some(PathBuf::from(next(&mut i)?)),
            "--predicate-compact-out" => {
                f.predicate_compact_out = Some(PathBuf::from(next(&mut i)?))
            }
            "--subject-out" => f.subject_out = Some(PathBuf::from(next(&mut i)?)),
            other => return Err(err(format!("unknown flag {other:?}"))),
        }
        i += 1;
    }
    Ok(Some(f))
}

/// Emit requested outputs (result JSON, step summary, predicate, subject) from
/// a completed [`GateResult`].
pub(crate) fn emit_outputs(
    result: &GateResult,
    out: Option<&Path>,
    summary_out: Option<&Path>,
    predicate_out: Option<&Path>,
    predicate_compact_out: Option<&Path>,
    subject_out: Option<&Path>,
) -> Result<()> {
    let rendered = serde_json::to_vec_pretty(result)?;
    if let Some(p) = out {
        write_file_creating_parents(p, &rendered)?;
    } else {
        io::stdout().write_all(&rendered)?;
        io::stdout().write_all(b"\n")?;
    }
    let summary = result.render_step_summary();
    if let Some(p) = summary_out {
        write_file_creating_parents(p, &summary)?;
    } else if let Some(gh) = env::var_os("GITHUB_STEP_SUMMARY").filter(|v| !v.is_empty()) {
        let mut f = fs::OpenOptions::new().append(true).create(true).open(gh)?;
        f.write_all(summary.as_bytes())?;
    }
    if let Some(p) = predicate_out {
        write_file_creating_parents(p, result.predicate_pretty_json()?)?;
    }
    if let Some(p) = predicate_compact_out {
        write_file_creating_parents(p, result.predicate_compact_json()?)?;
    }
    if let Some(p) = subject_out {
        write_file_creating_parents(p, result.subject_text()?)?;
    }
    Ok(())
}

pub(crate) fn load_gate_file(path: &Path) -> Result<serde_json::Value> {
    let bytes = fs::read(path)
        .map_err(|e| err(format!("couldn't read gate file {}: {e}", path.display())))?;
    let val: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| err(format!("invalid gate JSON {}: {e}", path.display())))?;
    if !val.is_object() {
        return Err(err(format!(
            "gate file {} must be a JSON object",
            path.display()
        )));
    }
    Ok(val)
}

fn usage() -> &'static str {
    "usage: burrow-flake-check join --plan <PATH> --plan-digest <DIGEST> [OPTIONS]

Options:
  --plan <PATH>                    Canonical plan JSON emitted by `plan`
  --plan-digest <DIGEST>           Expected SHA-256 digest of --plan (default: PLAN_DIGEST)
  --tree <OID>                     Expected git tree OID to verify against plan
  --leg-result <PATH>              Leg result JSON file (repeatable)
  --leg-log <N=PATH>               Leg log file to verify and combine (repeatable)
  --shared-log <PATH>              Shared cold build log to prepend when combining logs
  --log-out <PATH>                 Write combined log to PATH
  --log-sha256 <HEX>               Combined log SHA-256 (when not combining via --log-out)
  --log-artifact <NAME>            Log artifact name for attestation predicate
  --gate-file <PATH>               Gate identity JSON (`gate.json`)
  --commit <SHA>                   Commit SHA for commit subject
  --revision <BASE:HEAD>           Revision base:head for PR subject
  --skip <NAMES>                   Space-separated skipped check names
  --shared-build-ms <MS>           Shared cold build duration in milliseconds
  --shared-build-status <STATE>    Shared cold build status (pass, fail, error)
  --shared-build-error <MSG>       Shared cold build infrastructure error reason
  --plan-queue-wait-ms <MS>        Plan job runner queue wait in milliseconds
  --queue-wait-ms <MS>             Join job runner queue wait in milliseconds
  --flaky-filed <true|false>       Whether flaky check reports were filed
  --degradation <KEY>              Degradation key observed outside legs (repeatable)
  --out <PATH>                     Write unified result JSON (`burrow-flake-result/v1`) to PATH
  --summary-out <PATH>             Write GitHub step summary Markdown to PATH
  --predicate-out <PATH>           Write pretty Conary predicate JSON to PATH
  --predicate-compact-out <PATH>   Write compact Conary predicate JSON to PATH
  --subject-out <PATH>             Write Conary subject file to PATH"
}

/// CLI entrypoint for `burrow-flake-check join`. Returns `Ok(true)` on pass,
/// `Ok(false)` on fail/error after writing the unified result file, or `Err`
/// on plan/leg verification failure.
pub fn cli(args: &[String]) -> Result<bool> {
    let Some(f) = parse_join_flags(args)? else {
        println!("{}", usage());
        return Ok(true);
    };
    let join_disk = DiskSpace::start(None);
    let plan_path = f.plan.ok_or_else(|| err("join requires --plan <PATH>"))?;
    let plan_digest = f
        .plan_digest
        .or_else(|| {
            env::var("PLAN_DIGEST")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| err("join requires --plan-digest <DIGEST> (or PLAN_DIGEST)"))?;
    let plan_bytes = fs::read(&plan_path)
        .map_err(|e| err(format!("couldn't read plan {}: {e}", plan_path.display())))?;

    let mut leg_results = Vec::with_capacity(f.leg_results.len());
    for p in &f.leg_results {
        let bytes = fs::read(p)
            .map_err(|e| err(format!("couldn't read leg result {}: {e}", p.display())))?;
        let lr: LegResult = serde_json::from_slice(&bytes)
            .map_err(|e| err(format!("invalid leg result {}: {e}", p.display())))?;
        leg_results.push(lr);
    }
    let gate = match &f.gate_file {
        Some(p) => Some(load_gate_file(p)?),
        None => None,
    };
    let skip_override = f.skip.map(|s| {
        s.split(' ')
            .filter(|x| !x.is_empty())
            .map(str::to_owned)
            .collect()
    });
    let join_queue_wait_ms = match f.queue_wait_ms {
        Some(ms) => Some(ms),
        None => queue_wait_from_env(|k| env::var(k).ok())?,
    };

    let shared_build_status = f
        .shared_build_status
        .or_else(|| f.shared_build_error.as_ref().map(|_| GateVerdict::Error));
    let mut extra_degradations = f.degradations;
    if builds::was_dropped() {
        extra_degradations.push(builds::DEGRADED_BUILDS_FALLBACK.to_owned());
    }
    let result = join_plan(JoinInputs {
        plan_bytes,
        expected_plan_digest: plan_digest,
        expected_tree: f.tree,
        leg_results,
        leg_logs: f.leg_logs,
        shared_log: f.shared_log,
        log_out: f.log_out,
        log_sha256: f.log_sha256,
        log_artifact: f.log_artifact,
        gate,
        commit: f.commit,
        revision: f.revision,
        skip_override,
        shared_build_ms: f.shared_build_ms,
        shared_build_status,
        shared_build_error: f.shared_build_error,
        plan_queue_wait_ms: f.plan_queue_wait_ms,
        plan_disk: None,
        join_queue_wait_ms,
        join_disk,
        flaky_filed: f.flaky_filed,
        extra_degradations,
    })?;

    emit_outputs(
        &result,
        f.out.as_deref(),
        f.summary_out.as_deref(),
        f.predicate_out.as_deref(),
        f.predicate_compact_out.as_deref(),
        f.subject_out.as_deref(),
    )?;
    Ok(result.result == GateVerdict::Pass)
}
