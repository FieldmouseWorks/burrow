//! Host-owned durable budget cap, half-ceiling warning, preservation snapshot,
//! and notification delivery state.
//!
//! All state lives under `crate::ask::host_path(job, ...)` so neither the job
//! nor its sandbox can alter or clear a cap or delivery receipt.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use super::accounting::{CostBreakdown, JobSnapshot, snapshot_job};
use super::config::{Budgets, UnavailableTelemetry};
use crate::job::{Job, Request, Schedule, awaits};
use crate::record::JobFile;
use crate::{now, read, scratch, swap};

pub const CAP_FILE: &str = "budget-cap";
pub const WARNING_FILE: &str = "budget-warning";
pub const NOTIFY_FILE: &str = "budget-notify";
pub const PRIOR_AWAIT_FILE: &str = "budget-prior-await";

/// Which budget dimension crossed half or full ceiling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BudgetDimension {
    /// Never tripped now: no engine's context window is cut off. Kept so
    /// warning and cap records written before that still read.
    SessionContext,
    TurnCost,
    JobCost,
    UnavailableTelemetry,
}

impl BudgetDimension {
    /// Whether a recorded breach of this dimension still stops a job. Only
    /// the dropped session-context ceiling no longer does.
    pub fn holds(self) -> bool {
        self != Self::SessionContext
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::SessionContext => "session context",
            Self::TurnCost => "turn cost",
            Self::JobCost => "lifetime job cost",
            Self::UnavailableTelemetry => "unavailable cost telemetry",
        }
    }
}

/// Snapshot of configured ceilings at the moment a warning or cap fired.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CeilingsSnapshot {
    /// Only in records written while a context ceiling was still enforced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_context_tokens: Option<u64>,
    pub turn_cost_usd: f64,
    pub job_cost_usd: f64,
    pub unavailable_telemetry: UnavailableTelemetry,
}

impl From<&Budgets> for CeilingsSnapshot {
    fn from(b: &Budgets) -> Self {
        Self {
            session_context_tokens: None,
            turn_cost_usd: b.turn_cost_usd,
            job_cost_usd: b.job_cost_usd,
            unavailable_telemetry: b.unavailable_telemetry,
        }
    }
}

/// Compact measured/estimated usage summary persisted inside warning and cap
/// records so reports stay reproducible after restarts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub turns: usize,
    pub engines: Vec<String>,
    pub models: Vec<String>,
    pub active_session: Option<String>,
    pub current_session_context: u64,
    pub peak_session_context: u64,
    pub accumulated_input_traffic: u64,
    pub output_tokens: u64,
    pub tokens_partial: bool,
    pub turn_cost: CostBreakdown,
    pub lifetime_cost: CostBreakdown,
}

impl From<&JobSnapshot> for UsageSummary {
    fn from(s: &JobSnapshot) -> Self {
        Self {
            turns: s.turns.len(),
            engines: s.engines.iter().cloned().collect(),
            models: s.models.iter().cloned().collect(),
            active_session: s.active_session.clone(),
            current_session_context: s.current_session_context,
            peak_session_context: s.peak_session_context,
            accumulated_input_traffic: s.accumulated_input_traffic(),
            output_tokens: s.total_tokens[1],
            tokens_partial: s.tokens_partial,
            turn_cost: s.last_turn_cost.clone(),
            lifetime_cost: s.lifetime_cost.clone(),
        }
    }
}

/// Concrete ceiling violation that stopped the job.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetBreach {
    pub dimensions: Vec<BudgetDimension>,
    pub summary: String,
}

/// Durable half-ceiling warning event recorded on the day the threshold is
/// first crossed (including live while turn 1 runs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetWarning {
    pub recorded_at: i64,
    pub turn: String,
    pub dimensions: Vec<BudgetDimension>,
    pub usage: UsageSummary,
    pub ceilings: CeilingsSnapshot,
}

/// Worktree branch/commit status captured from scratch when a job is capped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeState {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty: bool,
}

/// Open question details preserved across a budget stop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedQuestion {
    pub default_answer: String,
    pub one_way: bool,
    pub due: i64,
    pub needs_owner: bool,
    pub excerpt: Option<String>,
}

/// Original task, authorization boundaries, current work, unresolved PRs/waits,
/// questions, and full-log links preserved durably in a budget cap record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreservedContext {
    pub source_issue: Option<String>,
    pub link: Option<String>,
    pub project: Option<String>,
    pub scratch_dir: String,
    pub task_source_path: Option<String>,
    pub prompt_1_path: String,
    pub original_task_excerpt: Option<String>,
    pub usage_kind: Option<String>,
    pub role: Option<String>,
    pub app: Option<String>,
    pub agent: Option<String>,
    pub inbox_issue: bool,
    pub owned: bool,
    pub waits: Vec<String>,
    pub worktrees: Vec<WorktreeState>,
    pub open_question: Option<PreservedQuestion>,
    pub log_commands: Vec<String>,
    pub transcript_paths: Vec<String>,
    pub turns_count: u64,
}

/// Durable host-owned budget cap record. Persisted BEFORE stopping execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetCap {
    pub capped_at: i64,
    pub turn: String,
    pub breach: BudgetBreach,
    pub usage: UsageSummary,
    pub ceilings: CeilingsSnapshot,
    pub preserved: PreservedContext,
    /// 0 for a job's first cap; one more than the record a cap replaced when
    /// that record no longer held, so its reports are told apart from the
    /// stale record's (see [`DeliveryState::track_cap`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub generation: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl BudgetCap {
    /// Whether this record still caps its job: a record whose only breach is
    /// the dropped session-context ceiling stays history, not a cap.
    pub fn holds(&self) -> bool {
        self.breach.dimensions.iter().any(|d| d.holds())
    }
}

/// Durable notification delivery state for warnings and cap reports.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryState {
    #[serde(default)]
    pub warning_attempted: bool,
    #[serde(default)]
    pub warning_delivered: bool,
    #[serde(default)]
    pub planning_bug_attempted: bool,
    #[serde(default)]
    pub planning_bug_delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning_bug_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning_bug_number: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning_bug_url: Option<String>,
    #[serde(default)]
    pub cap_comment_attempted: bool,
    #[serde(default)]
    pub cap_comment_delivered: bool,
    #[serde(default)]
    pub standalone_warning_delivered: bool,
    #[serde(default)]
    pub standalone_cap_delivered: bool,
    /// The [`BudgetCap::generation`] the cap fields above describe.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cap_generation: u32,
}

impl DeliveryState {
    /// Point the cap fields at `cap`: a cap that replaced a stale record
    /// starts its delivery afresh, warning fields kept.
    pub fn track_cap(&mut self, cap: &BudgetCap) {
        if self.cap_generation != cap.generation {
            *self = Self {
                warning_attempted: self.warning_attempted,
                warning_delivered: self.warning_delivered,
                standalone_warning_delivered: self.standalone_warning_delivered,
                cap_generation: cap.generation,
                ..Self::default()
            };
        }
    }
}

/// Evaluate which dimensions strictly passed half their configured ceiling.
/// Session context occupancy is telemetry only, never a ceiling.
pub fn half_crossed_dimensions(snap: &JobSnapshot, budgets: &Budgets) -> Vec<BudgetDimension> {
    let mut dims = Vec::new();
    if snap.last_turn_cost.effective_usd() > budgets.turn_cost_usd / 2.0 {
        dims.push(BudgetDimension::TurnCost);
    }
    if snap.lifetime_cost.effective_usd() > budgets.job_cost_usd / 2.0 {
        dims.push(BudgetDimension::JobCost);
    }
    dims
}

/// Evaluate whether `snap` crossed any configured budget ceiling (or triggered
/// fail-closed unavailable telemetry policy). Session context occupancy never
/// stops a job: each engine compacts and continues within its own window.
pub fn evaluate_breach(snap: &JobSnapshot, budgets: &Budgets) -> Option<BudgetBreach> {
    let mut dims = Vec::new();
    let mut parts = Vec::new();

    let turn_usd = snap.last_turn_cost.effective_usd();
    if turn_usd >= budgets.turn_cost_usd {
        dims.push(BudgetDimension::TurnCost);
        parts.push(format!(
            "turn cost ${turn_usd:.4} ({}) >= ceiling ${:.2}",
            snap.last_turn_cost.coverage_label(),
            budgets.turn_cost_usd
        ));
    }

    let job_usd = snap.lifetime_cost.effective_usd();
    if job_usd >= budgets.job_cost_usd {
        dims.push(BudgetDimension::JobCost);
        parts.push(format!(
            "lifetime job cost ${job_usd:.4} ({}) >= ceiling ${:.2}",
            snap.lifetime_cost.coverage_label(),
            budgets.job_cost_usd
        ));
    }

    if budgets.unavailable_telemetry == UnavailableTelemetry::Stop
        && snap.last_turn_cost.unavailable_runs > 0
    {
        dims.push(BudgetDimension::UnavailableTelemetry);
        parts.push(format!(
            "cost telemetry unavailable for {} run(s) under stop policy",
            snap.last_turn_cost.unavailable_runs
        ));
    }

    (!dims.is_empty()).then(|| BudgetBreach {
        dimensions: dims,
        summary: parts.join("; "),
    })
}

/// Check whether `job` has a durable budget cap record that still holds
/// (fail-closed if unreadable). See [`BudgetCap::holds`].
pub fn cap_checked(job: &Job) -> Result<Option<BudgetCap>, String> {
    Ok(read_cap(job)?.filter(BudgetCap::holds))
}

/// Read `job`'s `budget-cap` record as written, whether or not it still holds.
fn read_cap(job: &Job) -> Result<Option<BudgetCap>, String> {
    let path = crate::ask::host_path(job, CAP_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<BudgetCap>(&bytes)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// True if `outcome` text records a budget-cap stop that still holds: it
/// starts with `"budget cap exceeded"` and names more than the dropped
/// session-context ceiling.
pub fn is_capped_outcome(outcome: &str) -> bool {
    outcome.starts_with("budget cap exceeded")
        && !outcome_names_only_session_context(outcome.as_bytes())
}

pub(super) fn outcome_says_budget_capped(job: &Job) -> bool {
    let Some(n) = job.turns() else {
        return false;
    };
    matches!(
        crate::record::outcome_checked(job, &n),
        Ok(Some(bytes)) if is_capped_outcome(&String::from_utf8_lossy(&bytes))
    )
}

/// True for an outcome `budget cap exceeded: SUMMARY` whose every breach is
/// the dropped session-context ceiling, as [`evaluate_breach`] once wrote
/// them. Any other cap outcome, an unreadable or unpersisted cap included,
/// still holds.
fn outcome_names_only_session_context(outcome: &[u8]) -> bool {
    let Some(summary) = std::str::from_utf8(outcome)
        .ok()
        .and_then(|o| o.trim_end().strip_prefix("budget cap exceeded: "))
    else {
        return false;
    };
    summary
        .split("; ")
        .all(|part| part.starts_with("session context ") && part.ends_with(" tokens"))
}

/// Checked version of [`has_cap_record`]: propagates read/parse errors on
/// `budget-cap` so strict `Result`-returning readers fail closed.
pub(crate) fn cap_record_checked(job: &Job) -> Result<bool, String> {
    Ok(cap_checked(job)?.is_some() || outcome_says_budget_capped(job))
}

/// True if `job` has a durable cap record that still holds (see
/// [`BudgetCap::holds`]) or unreadable cap state, or its latest turn outcome
/// starts with `"budget cap exceeded"` and names more than the dropped
/// session-context ceiling. Does not replay `<N>.jsonl` transcripts.
pub(crate) fn has_cap_record(job: &Job) -> bool {
    cap_record_checked(job).unwrap_or(true)
}

/// True if `job` is capped, its cap file cannot be read, or its recorded
/// outcome / usage already crossed a ceiling (fail-closed even if `budget-cap`
/// could not be persisted).
pub fn is_capped(job: &Job) -> bool {
    has_cap_record(job) || evaluate_breach(&snapshot_job(job), &job.cfg.budgets).is_some()
}

/// `job`'s cap record as written, for reports; [`cap_checked`] says whether
/// it still holds.
pub fn load_cap(job: &Job) -> Option<BudgetCap> {
    read_cap(job).ok().flatten()
}

pub fn load_warning(job: &Job) -> Option<BudgetWarning> {
    let path = crate::ask::host_path(job, WARNING_FILE);
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

pub fn load_delivery(job: &Job) -> Result<DeliveryState, String> {
    let path = crate::ask::host_path(job, NOTIFY_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(DeliveryState::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn save_delivery(job: &Job, state: &DeliveryState) -> Result<(), String> {
    crate::ask::ensure(job)?;
    let path = crate::ask::host_path(job, NOTIFY_FILE);
    let json = serde_json::to_string(state).map_err(|e| e.to_string())?;
    swap(&path, &format!("{json}\n")).map_err(|e| format!("{}: {e}", path.display()))
}

/// Snapshot any active `Marker::Await` lines before `turn::exec` clears them
/// for a new turn, so a mid-turn budget stop still preserves earlier waits.
pub fn snapshot_prior_awaits(job: &Job) {
    let Some(text) = crate::record::await_text(job) else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    if crate::ask::ensure(job).is_ok() {
        let _ = swap(&crate::ask::host_path(job, PRIOR_AWAIT_FILE), &text);
    }
}

pub fn clear_prior_awaits(job: &Job) {
    let _ = fs::remove_file(crate::ask::host_path(job, PRIOR_AWAIT_FILE));
}

/// Record a durable half-ceiling warning if any threshold crossed 50% and has
/// not yet been recorded (or if new dimensions crossed). Returns `true` when
/// newly created or expanded so callers can kick notification delivery at once.
pub fn record_warning_if_needed(job: &Job, turn: &str, snap: &JobSnapshot) -> Result<bool, String> {
    let dims = half_crossed_dimensions(snap, &job.cfg.budgets);
    if dims.is_empty() {
        return Ok(false);
    }
    if let Some(existing) = load_warning(job)
        && dims.iter().all(|d| existing.dimensions.contains(d))
    {
        return Ok(false);
    }
    crate::ask::ensure(job)?;
    let recorded_at = load_warning(job).map_or_else(now, |w| w.recorded_at);
    let mut merged = load_warning(job).map_or_else(Vec::new, |w| w.dimensions);
    for d in dims {
        if !merged.contains(&d) {
            merged.push(d);
        }
    }
    let warning = BudgetWarning {
        recorded_at,
        turn: turn.to_owned(),
        dimensions: merged,
        usage: UsageSummary::from(snap),
        ceilings: CeilingsSnapshot::from(&job.cfg.budgets),
    };
    let path = crate::ask::host_path(job, WARNING_FILE);
    let json = serde_json::to_string(&warning).map_err(|e| e.to_string())?;
    swap(&path, &format!("{json}\n")).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

/// Construct the latest [`BudgetCap`] record by merging `snap` and `breach`
/// into any previously recorded cap without discarding prior breaches or
/// preserved context. A record that no longer holds is replaced, not merged
/// into.
pub fn build_cap(job: &Job, turn: &str, snap: &JobSnapshot, breach: BudgetBreach) -> BudgetCap {
    let (live, generation) = match load_cap(job) {
        Some(cap) if cap.holds() => (Some(cap), 0),
        Some(stale) => (None, stale.generation + 1),
        None => (None, 0),
    };
    match live {
        Some(mut existing) => {
            existing.usage = UsageSummary::from(snap);
            for d in breach.dimensions {
                if !existing.breach.dimensions.contains(&d) {
                    existing.breach.dimensions.push(d);
                }
            }
            // Refresh waits/worktrees/logs without dropping previously captured items.
            let fresh = capture_preserved_context(job, turn);
            for w in fresh.waits {
                if !existing.preserved.waits.contains(&w) {
                    existing.preserved.waits.push(w);
                }
            }
            if existing.preserved.open_question.is_none() {
                existing.preserved.open_question = fresh.open_question;
            }
            if fresh.turns_count > existing.preserved.turns_count {
                existing.preserved.turns_count = fresh.turns_count;
                existing.preserved.log_commands = fresh.log_commands;
                existing.preserved.transcript_paths = fresh.transcript_paths;
            }
            existing
        }
        None => BudgetCap {
            capped_at: now(),
            turn: turn.to_owned(),
            breach,
            usage: UsageSummary::from(snap),
            ceilings: CeilingsSnapshot::from(&job.cfg.budgets),
            preserved: capture_preserved_context(job, turn),
            generation,
        },
    }
}

/// Write a [`BudgetCap`] atomically to the host-owned `budget-cap` file.
pub fn save_cap(job: &Job, cap: &BudgetCap) -> Result<(), String> {
    crate::ask::ensure(job)?;
    let path = crate::ask::host_path(job, CAP_FILE);
    let json = serde_json::to_string(cap).map_err(|e| e.to_string())?;
    swap(&path, &format!("{json}\n")).map_err(|e| format!("{}: {e}", path.display()))
}

/// Persist durable cap state BEFORE stopping execution (idempotent if already
/// capped; updates usage summary with the latest snapshot if called again at
/// turn end without discarding the original breach or preserved context).
pub fn record_cap(
    job: &Job,
    turn: &str,
    snap: &JobSnapshot,
    breach: BudgetBreach,
) -> Result<BudgetCap, String> {
    let cap = build_cap(job, turn, snap, breach);
    save_cap(job, &cap)?;
    Ok(cap)
}

/// Capture original task, authorization boundaries, scratch worktrees/commits,
/// unresolved PRs/waits, open questions, and full-log links into a durable
/// preservation snapshot.
pub fn capture_preserved_context(job: &Job, turn: &str) -> PreservedContext {
    let request = Request::load(job).ok();
    let schedule = Schedule::peek(job).ok();
    let link = schedule
        .as_ref()
        .and_then(|s| s.link.clone())
        .or_else(|| read(&job.file(JobFile::Link)));
    let source_issue = read(&crate::ask::host_path(job, "inbox-issue"))
        .or_else(|| read(&crate::ask::host_path(job, "source")))
        .or_else(|| {
            link.as_deref()
                .and_then(crate::github::target)
                .map(|(r, n)| format!("{r}#{n}"))
        });
    let task_source = job.file(JobFile::TaskSource);
    let task_source_path = task_source
        .exists()
        .then(|| task_source.to_string_lossy().into_owned());
    let prompt_1 = job.prompt("1");
    let original_task_excerpt = read(&task_source)
        .or_else(|| read(&prompt_1))
        .map(|s| bounded_excerpt(&s, 2000));

    let waits = collect_preserved_waits(job);
    let scratch_dir = scratch::dir(job.cfg, job.id);
    let worktrees = collect_worktrees(job, &scratch_dir);
    let open_question = collect_open_question(job);

    let turns_count = job
        .turns()
        .and_then(|t| t.parse::<u64>().ok())
        .or_else(|| turn.parse::<u64>().ok())
        .unwrap_or(1);
    let mut log_commands = Vec::new();
    let mut transcript_paths = Vec::new();
    for k in 1..=turns_count {
        log_commands.push(format!("proj log {} --turn {k} --raw", job.id));
        transcript_paths.push(
            job.turn_file(&k.to_string(), crate::record::TurnFile::Jsonl)
                .to_string_lossy()
                .into_owned(),
        );
    }

    PreservedContext {
        source_issue,
        link,
        project: request
            .as_ref()
            .map(|r| r.project.clone())
            .or_else(|| read(&job.file(JobFile::Project))),
        scratch_dir: scratch_dir.to_string_lossy().into_owned(),
        task_source_path,
        prompt_1_path: prompt_1.to_string_lossy().into_owned(),
        original_task_excerpt,
        usage_kind: read(&job.file(JobFile::UsageKind)),
        role: request
            .as_ref()
            .and_then(|r| r.role.clone())
            .or_else(|| read(&job.file(JobFile::Role))),
        app: request
            .as_ref()
            .and_then(|r| r.app.clone())
            .or_else(|| read(&job.file(JobFile::App))),
        agent: request.as_ref().and_then(|r| r.agent.clone()),
        inbox_issue: job.file(JobFile::InboxIssue).exists(),
        owned: request.as_ref().is_some_and(|r| r.owned),
        waits,
        worktrees,
        open_question,
        log_commands,
        transcript_paths,
        turns_count,
    }
}

fn push_await_text(targets: &mut BTreeSet<String>, text: &str) {
    for a in awaits(text) {
        if !a.target.is_empty() && a.target != crate::job::USAGE_LIMIT {
            targets.insert(a.target);
        }
    }
}

fn collect_preserved_waits(job: &Job) -> Vec<String> {
    let mut targets = BTreeSet::new();
    if let Some(t) = crate::record::await_text(job) {
        push_await_text(&mut targets, &t);
    }
    if let Some(t) = read(&job.file(JobFile::AwaitNext)) {
        push_await_text(&mut targets, &t);
    }
    if let Some(t) = read(&crate::ask::host_path(job, PRIOR_AWAIT_FILE)) {
        push_await_text(&mut targets, &t);
    }
    if let Some(t) = read(&job.file(JobFile::GithubPending))
        && let Ok(pending) = serde_json::from_str::<crate::github_quota::Pending>(&t)
    {
        for target in pending.targets {
            if !target.trim().is_empty() {
                targets.insert(target);
            }
        }
        push_await_text(&mut targets, &pending.baselines);
    }
    targets.into_iter().collect()
}

fn collect_worktrees(job: &Job, scratch_dir: &Path) -> Vec<WorktreeState> {
    let Ok(entries) = fs::read_dir(scratch_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join(".git").exists() {
            continue;
        }
        let git_out = |args: &[&str]| -> Option<String> {
            let output = Command::new(&job.cfg.tools.git)
                .arg("-C")
                .arg(&path)
                .args(args)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        let branch = git_out(&["rev-parse", "--abbrev-ref", "HEAD"]).filter(|s| !s.is_empty());
        let head = git_out(&["log", "-1", "--oneline"]).filter(|s| !s.is_empty());
        let dirty = git_out(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty());
        out.push(WorktreeState {
            path: path.to_string_lossy().into_owned(),
            branch,
            head,
            dirty,
        });
    }
    out
}

fn collect_open_question(job: &Job) -> Option<PreservedQuestion> {
    let q = crate::ask::load(job).ok().flatten()?;
    let excerpt =
        read(&crate::ask::host_path(job, "question-text")).map(|s| bounded_excerpt(&s, 800));
    Some(PreservedQuestion {
        default_answer: q.recommendation.default,
        one_way: q.recommendation.one_way,
        due: q.due,
        needs_owner: crate::ask::host_path(job, "question-needs-owner").exists(),
        excerpt,
    })
}

fn bounded_excerpt(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}…")
    }
}
