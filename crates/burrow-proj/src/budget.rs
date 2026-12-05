//! Session context, per-turn cost, and lifetime job cost ceilings enforced live
//! for every job, sharing accounting with `proj probe usage` and backed by
//! durable host-owned cap and notification state.

pub mod accounting;
pub mod config;
pub mod probe;
pub mod report;
pub mod state;

pub use accounting::{CostBreakdown, JobSnapshot, LiveJobTracker, TurnSnapshot, snapshot_job};
pub use config::{
    Budgets, DEFAULT_JOB_COST_USD, DEFAULT_SESSION_CONTEXT_TOKENS, DEFAULT_TURN_COST_USD,
    TokenPricing, UnavailableTelemetry,
};
pub use state::{
    BudgetBreach, BudgetCap, BudgetDimension, BudgetWarning, DeliveryState, PreservedContext,
    cap_checked, clear_prior_awaits, evaluate_breach, half_crossed_dimensions, is_capped, load_cap,
    load_delivery, load_warning, record_cap, record_warning_if_needed, save_delivery,
    snapshot_prior_awaits,
};

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::job::Job;
use crate::record::{JobFile, Marker, TurnFile};

/// Admission gate called at every turn-start and resume boundary.
/// Refuses capped jobs (and fails closed if cap state cannot be read).
pub fn admit(job: &Job) -> Result<(), String> {
    match cap_checked(job)? {
        Some(cap) => Err(format!(
            "proj: {} hit its budget cap ({}); automatic recovery and replies are blocked — split the task into smaller children instead",
            job.id, cap.breach.summary
        )),
        None => Ok(()),
    }
}

/// Clear active watch/await markers AFTER a durable cap record has preserved
/// them, so the stall watchdog and `proj _watch` do not treat the stopped
/// capped job as awaiting resumption, while keeping scratch and logs intact.
pub fn clear_active_waits_after_cap(job: &Job) {
    let _ = crate::record::mark(job, Marker::Await).remove();
    let _ = crate::record::mark(job, Marker::AwaitNews).remove();
    for f in [JobFile::AwaitNext, JobFile::EndNext, JobFile::GithubPending] {
        let _ = crate::state_reads::remove(job.file(f));
    }
    clear_prior_awaits(job);
}

/// Kick the appropriate notification handlers once a half-budget warning or
/// cap event is persisted durably.
pub fn kick_reporting(cfg: &Config, job: &Job) {
    let mut kicks = Vec::new();
    if let Ok(schedule) = crate::job::Schedule::peek(job) {
        kicks.extend(schedule.kick);
    }
    if !job.file(JobFile::InboxIssue).exists() {
        kicks.push("proj-watch".to_owned());
    }
    crate::job::kick(cfg, kicks);
}

/// Pre-run check before spawning an engine invocation:
/// - If already capped, returns `Err(cap)`.
/// - If prior turns + existing records in this turn already crossed a ceiling,
///   persists the durable cap BEFORE spawning and returns `Err(cap)`.
/// - Also records a half-ceiling warning if already past 50%.
/// - Otherwise returns `Ok(remaining_micros)` to pass as `PROJ_MAX_BUDGET_USD`.
pub fn check_before_run(
    cfg: &Config,
    job: &Job,
    n: &str,
    engine: &str,
    model: Option<String>,
) -> Result<Option<i64>, Box<BudgetCap>> {
    if let Some(existing) = load_cap(job) {
        return Err(Box::new(existing));
    }
    let turn_num = n.parse::<u64>().unwrap_or(1);
    let tracker = LiveJobTracker::open(job, turn_num, engine, model, &cfg.budgets);
    let snap = tracker.snapshot();
    if let Ok(true) = record_warning_if_needed(job, n, &snap) {
        kick_reporting(cfg, job);
    }
    if let Some(breach) = evaluate_breach(&snap, &cfg.budgets) {
        let cap = record_cap(job, n, &snap, breach).unwrap_or_else(|_| BudgetCap {
            capped_at: crate::now(),
            turn: n.to_owned(),
            breach: BudgetBreach {
                dimensions: vec![BudgetDimension::JobCost],
                summary: "budget cap exceeded".into(),
            },
            usage: state::UsageSummary::from(&snap),
            ceilings: state::CeilingsSnapshot::from(&cfg.budgets),
            preserved: state::capture_preserved_context(job, n),
        });
        kick_reporting(cfg, job);
        return Err(Box::new(cap));
    }
    Ok(cfg.budgets.remaining_micros(
        snap.last_turn_cost.effective_usd(),
        snap.lifetime_cost.effective_usd(),
    ))
}

/// Post-run evaluation after an engine invocation exits: records any newly
/// crossed half-ceiling warning and persists a durable cap if any ceiling was
/// crossed (or if Claude's native `--max-budget-usd` fired for our budget).
pub fn evaluate_after_run(
    cfg: &Config,
    job: &Job,
    n: &str,
    native_budget_refused: bool,
) -> Option<BudgetCap> {
    let snap = snapshot_job(job);
    if let Ok(true) = record_warning_if_needed(job, n, &snap) {
        kick_reporting(cfg, job);
    }
    let breach = evaluate_breach(&snap, &cfg.budgets).or_else(|| {
        native_budget_refused.then(|| BudgetBreach {
            dimensions: vec![BudgetDimension::TurnCost],
            summary: format!(
                "engine native budget cap reached (turn ceiling ${:.2}, job ceiling ${:.2})",
                cfg.budgets.turn_cost_usd, cfg.budgets.job_cost_usd
            ),
        })
    });
    if let Some(breach) = breach
        && let Ok(cap) = record_cap(job, n, &snap, breach)
    {
        kick_reporting(cfg, job);
        return Some(cap);
    }
    load_cap(job)
}

/// Finalize a capped turn after its stream and normalized usage are written:
/// refresh the durable cap record with the final snapshot, clear active waits
/// now that they are preserved in `budget-cap`, record the turn outcome, and
/// kick notification delivery.
pub fn finalize_capped_turn(cfg: &Config, job: &Job, n: &str, outcome: &dyn Fn(&str)) -> bool {
    let Some(cap) = load_cap(job) else {
        return false;
    };
    let snap = snapshot_job(job);
    let cap = record_cap(job, n, &snap, cap.breach.clone()).unwrap_or(cap);
    clear_active_waits_after_cap(job);
    outcome(&format!("budget cap exceeded: {}", cap.breach.summary));
    kick_reporting(cfg, job);
    true
}

/// Write normalized per-run usage/cost metadata (`<N>.usage.json`) for turn `n`.
pub fn record_turn_usage(
    job: &Job,
    n: &str,
    choice: &crate::engine::Choice,
    fallback_started: i64,
) {
    let Ok(turn_num) = n.parse::<u64>() else {
        return;
    };
    let stream = job.turn_file(n, TurnFile::Jsonl);
    if std::fs::metadata(&stream).map_or(true, |m| m.len() == 0) {
        return;
    }
    match burrow_probe::usage_record::TurnUsage::from_job_turn(
        &job.dir,
        job.id,
        turn_num,
        &choice.engine,
        choice.model.clone(),
        fallback_started,
    ) {
        Ok(record) if !record.runs.is_empty() => {
            if let Ok(json) = serde_json::to_string(&record) {
                let _ = crate::state_reads::write(
                    job.turn_file(n, TurnFile::Usage),
                    format!("{json}\n"),
                );
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("proj: couldn't record turn {n} normalized usage: {e}"),
    }
}

/// Live incremental budget monitor driven by `turn/watch.rs` on every poll tick
/// while an engine subprocess is executing.
pub struct LiveMonitor<'a> {
    cfg: &'a Config,
    job: &'a Job<'a>,
    n: &'a str,
    stream: PathBuf,
    from: u64,
    reader: Option<BufReader<File>>,
    partial: Vec<u8>,
    tracker: LiveJobTracker,
    warned: bool,
    pub capped: bool,
}

impl<'a> LiveMonitor<'a> {
    pub fn new(
        cfg: &'a Config,
        job: &'a Job<'a>,
        n: &'a str,
        from: u64,
        engine: &str,
        model: Option<String>,
    ) -> Self {
        let turn_num = n.parse::<u64>().unwrap_or(1);
        let tracker =
            LiveJobTracker::open_prefix(job, turn_num, Some(from), engine, model, &cfg.budgets);
        let stream = job.turn_file(n, TurnFile::Jsonl);
        let reader = open_at(&stream, from);
        let warned = load_warning(job).is_some();
        Self {
            cfg,
            job,
            n,
            stream,
            from,
            reader,
            partial: Vec::new(),
            tracker,
            warned,
            capped: false,
        }
    }

    /// Consume any complete newly appended JSONL lines, emit half-budget
    /// warnings immediately, and return `true` the instant a budget ceiling is
    /// crossed (after persisting durable cap state BEFORE the caller stops the
    /// process).
    pub fn poll(&mut self) -> bool {
        if self.capped {
            return true;
        }
        if self.reader.is_none() {
            self.reader = open_at(&self.stream, self.from);
        }
        let mut saw_any = false;
        while let Some(reader) = &mut self.reader {
            let Ok(count) = reader.read_until(b'\n', &mut self.partial) else {
                break;
            };
            if self.partial.is_empty() || !self.partial.ends_with(b"\n") {
                break;
            }
            let whole = std::mem::take(&mut self.partial);
            let line = String::from_utf8_lossy(&whole);
            self.tracker.feed_line(&line);
            saw_any = true;
            self.partial = whole;
            self.partial.clear();
            if count == 0 {
                break;
            }
        }
        if !saw_any {
            return false;
        }
        let snap = self.tracker.snapshot();
        if !self.warned && record_warning_if_needed(self.job, self.n, &snap).unwrap_or(false) {
            self.warned = true;
            kick_reporting(self.cfg, self.job);
        }
        if let Some(breach) = evaluate_breach(&snap, &self.cfg.budgets) {
            let _ = record_cap(self.job, self.n, &snap, breach);
            self.capped = true;
            return true;
        }
        false
    }
}

fn open_at(stream: &Path, from: u64) -> Option<BufReader<File>> {
    let mut file = crate::state_reads::open(stream).ok()?;
    file.seek(SeekFrom::Start(from)).ok()?;
    Some(BufReader::new(file))
}

#[cfg(test)]
mod tests;
