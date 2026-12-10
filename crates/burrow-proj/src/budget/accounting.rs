//! Shared incremental and complete usage accounting for `proj` budget
//! enforcement and `proj probe usage` per-job totals.
//!
//! Shares session-cumulative cost deduplication and gap recovery semantics with
//! `burrow-probe` (`usage_record.rs` / `accounting.rs`), while additionally:
//! - Distinguishing single-request session context occupancy from accumulated
//!   input/cache traffic across multi-step turns.
//! - Keeping measured provider money (`measured_usd`) strictly separate from
//!   host-configured estimates (`estimated_usd`) and unavailable telemetry.
//! - Supporting incremental line-by-line decoding during a live run whose
//!   result agrees with complete replay from disk.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use burrow_probe::usage_record::TurnUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod extract;
use extract::{
    explicit_context, extract_model, extract_session_id, extract_step_usage, extract_usage_tokens,
    list_turns, read_jsonl, read_jsonl_prefix, replay_from_normalized, turn_started,
};

use super::config::{Budgets, TokenPricing, UnavailableTelemetry};
use crate::job::Job;
use crate::state_reads::Dir;

const FIELDS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

/// Cross-turn cumulative session meter state (mirrors `burrow-probe`'s
/// `accounting::Session`), plus per-session context occupancy tracking.
#[derive(Clone, Debug, Default)]
pub struct SessionMeter {
    pub cumulative_cost_usd: f64,
    pub gaps: BTreeSet<String>,
    pub latest_context_tokens: u64,
    pub peak_context_tokens: u64,
}

/// Measured vs estimated vs unavailable cost breakdown.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CostBreakdown {
    /// Cost strictly measured and reported by engines (deduplicated across
    /// cumulative session counters).
    pub measured_usd: f64,
    /// Cost estimated from host-configured `budgets.pricing` for runs or
    /// in-flight steps lacking measured cost. Never conflated with measured.
    pub estimated_usd: f64,
    /// Runs that emitted usage/completed without measured cost or a matching
    /// host pricing assumption.
    pub unavailable_runs: usize,
    /// True if any run lacked measured cost (even if estimated).
    pub cost_partial: bool,
    /// True if a cumulative recovery may include unreported earlier runs.
    pub prior_gap: bool,
    /// Unresolved missing-cost run identifiers.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub missing: BTreeSet<String>,
    /// Earlier missing-cost run identifiers recovered by later cumulative reads.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub recovered: BTreeSet<String>,
    /// Exact host pricing assumptions applied to produce `estimated_usd`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pricing_used: BTreeMap<String, TokenPricing>,
}

impl CostBreakdown {
    /// Total cost considered for budget ceiling evaluation: measured money plus
    /// host-configured estimates for unpriced runs.
    pub fn effective_usd(&self) -> f64 {
        self.measured_usd + self.estimated_usd
    }

    pub fn unresolved_missing(&self) -> usize {
        self.missing.difference(&self.recovered).count()
    }

    pub fn recovered_count(&self) -> usize {
        self.recovered.len()
    }

    pub fn unresolved_unavailable(&self) -> usize {
        let recovered_here = self.missing.intersection(&self.recovered).count();
        self.unavailable_runs.saturating_sub(recovered_here)
    }

    /// Human-readable telemetry coverage label distinguishing measured money,
    /// host estimates, and unavailable telemetry.
    pub fn coverage_label(&self) -> &'static str {
        let unavail = self.unresolved_unavailable();
        let unresolved = self.unresolved_missing();
        let has_measured = self.measured_usd > 0.0
            || (unresolved == 0 && unavail == 0 && self.estimated_usd == 0.0);
        let has_estimated = self.estimated_usd > 0.0;
        let has_unavail = unavail > 0;
        match (has_measured, has_estimated, has_unavail) {
            (_, false, false) if unresolved == 0 => "measured",
            (true, true, false) => "measured + estimated (host pricing)",
            (false, true, false) => "estimated (host pricing)",
            (true, true, true) => "measured + estimated + unavailable",
            (true, false, true) => "partial (measured + unavailable)",
            (false, true, true) => "partial (estimated + unavailable)",
            (false, false, true) => "unavailable",
            _ => "partial (cost unavailable)",
        }
    }

    /// Compact inline formatting keeping measured, estimated and unavailable
    /// explicitly distinct.
    pub fn show_inline(&self) -> String {
        let mut parts = vec![format!("measured=${:.4}", self.measured_usd)];
        if self.estimated_usd > 0.0 {
            parts.push(format!("estimated=${:.4}", self.estimated_usd));
        }
        let unavail = self.unresolved_unavailable();
        if unavail > 0 {
            parts.push(format!("unavailable={unavail}run(s)"));
        } else if self.unresolved_missing() > 0 && self.estimated_usd == 0.0 {
            parts.push("partial-cost".into());
        }
        if !self.recovered.is_empty() {
            parts.push(format!("recovered={}", self.recovered.len()));
        }
        parts.join(" ")
    }

    pub fn merge(&mut self, other: &Self) {
        self.measured_usd += other.measured_usd;
        self.estimated_usd += other.estimated_usd;
        self.unavailable_runs += other.unavailable_runs;
        self.cost_partial |= other.cost_partial;
        self.prior_gap |= other.prior_gap;
        self.missing.extend(other.missing.iter().cloned());
        self.recovered.extend(other.recovered.iter().cloned());
        for (k, v) in &other.pricing_used {
            self.pricing_used
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }
}

/// Aggregated usage and cost snapshot for one turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnSnapshot {
    pub turn: u64,
    pub started_at: Option<i64>,
    pub engines: BTreeSet<String>,
    pub models: BTreeSet<String>,
    pub sessions: BTreeSet<String>,
    /// Latest single-request context occupancy observed in this turn.
    pub context_tokens: u64,
    /// Peak single-request context occupancy observed in this turn.
    pub peak_context_tokens: u64,
    /// Accumulated traffic `[input, output, cache_read, cache_write]`.
    pub tokens: [u64; 4],
    pub tokens_partial: bool,
    pub cost: CostBreakdown,
}

impl TurnSnapshot {
    pub fn accumulated_input_traffic(&self) -> u64 {
        self.tokens[0]
            .saturating_add(self.tokens[2])
            .saturating_add(self.tokens[3])
    }
}

/// Complete or live lifetime snapshot for one job across all turns, resumes,
/// retries, and engine switches.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub job_id: String,
    pub turns: Vec<TurnSnapshot>,
    /// Accumulated traffic across all turns `[input, output, cache_read, cache_write]`.
    pub total_tokens: [u64; 4],
    pub tokens_partial: bool,
    /// Latest context occupancy of the job's current/active session.
    pub current_session_context: u64,
    /// Peak single-request context occupancy seen across the job.
    pub peak_session_context: u64,
    /// Cost breakdown of the latest/active turn.
    pub last_turn_cost: CostBreakdown,
    /// Lifetime cost breakdown across all turns (deduplicated across cumulative
    /// session counters).
    pub lifetime_cost: CostBreakdown,
    pub engines: BTreeSet<String>,
    pub models: BTreeSet<String>,
    pub active_session: Option<String>,
    pub active_turn: Option<u64>,
}

impl JobSnapshot {
    pub fn accumulated_input_traffic(&self) -> u64 {
        self.total_tokens[0]
            .saturating_add(self.total_tokens[2])
            .saturating_add(self.total_tokens[3])
    }

    pub fn first_started_at(&self) -> Option<i64> {
        self.turns.iter().filter_map(|t| t.started_at).min()
    }
}

/// Per-invocation accumulator used while streaming records of one turn.
#[derive(Clone, Debug, Default)]
struct ActiveRun {
    active: bool,
    initialized: bool,
    engine: String,
    model: Option<String>,
    messages: BTreeMap<String, [u64; 4]>,
    step_tokens: [u64; 4],
    saw_step_usage: bool,
    latest_context: u64,
    peak_context: u64,
    live_measured_delta: f64,
}

impl ActiveRun {
    fn new(engine: &str, model: Option<String>) -> Self {
        Self {
            engine: engine.to_owned(),
            model,
            ..Self::default()
        }
    }

    fn accumulated_tokens(&self) -> [u64; 4] {
        if !self.messages.is_empty() {
            let mut sum = [0u64; 4];
            for msg in self.messages.values() {
                for (s, v) in sum.iter_mut().zip(msg) {
                    *s = s.saturating_add(*v);
                }
            }
            sum
        } else {
            self.step_tokens
        }
    }

    fn has_any_tokens(&self) -> bool {
        self.accumulated_tokens().iter().any(|&v| v > 0) || self.saw_step_usage
    }
}

/// Incremental streaming decoder for one turn (`N.jsonl`), initialized from the
/// session state of all prior turns `1..N`. Produces identical totals when fed
/// lines incrementally during live execution or replayed completely from disk.
#[derive(Clone, Debug)]
pub struct TurnStreamDecoder {
    identity: String,
    default_engine: String,
    default_model: Option<String>,
    budgets: Budgets,
    sessions: BTreeMap<String, SessionMeter>,
    turn: TurnSnapshot,
    run: ActiveRun,
    session: String,
    any_result: bool,
    missing_seq: usize,
    last_session: Option<String>,
}

impl TurnStreamDecoder {
    pub fn new(
        job_id: &str,
        turn_num: u64,
        started_at: Option<i64>,
        default_engine: &str,
        default_model: Option<String>,
        budgets: Budgets,
        sessions: BTreeMap<String, SessionMeter>,
    ) -> Self {
        let identity = format!("{job_id}/{turn_num}");
        let mut turn = TurnSnapshot {
            turn: turn_num,
            started_at,
            ..TurnSnapshot::default()
        };
        if !default_engine.is_empty() {
            turn.engines.insert(default_engine.to_owned());
        }
        if let Some(m) = &default_model {
            turn.models.insert(m.clone());
        }
        Self {
            session: identity.clone(),
            identity,
            default_engine: default_engine.to_owned(),
            default_model: default_model.clone(),
            budgets,
            sessions,
            turn,
            run: ActiveRun::new(default_engine, default_model),
            any_result: false,
            missing_seq: 0,
            last_session: None,
        }
    }

    /// Feed one parsed JSON record from `N.jsonl`.
    pub fn feed(&mut self, v: &Value) {
        let kind = v["type"].as_str().unwrap_or_default();
        let event = v["event"].as_str().unwrap_or_default();

        // Host run boundary (`burrow.run`) or legacy `system/init`.
        if kind == "burrow.run" || (kind == "system" && v["subtype"] == "init") {
            let boundary =
                kind == "burrow.run" || self.run.initialized || !self.run.messages.is_empty();
            if boundary && self.run.active {
                self.finalize_partial_run();
            }
            if kind == "burrow.run" {
                let engine = v["engine"]
                    .as_str()
                    .filter(|e| !e.is_empty())
                    .unwrap_or(&self.default_engine)
                    .to_owned();
                let model = v["model"]
                    .as_str()
                    .filter(|m| !m.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        (engine == self.default_engine)
                            .then(|| self.default_model.clone())
                            .flatten()
                    });
                self.turn.engines.insert(engine.clone());
                if let Some(m) = &model {
                    self.turn.models.insert(m.clone());
                }
                self.run = ActiveRun::new(&engine, model);
            }
            self.run.active = true;
            if kind == "system" {
                self.run.initialized = true;
                if let Some(m) = v["model"].as_str().filter(|m| !m.is_empty()) {
                    self.turn.models.insert(m.to_owned());
                    if self.run.model.is_none() {
                        self.run.model = Some(m.to_owned());
                    }
                }
            }
        }

        if let Some(id) = extract_session_id(v) {
            self.session = id.clone();
            self.last_session = Some(id.clone());
            self.turn.sessions.insert(id);
        }

        if let Some(m) = extract_model(v) {
            self.turn.models.insert(m.clone());
            if self.run.model.is_none() {
                self.run.model = Some(m);
            }
        }

        // Intermediate per-call usage from Claude `assistant` records.
        if kind == "assistant" {
            self.run.active = true;
            if let Some(id) = v["message"]["id"].as_str() {
                let usage = &v["message"]["usage"];
                let new_tokens = FIELDS.map(|k| usage[k].as_u64().unwrap_or(0));
                let entry = self.run.messages.entry(id.to_owned()).or_insert([0; 4]);
                for (old, new) in entry.iter_mut().zip(new_tokens) {
                    *old = (*old).max(new);
                }
                let ctx = explicit_context(usage)
                    .unwrap_or_else(|| entry[0].saturating_add(entry[2]).saturating_add(entry[3]));
                self.observe_context(ctx);
            } else if let Some((tokens, ctx, cost)) = extract_step_usage(v) {
                self.record_step_usage(tokens, ctx, cost);
            }
            if let Some(cost) = v["total_cost_usd"]
                .as_f64()
                .or_else(|| v["cost_usd"].as_f64())
                .filter(|c| c.is_finite() && *c >= 0.0)
            {
                self.record_live_measured_cost(cost, v.get("total_cost_usd").is_some());
            }
            return;
        }

        // Antigravity or generic plugin intermediate step usage events.
        if matches!(event, "step_update" | "usage" | "assistant")
            || matches!(kind, "step_update" | "usage")
        {
            self.run.active = true;
            if let Some((tokens, ctx, cost)) = extract_step_usage(v) {
                self.record_step_usage(tokens, ctx, cost);
            }
            return;
        }

        // Terminal run usage (`result` or `burrow.usage`).
        if kind == "result" || kind == "burrow.usage" {
            self.any_result = true;
            self.record_result(v);
            let engine = self.run.engine.clone();
            let model = self.run.model.clone();
            self.run = ActiveRun::new(&engine, model);
        }
    }

    fn observe_context(&mut self, ctx: u64) {
        if ctx == 0 {
            return;
        }
        self.run.latest_context = ctx;
        self.run.peak_context = self.run.peak_context.max(ctx);
        self.turn.context_tokens = ctx;
        self.turn.peak_context_tokens = self.turn.peak_context_tokens.max(ctx);
        let meter = self.sessions.entry(self.session.clone()).or_default();
        meter.latest_context_tokens = ctx;
        meter.peak_context_tokens = meter.peak_context_tokens.max(ctx);
    }

    fn record_step_usage(&mut self, tokens: [u64; 4], ctx: Option<u64>, cost: Option<(f64, bool)>) {
        self.run.saw_step_usage = true;
        for (sum, val) in self.run.step_tokens.iter_mut().zip(tokens) {
            *sum = sum.saturating_add(val);
        }
        let step_ctx = ctx.unwrap_or_else(|| {
            tokens[0]
                .saturating_add(tokens[2])
                .saturating_add(tokens[3])
        });
        self.observe_context(step_ctx);
        if let Some((usd, is_cumulative)) = cost {
            self.record_live_measured_cost(usd, is_cumulative);
        }
    }

    fn record_live_measured_cost(&mut self, usd: f64, is_cumulative: bool) {
        if !usd.is_finite() || usd < 0.0 {
            return;
        }
        if is_cumulative {
            let prev = self
                .sessions
                .get(&self.session)
                .map_or(0.0, |s| s.cumulative_cost_usd);
            if usd >= prev {
                self.run.live_measured_delta = self.run.live_measured_delta.max(usd - prev);
            }
        } else {
            self.run.live_measured_delta += usd;
        }
    }

    fn record_result(&mut self, v: &Value) {
        let usage_obj = &v["usage"];
        let tokens = extract_usage_tokens(usage_obj);
        let cost = v["total_cost_usd"]
            .as_f64()
            .or_else(|| v["cost_usd"].as_f64())
            .filter(|c| c.is_finite() && *c >= 0.0);
        let execution_crash = v["subtype"] == "error_during_execution";

        // Context occupancy: prefer explicit `context_tokens`, else already-observed
        // per-message context from `assistant` records, else single-step result input+cache.
        if let Some(ctx) = explicit_context(usage_obj).or_else(|| explicit_context(v)) {
            self.observe_context(ctx);
        } else if self.run.peak_context == 0
            && usage_obj.is_object()
            && !(execution_crash && tokens == [0; 4])
        {
            let num_turns = v["num_turns"].as_u64().unwrap_or(1);
            if num_turns <= 1 {
                let single_ctx = tokens[0]
                    .saturating_add(tokens[2])
                    .saturating_add(tokens[3]);
                self.observe_context(single_ctx);
            }
        }

        let final_tokens = if usage_obj.is_object() && !(execution_crash && tokens == [0; 4]) {
            for (sum, val) in self.turn.tokens.iter_mut().zip(tokens) {
                *sum = sum.saturating_add(val);
            }
            tokens
        } else {
            self.flush_partial_tokens()
        };

        let previous = self.sessions.entry(self.session.clone()).or_default();
        if let Some(total) = cost
            && total >= previous.cumulative_cost_usd
            && !(execution_crash && total == 0.0)
        {
            let delta = (total - previous.cumulative_cost_usd).max(0.0);
            let had_gap = !previous.gaps.is_empty();
            self.turn.cost.prior_gap |= had_gap;
            let gaps = std::mem::take(&mut previous.gaps);
            previous.cumulative_cost_usd = total;
            self.turn.cost.measured_usd += delta;
            self.turn.cost.recovered.extend(gaps);
        } else {
            // Missing, zeroed crash, or regressed cumulative counter: never erase
            // the last trustworthy cumulative total. Apply host-configured pricing
            // estimate when policy allows, keeping it distinct from measured money.
            self.turn.cost.cost_partial = true;
            let gap_id = format!("{}:{}", self.identity, self.missing_seq);
            self.missing_seq += 1;
            self.turn.cost.missing.insert(gap_id.clone());
            previous.gaps.insert(gap_id);
            self.apply_unpriced_tokens(final_tokens);
        }
    }

    fn flush_partial_tokens(&mut self) -> [u64; 4] {
        self.turn.tokens_partial = true;
        let mut added = [0u64; 4];
        if !self.run.messages.is_empty() {
            for mut tokens in std::mem::take(&mut self.run.messages).into_values() {
                // Assistant output usage is a placeholder until the result arrives.
                tokens[1] = 0;
                for (sum, val) in added.iter_mut().zip(tokens) {
                    *sum = sum.saturating_add(val);
                }
            }
        } else {
            added = self.run.step_tokens;
        }
        for (sum, val) in self.turn.tokens.iter_mut().zip(added) {
            *sum = sum.saturating_add(val);
        }
        added
    }

    fn finalize_partial_run(&mut self) {
        self.turn.cost.cost_partial = true;
        let gap_id = format!("{}:{}", self.identity, self.missing_seq);
        self.missing_seq += 1;
        self.turn.cost.missing.insert(gap_id.clone());
        self.sessions
            .entry(self.session.clone())
            .or_default()
            .gaps
            .insert(gap_id);
        let tokens = self.flush_partial_tokens();
        if self.run.live_measured_delta > 0.0 {
            self.turn.cost.measured_usd += self.run.live_measured_delta;
        } else {
            self.apply_unpriced_tokens(tokens);
        }
        let engine = self.run.engine.clone();
        let model = self.run.model.clone();
        self.run = ActiveRun::new(&engine, model);
    }

    fn apply_unpriced_tokens(&mut self, tokens: [u64; 4]) {
        let any_tokens = tokens.iter().any(|&t| t > 0);
        if self.budgets.unavailable_telemetry != UnavailableTelemetry::TokenOnly
            && any_tokens
            && let Some((key, rate)) = self
                .budgets
                .pricing_for(&self.run.engine, self.run.model.as_deref())
        {
            self.turn.cost.estimated_usd += rate.estimate_usd(tokens);
            self.turn
                .cost
                .pricing_used
                .entry(key)
                .or_insert_with(|| rate.clone());
            return;
        }
        if any_tokens || self.run.active {
            self.turn.cost.unavailable_runs += 1;
        }
    }

    /// Snapshot current turn state WITHOUT mutating the decoder (for live
    /// mid-run checks while the engine subprocess is still streaming).
    pub fn live_snapshot(&self) -> (TurnSnapshot, BTreeMap<String, SessionMeter>, Option<String>) {
        let mut snap = self.turn.clone();
        let mut sessions = self.sessions.clone();
        if self.run.active {
            let live_tokens = self.run.accumulated_tokens();
            let mut partial = live_tokens;
            if !self.run.messages.is_empty() {
                // Output tokens on assistant messages are placeholders until result.
                partial[1] = 0;
            }
            for (sum, val) in snap.tokens.iter_mut().zip(partial) {
                *sum = sum.saturating_add(val);
            }
            if live_tokens.iter().any(|&v| v > 0) {
                snap.tokens_partial = true;
            }
            if self.run.live_measured_delta > 0.0 {
                snap.cost.measured_usd += self.run.live_measured_delta;
            } else if self.run.has_any_tokens() {
                snap.cost.cost_partial = true;
                if self.budgets.unavailable_telemetry != UnavailableTelemetry::TokenOnly
                    && let Some((key, rate)) = self
                        .budgets
                        .pricing_for(&self.run.engine, self.run.model.as_deref())
                {
                    snap.cost.estimated_usd += rate.estimate_usd(live_tokens);
                    snap.cost
                        .pricing_used
                        .entry(key)
                        .or_insert_with(|| rate.clone());
                } else {
                    snap.cost.unavailable_runs += 1;
                }
            }
            let meter = sessions.entry(self.session.clone()).or_default();
            if self.run.latest_context > 0 {
                meter.latest_context_tokens = self.run.latest_context;
                meter.peak_context_tokens = meter.peak_context_tokens.max(self.run.peak_context);
            }
        }
        (snap, sessions, self.last_session.clone())
    }

    /// Finish decoding a completed turn stream and return the turn snapshot plus
    /// updated cross-turn session meters.
    pub fn finish(mut self) -> (TurnSnapshot, BTreeMap<String, SessionMeter>, Option<String>) {
        if self.run.active || !self.any_result {
            self.finalize_partial_run();
        }
        (self.turn, self.sessions, self.last_session)
    }
}

/// Live incremental tracker for a running turn `turn_num` of a job, initialized
/// with the exact prior turns' totals and session state.
#[derive(Clone, Debug)]
pub struct LiveJobTracker {
    job_id: String,
    prior_turns: Vec<TurnSnapshot>,
    prior_tokens: [u64; 4],
    prior_tokens_partial: bool,
    prior_cost: CostBreakdown,
    prior_peak_context: u64,
    prior_engines: BTreeSet<String>,
    prior_models: BTreeSet<String>,
    prior_session: Option<String>,
    decoder: TurnStreamDecoder,
}

impl LiveJobTracker {
    /// Initialize from all prior turns `1..turn_num` in `job.dir`, plus any
    /// complete lines in `turn_num.jsonl` strictly before `byte_limit` (or all
    /// lines when `byte_limit` is `None`).
    pub fn open_prefix(
        job: &Job,
        turn_num: u64,
        byte_limit: Option<u64>,
        engine: &str,
        model: Option<String>,
        budgets: &Budgets,
    ) -> Self {
        let (prior_snap, sessions) = replay_turns_before(&job.dir, job.id, turn_num, budgets);
        let started_at = Dir::open(&job.dir)
            .ok()
            .and_then(|d| turn_started(&d, turn_num));
        let mut decoder = TurnStreamDecoder::new(
            job.id,
            turn_num,
            started_at,
            engine,
            model,
            budgets.clone(),
            sessions,
        );
        if let Ok(dir) = Dir::open(&job.dir) {
            for rec in read_jsonl_prefix(&dir, turn_num, byte_limit) {
                decoder.feed(&rec);
            }
        }
        Self {
            job_id: job.id.to_owned(),
            prior_turns: prior_snap.turns,
            prior_tokens: prior_snap.total_tokens,
            prior_tokens_partial: prior_snap.tokens_partial,
            prior_cost: prior_snap.lifetime_cost,
            prior_peak_context: prior_snap.peak_session_context,
            prior_engines: prior_snap.engines,
            prior_models: prior_snap.models,
            prior_session: prior_snap.active_session,
            decoder,
        }
    }

    /// Initialize from all prior turns `1..turn_num` in `job.dir`, plus any
    /// lines already present in `turn_num.jsonl`.
    pub fn open(
        job: &Job,
        turn_num: u64,
        engine: &str,
        model: Option<String>,
        budgets: &Budgets,
    ) -> Self {
        Self::open_prefix(job, turn_num, None, engine, model, budgets)
    }

    /// Feed one newly streamed JSONL line from the active turn.
    pub fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.starts_with('{')
            && let Ok(v) = serde_json::from_str::<Value>(trimmed)
        {
            self.decoder.feed(&v);
        }
    }

    /// Produce the current live [`JobSnapshot`] without finalizing the active run.
    pub fn snapshot(&self) -> JobSnapshot {
        let (active_turn, sessions, active_session) = self.decoder.live_snapshot();
        assemble_job_snapshot(
            &self.job_id,
            &self.prior_turns,
            self.prior_tokens,
            self.prior_tokens_partial,
            &self.prior_cost,
            self.prior_peak_context,
            &self.prior_engines,
            &self.prior_models,
            self.prior_session.as_deref(),
            active_turn,
            &sessions,
            active_session,
        )
    }
}

/// Complete replay of every turn in `job_dir` (for post-turn accounting and
/// `proj probe usage`), guaranteed to agree with [`LiveJobTracker`].
pub fn snapshot_job_dir(job_dir: &Path, job_id: &str, budgets: &Budgets) -> JobSnapshot {
    let Ok(dir) = Dir::open(job_dir) else {
        return JobSnapshot {
            job_id: job_id.to_owned(),
            ..JobSnapshot::default()
        };
    };
    let turns = list_turns(&dir);
    let mut sessions: BTreeMap<String, SessionMeter> = BTreeMap::new();
    let mut snap = JobSnapshot {
        job_id: job_id.to_owned(),
        ..JobSnapshot::default()
    };
    let mut last_session: Option<String> = None;

    for n in turns {
        let (turn_snap, turn_session) = replay_one_turn(&dir, job_id, n, budgets, &mut sessions);
        if let Some(s) = turn_session {
            last_session = Some(s);
        }
        snap.engines.extend(turn_snap.engines.iter().cloned());
        snap.models.extend(turn_snap.models.iter().cloned());
        for (sum, val) in snap.total_tokens.iter_mut().zip(turn_snap.tokens) {
            *sum = sum.saturating_add(val);
        }
        snap.tokens_partial |= turn_snap.tokens_partial;
        snap.peak_session_context = snap.peak_session_context.max(turn_snap.peak_context_tokens);
        snap.lifetime_cost.merge(&turn_snap.cost);
        snap.last_turn_cost = turn_snap.cost.clone();
        snap.active_turn = Some(n);
        snap.turns.push(turn_snap);
    }

    snap.active_session = last_session.clone();
    snap.current_session_context = last_session
        .as_deref()
        .and_then(|s| sessions.get(s))
        .map(|m| m.latest_context_tokens)
        .or_else(|| snap.turns.last().map(|t| t.context_tokens))
        .unwrap_or(0);
    snap
}

/// Complete replay for a [`Job`].
pub fn snapshot_job(job: &Job) -> JobSnapshot {
    snapshot_job_dir(&job.dir, job.id, &job.cfg.budgets)
}

#[allow(clippy::too_many_arguments)]
fn assemble_job_snapshot(
    job_id: &str,
    prior_turns: &[TurnSnapshot],
    prior_tokens: [u64; 4],
    prior_tokens_partial: bool,
    prior_cost: &CostBreakdown,
    prior_peak_context: u64,
    prior_engines: &BTreeSet<String>,
    prior_models: &BTreeSet<String>,
    prior_session: Option<&str>,
    active_turn: TurnSnapshot,
    sessions: &BTreeMap<String, SessionMeter>,
    active_session: Option<String>,
) -> JobSnapshot {
    let mut total_tokens = prior_tokens;
    for (sum, val) in total_tokens.iter_mut().zip(active_turn.tokens) {
        *sum = sum.saturating_add(val);
    }
    let mut lifetime_cost = prior_cost.clone();
    lifetime_cost.merge(&active_turn.cost);
    let mut engines = prior_engines.clone();
    engines.extend(active_turn.engines.iter().cloned());
    let mut models = prior_models.clone();
    models.extend(active_turn.models.iter().cloned());
    let effective_session = active_session.or_else(|| prior_session.map(str::to_owned));
    let current_session_context = if active_turn.context_tokens > 0 {
        active_turn.context_tokens
    } else {
        effective_session
            .as_deref()
            .and_then(|s| sessions.get(s))
            .map_or(0, |m| m.latest_context_tokens)
    };
    let peak_session_context = prior_peak_context.max(active_turn.peak_context_tokens);
    let active_tokens_partial = active_turn.tokens_partial;
    let last_turn_cost = active_turn.cost.clone();
    let active_turn_num = Some(active_turn.turn);
    let mut turns = prior_turns.to_vec();
    turns.push(active_turn);
    JobSnapshot {
        job_id: job_id.to_owned(),
        turns,
        total_tokens,
        tokens_partial: prior_tokens_partial || active_tokens_partial,
        current_session_context,
        peak_session_context,
        last_turn_cost,
        lifetime_cost,
        engines,
        models,
        active_session: effective_session,
        active_turn: active_turn_num,
    }
}

fn replay_turns_before(
    job_dir: &Path,
    job_id: &str,
    before_turn: u64,
    budgets: &Budgets,
) -> (JobSnapshot, BTreeMap<String, SessionMeter>) {
    let mut sessions = BTreeMap::new();
    let mut snap = JobSnapshot {
        job_id: job_id.to_owned(),
        ..JobSnapshot::default()
    };
    let Ok(dir) = Dir::open(job_dir) else {
        return (snap, sessions);
    };
    let mut last_session = None;
    for n in list_turns(&dir).into_iter().filter(|&m| m < before_turn) {
        let (turn_snap, turn_session) = replay_one_turn(&dir, job_id, n, budgets, &mut sessions);
        if let Some(s) = turn_session {
            last_session = Some(s);
        }
        snap.engines.extend(turn_snap.engines.iter().cloned());
        snap.models.extend(turn_snap.models.iter().cloned());
        for (sum, val) in snap.total_tokens.iter_mut().zip(turn_snap.tokens) {
            *sum = sum.saturating_add(val);
        }
        snap.tokens_partial |= turn_snap.tokens_partial;
        snap.peak_session_context = snap.peak_session_context.max(turn_snap.peak_context_tokens);
        snap.lifetime_cost.merge(&turn_snap.cost);
        snap.last_turn_cost = turn_snap.cost.clone();
        snap.active_turn = Some(n);
        snap.turns.push(turn_snap);
    }
    snap.active_session = last_session.clone();
    snap.current_session_context = last_session
        .as_deref()
        .and_then(|s| sessions.get(s))
        .map_or(0, |m| m.latest_context_tokens);
    (snap, sessions)
}

fn replay_one_turn(
    dir: &Dir,
    job_id: &str,
    n: u64,
    budgets: &Budgets,
    sessions: &mut BTreeMap<String, SessionMeter>,
) -> (TurnSnapshot, Option<String>) {
    let started_at = turn_started(dir, n);
    let normalized = TurnUsage::load(dir, n).ok().flatten();
    let engine = dir
        .text(&format!("{n}.engine"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| normalized.as_ref().map(|u| u.engine.clone()))
        .unwrap_or_else(|| "claude".to_owned());
    let model = dir
        .text(&format!("{n}.model"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| normalized.as_ref().and_then(|u| u.model.clone()));

    let jsonl = read_jsonl(dir, n);
    if let Some(usage) = normalized
        && !usage.runs.is_empty()
    {
        return replay_from_normalized(job_id, n, started_at, &usage, &jsonl, budgets, sessions);
    }

    let mut decoder = TurnStreamDecoder::new(
        job_id,
        n,
        started_at,
        &engine,
        model,
        budgets.clone(),
        std::mem::take(sessions),
    );
    for rec in &jsonl {
        decoder.feed(rec);
    }
    let (snap, updated, last_session) = decoder.finish();
    *sessions = updated;
    (snap, last_session)
}
