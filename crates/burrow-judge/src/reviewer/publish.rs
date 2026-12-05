//! Durable, idempotent PR review/state comment publisher for `burrow-reviewer`.
//!
//! A finished look persists a [`PendingPost`] before calling GitHub and removes
//! it only once the outcome is settled (posted or withdrawn because the PR
//! moved/closed). On crash recovery, [`publish_pending`] inspects reviews and
//! issue comments created strictly after the recorded high-water mark IDs
//! (`before_review_id`, `before_comment_id`) so same-head pass-2 reviews still
//! post cleanly while mid-posting restarts never duplicate a review or state
//! comment.

use crate::reviewer::github::{self, flatten_pages};
use crate::reviewer::post::{Plan, RECEIPT, STATE};
use burrow_github::{Api, call, pages};
use burrow_process::durable::write_private;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Durable intent saved in `state/posting/{id}.json` right before posting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingPost {
    pub id: String,
    #[serde(default)]
    pub queue_id: Option<String>,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub base_sha: String,
    pub base_ref: String,
    pub account_id: u64,
    pub plan: Plan,
    pub before_review_id: u64,
    pub before_comment_id: u64,
}

impl PendingPost {
    /// Persist durably (`0600`, fsynced) in `posting_dir/{id}.json`.
    pub fn write(&self, posting_dir: &Path) -> Result<PathBuf, String> {
        fs::create_dir_all(posting_dir)
            .map_err(|e| format!("create posting dir {}: {e}", posting_dir.display()))?;
        let path = posting_dir.join(format!("{}.json", self.id));
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        write_private(&path, &bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
        Ok(path)
    }

    /// Read a pending post record left on disk by an earlier run.
    pub fn read(path: &Path) -> Result<Self, String> {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Result of a live admission/cancellation check performed right before each GitHub write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Proceed,
    Paused,
    Cancelled,
}

/// Terminal or deferred disposition of a [`PendingPost`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Posted,
    Withdrawn(String),
    Deferred,
}

/// Publish `pending` idempotently, checking `check()` immediately before every
/// GitHub POST so a concurrent pause or supersession prevents stale writes.
pub fn publish_pending(
    api: &mut dyn Api,
    pending: &PendingPost,
    check: &dyn Fn() -> Decision,
) -> Result<Outcome, String> {
    if state_comment_already_posted(api, pending)? {
        return Ok(Outcome::Posted);
    }

    let review_already_posted = if pending.plan.review.is_some() {
        review_already_posted(api, pending)?
    } else {
        false
    };

    if !review_already_posted {
        let pull = github::read_pull(api, &pending.repo, pending.pr)?;
        if !pull.open {
            return Ok(Outcome::Withdrawn(format!(
                "{}#{} closed before review posted",
                pending.repo, pending.pr
            )));
        }
        if pull.head_sha != pending.head {
            return Ok(Outcome::Withdrawn(format!(
                "{}#{} moved to {} before review posted",
                pending.repo, pending.pr, pull.head_sha
            )));
        }
        if pull.base_sha != pending.base_sha || pull.base_ref != pending.base_ref {
            return Ok(Outcome::Withdrawn(format!(
                "{}#{} base changed to {}@{} before review posted",
                pending.repo, pending.pr, pull.base_ref, pull.base_sha
            )));
        }
        if let Some(review) = &pending.plan.review {
            match check() {
                Decision::Cancelled => {
                    return Ok(Outcome::Withdrawn(
                        "cancelled or superseded before posting".into(),
                    ));
                }
                Decision::Paused => return Ok(Outcome::Deferred),
                Decision::Proceed => {}
            }
            call(
                api,
                "POST",
                &format!("repos/{}/pulls/{}/reviews", pending.repo, pending.pr),
                Some(review),
                None,
            )
            .map_err(|e| format!("post review on {}#{}: {e}", pending.repo, pending.pr))?;
        }
    }

    match check() {
        Decision::Cancelled => {
            return Ok(Outcome::Withdrawn(
                "cancelled or superseded before state comment".into(),
            ));
        }
        Decision::Paused => return Ok(Outcome::Deferred),
        Decision::Proceed => {}
    }

    let state_body = json!({ "body": pending.plan.state });
    call(
        api,
        "POST",
        &format!("repos/{}/issues/{}/comments", pending.repo, pending.pr),
        Some(&state_body),
        None,
    )
    .map_err(|e| format!("post state comment on {}#{}: {e}", pending.repo, pending.pr))?;

    Ok(Outcome::Posted)
}

fn state_comment_already_posted(api: &mut dyn Api, pending: &PendingPost) -> Result<bool, String> {
    let raw = pages(
        api,
        &format!(
            "repos/{}/issues/{}/comments?per_page=100",
            pending.repo, pending.pr
        ),
    )
    .map_err(|e| {
        format!(
            "{}#{}'s comments can't be read: {e}",
            pending.repo, pending.pr
        )
    })?;
    let comments = flatten_pages(&format!("{}#{} comments", pending.repo, pending.pr), raw)?;
    Ok(comments.iter().any(|c| {
        c["id"]
            .as_u64()
            .is_some_and(|id| id > pending.before_comment_id)
            && c["user"]["id"].as_u64() == Some(pending.account_id)
            && has_mark_for_head(c["body"].as_str().unwrap_or(""), STATE, &pending.head)
    }))
}

fn review_already_posted(api: &mut dyn Api, pending: &PendingPost) -> Result<bool, String> {
    let raw = pages(
        api,
        &format!(
            "repos/{}/pulls/{}/reviews?per_page=100",
            pending.repo, pending.pr
        ),
    )
    .map_err(|e| {
        format!(
            "{}#{}'s reviews can't be read: {e}",
            pending.repo, pending.pr
        )
    })?;
    let reviews = flatten_pages(&format!("{}#{} reviews", pending.repo, pending.pr), raw)?;
    Ok(reviews.iter().any(|r| {
        r["id"]
            .as_u64()
            .is_some_and(|id| id > pending.before_review_id)
            && r["user"]["id"].as_u64() == Some(pending.account_id)
            && (r["commit_id"].as_str() == Some(pending.head.as_str())
                || has_mark_for_head(r["body"].as_str().unwrap_or(""), RECEIPT, &pending.head))
    }))
}

fn has_mark_for_head(body: &str, marker: &str, head: &str) -> bool {
    let prefix = format!("<!-- {marker} ");
    let mut rest = body;
    while let Some(start) = rest.find(&prefix) {
        let after = &rest[start + prefix.len()..];
        let Some(end) = after.find("-->") else {
            break;
        };
        let payload = after[..end].trim();
        if let Ok(val) = serde_json::from_str::<Value>(payload)
            && val["commit_sha"].as_str() == Some(head)
        {
            return true;
        }
        rest = &after[end + 3..];
    }
    false
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
