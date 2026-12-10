//! Durable, idempotent budget warning and cap handoff publication.
//!
//! Covers both inbox jobs (commenting on the source issue and filing a linked
//! planning-bug issue in the repository) and standalone/non-inbox jobs (filing
//! to the configured `budgets.reportRepo`, project GitHub repo, or `cfg.notify`
//! fallback). Reconciles against existing GitHub comments and issues by durable
//! HTML markers before every write so crashes, lost HTTP responses, retries,
//! and duplicate events never duplicate notifications or lose reports.

use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use super::state::{
    BudgetCap, BudgetWarning, CeilingsSnapshot, UsageSummary, load_cap, load_delivery,
    load_warning, save_delivery,
};
use crate::config::Config;
use crate::job::Job;

/// Durable marker embedded in a job's half-budget warning comment.
pub fn warning_marker(job_id: &str) -> String {
    format!("<!-- proj-budget-warning {job_id} -->")
}

/// What a cap's reports are keyed by: the job id for its first cap, and the
/// id with the cap's generation for one that replaced a stale record, so the
/// stale record's issue, comment or notice never passes for it.
pub fn cap_tag(job_id: &str, cap: &BudgetCap) -> String {
    match cap.generation {
        0 => job_id.to_owned(),
        n => format!("{job_id} cap-{n}"),
    }
}

/// Durable marker embedded in a job's budget-cap notice comment on its issue.
pub fn cap_comment_marker(tag: &str) -> String {
    format!("<!-- proj-budget-cap-notice {tag} -->")
}

/// Durable marker embedded in the linked planning-bug report issue.
pub fn planning_bug_marker(tag: &str) -> String {
    format!("<!-- proj-budget-planning-bug {tag} -->")
}

/// Whether a standalone (non-inbox) job belongs to the machine's own
/// short-lived machinery (`--pipeline`, `--owned`, or sorting via `planner` /
/// `triage`), derived from host-owned `Schedule` and `Request` metadata
/// (falling back to `cap.preserved.role` only if `Request` has no role).
pub(crate) fn is_machinery_job(job: &Job, cap: Option<&BudgetCap>) -> bool {
    let pipeline = crate::job::Schedule::peek(job)
        .ok()
        .is_some_and(|s| s.pipeline);
    let request = crate::job::Request::peek(job).ok();
    let owned = request.as_ref().is_some_and(|r| r.owned);
    let role = request
        .as_ref()
        .and_then(|r| r.role.as_deref())
        .or_else(|| cap.and_then(|c| c.preserved.role.as_deref()));
    let sorting = matches!(
        crate::policy::kind(role, false),
        crate::policy::Kind::Sorting
    );
    pipeline || owned || sorting
}

/// Session context occupancy, which is telemetry: no engine's context window
/// is cut off. A record written while a ceiling was enforced still names it.
fn occupancy(usage: &UsageSummary, ceilings: &CeilingsSnapshot) -> String {
    let ctx = usage
        .current_session_context
        .max(usage.peak_session_context);
    let dropped = ceilings
        .session_context_tokens
        .map(|c| format!("; recorded under a since-dropped `{c}`-token ceiling"))
        .unwrap_or_default();
    format!(
        "`{ctx}` tokens (accumulated input/cache traffic: `{}` tokens, output: `{}` tokens{dropped})",
        usage.accumulated_input_traffic, usage.output_tokens
    )
}

/// Format the half-budget warning comment body (without signature).
pub fn render_warning_body(job_id: &str, warning: &BudgetWarning) -> String {
    let dims: Vec<&str> = warning.dimensions.iter().map(|d| d.label()).collect();
    let mut out = format!(
        "**Budget warning (`proj` job `{job_id}`, turn {})**\n\n\
         This job crossed half its configured budget ceiling ({}) on {}.\n\n\
         - Session context occupancy: {}\n\
         - Current turn cost: `{}` (coverage: `{}`; ceiling `${:.2}`)\n\
         - Lifetime job cost: `{}` (coverage: `{}`; ceiling `${:.2}`)\n\
         - Unavailable-telemetry policy: `{}`\n",
        warning.turn,
        dims.join(", "),
        burrow_probe::answer::utc(warning.recorded_at),
        occupancy(&warning.usage, &warning.ceilings),
        warning.usage.turn_cost.show_inline(),
        warning.usage.turn_cost.coverage_label(),
        warning.ceilings.turn_cost_usd,
        warning.usage.lifetime_cost.show_inline(),
        warning.usage.lifetime_cost.coverage_label(),
        warning.ceilings.job_cost_usd,
        warning.ceilings.unavailable_telemetry.as_str(),
    );
    append_pricing_assumptions(&mut out, &warning.usage.lifetime_cost.pricing_used);
    out.push_str("\nIf this task is larger than one self-contained PR, publish progress and split it with `proj split FILE` before hitting the cap.");
    out
}

/// Format the cap notice comment posted on the job's source issue.
pub fn render_cap_comment_body(
    job_id: &str,
    cap: &BudgetCap,
    planning_bug_url: Option<&str>,
) -> String {
    let mut out = format!(
        "**Budget cap reached — job `{job_id}` stopped (turn {})**\n\n\
         Stopped because: {}.\n\n\
         This is a budget backstop stop, not a recoverable cutoff. Automatic cutoff recovery, usage retries, await wakeups, and ordinary replies will not continue this oversized session. The task needs a smaller split.\n\n\
         ### Measured usage vs configured ceilings\n\
         - Session context occupancy: {}\n\
         - Turn {} cost: `{}` (coverage: `{}`; ceiling `${:.2}`)\n\
         - Lifetime job cost ({} turn(s), engines: {}): `{}` (coverage: `{}`; ceiling `${:.2}`)\n\
         - Unavailable-telemetry policy: `{}`\n",
        cap.turn,
        cap.breach.summary,
        occupancy(&cap.usage, &cap.ceilings),
        cap.turn,
        cap.usage.turn_cost.show_inline(),
        cap.usage.turn_cost.coverage_label(),
        cap.ceilings.turn_cost_usd,
        cap.usage.turns,
        if cap.usage.engines.is_empty() {
            "unknown".to_owned()
        } else {
            cap.usage.engines.join(", ")
        },
        cap.usage.lifetime_cost.show_inline(),
        cap.usage.lifetime_cost.coverage_label(),
        cap.ceilings.job_cost_usd,
        cap.ceilings.unavailable_telemetry.as_str(),
    );
    append_pricing_assumptions(&mut out, &cap.usage.lifetime_cost.pricing_used);
    if let Some(url) = planning_bug_url {
        out.push_str(&format!("\nPlanning-bug report: {url}\n"));
    }
    append_preserved_summary(&mut out, &cap.preserved);
    out
}

/// Title and body for the linked planning-bug report issue.
pub fn render_planning_bug_issue(job_id: &str, cap: &BudgetCap) -> (String, String) {
    let subject = cap.preserved.source_issue.as_deref().unwrap_or(job_id);
    let title = format!("planning: split oversized task from {subject} (budget cap)");
    let mut body = format!(
        "Planning-bug report: `proj` job `{job_id}` crossed a budget ceiling at turn {} ({}) and was stopped. The task needs a smaller split before further work.\n\n\
         - Breach: {}\n\
         - Source task: {}\n\
         - Session context occupancy: {}\n\
         - Turn {} cost: `{}` (coverage: `{}`; ceiling `${:.2}`)\n\
         - Lifetime job cost ({} turn(s), engines: {}): `{}` (coverage: `{}`; ceiling `${:.2}`)\n\
         - Unavailable-telemetry policy: `{}`\n\
         - Policy note: this cap is a spend backstop. Reuse the existing planning lifecycle to split remaining work into bounded, single-PR children.\n",
        cap.turn,
        burrow_probe::answer::utc(cap.capped_at),
        cap.breach.summary,
        cap.preserved
            .link
            .as_deref()
            .or(cap.preserved.source_issue.as_deref())
            .unwrap_or("(standalone job — no source GitHub issue)"),
        occupancy(&cap.usage, &cap.ceilings),
        cap.turn,
        cap.usage.turn_cost.show_inline(),
        cap.usage.turn_cost.coverage_label(),
        cap.ceilings.turn_cost_usd,
        cap.usage.turns,
        if cap.usage.engines.is_empty() {
            "unknown".to_owned()
        } else {
            cap.usage.engines.join(", ")
        },
        cap.usage.lifetime_cost.show_inline(),
        cap.usage.lifetime_cost.coverage_label(),
        cap.ceilings.job_cost_usd,
        cap.ceilings.unavailable_telemetry.as_str(),
    );
    append_pricing_assumptions(&mut body, &cap.usage.lifetime_cost.pricing_used);
    append_preserved_summary(&mut body, &cap.preserved);
    (title, body)
}

/// Title and body of the owner's notice for a machinery job stopped at its
/// cap ([`is_machinery_job`]), sent instead of a planning-bug issue.
pub fn render_machinery_cap_notice(job_id: &str, cap: &BudgetCap) -> (String, String) {
    let role = cap.preserved.role.as_deref().unwrap_or("unknown");
    (
        format!("proj job {job_id} ({role}) stopped at its budget cap"),
        render_cap_comment_body(job_id, cap, None),
    )
}

fn append_pricing_assumptions(
    out: &mut String,
    pricing: &std::collections::BTreeMap<String, super::config::TokenPricing>,
) {
    if pricing.is_empty() {
        return;
    }
    out.push_str("\n### Host pricing assumptions (estimates only, not measured provider money)\n");
    for (key, rate) in pricing {
        out.push_str(&format!("- `{key}`: {}\n", rate.display_rates()));
    }
}

fn append_preserved_summary(out: &mut String, p: &super::state::PreservedContext) {
    out.push_str("\n### Preserved task, authorization, work, waits, and logs\n");
    out.push_str(
        "- Authorization boundary: original task authorization boundaries still apply; this report grants no additional authority.\n",
    );
    if let Some(kind) = &p.usage_kind {
        out.push_str(&format!("- Origin / usage kind: `{kind}`\n"));
    }
    if let Some(role) = &p.role {
        out.push_str(&format!("- Role: `{role}`\n"));
    }
    if let Some(app) = &p.app {
        out.push_str(&format!("- GitHub App: `{app}`\n"));
    }
    if let Some(project) = &p.project {
        out.push_str(&format!("- Project: `{project}`\n"));
    }
    out.push_str(&format!("- Retained scratch: `{}`\n", p.scratch_dir));
    if !p.worktrees.is_empty() {
        out.push_str("- Scratch worktrees:\n");
        for wt in &p.worktrees {
            out.push_str(&format!(
                "  - `{}` (branch: `{}`, HEAD: `{}`{})\n",
                wt.path,
                wt.branch.as_deref().unwrap_or("detached"),
                wt.head.as_deref().unwrap_or("unknown"),
                if wt.dirty { ", dirty" } else { "" }
            ));
        }
    }
    if !p.waits.is_empty() {
        out.push_str("- Unresolved PRs / waits:\n");
        for w in &p.waits {
            out.push_str(&format!("  - {w}\n"));
        }
    }
    if let Some(q) = &p.open_question {
        out.push_str(&format!(
            "- Preserved open question (one-way={}, needs-owner={}, due {}): default `{}`\n",
            q.one_way,
            q.needs_owner,
            burrow_probe::answer::utc(q.due),
            q.default_answer
        ));
    }
    if let Some(src) = &p.task_source_path {
        out.push_str(&format!("- Verified task source file: `{src}`\n"));
    }
    out.push_str(&format!("- Original prompt file: `{}`\n", p.prompt_1_path));
    if let Some(excerpt) = &p.original_task_excerpt {
        out.push_str("\n<details><summary>Original task excerpt</summary>\n\n");
        out.push_str(excerpt);
        out.push_str("\n\n</details>\n");
    }
    if !p.log_commands.is_empty() {
        out.push_str("\nFull logs:\n");
        for (cmd, path) in p.log_commands.iter().zip(&p.transcript_paths) {
            out.push_str(&format!("- `{cmd}` (`{path}`)\n"));
        }
    }
}

/// Sign a GitHub comment/issue body with `cfg.inbox_mark` and host line.
pub fn signed(cfg: &Config, body: &str) -> String {
    let host = cfg
        .inbox
        .as_ref()
        .map(|i| i.host.as_str())
        .or_else(|| cfg.probe.as_ref().map(|p| p.host.as_str()))
        .unwrap_or("proj");
    format!("{body}\n\n---\n{}\n_proj on {host}_\n", cfg.inbox_mark)
}

/// Reconcile and post a marked comment on `repo#n` idempotently.
/// Returns `Ok(true)` if delivered (already present or newly posted),
/// `Ok(false)` on transient GitHub failure (caller retries later).
pub fn post_marked_comment_once(
    cfg: &Config,
    repo: &str,
    n: &str,
    marker: &str,
    body: &str,
) -> bool {
    let Some(comments) = crate::github::every(
        cfg,
        &format!("repos/{repo}/issues/{n}/comments?per_page=100"),
    ) else {
        return false;
    };
    if comments.iter().any(|c| {
        c["body"]
            .as_str()
            .is_some_and(|b| b.contains(marker) && b.contains(&cfg.inbox_mark))
    }) {
        return true;
    }
    let text = signed(cfg, &format!("{body}\n\n{marker}"));
    crate::github::reported(burrow_github::call(
        &mut crate::github::client(cfg),
        "POST",
        &format!("repos/{repo}/issues/{n}/comments"),
        Some(&json!({ "body": text })),
        None,
    ))
    .is_some()
}

/// Reconcile and file ONE linked planning-bug issue in `target_repo` carrying
/// `marker`. Reconciles against existing open/closed issues in `target_repo`
/// before calling `POST` so ambiguous responses or crashes never create a
/// duplicate issue.
pub fn file_planning_bug_once(
    cfg: &Config,
    target_repo: &str,
    marker: &str,
    title: &str,
    body: &str,
) -> Option<(u64, String)> {
    let existing = crate::github::every(
        cfg,
        &format!("repos/{target_repo}/issues?state=all&per_page=100"),
    )?;
    if let Some(found) = existing.iter().find(|i| {
        i.get("pull_request").is_none()
            && i["body"]
                .as_str()
                .is_some_and(|b| b.contains(marker) && b.contains(&cfg.inbox_mark))
    }) && let Some(num) = found["number"].as_u64()
    {
        let url = found["html_url"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{target_repo}/issues/{num}"));
        return Some((num, url));
    }

    let text = signed(cfg, &format!("{body}\n\n{marker}"));
    let resp = crate::github::reported(burrow_github::call_once(
        &mut crate::github::client(cfg),
        "POST",
        &format!("repos/{target_repo}/issues"),
        Some(&json!({ "title": title, "body": text })),
    ))?;
    let v: Value = resp.json().ok()?;
    let num = v["number"].as_u64()?;
    let url = v["html_url"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("https://github.com/{target_repo}/issues/{num}"));
    Some((num, url))
}

/// Resolve the GitHub repository for filing a planning-bug report for `job`.
pub fn planning_bug_repo(cfg: &Config, job: &Job, source_repo: Option<&str>) -> Option<String> {
    if let Some(repo) = source_repo.filter(|r| !r.is_empty()) {
        return Some(repo.to_owned());
    }
    if let Some(repo) = cfg.budgets.report_repo.as_deref().filter(|r| !r.is_empty()) {
        return Some(repo.to_owned());
    }
    if let Ok(req) = crate::job::Request::load(job) {
        let gh = crate::pick::github_repo(cfg, &req.project);
        if !gh.is_empty() {
            return Some(gh);
        }
    }
    None
}

/// Deliver pending half-budget warnings and cap reports for a job tied to
/// `source_repo#source_n` (inbox jobs or linked jobs). Returns `Ok(true)` when
/// all pending reports are durably delivered, `Ok(false)` when a GitHub write
/// failed and must be retried later.
pub fn deliver_for_issue(
    cfg: &Config,
    job: &Job,
    source_repo: &str,
    source_n: &str,
) -> Result<bool, String> {
    let mut delivery = load_delivery(job)?;
    let mut all_ok = true;

    if let Some(warning) = load_warning(job)
        && !delivery.warning_delivered
    {
        if !delivery.warning_attempted {
            delivery.warning_attempted = true;
            save_delivery(job, &delivery)?;
        }
        let body = render_warning_body(job.id, &warning);
        let marker = warning_marker(job.id);
        if post_marked_comment_once(cfg, source_repo, source_n, &marker, &body) {
            delivery.warning_delivered = true;
            save_delivery(job, &delivery)?;
        } else {
            all_ok = false;
        }
    }

    if let Some(cap) = load_cap(job) {
        delivery.track_cap(&cap);
        let tag = cap_tag(job.id, &cap);
        if !delivery.planning_bug_delivered {
            let target_repo = planning_bug_repo(cfg, job, Some(source_repo))
                .unwrap_or_else(|| source_repo.to_owned());
            if !delivery.planning_bug_attempted {
                delivery.planning_bug_attempted = true;
                delivery.planning_bug_repo = Some(target_repo.clone());
                save_delivery(job, &delivery)?;
            }
            let (title, body) = render_planning_bug_issue(job.id, &cap);
            let marker = planning_bug_marker(&tag);
            if let Some((num, url)) =
                file_planning_bug_once(cfg, &target_repo, &marker, &title, &body)
            {
                delivery.planning_bug_delivered = true;
                delivery.planning_bug_number = Some(num);
                delivery.planning_bug_url = Some(url);
                save_delivery(job, &delivery)?;
            } else {
                all_ok = false;
            }
        }

        if delivery.planning_bug_delivered && !delivery.cap_comment_delivered {
            if !delivery.cap_comment_attempted {
                delivery.cap_comment_attempted = true;
                save_delivery(job, &delivery)?;
            }
            let body = render_cap_comment_body(job.id, &cap, delivery.planning_bug_url.as_deref());
            let marker = cap_comment_marker(&tag);
            if post_marked_comment_once(cfg, source_repo, source_n, &marker, &body) {
                delivery.cap_comment_delivered = true;
                save_delivery(job, &delivery)?;
            } else {
                all_ok = false;
            }
        }
    }

    Ok(all_ok)
}

/// Deliver pending warnings and cap reports for a standalone (non-inbox) job
/// without resuming it. Uses the job's `--link` issue if present, else
/// `budgets.reportRepo`, else the project's GitHub repo, else `cfg.notify`.
/// A machinery job's cap ([`is_machinery_job`]) only ever goes to `cfg.notify`.
/// Every notice is `--handled`: proj has it in hand, so the inbox never sorts
/// it. Returns `Ok(true)` if all pending deliveries completed, `Ok(false)` to
/// retry.
pub fn deliver_standalone(cfg: &Config, job: &Job) -> Result<bool, String> {
    // Inbox jobs are delivered by `proj-inbox` (which coordinates answer ordering).
    if job.file(crate::record::JobFile::InboxIssue).exists() {
        return Ok(true);
    }
    let warning = load_warning(job);
    let cap = load_cap(job);
    if warning.is_none() && cap.is_none() {
        return Ok(true);
    }
    // If the standalone job links to a GitHub issue, deliver there as well.
    let linked_issue = crate::job::Schedule::peek(job)
        .ok()
        .and_then(|s| s.link)
        .or_else(|| crate::read(&job.file(crate::record::JobFile::Link)))
        .filter(|l| l.contains("/issues/"))
        .and_then(|l| crate::github::target(&l));

    let machinery = is_machinery_job(job, cap.as_ref());
    if !machinery && let Some((repo, n)) = linked_issue {
        return deliver_for_issue(cfg, job, &repo, &n);
    }

    let mut delivery = load_delivery(job)?;
    if let Some(c) = &cap {
        delivery.track_cap(c);
    }
    let mut all_ok = true;

    if let Some(w) = warning
        && !delivery.warning_delivered
    {
        if let Some(notify) = &cfg.notify {
            let ok = notify_handled(
                notify,
                &format!("proj-budget-warn-{}", job.id),
                &format!("proj job {} crossed half its budget ceiling", job.id),
                &render_warning_body(job.id, &w),
            );
            if ok {
                delivery.standalone_warning_delivered = true;
                delivery.warning_delivered = true;
                save_delivery(job, &delivery)?;
            } else {
                all_ok = false;
            }
        } else {
            delivery.standalone_warning_delivered = true;
            delivery.warning_delivered = true;
            save_delivery(job, &delivery)?;
        }
    }

    if let Some(c) = cap
        && !delivery.planning_bug_delivered
    {
        let tag = cap_tag(job.id, &c);
        if !machinery && let Some(target_repo) = planning_bug_repo(cfg, job, None) {
            if !delivery.planning_bug_attempted {
                delivery.planning_bug_attempted = true;
                delivery.planning_bug_repo = Some(target_repo.clone());
                save_delivery(job, &delivery)?;
            }
            let (title, body) = render_planning_bug_issue(job.id, &c);
            let marker = planning_bug_marker(&tag);
            if let Some((num, url)) =
                file_planning_bug_once(cfg, &target_repo, &marker, &title, &body)
            {
                delivery.planning_bug_delivered = true;
                delivery.planning_bug_number = Some(num);
                delivery.planning_bug_url = Some(url);
                save_delivery(job, &delivery)?;
            } else {
                all_ok = false;
            }
        } else if let Some(notify) = &cfg.notify {
            let (title, body) = if machinery {
                render_machinery_cap_notice(job.id, &c)
            } else {
                render_planning_bug_issue(job.id, &c)
            };
            if notify_handled(
                notify,
                &format!("proj-budget-cap-{}", tag.replace(' ', "-")),
                &title,
                &body,
            ) {
                delivery.planning_bug_delivered = true;
                delivery.standalone_cap_delivered = true;
                delivery.cap_comment_delivered = true;
                save_delivery(job, &delivery)?;
            } else {
                all_ok = false;
            }
        } else {
            delivery.planning_bug_delivered = true;
            delivery.standalone_cap_delivered = true;
            delivery.cap_comment_delivered = true;
            save_delivery(job, &delivery)?;
        }
    }

    Ok(all_ok)
}

/// Open a notice with the owner's notifier, `--handled`: proj has it in hand,
/// so the inbox never sorts it into a job of its own.
fn notify_handled(notify: &Path, key: &str, title: &str, body: &str) -> bool {
    Command::new(notify)
        .args(["open", "--handled", key, title, body])
        .status()
        .is_ok_and(|s| s.success())
}

/// True while a job has a recorded warning or cap whose durable delivery is not
/// yet complete (used by `prune.rs` and `watch.rs`).
pub fn has_pending_reports(job: &Job) -> bool {
    let Ok(mut delivery) = load_delivery(job) else {
        return true;
    };
    let warn_pending = load_warning(job).is_some() && !delivery.warning_delivered;
    let cap = load_cap(job);
    if let Some(c) = &cap {
        delivery.track_cap(c);
    }
    let cap_pending = cap.is_some()
        && (!delivery.planning_bug_delivered
            || (job.file(crate::record::JobFile::InboxIssue).exists()
                && !delivery.cap_comment_delivered));
    warn_pending || cap_pending
}
