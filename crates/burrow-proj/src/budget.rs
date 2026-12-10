//! Per-turn and lifetime job USD cost ceilings enforced live for every job,
//! sharing accounting with `proj probe usage` and backed by durable host-owned
//! cap and notification state. Session context occupancy is reported, never
//! capped.

pub mod accounting;
pub mod config;
pub mod probe;
pub mod report;
pub mod state;

pub use accounting::{CostBreakdown, JobSnapshot, LiveJobTracker, TurnSnapshot, snapshot_job};
pub use config::{
    Budgets, DEFAULT_JOB_COST_USD, DEFAULT_TURN_COST_USD, TokenPricing, UnavailableTelemetry,
};
pub use state::{
    BudgetBreach, BudgetCap, BudgetDimension, BudgetWarning, DeliveryState, PreservedContext,
    cap_checked, clear_prior_awaits, evaluate_breach, half_crossed_dimensions, is_capped, load_cap,
    load_delivery, load_warning, record_cap, record_warning_if_needed, save_delivery,
    snapshot_prior_awaits,
};
pub(crate) use state::{cap_record_checked, has_cap_record, stopped_by_cap};

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::job::Job;
use crate::record::{JobFile, Marker, TurnFile};

/// Admission gate called at every turn-start and resume boundary.
/// Refuses capped jobs (and fails closed if cap state cannot be read or if
/// recorded usage/outcomes already breached a ceiling).
pub fn admit(job: &Job) -> Result<(), String> {
    match cap_checked(job)? {
        Some(cap) => Err(format!(
            "proj: {} hit its budget cap ({}); automatic recovery and replies are blocked — split the task into smaller children instead",
            job.id, cap.breach.summary
        )),
        None => {
            if state::outcome_says_budget_capped(job) {
                return Err(format!(
                    "proj: {} hit its budget cap; automatic recovery and replies are blocked — split the task into smaller children instead",
                    job.id
                ));
            }
            let snap = snapshot_job(job);
            if let Some(breach) = evaluate_breach(&snap, &job.cfg.budgets) {
                return Err(format!(
                    "proj: {} hit its budget cap ({}); automatic recovery and replies are blocked — split the task into smaller children instead",
                    job.id, breach.summary
                ));
            }
            Ok(())
        }
    }
}

/// In-memory record of a triggered budget stop, retaining the built [`BudgetCap`]
/// and any persistence error so finalization can retry persisting `budget-cap`
/// and fail closed without ever falling through to an ordinary retryable failure.
#[derive(Clone, Debug)]
pub struct CapTrigger {
    pub cap: Box<BudgetCap>,
    pub persist_error: Option<String>,
}

/// Clear active watch/await markers AFTER a durable cap record has preserved
/// them, so the stall watchdog and `proj _watch` do not treat the stopped
/// capped job as awaiting resumption, while keeping scratch and logs intact.
pub fn clear_active_waits_after_cap(job: &Job) {
    let _ = crate::record::mark(job, Marker::Await).remove();
    let _ = crate::record::mark(job, Marker::AwaitNews).remove();
    for f in [
        JobFile::AwaitNext,
        JobFile::EndNext,
        JobFile::GithubPending,
        JobFile::OpenQuestion,
    ] {
        let _ = crate::state_reads::remove(job.file(f));
    }
    crate::ask::clear(job);
    let _ = crate::ask::clear_declaration(job);
    if let Some(n) = job.turns() {
        let _ = crate::state_reads::remove(job.turn_file(&n, TurnFile::GithubLimit));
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
) -> Result<Option<i64>, CapTrigger> {
    match cap_checked(job) {
        Ok(Some(existing)) => {
            return Err(CapTrigger {
                cap: Box::new(existing),
                persist_error: None,
            });
        }
        Err(err) => {
            let snap = snapshot_job(job);
            let cap = state::build_cap(
                job,
                n,
                &snap,
                BudgetBreach {
                    dimensions: vec![BudgetDimension::JobCost],
                    summary: format!("budget-cap state unreadable ({err})"),
                },
            );
            return Err(CapTrigger {
                cap: Box::new(cap),
                persist_error: Some(err),
            });
        }
        Ok(None) => {}
    }
    let turn_num = n.parse::<u64>().unwrap_or(1);
    let tracker = LiveJobTracker::open(job, turn_num, engine, model, &cfg.budgets);
    let snap = tracker.snapshot();
    if let Ok(true) = record_warning_if_needed(job, n, &snap) {
        kick_reporting(cfg, job);
    }
    if let Some(breach) = evaluate_breach(&snap, &cfg.budgets) {
        let cap = state::build_cap(job, n, &snap, breach);
        let persist_error = state::save_cap(job, &cap).err();
        if let Some(err) = &persist_error {
            eprintln!("proj: failed to persist budget-cap for {}: {err}", job.id);
        } else {
            kick_reporting(cfg, job);
        }
        return Err(CapTrigger {
            cap: Box::new(cap),
            persist_error,
        });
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
) -> Option<CapTrigger> {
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
    if let Some(breach) = breach {
        let cap = state::build_cap(job, n, &snap, breach);
        let persist_error = state::save_cap(job, &cap).err();
        if let Some(err) = &persist_error {
            eprintln!("proj: failed to persist budget-cap for {}: {err}", job.id);
        } else {
            kick_reporting(cfg, job);
        }
        return Some(CapTrigger {
            cap: Box::new(cap),
            persist_error,
        });
    }
    match cap_checked(job) {
        Ok(Some(existing)) => Some(CapTrigger {
            cap: Box::new(existing),
            persist_error: None,
        }),
        Err(err) => {
            let cap = state::build_cap(
                job,
                n,
                &snap,
                BudgetBreach {
                    dimensions: vec![BudgetDimension::JobCost],
                    summary: format!("budget-cap state unreadable ({err})"),
                },
            );
            Some(CapTrigger {
                cap: Box::new(cap),
                persist_error: Some(err),
            })
        }
        Ok(None) => None,
    }
}

/// Finalize a capped turn after its stream and normalized usage are written:
/// retry persisting the durable cap record with the final snapshot, clear
/// active waits, record the budget-cap turn outcome, and kick notification
/// delivery. If persistence still fails, records a non-retryable budget-cap
/// outcome and returns `Err` so the persistence failure is surfaced and the
/// turn never falls through to an ordinary retryable failure.
pub fn finalize_capped_turn(
    cfg: &Config,
    job: &Job,
    n: &str,
    trigger: Option<CapTrigger>,
    outcome: &dyn Fn(&str),
) -> Result<bool, String> {
    let (cap, prior_err) = match trigger {
        Some(t) => (*t.cap, t.persist_error),
        None => match cap_checked(job) {
            Ok(Some(existing)) => (existing, None),
            Ok(None) => return Ok(false),
            Err(err) => {
                clear_active_waits_after_cap(job);
                let msg = format!("budget cap exceeded (budget-cap state unreadable: {err})");
                outcome(&msg);
                return Err(format!("proj: job {}: {msg}", job.id));
            }
        },
    };
    let snap = snapshot_job(job);
    match record_cap(job, n, &snap, cap.breach.clone()) {
        Ok(persisted) => {
            clear_active_waits_after_cap(job);
            outcome(&format!(
                "budget cap exceeded: {}",
                persisted.breach.summary
            ));
            kick_reporting(cfg, job);
            Ok(true)
        }
        Err(err) => {
            clear_active_waits_after_cap(job);
            let detail = match prior_err {
                Some(first) if first != err => format!("{first}; retry failed: {err}"),
                _ => err,
            };
            outcome(&format!(
                "budget cap exceeded (failed to persist budget-cap: {detail}): {}",
                cap.breach.summary
            ));
            Err(format!(
                "proj: job {} hit budget cap ({}) but failed to persist budget-cap: {detail}",
                job.id, cap.breach.summary
            ))
        }
    }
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
    pub triggered: Option<CapTrigger>,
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
            triggered: None,
        }
    }

    pub fn take_trigger(&mut self) -> Option<CapTrigger> {
        self.triggered.take()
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
            let cap = state::build_cap(self.job, self.n, &snap, breach);
            let persist_error = state::save_cap(self.job, &cap).err();
            if let Some(err) = &persist_error {
                eprintln!(
                    "proj: failed to persist budget-cap for {}: {err}",
                    self.job.id
                );
            }
            self.triggered = Some(CapTrigger {
                cap: Box::new(cap),
                persist_error,
            });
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
