//! Per-job totals and budget warning/cap flags for `proj probe usage`, built on
//! the exact same shared accounting and threshold evaluation as live
//! enforcement.

use std::collections::BTreeMap;
use std::path::Path;

use super::accounting::{JobSnapshot, snapshot_job_dir};
use super::config::TokenPricing;
use super::state::{evaluate_breach, half_crossed_dimensions, load_cap, load_warning};
use crate::config::Config;
use crate::job::Job;
use crate::state_reads::Dir;

/// Render the `Per-job totals:` section appended into `proj probe usage`
/// responses (both default and `--totals`).
pub fn render_jobs_section(cfg: &Config, since: i64, now: i64) -> String {
    let jobs_root = cfg
        .probe
        .as_ref()
        .and_then(|p| p.jobs.as_deref())
        .unwrap_or(&cfg.jobs);
    let Ok(root) = Dir::open(jobs_root) else {
        return String::new();
    };
    let mut names: Vec<String> = root
        .names()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|n| n.into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .collect();
    names.sort();

    let mut rows = Vec::new();
    let mut all_pricing: BTreeMap<String, TokenPricing> = BTreeMap::new();

    for name in names {
        let dir_path = jobs_root.join(&name);
        if !dir_path.is_dir() {
            continue;
        }
        let snap = snapshot_job_dir(&dir_path, &name, &cfg.budgets);
        let job = Job::new(cfg, &name);
        let cap = load_cap(&job);
        let warning = load_warning(&job);
        let in_span = snap
            .turns
            .iter()
            .any(|t| t.started_at.is_some_and(|at| at >= since && at <= now))
            || cap
                .as_ref()
                .is_some_and(|c| c.capped_at >= since && c.capped_at <= now)
            || warning
                .as_ref()
                .is_some_and(|w| w.recorded_at >= since && w.recorded_at <= now);
        if !in_span {
            continue;
        }
        for (k, v) in &snap.lifetime_cost.pricing_used {
            all_pricing.entry(k.clone()).or_insert_with(|| v.clone());
        }
        rows.push(format_job_row(
            cfg,
            &dir_path,
            &snap,
            cap.as_ref(),
            warning.as_ref(),
            since,
            now,
        ));
    }

    if rows.is_empty() {
        return String::new();
    }

    let mut out = format!(
        "Per-job totals (ceilings: turn=${:.2}, job=${:.2}; unavailable-telemetry={}):\n",
        cfg.budgets.turn_cost_usd,
        cfg.budgets.job_cost_usd,
        cfg.budgets.unavailable_telemetry.as_str(),
    );
    if !all_pricing.is_empty() {
        out.push_str("Host pricing assumptions (estimates only, not measured provider money):\n");
        for (key, rate) in &all_pricing {
            out.push_str(&format!("  {key}: {}\n", rate.display_rates()));
        }
    }
    for row in rows {
        out.push_str(&row);
        out.push('\n');
    }
    out
}

fn format_job_row(
    cfg: &Config,
    dir_path: &Path,
    snap: &JobSnapshot,
    cap: Option<&super::state::BudgetCap>,
    warning: Option<&super::state::BudgetWarning>,
    since: i64,
    now: i64,
) -> String {
    let reference = Dir::open(dir_path)
        .ok()
        .and_then(|d| d.text("link").ok())
        .map(|s| s.trim().to_owned())
        .and_then(|link| {
            link.strip_prefix("https://github.com/")
                .and_then(|s| s.split_once("/issues/"))
                .filter(|(repo, n)| {
                    !repo.is_empty() && repo.contains('/') && n.bytes().all(|b| b.is_ascii_digit())
                })
                .map(|(repo, n)| format!(" {repo}#{n}"))
        })
        .unwrap_or_default();

    let span_turns = snap
        .turns
        .iter()
        .filter(|t| t.started_at.is_some_and(|at| at >= since && at <= now))
        .count();
    let total_turns = snap.turns.len();
    let turns_desc = if span_turns == total_turns {
        format!("turns={total_turns}")
    } else {
        format!("turns={total_turns} (in-span={span_turns})")
    };
    let engines = if snap.engines.is_empty() {
        "unknown".to_owned()
    } else {
        snap.engines.iter().cloned().collect::<Vec<_>>().join(",")
    };
    let ctx = snap.current_session_context.max(snap.peak_session_context);

    // A record that no longer holds is history, not a cap or a warning.
    let flag = if let Some(c) = cap.filter(|c| c.holds()) {
        format!(" [BUDGET CAPPED: {}]", c.breach.summary)
    } else if let Some(b) = evaluate_breach(snap, &cfg.budgets) {
        format!(" [BUDGET CAPPED: {}]", b.summary)
    } else {
        let mut dims = half_crossed_dimensions(snap, &cfg.budgets);
        if let Some(w) = warning {
            for d in &w.dimensions {
                if d.holds() && !dims.contains(d) {
                    dims.push(*d);
                }
            }
        }
        if dims.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = dims.iter().map(|d| d.label()).collect();
            format!(" [BUDGET WARNING: >50% {}]", names.join(", "))
        }
    };

    format!(
        "  {}{reference} {turns_desc} engines={engines} context={ctx}tok traffic-in={}tok output={}tok last-turn=[{}] job-total=[{}] coverage=[{}]{flag}",
        snap.job_id,
        snap.accumulated_input_traffic(),
        snap.total_tokens[1],
        snap.last_turn_cost.show_inline(),
        snap.lifetime_cost.show_inline(),
        snap.lifetime_cost.coverage_label(),
    )
}

/// Splice `Per-job totals:` into an existing `burrow-probe` usage answer right
/// before `Meter readings:` (or `Each turn:`, or at the end for `--totals`),
/// ensuring per-job totals are always visible before verbose per-turn lines.
pub fn splice_into_usage_answer(base: String, jobs_section: &str) -> String {
    if jobs_section.is_empty() {
        return base;
    }
    for marker in ["Meter readings:\n", "Each turn:\n"] {
        if let Some(pos) = base.find(marker) {
            let mut out = String::with_capacity(base.len() + jobs_section.len());
            out.push_str(&base[..pos]);
            out.push_str(jobs_section);
            out.push_str(&base[pos..]);
            return out;
        }
    }
    let mut out = base;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(jobs_section);
    out
}
