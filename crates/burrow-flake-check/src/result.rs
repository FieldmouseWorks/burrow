//! Unified gate result file (`burrow-flake-result/v1`), per-leg result record
//! (`burrow-flake-leg/v1`), disk free-space capture, GitHub step summary
//! rendering, and byte-identical Conary attestation predicate generation.
use super::*;
use crate::planner::{CacheSource, EvaluatedOutput, SharedColdDrv, StoreInfo, TreeIdentity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::Read as _;

/// Schema identifier for per-leg build results written by `burrow-flake-check leg`.
pub const LEG_CONTRACT: &str = "burrow-flake-leg/v1";

/// Schema identifier for the run's single unified result file written by
/// `burrow-flake-check join` and single-job `burrow-flake-check run`.
pub const RESULT_CONTRACT: &str = "burrow-flake-result/v1";

/// Free disk space observed on the build volume at the start and end of a job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpace {
    pub path: String,
    pub start_free_bytes: Option<u64>,
    pub end_free_bytes: Option<u64>,
}

impl DiskSpace {
    /// Capture free disk space at job start on `preferred` (falling back to
    /// its nearest existing ancestor, the current directory, or `/`).
    pub fn start(preferred: Option<&Path>) -> Self {
        let probe = resolve_disk_probe_path(preferred);
        let start_free_bytes = free_disk_bytes(&probe);
        Self {
            path: probe.to_string_lossy().into_owned(),
            start_free_bytes,
            end_free_bytes: None,
        }
    }

    /// Capture free disk space at job end on the same path recorded at start.
    pub fn finish(&mut self) {
        let probe = resolve_disk_probe_path(Some(Path::new(&self.path)));
        self.end_free_bytes = free_disk_bytes(&probe);
    }
}

fn resolve_disk_probe_path(preferred: Option<&Path>) -> PathBuf {
    if let Some(p) = preferred
        && !p.as_os_str().is_empty()
    {
        let mut cur = p.to_path_buf();
        loop {
            if cur.exists() {
                return cur;
            }
            if !cur.pop() {
                break;
            }
        }
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

/// Parse `stat -f -c '%a %S'` output (`<avail_blocks> <block_size>`) into bytes.
pub(crate) fn parse_stat_free_bytes(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let avail: u64 = parts.next()?.parse().ok()?;
    let bsize: u64 = parts.next()?.parse().ok()?;
    avail.checked_mul(bsize)
}

/// Parse POSIX `df -Pk` output (`Available` 1024-byte blocks column) into bytes.
pub(crate) fn parse_df_free_bytes(text: &str) -> Option<u64> {
    let row = text.lines().nth(1)?;
    let avail_kib: u64 = row.split_whitespace().nth(3)?.parse().ok()?;
    avail_kib.checked_mul(1024)
}

/// Query free disk bytes available to non-root users on `path`'s filesystem
/// without using `unsafe`.
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    let target = resolve_disk_probe_path(Some(path));
    if let Ok(o) = output(cmd("stat", &["-f", "-c", "%a %S", "--", s(&target)]))
        && o.status.success()
        && let Some(bytes) = parse_stat_free_bytes(&String::from_utf8_lossy(&o.stdout))
    {
        return Some(bytes);
    }
    if let Ok(o) = output(cmd("df", &["-Pk", "--", s(&target)]))
        && o.status.success()
        && let Some(bytes) = parse_df_free_bytes(&String::from_utf8_lossy(&o.stdout))
    {
        return Some(bytes);
    }
    None
}

/// Overall status of a leg or gate run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Pass,
    Fail,
    Error,
}

impl GateVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Error => "error",
        }
    }
}

/// Outcome of a single check built by a leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegCheckOutcome {
    Built,
    Failed,
    Flaked,
}

/// Per-check build result recorded by `burrow-flake-check leg`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegCheckResult {
    pub name: String,
    pub drv: String,
    pub outcome: LegCheckOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub cold_drvs: Vec<String>,
    pub attempts: u32,
    pub flaky_reported: bool,
}

/// Result record emitted by `burrow-flake-check leg`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegResult {
    pub contract: String,
    pub leg: usize,
    pub plan_digest: String,
    pub tree: TreeIdentity,
    pub status: GateVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub checks: Vec<LegCheckResult>,
    pub duration_ms: u64,
    pub queue_wait_ms: Option<u64>,
    pub disk: DiskSpace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default)]
    pub degradations: Vec<String>,
}

/// Unified outcome of a check across the whole run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Cached,
    Built,
    Failed,
    Flaked,
    Skipped,
    Unrun,
}

impl CheckOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Built => "built",
            Self::Failed => "failed",
            Self::Flaked => "flaked",
            Self::Skipped => "skipped",
            Self::Unrun => "unrun",
        }
    }
}

/// Per-check entry in the unified result file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub what: String,
    pub drv: String,
    pub eval_ms: u64,
    pub outcome: CheckOutcome,
    pub cache_source: Option<CacheSource>,
    pub built_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub cold_drvs: Vec<String>,
    pub leg: Option<usize>,
    pub attempts: u32,
}

/// Per-job resource, status, and timing summary recorded in the unified result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job: String,
    pub status: GateVerdict,
    pub duration_ms: u64,
    pub queue_wait_ms: Option<u64>,
    pub disk: DiskSpace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Plan evaluation wall-clock breakdown, kept strictly separate from build time
/// and runner queue wait.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEvalTiming {
    pub discovery_ms: u64,
    pub eval_ms: u64,
    pub eval_outputs_sum_ms: u64,
    pub store_query_ms: u64,
    pub total_ms: u64,
}

/// Run-level timing breakdown keeping plan evaluation, build time, and runner
/// queue wait strictly separate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTiming {
    pub plan: PlanEvalTiming,
    pub shared_build_ms: u64,
    pub build_ms: u64,
    pub build_sum_ms: u64,
    pub queue_wait_ms: Option<u64>,
    pub join_ms: u64,
}

/// Pull request revision subject (`base` merge-base and `head` commit).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub base: String,
    pub head: String,
}

/// Combined gate log reference carried in the Conary attestation predicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRef {
    pub sha256: String,
    pub artifact: String,
}

/// Single unified result file (`burrow-flake-result/v1`) for the whole gate
/// run, written by both `burrow-flake-check join` and single-job `run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateResult {
    pub contract: String,
    pub result: GateVerdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tree: TreeIdentity,
    pub commit: Option<String>,
    pub revision: Option<Revision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<serde_json::Value>,
    pub plan_digest: String,
    pub system: String,
    pub store: StoreInfo,
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogRef>,
    pub timing: RunTiming,
    pub unknown_outputs: Vec<String>,
    pub outputs: Vec<EvaluatedOutput>,
    pub checks: Vec<CheckResult>,
    pub shared_cold: Vec<SharedColdDrv>,
    pub jobs: Vec<JobRecord>,
    pub flaky_checks: Vec<String>,
    pub degradations: Vec<String>,
}

/// Conary v1 CI attestation predicate. Field order MUST remain identical to
/// `.github/workflows/flake-check.yml`'s `subject` step:
/// `result`, `revision`, `tree`, `skipped`, `log`, optional `error`, optional
/// `checks` (on pass), optional `gate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestationPredicate {
    pub result: String,
    pub revision: Option<Revision>,
    pub tree: String,
    pub skipped: Vec<String>,
    pub log: LogRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<serde_json::Value>,
}

impl GateResult {
    /// Derive the Conary attestation predicate directly from this unified
    /// result file.
    pub fn predicate(&self) -> Result<AttestationPredicate> {
        let tree = self
            .tree
            .git_tree
            .as_deref()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| err("result has no git tree OID for attestation predicate"))?
            .to_owned();
        let log = self
            .log
            .clone()
            .ok_or_else(|| err("result has no log reference (sha256/artifact) for predicate"))?;
        let error = match self.result {
            GateVerdict::Error => self.error.clone().filter(|w| !w.is_empty()),
            GateVerdict::Pass | GateVerdict::Fail => None,
        };
        let checks = match self.result {
            GateVerdict::Pass => {
                let mut names: Vec<String> = self.checks.iter().map(|c| c.name.clone()).collect();
                names.sort();
                names.dedup();
                Some(names)
            }
            GateVerdict::Fail | GateVerdict::Error => None,
        };
        Ok(AttestationPredicate {
            result: self.result.as_str().to_owned(),
            revision: self.revision.clone(),
            tree,
            skipped: self.skipped.clone(),
            log,
            error,
            checks,
            gate: self.gate.clone(),
        })
    }

    /// Pretty-printed Conary predicate JSON (`predicate.json`), byte-for-byte
    /// identical to `jq -n` in `.github/workflows/flake-check.yml`.
    pub fn predicate_pretty_json(&self) -> Result<String> {
        let pred = self.predicate()?;
        let mut s = serde_json::to_string_pretty(&pred)?;
        s.push('\n');
        Ok(s)
    }

    /// Single-line compact Conary predicate JSON (`jq -c . predicate.json`),
    /// byte-for-byte identical to the statement line in `conary-attestation`.
    pub fn predicate_compact_json(&self) -> Result<String> {
        let pred = self.predicate()?;
        let mut s = serde_json::to_string(&pred)?;
        s.push('\n');
        Ok(s)
    }

    /// Conary subject file text (`conary commit v1` or `conary revision v1`).
    pub fn subject_text(&self) -> Result<String> {
        if let Some(rev) = &self.revision {
            return Ok(format!("conary revision v1\n{}\n{}\n", rev.base, rev.head));
        }
        let commit = self
            .commit
            .as_deref()
            .or(self.tree.git_commit.as_deref())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| err("result has neither revision nor commit for subject"))?;
        Ok(format!("conary commit v1\n{commit}\n"))
    }

    /// Render the GitHub step summary Markdown directly from this unified
    /// result file.
    pub fn render_step_summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "## Flake gate: {}\n", self.result.as_str());
        render_summary_header(&mut out, self);
        render_summary_timings(&mut out, self);
        render_summary_checks(&mut out, self);
        render_summary_outputs(&mut out, self);
        render_summary_jobs(&mut out, self);
        out
    }
}

fn render_summary_header(out: &mut String, r: &GateResult) {
    let tree_desc = match (&r.tree.git_tree, r.tree.dirty) {
        (Some(t), true) => format!("`{t}` (dirty)"),
        (Some(t), false) => format!("`{t}`"),
        (None, true) => "dirty worktree".to_owned(),
        (None, false) => "unknown".to_owned(),
    };
    let _ = writeln!(out, "- **Tree:** {tree_desc}");
    if let Some(rev) = &r.revision {
        let _ = writeln!(
            out,
            "- **Revision:** base `{}` -> head `{}`",
            rev.base, rev.head
        );
    } else if let Some(commit) = r.commit.as_deref().or(r.tree.git_commit.as_deref()) {
        let _ = writeln!(out, "- **Commit:** `{commit}`");
    }
    let _ = writeln!(out, "- **System:** `{}`", r.system);
    let _ = writeln!(out, "- **Plan digest:** `sha256:{}`", r.plan_digest);
    if let Some(err_msg) = &r.error {
        let _ = writeln!(out, "- **Error:** {err_msg}");
    }
    if !r.degradations.is_empty() {
        let list: Vec<String> = r.degradations.iter().map(|d| format!("`{d}`")).collect();
        let _ = writeln!(out, "- **Degradations:** {}", list.join(", "));
    }
    if !r.flaky_checks.is_empty() {
        let list: Vec<String> = r.flaky_checks.iter().map(|c| format!("`{c}`")).collect();
        let _ = writeln!(out, "- **Flaky checks:** {}", list.join(", "));
    }
}

fn render_summary_timings(out: &mut String, r: &GateResult) {
    let p = &r.timing.plan;
    let _ = writeln!(
        out,
        "- **Plan evaluation:** {} total (discovery {}, eval {}, outputs sum {}, store query {})",
        format_ms(p.total_ms),
        format_ms(p.discovery_ms),
        format_ms(p.eval_ms),
        format_ms(p.eval_outputs_sum_ms),
        format_ms(p.store_query_ms),
    );
    let legs_wall = r.timing.build_ms.saturating_sub(r.timing.shared_build_ms);
    let _ = writeln!(
        out,
        "- **Build time:** {} (shared {}, legs wall {}, legs sum {})",
        format_ms(r.timing.build_ms),
        format_ms(r.timing.shared_build_ms),
        format_ms(legs_wall),
        format_ms(r.timing.build_sum_ms),
    );
    let queue_str = match r.timing.queue_wait_ms {
        Some(ms) => format_ms(ms),
        None => "not reported".to_owned(),
    };
    let _ = writeln!(out, "- **Runner queue wait:** {queue_str}");
    let _ = writeln!(out, "- **Join:** {}\n", format_ms(r.timing.join_ms));
}

fn render_summary_checks(out: &mut String, r: &GateResult) {
    let _ = writeln!(out, "### Checks\n");
    if r.checks.is_empty() {
        let _ = writeln!(out, "_No checks._\n");
        return;
    }
    let _ = writeln!(
        out,
        "| Check | Outcome | Eval | Build | Cold deps | Source / Built by |"
    );
    let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");
    for c in &r.checks {
        let cold = format_cold_deps(&c.cold_drvs);
        let source = format_check_source(c);
        let build_cell = match c.duration_ms {
            Some(ms) => format_ms(ms),
            None if matches!(
                c.outcome,
                CheckOutcome::Built | CheckOutcome::Failed | CheckOutcome::Flaked
            ) =>
            {
                "batch".to_owned()
            }
            None => "-".to_owned(),
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} |",
            c.name,
            c.outcome.as_str(),
            format_ms(c.eval_ms),
            build_cell,
            cold,
            source,
        );
    }
    out.push('\n');
}

fn format_cold_deps(cold_drvs: &[String]) -> String {
    if cold_drvs.is_empty() {
        return "0".to_owned();
    }
    let mut names: Vec<String> = cold_drvs.iter().map(|d| builds::name(d)).collect();
    names.sort();
    names.dedup();
    let shown: Vec<String> = names.iter().take(5).map(|n| format!("`{n}`")).collect();
    if names.len() > 5 {
        format!(
            "{} ({}, +{} more)",
            cold_drvs.len(),
            shown.join(", "),
            names.len() - 5
        )
    } else {
        format!("{} ({})", cold_drvs.len(), shown.join(", "))
    }
}

fn format_check_source(c: &CheckResult) -> String {
    match c.outcome {
        CheckOutcome::Cached => {
            let src = match c.cache_source {
                Some(CacheSource::Local) => "local",
                Some(CacheSource::BuildStore) => "build_store",
                Some(CacheSource::Substituter) => "substituter",
                Some(CacheSource::Mixed) => "mixed",
                None => "cached",
            };
            match &c.built_by {
                Some(run) => format!("{src} ({run})"),
                None => src.to_owned(),
            }
        }
        CheckOutcome::Skipped => "build-skip".to_owned(),
        CheckOutcome::Unrun => match c.leg {
            Some(k) => format!("leg {k} (no result)"),
            None => "shared (no result)".to_owned(),
        },
        CheckOutcome::Built | CheckOutcome::Failed | CheckOutcome::Flaked => {
            let where_built = match c.leg {
                Some(k) => format!("leg {k}"),
                None => "local".to_owned(),
            };
            if c.attempts > 1 {
                format!("{where_built} ({} attempts)", c.attempts)
            } else {
                where_built
            }
        }
    }
}

fn render_summary_outputs(out: &mut String, r: &GateResult) {
    if r.outputs.is_empty() {
        return;
    }
    let _ = writeln!(out, "### Plan outputs (eval)\n");
    let _ = writeln!(out, "| Output | Check | Eval |");
    let _ = writeln!(out, "| --- | --- | --- |");
    let mut sorted: Vec<&EvaluatedOutput> = r.outputs.iter().collect();
    sorted.sort_by(|a, b| b.eval_ms.cmp(&a.eval_ms).then_with(|| a.what.cmp(&b.what)));
    for o in sorted.iter().take(20) {
        let _ = writeln!(
            out,
            "| `{}` | {} | {} |",
            o.what,
            if o.check { "yes" } else { "no" },
            format_ms(o.eval_ms),
        );
    }
    if sorted.len() > 20 {
        let _ = writeln!(
            out,
            "\n_Showing 20 slowest of {} evaluated outputs._",
            sorted.len()
        );
    }
    out.push('\n');
}

fn render_summary_jobs(out: &mut String, r: &GateResult) {
    let _ = writeln!(out, "### Jobs & Disk\n");
    if r.jobs.is_empty() {
        let _ = writeln!(out, "_No jobs recorded._\n");
        return;
    }
    let _ = writeln!(
        out,
        "| Job | Status | Duration | Queue wait | Free disk (start -> end) |"
    );
    let _ = writeln!(out, "| --- | --- | --- | --- | --- |");
    for j in &r.jobs {
        let wait = j
            .queue_wait_ms
            .map(format_ms)
            .unwrap_or_else(|| "-".to_owned());
        let disk = format!(
            "{} -> {}",
            j.disk
                .start_free_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "unknown".to_owned()),
            j.disk
                .end_free_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "unknown".to_owned()),
        );
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} |",
            j.job,
            j.status.as_str(),
            format_ms(j.duration_ms),
            wait,
            disk,
        );
    }
    out.push('\n');
}

/// Format milliseconds as human-readable seconds (`0.00s` / `12.34s`).
pub fn format_ms(ms: u64) -> String {
    format!("{}.{:02}s", ms / 1000, (ms % 1000) / 10)
}

/// Format byte counts cleanly for step summaries.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Fixed chunk size used when streaming log files for hashing or combining so
/// large logs are never buffered whole in memory.
pub(crate) const LOG_STREAM_BUF_BYTES: usize = 64 * 1024;

/// Compute lowercase 64-character hex SHA-256 of a file on disk by streaming
/// in fixed-size chunks.
/// Check an optional wall-clock deadline before or during synchronous work.
pub(crate) fn check_deadline(deadline: Option<std::time::Instant>, phase: &str) -> Result<()> {
    if let Some(d) = deadline
        && std::time::Instant::now() >= d
    {
        return Err(err(format!("{phase} ran past its run deadline")));
    }
    Ok(())
}

/// Stream a file in fixed-size chunks to compute its lowercase hex SHA-256
/// digest while enforcing an optional wall-clock `deadline`.
pub(crate) fn sha256_file_until(
    path: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<String> {
    check_deadline(deadline, "log hashing")?;
    let mut file =
        fs::File::open(path).map_err(|e| err(format!("couldn't read {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; LOG_STREAM_BUF_BYTES];
    loop {
        check_deadline(deadline, "log hashing")?;
        let n = file
            .read(&mut buf)
            .map_err(|e| err(format!("couldn't read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    sha256_file_until(path, None)
}

/// Parse an optional non-negative millisecond value from a CLI flag or env var.
pub(crate) fn parse_u64(raw: &str, name: &str) -> Result<u64> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| err(format!("{name}: {raw:?} is not a non-negative integer")))
}

/// Parse optional queue wait milliseconds from `BURROW_QUEUE_WAIT_MS` or `QUEUE_WAIT_MS`.
pub(crate) fn queue_wait_from_env<F>(mut env_var: F) -> Result<Option<u64>>
where
    F: FnMut(&str) -> Option<String>,
{
    for key in ["BURROW_QUEUE_WAIT_MS", "QUEUE_WAIT_MS"] {
        if let Some(v) = env_var(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Ok(Some(parse_u64(trimmed, key)?));
            }
        }
    }
    Ok(None)
}

/// Write `bytes` to `path`, creating parent directories when needed.
pub(crate) fn write_file_creating_parents(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    save(path, bytes)
}

/// Emit requested outputs (result JSON, step summary, predicate, subject) from
/// a completed [`GateResult`], checking `deadline` before each write.
pub(crate) fn emit_outputs(
    result: &GateResult,
    out: Option<&Path>,
    summary_out: Option<&Path>,
    predicate_out: Option<&Path>,
    predicate_compact_out: Option<&Path>,
    subject_out: Option<&Path>,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    check_deadline(deadline, "writing outputs")?;
    let rendered = serde_json::to_vec_pretty(result)?;
    if let Some(p) = out {
        check_deadline(deadline, "writing outputs")?;
        write_file_creating_parents(p, &rendered)?;
    } else {
        check_deadline(deadline, "writing outputs")?;
        io::stdout().write_all(&rendered)?;
        io::stdout().write_all(b"\n")?;
    }
    check_deadline(deadline, "writing outputs")?;
    let summary = result.render_step_summary();
    if let Some(p) = summary_out {
        write_file_creating_parents(p, &summary)?;
    } else if let Some(gh) = env::var_os("GITHUB_STEP_SUMMARY").filter(|v| !v.is_empty()) {
        let mut f = fs::OpenOptions::new().append(true).create(true).open(gh)?;
        f.write_all(summary.as_bytes())?;
    }
    if let Some(p) = predicate_out {
        check_deadline(deadline, "writing outputs")?;
        write_file_creating_parents(p, result.predicate_pretty_json()?)?;
    }
    if let Some(p) = predicate_compact_out {
        check_deadline(deadline, "writing outputs")?;
        write_file_creating_parents(p, result.predicate_compact_json()?)?;
    }
    if let Some(p) = subject_out {
        check_deadline(deadline, "writing outputs")?;
        write_file_creating_parents(p, result.subject_text()?)?;
    }
    check_deadline(deadline, "writing outputs")?;
    Ok(())
}

/// Load and validate a unified [`GateResult`] file.
pub fn read_gate_result(path: &Path) -> Result<GateResult> {
    let bytes =
        fs::read(path).map_err(|e| err(format!("couldn't read {}: {e}", path.display())))?;
    let result: GateResult = serde_json::from_slice(&bytes)
        .map_err(|e| err(format!("invalid gate result {}: {e}", path.display())))?;
    if result.contract != RESULT_CONTRACT {
        return Err(err(format!(
            "unexpected result contract {:?}, expected {RESULT_CONTRACT:?}",
            result.contract
        )));
    }
    Ok(result)
}

/// CLI entrypoint for `burrow-flake-check summary`.
pub fn summary_cli(args: &[String]) -> Result<()> {
    let mut result_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "usage: burrow-flake-check summary --result <PATH> [--out <PATH>]\n\n\
                     Renders the GitHub step summary directly from a unified result file."
                );
                return Ok(());
            }
            "--result" => {
                i += 1;
                result_path = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| err("--result requires a value"))?,
                ));
            }
            "--out" => {
                i += 1;
                out_path = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| err("--out requires a value"))?,
                ));
            }
            other if other.starts_with('-') => return Err(err(format!("unknown flag {other:?}"))),
            positional if result_path.is_none() => result_path = Some(PathBuf::from(positional)),
            positional => return Err(err(format!("unexpected argument {positional:?}"))),
        }
        i += 1;
    }
    let path = result_path.ok_or_else(|| err("summary requires --result <PATH>"))?;
    let result = read_gate_result(&path)?;
    let rendered = result.render_step_summary();
    if let Some(out) = out_path {
        write_file_creating_parents(&out, rendered)?;
    } else {
        io::stdout().write_all(rendered.as_bytes())?;
        io::stdout().flush()?;
    }
    Ok(())
}

/// CLI entrypoint for `burrow-flake-check predicate`.
pub fn predicate_cli(args: &[String]) -> Result<()> {
    let mut result_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut subject_out: Option<PathBuf> = None;
    let mut compact = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "usage: burrow-flake-check predicate --result <PATH> [--out <PATH>] [--compact] [--subject-out <PATH>]\n\n\
                     Emits the Conary v1 attestation predicate directly from a unified result file."
                );
                return Ok(());
            }
            "--result" => {
                i += 1;
                result_path = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| err("--result requires a value"))?,
                ));
            }
            "--out" => {
                i += 1;
                out_path = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| err("--out requires a value"))?,
                ));
            }
            "--subject-out" => {
                i += 1;
                subject_out = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| err("--subject-out requires a value"))?,
                ));
            }
            "--compact" => compact = true,
            other if other.starts_with('-') => return Err(err(format!("unknown flag {other:?}"))),
            positional if result_path.is_none() => result_path = Some(PathBuf::from(positional)),
            positional => return Err(err(format!("unexpected argument {positional:?}"))),
        }
        i += 1;
    }
    let path = result_path.ok_or_else(|| err("predicate requires --result <PATH>"))?;
    let result = read_gate_result(&path)?;
    let body = if compact {
        result.predicate_compact_json()?
    } else {
        result.predicate_pretty_json()?
    };
    if let Some(sub) = subject_out {
        write_file_creating_parents(&sub, result.subject_text()?)?;
    }
    if let Some(out) = out_path {
        write_file_creating_parents(&out, body)?;
    } else {
        io::stdout().write_all(body.as_bytes())?;
        io::stdout().flush()?;
    }
    Ok(())
}
