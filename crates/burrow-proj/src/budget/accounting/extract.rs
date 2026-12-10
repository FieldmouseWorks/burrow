//! Normalized turn replay and JSONL field extraction helpers for budget
//! accounting.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use burrow_probe::usage_record::{SUFFIX as USAGE_SUFFIX, TurnUsage};
use serde_json::Value;

use super::{FIELDS, SessionMeter, TurnSnapshot};
use crate::budget::config::{Budgets, UnavailableTelemetry};
use crate::state_reads::Dir;

pub(super) type StepUsage = ([u64; 4], Option<u64>, Option<(f64, bool)>);

/// Replay a completed turn from its normalized `<N>.usage.json` (shared with
/// `burrow-probe`), using `<N>.jsonl` solely to extract per-call context
/// occupancy (which `TurnUsage` v1 does not store).
pub(super) fn replay_from_normalized(
    job_id: &str,
    n: u64,
    started_at: Option<i64>,
    usage: &TurnUsage,
    jsonl: &[Value],
    budgets: &Budgets,
    sessions: &mut BTreeMap<String, SessionMeter>,
) -> (TurnSnapshot, Option<String>) {
    let fallback = format!("{job_id}/{n}");
    let mut turn = TurnSnapshot {
        turn: n,
        started_at,
        ..TurnSnapshot::default()
    };
    turn.engines.insert(usage.engine.clone());
    if let Some(m) = &usage.model {
        turn.models.insert(m.clone());
    }
    let mut last_session = None;
    let recovered_in_turn: std::collections::BTreeSet<&str> = usage
        .runs
        .iter()
        .flat_map(|r| r.recovered.iter().map(String::as_str))
        .collect();

    for (idx, run) in usage.runs.iter().enumerate() {
        if let Some(s) = record_normalized_run(
            &mut turn,
            &fallback,
            idx,
            run,
            &recovered_in_turn,
            budgets,
            sessions,
        ) {
            last_session = Some(s);
        }
    }

    // Extract single-request context occupancy from the turn's JSONL stream so
    // session context occupancy stays distinct from accumulated input traffic.
    let (latest_ctx, peak_ctx, stream_session) = extract_context_from_jsonl(jsonl);
    if latest_ctx > 0 {
        turn.context_tokens = latest_ctx;
        turn.peak_context_tokens = peak_ctx;
        let session_key = last_session
            .as_deref()
            .or(stream_session.as_deref())
            .unwrap_or(&fallback);
        let entry = sessions.entry(session_key.to_owned()).or_default();
        entry.latest_context_tokens = latest_ctx;
        entry.peak_context_tokens = entry.peak_context_tokens.max(peak_ctx);
    }
    if last_session.is_none() {
        last_session = stream_session;
    }
    (turn, last_session)
}

fn record_normalized_run(
    turn: &mut TurnSnapshot,
    fallback: &str,
    idx: usize,
    run: &burrow_probe::usage_record::RunUsage,
    recovered_in_turn: &std::collections::BTreeSet<&str>,
    budgets: &Budgets,
    sessions: &mut BTreeMap<String, SessionMeter>,
) -> Option<String> {
    turn.engines.insert(run.engine.clone());
    if let Some(m) = &run.model {
        turn.models.insert(m.clone());
    }
    let session = run.session.clone();
    if let Some(s) = &session {
        turn.sessions.insert(s.clone());
    }
    let tokens = [
        run.input_tokens,
        run.output_tokens,
        run.cache_read_tokens,
        run.cache_write_tokens,
    ];
    for (sum, val) in turn.tokens.iter_mut().zip(tokens) {
        *sum = sum.saturating_add(val);
    }
    turn.tokens_partial |= run.tokens_partial;
    let cost_missing = run.cost_partial || run.cost_usd.is_none();
    turn.cost.cost_partial |= cost_missing;
    turn.cost.prior_gap |= run.prior_gap;

    if let Some(usd) = run.cost_usd {
        turn.cost.measured_usd += usd;
    }
    if cost_missing {
        let mut missing_ids = run.missing.clone();
        if missing_ids.is_empty() {
            missing_ids.push(format!("{fallback}:{idx}"));
        }
        turn.cost.missing.extend(missing_ids.iter().cloned());
        let recovered_later = !missing_ids.is_empty()
            && missing_ids
                .iter()
                .all(|id| recovered_in_turn.contains(id.as_str()));
        if run.cost_usd.is_none() && !recovered_later {
            let any_tokens = tokens.iter().any(|&t| t > 0);
            if budgets.unavailable_telemetry != UnavailableTelemetry::TokenOnly
                && any_tokens
                && let Some((key, rate)) = budgets.pricing_for(&run.engine, run.model.as_deref())
            {
                turn.cost.estimated_usd += rate.estimate_usd(tokens);
                turn.cost
                    .pricing_used
                    .entry(key)
                    .or_insert_with(|| rate.clone());
            } else {
                turn.cost.unavailable_runs += 1;
            }
        }
        if let Some(key) = run
            .session
            .as_deref()
            .or_else(|| run.cumulative_cost_usd.map(|_| fallback))
        {
            let entry = sessions.entry(key.to_owned()).or_default();
            for id in &missing_ids {
                entry.gaps.insert(id.clone());
            }
        }
    }
    turn.cost.recovered.extend(run.recovered.iter().cloned());
    if let Some(key) = run
        .session
        .as_deref()
        .or_else(|| run.cumulative_cost_usd.map(|_| fallback))
    {
        let entry = sessions.entry(key.to_owned()).or_default();
        if let Some(cum) = run.cumulative_cost_usd {
            entry.cumulative_cost_usd = entry.cumulative_cost_usd.max(cum);
        }
        for id in &run.recovered {
            entry.gaps.remove(id);
        }
    }
    session
}

fn extract_context_from_jsonl(jsonl: &[Value]) -> (u64, u64, Option<String>) {
    let mut messages: BTreeMap<String, [u64; 4]> = BTreeMap::new();
    let mut latest = 0u64;
    let mut peak = 0u64;
    let mut session = None;
    for v in jsonl {
        if let Some(s) = extract_session_id(v) {
            session = Some(s);
        }
        let kind = v["type"].as_str().unwrap_or_default();
        let event = v["event"].as_str().unwrap_or_default();
        if kind == "assistant"
            && let Some(id) = v["message"]["id"].as_str()
        {
            let usage = &v["message"]["usage"];
            let entry = messages.entry(id.to_owned()).or_insert([0; 4]);
            for (old, new) in entry
                .iter_mut()
                .zip(FIELDS.map(|k| usage[k].as_u64().unwrap_or(0)))
            {
                *old = (*old).max(new);
            }
            let ctx = explicit_context(usage)
                .unwrap_or_else(|| entry[0].saturating_add(entry[2]).saturating_add(entry[3]));
            if ctx > 0 {
                latest = ctx;
                peak = peak.max(ctx);
            }
        } else if (matches!(event, "step_update" | "usage" | "assistant")
            || matches!(kind, "step_update" | "usage" | "assistant"))
            && let Some((tokens, ctx, _)) = extract_step_usage(v)
        {
            let c = ctx.unwrap_or_else(|| {
                tokens[0]
                    .saturating_add(tokens[2])
                    .saturating_add(tokens[3])
            });
            if c > 0 {
                latest = c;
                peak = peak.max(c);
            }
        } else if kind == "result" || kind == "burrow.usage" {
            let usage = &v["usage"];
            if let Some(ctx) = explicit_context(usage).or_else(|| explicit_context(v)) {
                latest = ctx;
                peak = peak.max(ctx);
            } else if peak == 0 && usage.is_object() && v["num_turns"].as_u64().unwrap_or(1) <= 1 {
                let t = extract_usage_tokens(usage);
                let c = t[0].saturating_add(t[2]).saturating_add(t[3]);
                if c > 0 {
                    latest = c;
                    peak = peak.max(c);
                }
            }
        }
    }
    (latest, peak, session)
}

pub(super) fn list_turns(dir: &Dir) -> Vec<u64> {
    let mut turns: Vec<u64> = dir
        .names()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| {
            let s = name.to_str()?;
            s.strip_suffix(USAGE_SUFFIX)
                .or_else(|| s.strip_suffix(".jsonl"))?
                .parse::<u64>()
                .ok()
        })
        .collect();
    turns.sort_unstable();
    turns.dedup();
    turns
}

pub(super) fn turn_started(dir: &Dir, n: u64) -> Option<i64> {
    dir.text(&format!("{n}.started"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

pub(super) fn read_jsonl(dir: &Dir, n: u64) -> Vec<Value> {
    read_jsonl_prefix(dir, n, None)
}

pub(super) fn read_jsonl_prefix(dir: &Dir, n: u64, byte_limit: Option<u64>) -> Vec<Value> {
    let Ok(file) = dir.file(Path::new(&format!("{n}.jsonl"))) else {
        return Vec::new();
    };
    let reader: Box<dyn Read> = match byte_limit {
        Some(limit) => Box::new(file.take(limit)),
        None => Box::new(file),
    };
    BufReader::new(reader)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect()
}

pub(super) fn extract_session_id(v: &Value) -> Option<String> {
    for key in ["session_id", "conversation_id", "conversationId"] {
        if let Some(s) = v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(s.to_owned());
        }
    }
    if let Some(event) = v.get("event").and_then(Value::as_str)
        && let Some(payload) = v.get(event)
    {
        for key in ["session_id", "conversation_id", "conversationId"] {
            if let Some(s) = payload
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_owned());
            }
        }
    }
    None
}

pub(super) fn extract_model(v: &Value) -> Option<String> {
    for candidate in [
        v["message"]["model"].as_str(),
        v["model"].as_str(),
        v["init"]["model"].as_str(),
    ] {
        if let Some(m) = candidate.filter(|m| !m.trim().is_empty()) {
            return Some(m.to_owned());
        }
    }
    None
}

pub(super) fn explicit_context(v: &Value) -> Option<u64> {
    for key in [
        "context_tokens",
        "contextTokens",
        "context_window_tokens",
        "current_context_tokens",
    ] {
        if let Some(n) = v.get(key).and_then(Value::as_u64).filter(|&n| n > 0) {
            return Some(n);
        }
    }
    None
}

pub(super) fn extract_usage_tokens(usage: &Value) -> [u64; 4] {
    let u64_any = |keys: &[&str]| -> u64 {
        keys.iter()
            .find_map(|k| usage.get(*k).and_then(Value::as_u64))
            .unwrap_or(0)
    };
    [
        u64_any(&[
            "input_tokens",
            "inputTokens",
            "prompt_tokens",
            "promptTokenCount",
        ]),
        u64_any(&[
            "output_tokens",
            "outputTokens",
            "completion_tokens",
            "candidatesTokenCount",
        ]),
        u64_any(&[
            "cache_read_input_tokens",
            "cache_read_tokens",
            "cacheReadInputTokens",
            "cachedContentTokenCount",
        ]),
        u64_any(&[
            "cache_creation_input_tokens",
            "cache_write_tokens",
            "cacheCreationInputTokens",
        ]),
    ]
}

/// Extract intermediate step usage `(tokens, explicit_context, cost_with_cumulative_flag)`
/// from Antigravity or generic plugin stream records.
pub(super) fn extract_step_usage(v: &Value) -> Option<StepUsage> {
    let payload = v
        .get("event")
        .and_then(Value::as_str)
        .and_then(|e| v.get(e))
        .filter(|p| p.is_object())
        .unwrap_or(v);
    let usage = payload
        .get("usage")
        .or_else(|| payload.get("usageMetadata"))
        .or_else(|| v.get("usage"))
        .or_else(|| v.get("usageMetadata"));
    let cost = payload
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .map(|c| (c, true))
        .or_else(|| {
            v.get("total_cost_usd")
                .and_then(Value::as_f64)
                .map(|c| (c, true))
        })
        .or_else(|| {
            usage
                .and_then(|u| u.get("cost_usd").or_else(|| u.get("total_cost_usd")))
                .and_then(Value::as_f64)
                .map(|c| (c, false))
        })
        .or_else(|| {
            payload
                .get("cost_usd")
                .and_then(Value::as_f64)
                .map(|c| (c, false))
        })
        .filter(|(c, _)| c.is_finite() && *c >= 0.0);
    let tokens = usage.map(extract_usage_tokens).unwrap_or([0; 4]);
    let ctx = usage
        .and_then(explicit_context)
        .or_else(|| explicit_context(payload))
        .or_else(|| explicit_context(v));
    if tokens == [0; 4] && ctx.is_none() && cost.is_none() {
        return None;
    }
    Some((tokens, ctx, cost))
}
