//! Bounded GitHub REST reads for `burrow-reviewer` via `burrow-github`:
//! PR head/base metadata, paginated PR file patches, owned prior review threads
//! filtered to trusted reply accounts, and high-water mark IDs for idempotent
//! crash recovery.

use crate::reviewer::config::{FlowAccounts, is_sha};
use crate::reviewer::files::{self, File};
use burrow_github::{Api, call, pages};
use serde_json::Value;
use std::collections::BTreeMap;

/// PR state fetched from `GET repos/{repo}/pulls/{pr}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pull {
    pub base_sha: String,
    pub base_ref: String,
    pub head_sha: String,
    pub title: String,
    pub body: String,
    pub open: bool,
}

/// One owned earlier review thread with only trusted replies preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedEarlier {
    pub path: String,
    pub line: Option<u64>,
    pub said: String,
    pub replies: Vec<String>,
}

/// Read PR metadata from GitHub and validate commit SHAs and base branch ref.
pub fn read_pull(api: &mut dyn Api, repo: &str, pr: u64) -> Result<Pull, String> {
    let val = call(api, "GET", &format!("repos/{repo}/pulls/{pr}"), None, None)
        .and_then(|r| r.json())
        .map_err(|e| format!("{repo}#{pr} can't be read: {e}"))?;

    let base_sha = val["base"]["sha"]
        .as_str()
        .filter(|s| is_sha(s))
        .ok_or_else(|| format!("{repo}#{pr} has invalid base.sha"))?
        .to_owned();
    let base_ref = val["base"]["ref"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("{repo}#{pr} has no base.ref"))?
        .to_owned();
    let head_sha = val["head"]["sha"]
        .as_str()
        .filter(|s| is_sha(s))
        .ok_or_else(|| format!("{repo}#{pr} has invalid head.sha"))?
        .to_owned();
    let title = val["title"]
        .as_str()
        .ok_or_else(|| format!("{repo}#{pr} has no title"))?
        .to_owned();
    let body = val["body"].as_str().unwrap_or("").to_owned();
    let open = val["state"].as_str() == Some("open");

    Ok(Pull {
        base_sha,
        base_ref,
        head_sha,
        title,
        body,
        open,
    })
}

/// Read all paginated PR file diffs via `GET repos/{repo}/pulls/{pr}/files`.
pub fn read_files(api: &mut dyn Api, repo: &str, pr: u64) -> Result<Vec<File>, String> {
    let raw = pages(api, &format!("repos/{repo}/pulls/{pr}/files?per_page=100"))
        .map_err(|e| format!("{repo}#{pr}'s files can't be read: {e}"))?;
    files::read(&raw).map_err(|e| format!("{repo}#{pr}: {}", e.0))
}

/// Flatten paginated array responses into objects, failing if any page isn't an
/// array so truncated/malformed JSON never silently drops items.
pub(crate) fn flatten_pages(what: &str, page_list: Vec<Value>) -> Result<Vec<Value>, String> {
    let mut items = Vec::new();
    for page in page_list {
        let arr = page
            .as_array()
            .ok_or_else(|| format!("{what}: GitHub page is not a JSON array"))?;
        items.extend(arr.iter().cloned());
    }
    Ok(items)
}

/// Read review comments (`pulls/{pr}/comments`), keeping only root threads opened
/// by configured reviewer accounts (`accounts.is_reviewer`) and only replies by
/// accounts the flow trusts (`accounts.is_trusted_reply`), sorted chronologically.
pub fn read_earlier_threads(
    api: &mut dyn Api,
    repo: &str,
    pr: u64,
    accounts: &FlowAccounts,
) -> Result<Vec<OwnedEarlier>, String> {
    let page_list = pages(
        api,
        &format!("repos/{repo}/pulls/{pr}/comments?per_page=100"),
    )
    .map_err(|e| format!("{repo}#{pr}'s review threads can't be read: {e}"))?;
    let items = flatten_pages(&format!("{repo}#{pr} comments"), page_list)?;

    let mut roots: BTreeMap<u64, OwnedEarlier> = BTreeMap::new();
    let mut pending_replies: Vec<(u64, u64, String)> = Vec::new();

    for c in &items {
        let Some(id) = c["id"].as_u64() else {
            continue;
        };
        let uid = c["user"]["id"].as_u64();
        let body = c["body"].as_str().unwrap_or("");

        if let Some(parent_id) = c["in_reply_to_id"].as_u64() {
            if uid.is_some_and(|u| accounts.is_trusted_reply(u)) {
                pending_replies.push((id, parent_id, body.to_owned()));
            }
            continue;
        }

        if !uid.is_some_and(|u| accounts.is_reviewer(u)) {
            continue;
        }
        let Some(path) = c["path"].as_str().filter(|p| !p.is_empty()) else {
            continue;
        };
        let line = c["line"].as_u64().or_else(|| c["original_line"].as_u64());
        roots.insert(
            id,
            OwnedEarlier {
                path: path.to_owned(),
                line,
                said: body.to_owned(),
                replies: Vec::new(),
            },
        );
    }

    pending_replies.sort_by_key(|(id, _, _)| *id);
    for (_id, parent_id, body) in pending_replies {
        if let Some(root) = roots.get_mut(&parent_id) {
            root.replies.push(body);
        }
    }

    Ok(roots.into_values().collect())
}

/// High-water mark `(max_review_id, max_comment_id)` on `repo#pr` before
/// recording a durable pending post.
pub fn latest_ids(api: &mut dyn Api, repo: &str, pr: u64) -> Result<(u64, u64), String> {
    let review_pages = pages(
        api,
        &format!("repos/{repo}/pulls/{pr}/reviews?per_page=100"),
    )
    .map_err(|e| format!("{repo}#{pr}'s reviews can't be read: {e}"))?;
    let reviews = flatten_pages(&format!("{repo}#{pr} reviews"), review_pages)?;
    let max_review = reviews
        .iter()
        .filter_map(|r| r["id"].as_u64())
        .max()
        .unwrap_or(0);

    let comment_pages = pages(
        api,
        &format!("repos/{repo}/issues/{pr}/comments?per_page=100"),
    )
    .map_err(|e| format!("{repo}#{pr}'s comments can't be read: {e}"))?;
    let comments = flatten_pages(&format!("{repo}#{pr} issue comments"), comment_pages)?;
    let max_comment = comments
        .iter()
        .filter_map(|c| c["id"].as_u64())
        .max()
        .unwrap_or(0);

    Ok((max_review, max_comment))
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
