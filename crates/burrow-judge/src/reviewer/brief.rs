//! What a look is told: burrow-brief's review brief (never a copy of its
//! text), with where this reviewer lays the head, its base and the change
//! out, and its own earlier findings on the PR with their replies.

pub use burrow_producer::brief::Pass;
use burrow_producer::brief::{Review, quote};

/// Where the PR's head is checked out in the look's folder.
pub const HEAD: &str = "head";
/// Where the commit the PR branched off is checked out.
pub const BASE: &str = "base";
/// The change, from the base to the head.
pub const DIFF: &str = "changes.diff";
/// The fix's own change, from an earlier reviewed head to the current head.
pub const FIX_DIFF: &str = "fix.diff";

/// One of the reviewer's earlier threads on the PR, as the look is shown
/// it. Only the reviewer's own threads, and only the replies of accounts
/// the flow trusts to answer (its own, and the PR's authors'), are given:
/// whoever else commented, the look never reads it as an answer.
pub struct Earlier<'a> {
    pub path: &'a str,
    pub line: Option<u64>,
    /// The thread's first comment, as the reviewer posted it.
    pub said: &'a str,
    pub replies: &'a [&'a str],
}

/// What the look reads, from the PR's facts: `brief` with the layout and
/// the earlier threads filled in.
pub struct Look<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub number: u64,
    pub title: &'a str,
    pub base: &'a str,
    /// The PR's description, as it is now.
    pub body: &'a str,
    pub rules: &'a str,
    pub house: &'a str,
    pub secret: &'a [String],
    pub earlier: &'a [Earlier<'a>],
}

/// The look's whole brief, for the full first-pass review.
pub fn brief(l: &Look) -> String {
    brief_pass(l, Pass::Full)
}

/// The look's whole brief for `pass`: including `fix.diff` in the layout
/// when checking a pushed fix since an earlier reviewed head.
pub fn brief_pass(l: &Look, pass: Pass) -> String {
    let layout = match pass {
        Pass::CheckFix {
            has_fix_diff: true, ..
        } => format!(
            "The PR's head is checked out in {HEAD}/, the commit it branched off {} at in {BASE}/, {DIFF} is the full PR change, and {FIX_DIFF} is the fix diff since the earlier reviewed commit.",
            l.base
        ),
        _ => format!(
            "The PR's head is checked out in {HEAD}/, the commit it branched off {} at in {BASE}/, and {DIFF} is the change between them.",
            l.base
        ),
    };
    burrow_producer::brief::review_pass(
        &Review {
            owner: l.owner,
            repo: l.repo,
            number: l.number,
            title: l.title,
            base: l.base,
            layout: &layout,
            body: l.body,
            rules: l.rules,
            house: l.house,
            secret: l.secret,
            prior: &earlier(l.earlier),
        },
        pass,
    )
}

/// The earlier threads, each its path and what it said, quoted, then its
/// replies, each quoted under it: none of it reads as the brief going on,
/// the path a PR's author chose included.
fn earlier(threads: &[Earlier]) -> String {
    let mut out = vec![];
    for t in threads {
        out.push(match t.line {
            Some(l) => format!("- A thread on line {l} of:"),
            None => "- A thread on the file:".into(),
        });
        out.push(indent(&quote(t.path), "  "));
        out.push("  It said:".into());
        out.push(indent(&quote(t.said), "  "));
        for r in t.replies {
            out.push("  Reply:".into());
            out.push(indent(&quote(r), "    "));
        }
    }
    out.join("\n")
}

fn indent(text: &str, by: &str) -> String {
    text.lines()
        .map(|l| format!("{by}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Parameters describing the review ask being formatted into a brief prompt.
pub struct PromptAsk<'a> {
    pub owner: &'a str,
    pub repo: &'a str,
    pub pr: u64,
    pub head: &'a str,
    pub since: Option<&'a str>,
}

/// Build the full pass-1 or pass-2 prompt from the PR metadata, snapshot, and earlier threads.
pub fn render_prompt(
    ask: &PromptAsk<'_>,
    pull: &crate::reviewer::github::Pull,
    snap: &crate::reviewer::snapshot::Snapshot,
    earlier: &[crate::reviewer::github::OwnedEarlier],
) -> String {
    let reply_slices: Vec<Vec<&str>> = earlier
        .iter()
        .map(|e| e.replies.iter().map(String::as_str).collect())
        .collect();
    let earlier_refs: Vec<Earlier<'_>> = earlier
        .iter()
        .zip(&reply_slices)
        .map(|(e, r)| Earlier {
            path: &e.path,
            line: e.line,
            said: &e.said,
            replies: r,
        })
        .collect();
    let pass = match ask.since {
        Some(s) if s == ask.head => Pass::CheckFix {
            since: s,
            has_fix_diff: false,
        },
        Some(s) if snap.has_fix_diff => Pass::CheckFix {
            since: s,
            has_fix_diff: true,
        },
        _ => Pass::Full,
    };
    let (repo_owner, _repo_name) = ask.repo.split_once('/').unwrap_or((ask.owner, ask.repo));
    brief_pass(
        &Look {
            owner: if ask.owner.trim().is_empty() {
                repo_owner
            } else {
                ask.owner
            },
            repo: ask.repo,
            number: ask.pr,
            title: &pull.title,
            base: &pull.base_ref,
            body: &pull.body,
            rules: &snap.rules,
            house: &snap.house,
            secret: &snap.secret,
            earlier: &earlier_refs,
        },
        pass,
    )
}

#[cfg(test)]
#[path = "brief_tests.rs"]
mod tests;
