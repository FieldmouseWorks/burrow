//! What the PR review connector last said of a PR's head, read from its
//! summary comment (`codex-review-state:v1` naming the commit, status, and
//! findings flag) and inline finding reviews naming the commit. Only the
//! connector's own posts count, since anyone can write the marks.
//!
//! Each push is reviewed independently, so a head is clean only once a review
//! of that exact commit finished with nothing found. A PR retargeted or
//! edited after its head was pushed is `changed`: its review cannot settle it
//! alone without judging the new diff or description.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Whether `actor` (as GraphQL gives it) matches any configured review
/// author login (in REST `NAME[bot]` form). Empty when none are configured.
pub fn is_review_author(actor: &Value, review_authors: &[String]) -> bool {
    let who = login(actor);
    !who.is_empty() && review_authors.iter().any(|a| a.eq_ignore_ascii_case(&who))
}

/// A GraphQL actor login normalized to REST format (`NAME[bot]` for bots).
pub fn login(actor: &Value) -> String {
    let Some(name) = actor["login"].as_str() else {
        return String::new();
    };
    if actor["__typename"] == "Bot" {
        format!("{name}[bot]")
    } else {
        name.to_string()
    }
}

/// GitHub's RFC 3339 timestamp, in seconds.
pub fn ts(at: &str) -> Result<f64, String> {
    let t: jiff::Timestamp = at
        .parse()
        .map_err(|e| format!("GitHub's time {at:?}: {e}"))?;
    Ok(t.as_millisecond() as f64 / 1000.0)
}

/// What a caller hands `said`: the PR's head, reviews, comments, and edit times.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    pub head: String,
    pub reviews: Vec<Review>,
    pub comments: Vec<Comment>,
    /// When its description was last edited (GraphQL's `lastEditedAt`).
    #[serde(default)]
    pub edited: Option<String>,
    /// When it was last retargeted (its last `BaseRefChangedEvent`).
    #[serde(default)]
    pub retargeted: Option<String>,
    /// When GitHub received its head, in seconds, or null if unknown.
    #[serde(default)]
    pub pushed: Option<f64>,
}

/// One of a PR's reviews, as GraphQL gives it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    /// Who posted it (null for a deleted account).
    #[serde(default)]
    pub author: Value,
    pub body: Option<String>,
    /// The commit it's on.
    pub commit: Option<Commit>,
    pub submitted_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Commit {
    pub oid: String,
}

/// One of a PR's comments, as GraphQL gives it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    #[serde(default)]
    pub author: Value,
    pub body: Option<String>,
    pub updated_at: Option<String>,
}

/// What the connector last said of the head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Nothing about this head yet, or nothing that's a verdict or a
    /// review under way (a summary that ended with no word on findings).
    None,
    /// A review of this head is under way.
    Running,
    Clean,
    Findings,
}

/// The connector's verdict on the PR.
#[derive(Debug, PartialEq, Serialize)]
pub struct Said {
    /// What it last said of this head.
    pub verdict: Verdict,
    /// When it said it, in seconds (0 with nothing).
    pub at: f64,
    /// Its reviews of the PR that had findings, at any head: each one is a
    /// round.
    pub rounds: u64,
    /// Whether the PR was retargeted or its description edited after its
    /// head was pushed (or at some time when GitHub can't say when it was
    /// pushed).
    pub changed: bool,
}

/// The summary's statuses for a review under way: only these are `Running`.
const IN_FLIGHT: [&str; 1] = ["running"];

/// The summary comment's state for one kind of review.
#[derive(Debug, Deserialize)]
struct State {
    commit_sha: Option<String>,
    status: Option<String>,
    has_any_findings: Option<bool>,
}

/// What the configured `review_authors` last said of the PR as it is now.
/// Fails on a malformed timestamp.
pub fn said(asked: &Asked, review_authors: &[String]) -> Result<Said, String> {
    let state = Regex::new(r"(?s)<!-- codex-review-state:v1 (\{.*?\}) -->").expect("pattern");
    let receipt = Regex::new(r"Reviewed commit:\*\*\s*`([0-9a-f]{7,40})`").expect("pattern");
    let when = |t: &Option<String>| match t.as_deref() {
        None | Some("") => Ok(0.0),
        Some(t) => ts(t),
    };
    let since = when(&asked.edited)?.max(when(&asked.retargeted)?);
    let mut s = Said {
        verdict: Verdict::None,
        at: 0.0,
        rounds: 0,
        changed: since > 0.0 && asked.pushed.is_none_or(|p| since >= p),
    };
    let mut saw = |verdict, at: f64| {
        if at >= s.at {
            s.verdict = verdict;
            s.at = at;
        }
    };
    for c in &asked.comments {
        if !is_review_author(&c.author, review_authors) {
            continue;
        }
        let Some(m) = c.body.as_deref().and_then(|b| state.captures(b)) else {
            continue;
        };
        let Ok(all) = serde_json::from_str::<Value>(&m[1]) else {
            continue;
        };
        let Ok(code) = serde_json::from_value::<State>(all["code_review"].clone()) else {
            continue;
        };
        if code.commit_sha.as_deref() != Some(asked.head.as_str()) {
            continue;
        }
        let verdict = match (code.status.as_deref(), code.has_any_findings) {
            (Some("completed"), Some(false)) => Verdict::Clean,
            (Some("completed"), Some(true)) => Verdict::Findings,
            (Some(s), _) if IN_FLIGHT.contains(&s) => Verdict::Running,
            // Ended with no word on findings (completed with them null, as
            // on Conary#511), failed, or an unknown state: nothing said of the
            // head. Calling it running stalled the PR with nothing under way.
            _ => continue,
        };
        saw(verdict, when(&c.updated_at)?);
    }
    for r in &asked.reviews {
        if !is_review_author(&r.author, review_authors) {
            continue;
        }
        let Some(read) = r.body.as_deref().and_then(|b| receipt.captures(b)) else {
            continue;
        };
        s.rounds += 1;
        // A receipt names only a prefix of the commit, so it counts only on
        // the commit the review is on: findings there, never clean (the
        // summary says that).
        let on = r.commit.as_ref().map(|c| c.oid.as_str());
        if on == Some(asked.head.as_str()) && asked.head.starts_with(&read[1]) {
            let at = when(&r.submitted_at)?;
            if at >= s.at {
                s.verdict = Verdict::Findings;
                s.at = at;
            }
        }
    }
    Ok(s)
}

#[cfg(test)]
#[path = "verdict_tests.rs"]
mod tests;
