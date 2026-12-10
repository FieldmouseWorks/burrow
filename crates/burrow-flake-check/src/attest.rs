//! Attestation predicate & subject generation (`burrow-flake-check predicate`)
//! and plan-failure result synthesis so every run—whether it passed, failed in
//! evaluation/planning, failed a check, or broke—produces the same unified
//! result file, step summary, and byte-identical Conary v1 predicate without
//! shell `jq` formatting.
use super::*;
use crate::join::load_gate_file;
use crate::planner::{StoreInfo, TreeIdentity};
use crate::result::{
    DiskSpace, GateResult, GateVerdict, JobRecord, LogRef, PlanEvalTiming, RESULT_CONTRACT,
    Revision, RunTiming, emit_outputs, read_gate_result, sha256_file, write_file_creating_parents,
};
use std::collections::BTreeSet;

pub(crate) const FLAKY_UNFILED_ERROR: &str =
    "its flaky checks' report couldn't be filed (docs/CANON.md#flaky-tests)";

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

fn parse_flaky_filed(raw: &str) -> Result<bool> {
    match raw {
        "true" | "success" => Ok(true),
        "false" | "failure" => Ok(false),
        _ => Err(err(format!("--flaky-filed: invalid value {raw:?}"))),
    }
}

fn split_skip(raw: &str) -> Vec<String> {
    raw.split(' ')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Append a `flake-check: error: <why>` line to `log_path` (creating the file
/// if absent) so the uploaded log always records why an error run failed.
fn append_error_to_log(log_path: &Path, why: &str) -> Result<()> {
    if let Some(parent) = log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| err(format!("couldn't open {}: {e}", log_path.display())))?;
    writeln!(f, "\nflake-check: error: {why}").map_err(|e| {
        err(format!(
            "couldn't append error to {}: {e}",
            log_path.display()
        ))
    })
}

/// Inputs for synthesizing a unified [`GateResult`] when `plan` itself failed
/// before emitting a valid `plan.json` (evaluation error, refused flake, or
/// plan infrastructure error).
pub struct PlanFailureInputs<'a> {
    pub verdict: GateVerdict,
    pub error: Option<String>,
    pub tree: Option<String>,
    pub commit: Option<String>,
    pub revision: Option<Revision>,
    pub gate: Option<serde_json::Value>,
    pub skipped: Vec<String>,
    pub plan_log: Option<&'a Path>,
    pub log_out: Option<&'a Path>,
    pub log_artifact: Option<String>,
    pub degradations: Vec<String>,
    pub duration_ms: u64,
}

/// Build a unified [`GateResult`] for a run that ended during planning (no
/// valid `plan.json`), copying `plan_log` into `log_out` and appending any
/// error message so the result file, step summary, and predicate stay uniform.
pub fn build_plan_failure_result(inputs: PlanFailureInputs<'_>) -> Result<GateResult> {
    let mut disk = DiskSpace::start(None);
    let error = match inputs.verdict {
        GateVerdict::Error => Some(inputs.error.filter(|s| !s.is_empty()).unwrap_or_else(|| {
            "the gate ended without saying a check failed (the job's log has the last it said)"
                .to_owned()
        })),
        GateVerdict::Pass | GateVerdict::Fail => None,
    };

    let log_sha = if let Some(log_out) = inputs.log_out {
        if let Some(parent) = log_out.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(log_out)
            .map_err(|e| err(format!("couldn't create {}: {e}", log_out.display())))?;
        if let Some(src) = inputs.plan_log
            && src.is_file()
        {
            let mut src_f = fs::File::open(src)
                .map_err(|e| err(format!("couldn't read {}: {e}", src.display())))?;
            io::copy(&mut src_f, &mut out)
                .map_err(|e| err(format!("couldn't copy {}: {e}", src.display())))?;
        }
        if let Some(why) = &error {
            writeln!(out, "\nflake-check: error: {why}")
                .map_err(|e| err(format!("couldn't write {}: {e}", log_out.display())))?;
        }
        out.flush()
            .map_err(|e| err(format!("couldn't flush {}: {e}", log_out.display())))?;
        drop(out);
        Some(sha256_file(log_out)?)
    } else {
        None
    };

    let log = match (log_sha, inputs.log_artifact) {
        (Some(sha256), Some(artifact)) => Some(LogRef { sha256, artifact }),
        _ => None,
    };

    let degradations: Vec<String> = inputs
        .degradations
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    disk.finish();

    let jobs = vec![JobRecord {
        job: "plan".to_owned(),
        status: inputs.verdict,
        duration_ms: inputs.duration_ms,
        queue_wait_ms: None,
        disk,
        error: error.clone(),
    }];

    Ok(GateResult {
        contract: RESULT_CONTRACT.to_owned(),
        result: inputs.verdict,
        error,
        tree: TreeIdentity {
            git_tree: inputs.tree,
            git_commit: inputs.commit.clone(),
            dirty: false,
            flake_subpath: String::new(),
        },
        commit: inputs.commit,
        revision: inputs.revision,
        gate: inputs.gate,
        plan_digest: String::new(),
        system: system().unwrap_or_else(|_| "unknown".to_owned()),
        store: StoreInfo {
            store_dir: "/nix/store".to_owned(),
            build_store: None,
            build_store_public_key: None,
            substituters: Vec::new(),
        },
        skipped: inputs.skipped,
        log,
        timing: RunTiming {
            plan: PlanEvalTiming {
                total_ms: inputs.duration_ms,
                ..PlanEvalTiming::default()
            },
            ..RunTiming::default()
        },
        unknown_outputs: Vec::new(),
        outputs: Vec::new(),
        checks: Vec::new(),
        shared_cold: Vec::new(),
        jobs,
        flaky_checks: Vec::new(),
        degradations,
    })
}

#[derive(Default)]
struct PredicateFlags {
    result: Option<PathBuf>,
    error: Option<String>,
    out: Option<PathBuf>,
    compact_out: Option<PathBuf>,
    subject_out: Option<PathBuf>,
    result_out: Option<PathBuf>,
    summary_out: Option<PathBuf>,
    compact: bool,
    log: Option<PathBuf>,
    log_artifact: Option<String>,
    commit: Option<String>,
    revision: Option<Revision>,
    gate_file: Option<PathBuf>,
    tree: Option<String>,
    skip: Option<String>,
    flaky_filed: Option<bool>,
}

fn parse_predicate_flags(args: &[String]) -> Result<Option<PredicateFlags>> {
    let mut f = PredicateFlags::default();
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
            "--result" => f.result = Some(PathBuf::from(next(&mut i)?)),
            "--error" => f.error = Some(next(&mut i)?),
            "--out" => f.out = Some(PathBuf::from(next(&mut i)?)),
            "--compact-out" => f.compact_out = Some(PathBuf::from(next(&mut i)?)),
            "--subject-out" => f.subject_out = Some(PathBuf::from(next(&mut i)?)),
            "--result-out" => f.result_out = Some(PathBuf::from(next(&mut i)?)),
            "--summary-out" => f.summary_out = Some(PathBuf::from(next(&mut i)?)),
            "--compact" => f.compact = true,
            "--log" => f.log = Some(PathBuf::from(next(&mut i)?)),
            "--log-artifact" => f.log_artifact = Some(next(&mut i)?),
            "--commit" => f.commit = Some(next(&mut i)?),
            "--revision" => f.revision = Some(parse_revision(&next(&mut i)?)?),
            "--gate-file" => f.gate_file = Some(PathBuf::from(next(&mut i)?)),
            "--tree" => f.tree = Some(next(&mut i)?),
            "--skip" => f.skip = Some(next(&mut i)?),
            "--flaky-filed" => f.flaky_filed = Some(parse_flaky_filed(&next(&mut i)?)?),
            other if other.starts_with('-') => return Err(err(format!("unknown flag {other:?}"))),
            positional if f.result.is_none() => f.result = Some(PathBuf::from(positional)),
            positional => return Err(err(format!("unexpected argument {positional:?}"))),
        }
        i += 1;
    }
    Ok(Some(f))
}

fn usage() -> &'static str {
    "usage: burrow-flake-check predicate (--result <PATH> | --error <MSG>) [OPTIONS]

Emits the Conary v1 attestation predicate directly from a unified result file
(or synthesizes an error predicate when the gate ended without a result file).

Options:
  --result <PATH>            Unified result JSON (`burrow-flake-result/v1`)
  --error <MSG>              Synthesize an error predicate with reason MSG
  --out <PATH>               Write pretty (or compact with --compact) predicate JSON
  --compact-out <PATH>       Write single-line compact predicate JSON to PATH
  --compact                  Emit compact predicate JSON to --out / stdout
  --subject-out <PATH>       Write Conary subject file to PATH
  --result-out <PATH>        Write updated unified result JSON to PATH
  --summary-out <PATH>       Write GitHub step summary Markdown to PATH
  --log <PATH>               Gate log file to hash (and append error line if needed)
  --log-artifact <NAME>      Log artifact name for predicate
  --commit <SHA>             Commit SHA for commit subject
  --revision <BASE:HEAD>     Revision base:head for PR subject
  --gate-file <PATH>         Gate identity JSON (`gate.json`)
  --tree <OID>               Git tree OID (required with --error if not in result)
  --skip <NAMES>             Space-separated skipped checks
  --flaky-filed <true|false> Whether flaky check reports were filed"
}

/// CLI entrypoint for `burrow-flake-check predicate`.
pub fn predicate_cli(args: &[String]) -> Result<()> {
    let Some(f) = parse_predicate_flags(args)? else {
        println!("{}", usage());
        return Ok(());
    };
    let gate = match &f.gate_file {
        Some(p) => Some(load_gate_file(p)?),
        None => None,
    };

    let mut result = if let Some(path) = &f.result {
        read_gate_result(path)?
    } else if let Some(why) = &f.error {
        let mut r = build_plan_failure_result(PlanFailureInputs {
            verdict: GateVerdict::Error,
            error: Some(why.clone()),
            tree: f.tree.clone(),
            commit: f.commit.clone(),
            revision: f.revision.clone(),
            gate: gate.clone(),
            skipped: f.skip.as_deref().map(split_skip).unwrap_or_default(),
            plan_log: None,
            log_out: None,
            log_artifact: None,
            degradations: Vec::new(),
            duration_ms: 0,
        })?;
        if let Some(log_path) = &f.log {
            let err_msg = r.error.as_deref().unwrap_or(why.as_str());
            let _ = append_error_to_log(log_path, err_msg);
        }
        r.gate = gate.clone();
        r
    } else {
        return Err(err("predicate requires --result <PATH> or --error <MSG>"));
    };

    if let Some(tree) = f.tree.filter(|t| !t.is_empty())
        && result.tree.git_tree.as_deref().unwrap_or("").is_empty()
    {
        result.tree.git_tree = Some(tree);
    }
    if let Some(rev) = f.revision {
        result.revision = Some(rev);
    }
    if let Some(commit) = f.commit {
        result.commit = Some(commit);
    }
    if let Some(g) = gate {
        result.gate = Some(g);
    }
    if let Some(skip) = &f.skip {
        result.skipped = split_skip(skip);
    }
    if f.flaky_filed == Some(false) && result.result == GateVerdict::Pass {
        result.result = GateVerdict::Error;
        result.error = Some(FLAKY_UNFILED_ERROR.to_owned());
        if let Some(log_path) = &f.log {
            let _ = append_error_to_log(log_path, FLAKY_UNFILED_ERROR);
        }
    }

    if let Some(artifact) = f.log_artifact {
        let sha256 = if let Some(log_path) = &f.log {
            sha256_file(log_path)?
        } else if let Some(existing) = &result.log {
            existing.sha256.clone()
        } else {
            return Err(err(
                "--log-artifact requires --log <PATH> or existing result.log",
            ));
        };
        result.log = Some(LogRef { sha256, artifact });
    }

    if let Some(res_out) = &f.result_out {
        write_file_creating_parents(res_out, serde_json::to_vec_pretty(&result)?)?;
    }
    if let Some(sum_out) = &f.summary_out {
        write_file_creating_parents(sum_out, result.render_step_summary())?;
    }
    if let Some(sub) = &f.subject_out {
        write_file_creating_parents(sub, result.subject_text()?)?;
    }
    if let Some(compact_out) = &f.compact_out {
        write_file_creating_parents(compact_out, result.predicate_compact_json()?)?;
    }
    let body = if f.compact {
        result.predicate_compact_json()?
    } else {
        result.predicate_pretty_json()?
    };
    if let Some(out) = &f.out {
        write_file_creating_parents(out, body)?;
    } else if f.compact_out.is_none() {
        io::stdout().write_all(body.as_bytes())?;
        io::stdout().flush()?;
    }
    Ok(())
}

/// Destination paths for [`emit_outputs`].
pub(crate) struct EmitPaths<'a> {
    pub out: Option<&'a Path>,
    pub summary_out: Option<&'a Path>,
    pub predicate_out: Option<&'a Path>,
    pub predicate_compact_out: Option<&'a Path>,
    pub subject_out: Option<&'a Path>,
}

/// Helper invoked by `join::cli` when `--plan-failed` is passed (no valid
/// `plan.json` exists).
pub(crate) fn join_plan_failed(
    inputs: PlanFailureInputs<'_>,
    paths: EmitPaths<'_>,
) -> Result<bool> {
    let result = build_plan_failure_result(inputs)?;
    emit_outputs(
        &result,
        paths.out,
        paths.summary_out,
        paths.predicate_out,
        paths.predicate_compact_out,
        paths.subject_out,
        None,
    )?;
    Ok(false)
}
