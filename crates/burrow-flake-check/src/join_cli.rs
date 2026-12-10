//! CLI flag parsing and entrypoint for `burrow-flake-check join`.
use super::*;
use crate::join::{JoinInputs, join_plan, load_gate_file};
use crate::result::{
    DiskSpace, GateVerdict, LegResult, Revision, emit_outputs, parse_u64, queue_wait_from_env,
    write_file_creating_parents,
};
use std::collections::BTreeMap;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedLegDir {
    pub digest: Option<String>,
    pub leg: usize,
    pub attempt: Option<u32>,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse an attempt token `a<N>` where `<N>` is a 1..=6 digit positive integer
/// (1..=999_999). The 6-digit cap ensures an 8-hex-char UUID v4 first segment
/// starting with `a` followed by 7 digits (`a1234567-...`) in legacy
/// `flake-leg-<leg>-<uuid>` names is never misread as an attempt tag.
fn parse_attempt_token(token: &str, dir_name: &str) -> Result<Option<u32>> {
    let Some(digits) = token.strip_prefix('a') else {
        return Ok(None);
    };
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let n = digits.parse::<u32>().map_err(|_| {
        err(format!(
            "leg artifact {dir_name:?} has invalid attempt tag {token:?}"
        ))
    })?;
    if n == 0 {
        return Err(err(format!(
            "leg artifact {dir_name:?} has invalid attempt 0"
        )));
    }
    Ok(Some(n))
}

/// Parse `(optional plan digest, leg, optional run attempt)` from a downloaded
/// leg artifact directory name:
/// - `flake-leg-<64-hex-plan-digest>-<leg>-a<attempt>-<suffix>`
/// - `flake-leg-<64-hex-plan-digest>-<leg>-<suffix>`
/// - `flake-leg-<leg>-a<attempt>-<suffix>`
/// - `flake-leg-<leg>-<suffix>` (legacy/test single-attempt format)
pub(crate) fn parse_leg_dir_name(name: &str) -> Result<Option<ParsedLegDir>> {
    let Some(rest) = name.strip_prefix("flake-leg-") else {
        return Ok(None);
    };
    let mut parts = rest.split('-');
    let Some(first) = parts.next() else {
        return Ok(None);
    };
    let (digest, leg_tok) = if is_sha256_hex(first) {
        let Some(tok) = parts.next() else {
            return Ok(None);
        };
        (Some(first.to_ascii_lowercase()), tok)
    } else {
        (None, first)
    };
    if leg_tok.is_empty() || !leg_tok.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let leg: usize = match leg_tok.parse() {
        Ok(n) if n >= 1 => n,
        _ => return Ok(None),
    };
    let attempt = match parts.next() {
        Some(tok) => parse_attempt_token(tok, name)?,
        None => None,
    };
    Ok(Some(ParsedLegDir {
        digest,
        leg,
        attempt,
    }))
}

#[derive(Debug, Clone)]
pub(crate) struct SelectedLegArtifacts {
    pub leg_results: Vec<LegResult>,
    pub leg_logs: BTreeMap<usize, PathBuf>,
    pub flaky_failed: bool,
}

struct LegDirCandidate {
    dir_name: String,
    attempt: Option<u32>,
    result: Result<Option<LegResult>>,
    log_path: Option<PathBuf>,
    flaky_failed: bool,
}

fn read_leg_result_file(path: &Path) -> Result<LegResult> {
    let bytes = fs::read(path)
        .map_err(|e| err(format!("couldn't read leg result {}: {e}", path.display())))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| err(format!("invalid leg result {}: {e}", path.display())))
}

fn validate_leg_result_against_dir(
    lr: &LegResult,
    dir_name: &str,
    dir_meta: Option<&ParsedLegDir>,
) -> Result<()> {
    if lr.run_attempt == Some(0) {
        return Err(err(format!(
            "leg {} artifact {dir_name:?} has invalid run_attempt 0",
            lr.leg
        )));
    }
    let Some(meta) = dir_meta else {
        return Ok(());
    };
    if meta.leg != lr.leg {
        return Err(err(format!(
            "leg artifact {dir_name:?} names leg {}, but leg-result.json says leg {}",
            meta.leg, lr.leg
        )));
    }
    if let (Some(a), Some(b)) = (lr.run_attempt, meta.attempt)
        && a != b
    {
        return Err(err(format!(
            "leg {} artifact {dir_name:?} attempt mismatch: directory says a{b}, leg-result.json says {a}",
            lr.leg
        )));
    }
    if let Some(dd) = &meta.digest {
        let lr_dig = lr
            .plan_digest
            .trim()
            .strip_prefix("sha256:")
            .unwrap_or(lr.plan_digest.trim())
            .to_ascii_lowercase();
        if lr_dig != *dd {
            return Err(err(format!(
                "leg {} artifact {dir_name:?} plan digest mismatch: directory says {dd}, leg-result.json says {lr_dig}",
                lr.leg
            )));
        }
    }
    Ok(())
}

fn load_leg_dir_candidate(
    dir_name: String,
    subdir: &Path,
) -> Result<Option<(usize, LegDirCandidate)>> {
    let dir_meta = parse_leg_dir_name(&dir_name)?;
    let result_path = subdir.join("leg-result.json");
    let log_path = subdir.join("leg.log");
    let log_opt = log_path.is_file().then_some(log_path);
    let flaky_failed = subdir.join("flaky-failed").is_file();

    if result_path.is_file() {
        return match read_leg_result_file(&result_path) {
            Ok(lr) => {
                validate_leg_result_against_dir(&lr, &dir_name, dir_meta.as_ref())?;
                let leg = lr.leg;
                let attempt = lr.run_attempt.or(dir_meta.and_then(|m| m.attempt));
                Ok(Some((
                    leg,
                    LegDirCandidate {
                        dir_name,
                        attempt,
                        result: Ok(Some(lr)),
                        log_path: log_opt,
                        flaky_failed,
                    },
                )))
            }
            Err(parse_err) => match dir_meta {
                Some(meta) => Ok(Some((
                    meta.leg,
                    LegDirCandidate {
                        dir_name,
                        attempt: meta.attempt,
                        result: Err(parse_err),
                        log_path: None,
                        flaky_failed,
                    },
                ))),
                None => Err(parse_err),
            },
        };
    }
    if let Some(meta) = dir_meta {
        return Ok(Some((
            meta.leg,
            LegDirCandidate {
                dir_name,
                attempt: meta.attempt,
                result: Ok(None),
                log_path: log_opt,
                flaky_failed,
            },
        )));
    }
    if flaky_failed {
        return Err(err(format!(
            "leg artifact {dir_name:?} has flaky-failed without leg-result.json"
        )));
    }
    Ok(None)
}

/// Scan `legs_dir` for `flake-leg-*` artifact directories and select ONLY the
/// highest workflow run attempt per leg, pairing each winning attempt's
/// `leg-result.json`, sibling `leg.log`, and sibling `flaky-failed` marker so
/// an older failed attempt's log or `flaky-failed` marker can never collide
/// with or leak into a rerun's passing attempt.
pub(crate) fn select_leg_artifacts(legs_dir: &Path) -> Result<SelectedLegArtifacts> {
    let entries = fs::read_dir(legs_dir).map_err(|e| {
        err(format!(
            "couldn't read legs directory {}: {e}",
            legs_dir.display()
        ))
    })?;
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            err(format!(
                "couldn't read entry in legs directory {}: {e}",
                legs_dir.display()
            ))
        })?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("flake-leg-") {
            dirs.push((name, path));
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut by_leg: BTreeMap<usize, Vec<LegDirCandidate>> = BTreeMap::new();
    if dirs.is_empty()
        && (legs_dir.join("leg-result.json").is_file() || legs_dir.join("flaky-failed").is_file())
    {
        // actions/download-artifact with `pattern:` extracts directly into `legs_dir`
        // (without an artifact-name subdirectory) when exactly one artifact matches.
        let flat_name = legs_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| String::from("legs"));
        if let Some((leg, cand)) = load_leg_dir_candidate(flat_name, legs_dir)? {
            by_leg.entry(leg).or_default().push(cand);
        }
    } else {
        for (dir_name, subdir) in dirs {
            if let Some((leg, cand)) = load_leg_dir_candidate(dir_name, &subdir)? {
                by_leg.entry(leg).or_default().push(cand);
            }
        }
    }

    let mut leg_results = Vec::with_capacity(by_leg.len());
    let mut leg_logs = BTreeMap::new();
    let mut flaky_failed = false;

    for (leg, candidates) in by_leg {
        let max_rank = candidates
            .iter()
            .map(|c| c.attempt.unwrap_or(0))
            .max()
            .unwrap_or(0);
        let mut winners: Vec<LegDirCandidate> = candidates
            .into_iter()
            .filter(|c| c.attempt.unwrap_or(0) == max_rank)
            .collect();
        if winners.len() > 1 {
            if max_rank == 0 {
                return Err(err(format!("duplicate result for leg {leg}")));
            }
            return Err(err(format!(
                "duplicate result for leg {leg} (attempt {max_rank})"
            )));
        }
        let winner = winners.pop().expect("at least one winner per leg");
        let Some(lr) = winner.result? else {
            return Err(err(format!(
                "leg {leg} artifact {:?} is missing leg-result.json",
                winner.dir_name
            )));
        };
        leg_results.push(lr);
        if let Some(lp) = winner.log_path {
            leg_logs.insert(leg, lp);
        }
        if winner.flaky_failed {
            flaky_failed = true;
        }
    }

    Ok(SelectedLegArtifacts {
        leg_results,
        leg_logs,
        flaky_failed,
    })
}

#[derive(Default)]
struct JoinCliFlags {
    plan: Option<PathBuf>,
    plan_digest: Option<String>,
    tree: Option<String>,
    legs_dir: Option<PathBuf>,
    leg_results: Vec<PathBuf>,
    leg_logs: BTreeMap<usize, PathBuf>,
    shared_log: Option<PathBuf>,
    shared_result: Option<PathBuf>,
    plan_failed: Option<GateVerdict>,
    plan_error: Option<String>,
    plan_log: Option<PathBuf>,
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
    error_out: Option<PathBuf>,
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
            "--legs-dir" => f.legs_dir = Some(PathBuf::from(next(&mut i)?)),
            "--leg-result" => f.leg_results.push(PathBuf::from(next(&mut i)?)),
            "--leg-log" => {
                let (k, p) = parse_leg_log_arg(&next(&mut i)?)?;
                if f.leg_logs.insert(k, p).is_some() {
                    return Err(err(format!("duplicate --leg-log for leg {k}")));
                }
            }
            "--shared-log" => f.shared_log = Some(PathBuf::from(next(&mut i)?)),
            "--shared-result" => f.shared_result = Some(PathBuf::from(next(&mut i)?)),
            "--plan-failed" => {
                let raw = next(&mut i)?;
                f.plan_failed = match raw.as_str() {
                    "fail" => Some(GateVerdict::Fail),
                    "error" => Some(GateVerdict::Error),
                    _ => return Err(err(format!("--plan-failed: invalid value {raw:?}"))),
                };
            }
            "--plan-error" => f.plan_error = Some(next(&mut i)?),
            "--plan-log" => f.plan_log = Some(PathBuf::from(next(&mut i)?)),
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
            "--error-out" => f.error_out = Some(PathBuf::from(next(&mut i)?)),
            other => return Err(err(format!("unknown flag {other:?}"))),
        }
        i += 1;
    }
    Ok(Some(f))
}

fn usage() -> &'static str {
    "usage: burrow-flake-check join --plan <PATH> --plan-digest <DIGEST> [OPTIONS]

Options:
  --plan <PATH>                    Canonical plan JSON emitted by `plan`
  --plan-digest <DIGEST>           Expected SHA-256 digest of --plan (default: PLAN_DIGEST)
  --tree <OID>                     Expected git tree OID to verify against plan
  --legs-dir <DIR>                 Directory of downloaded `flake-leg-*` artifact directories
  --leg-result <PATH>              Leg result JSON file (repeatable)
  --leg-log <N=PATH>               Leg log file to verify and combine (repeatable)
  --shared-log <PATH>              Shared cold build log to prepend when combining logs
  --shared-result <PATH>           Shared cold build outcome JSON written by `shared`
  --plan-failed <fail|error>       Synthesize unified result when `plan` failed before writing plan
  --plan-error <MSG>               Plan failure error reason (with --plan-failed error)
  --plan-log <PATH>                Plan log to copy into combined log (with --plan-failed)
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
  --subject-out <PATH>             Write Conary subject file to PATH
  --error-out <PATH>               Write infrastructure error message to PATH on failure"
}

fn load_leg_results(paths: &[PathBuf]) -> Result<Vec<LegResult>> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        out.push(read_leg_result_file(p)?);
    }
    Ok(out)
}

fn run_join_with_plan(
    f: JoinCliFlags,
    gate: Option<serde_json::Value>,
    skip_override: Option<Vec<String>>,
    mut extra_degradations: Vec<String>,
) -> Result<bool> {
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
    let mut leg_results = load_leg_results(&f.leg_results)?;
    let mut leg_logs = f.leg_logs;
    let mut flaky_filed = f.flaky_filed;
    if let Some(legs_dir) = &f.legs_dir {
        let selected = select_leg_artifacts(legs_dir)?;
        leg_results.extend(selected.leg_results);
        for (k, p) in selected.leg_logs {
            if leg_logs.insert(k, p).is_some() {
                return Err(err(format!("duplicate leg log for leg {k}")));
            }
        }
        if selected.flaky_failed {
            flaky_filed = Some(false);
        }
    }
    let join_queue_wait_ms = match f.queue_wait_ms {
        Some(ms) => Some(ms),
        None => queue_wait_from_env(|k| env::var(k).ok())?,
    };
    let (mut shared_ms, mut shared_status, mut shared_err) = (
        f.shared_build_ms,
        f.shared_build_status,
        f.shared_build_error,
    );
    if let Some(sp) = &f.shared_result {
        let so = crate::shared::read_shared_outcome(sp)?;
        shared_ms = so.duration_ms;
        shared_status = Some(so.status);
        shared_err = so.error;
        extra_degradations.extend(so.degradations);
    }
    let shared_build_status =
        shared_status.or_else(|| shared_err.as_ref().map(|_| GateVerdict::Error));
    let result = join_plan(JoinInputs {
        plan_bytes,
        expected_plan_digest: plan_digest,
        expected_tree: f.tree,
        leg_results,
        leg_logs,
        shared_log: f.shared_log,
        log_out: f.log_out,
        log_sha256: f.log_sha256,
        log_artifact: f.log_artifact,
        gate,
        commit: f.commit,
        revision: f.revision,
        skip_override,
        shared_build_ms: shared_ms,
        shared_build_status,
        shared_build_error: shared_err,
        plan_queue_wait_ms: f.plan_queue_wait_ms,
        plan_disk: None,
        join_queue_wait_ms,
        join_disk,
        flaky_filed,
        extra_degradations,
        deadline: None,
    })?;
    emit_outputs(
        &result,
        f.out.as_deref(),
        f.summary_out.as_deref(),
        f.predicate_out.as_deref(),
        f.predicate_compact_out.as_deref(),
        f.subject_out.as_deref(),
        None,
    )?;
    Ok(result.result == GateVerdict::Pass)
}

/// CLI entrypoint for `burrow-flake-check join`. Returns `Ok(true)` on pass,
/// `Ok(false)` on fail/error after writing the unified result file, or `Err`
/// on plan/leg verification failure.
pub fn cli(args: &[String]) -> Result<bool> {
    let Some(f) = parse_join_flags(args)? else {
        println!("{}", usage());
        return Ok(true);
    };
    let error_out = f.error_out.clone();
    let outcome = (|| -> Result<bool> {
        let gate = match &f.gate_file {
            Some(p) => Some(load_gate_file(p)?),
            None => None,
        };
        let skip_override = f.skip.clone().map(|s| {
            s.split(' ')
                .filter(|x| !x.is_empty())
                .map(str::to_owned)
                .collect()
        });
        let mut extra_degradations = f.degradations.clone();
        if builds::was_dropped() {
            extra_degradations.push(builds::DEGRADED_BUILDS_FALLBACK.to_owned());
        }
        if let Some(verdict) = f.plan_failed {
            return crate::attest::join_plan_failed(
                crate::attest::PlanFailureInputs {
                    verdict,
                    error: f.plan_error,
                    tree: f.tree,
                    commit: f.commit,
                    revision: f.revision,
                    gate,
                    skipped: skip_override.unwrap_or_default(),
                    plan_log: f.plan_log.as_deref(),
                    log_out: f.log_out.as_deref(),
                    log_artifact: f.log_artifact,
                    degradations: extra_degradations,
                    duration_ms: 0,
                },
                crate::attest::EmitPaths {
                    out: f.out.as_deref(),
                    summary_out: f.summary_out.as_deref(),
                    predicate_out: f.predicate_out.as_deref(),
                    predicate_compact_out: f.predicate_compact_out.as_deref(),
                    subject_out: f.subject_out.as_deref(),
                },
            );
        }
        run_join_with_plan(f, gate, skip_override, extra_degradations)
    })();
    if let Err(e) = &outcome {
        let msg = e.to_string();
        verdict::note(&msg);
        if let Some(err_path) = &error_out {
            let line = msg.replace(['\r', '\n'], " ");
            let _ = write_file_creating_parents(err_path, format!("{line}\n"));
        }
    }
    outcome
}
