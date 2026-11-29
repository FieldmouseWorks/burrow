//! What a look is told: burrow-brief's review brief (never a copy of its
//! text), with where this reviewer lays the head, its base and the change
//! out, and its own earlier findings on the PR with their replies.

use burrow_brief::{Review, quote};

/// Where the PR's head is checked out in the look's folder.
pub const HEAD: &str = "head";
/// Where the commit the PR branched off is checked out.
pub const BASE: &str = "base";
/// The change, from the base to the head.
pub const DIFF: &str = "changes.diff";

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

/// The look's whole brief.
pub fn brief(l: &Look) -> String {
    let layout = format!(
        "The PR's head is checked out in {HEAD}/, the commit it branched off {} at in {BASE}/, and {DIFF} is the change between them.",
        l.base
    );
    burrow_brief::review(&Review {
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
    })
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

#[cfg(test)]
#[path = "brief_tests.rs"]
mod tests;
