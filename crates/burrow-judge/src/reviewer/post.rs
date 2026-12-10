//! A look's answer as what goes up on the PR, in Conary's own reviewer
//! protocol (its `flow/reviews/marker.rs`, the `conary` adapter): with
//! findings, one review on the head whose body opens with the receipt and
//! that holds a thread for each finding that blocks, then the state comment
//! saying it's done and found something; with none, the state comment
//! alone, so a clean look spends no round. Nothing ever says `running`: a
//! look that never ends must leave the head with no word, which the flow
//! asks again for and tells the owner of.
//!
//! The plan is made whole before anything goes up: a finding with no line
//! GitHub would take moves to one it will, saying where it's about, since
//! one bad position turns the whole review away. Only a PR with no line to
//! go on at all has no plan, and then nothing is posted.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::reviewer::answer::{Answer, Finding};
use crate::reviewer::files::File;

/// The state comment's mark: the reviewer's word on a head.
pub const STATE: &str = "conary-review-state:v1";
/// The receipt's mark: a review on a head that holds findings.
pub const RECEIPT: &str = "conary-review-receipt:v1";

/// The most of a look's text any one field carries up, in characters.
const LIMIT: usize = 6000;
/// The most of a title or a path that goes up, on its one line.
const TITLE: usize = 200;
/// The most P3 notes the state comment lists, the rest counted: with the
/// limits above, what goes up stays well inside GitHub's 65,536 characters
/// for a comment, which would refuse the state comment, and with it the
/// look's word, whole.
const NOTES: usize = 20;

/// What goes up for one look, in this order: the review, if there is one,
/// then the state comment. Each only while the PR's head is still `head`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// `POST repos/OWNER/REPO/pulls/N/reviews`'s body.
    pub review: Option<Value>,
    /// `POST repos/OWNER/REPO/issues/N/comments`'s `body`.
    pub state: String,
    /// What the state comment says: the answer found what holds the merge.
    pub blocks: bool,
}

/// Why a look's answer has no plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unplanned {
    /// The head isn't a full commit id, which the flow compares exactly.
    Head(String),
    /// It found what holds the merge, and the PR has no line a thread can go
    /// on: posting the receipt without threads would read as answered.
    Nowhere,
}

/// The plan for `answer`, read at `head`, on a PR that changes `files`.
pub fn plan(head: &str, answer: &Answer, files: &[File]) -> Result<Plan, Unplanned> {
    let is_hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    if !(head.len() == 40 || head.len() == 64) || !head.chars().all(is_hex) {
        return Err(Unplanned::Head(head.chars().take(80).collect()));
    }
    let short = &head[..7];
    let blocking: Vec<&Finding> = answer
        .findings
        .iter()
        .filter(|f| f.severity.blocks())
        .collect();
    let notes: Vec<&Finding> = answer
        .findings
        .iter()
        .filter(|f| !f.severity.blocks())
        .collect();
    let review = if blocking.is_empty() {
        None
    } else {
        let mut comments = vec![];
        for f in &blocking {
            comments.push(thread(f, files).ok_or(Unplanned::Nowhere)?);
        }
        let n = blocking.len();
        let count = if n == 1 {
            "1 finding".to_string()
        } else {
            format!("{n} findings")
        };
        let body = format!(
            "{}\n\n**Review** of {short}: {count}. Fix or answer each, then resolve its thread.",
            mark(RECEIPT, &format!(r#"{{"commit_sha":"{head}"}}"#)),
        );
        Some(json!({
            "commit_id": head,
            "event": "COMMENT",
            "body": body,
            "comments": comments,
        }))
    };
    let blocks = review.is_some();
    let said = if blocks {
        "found what holds the merge: each finding is a thread on the review."
    } else {
        "nothing found that holds the merge."
    };
    let mut state = format!(
        "{}\n\n**Review** of {short}: {said}\n\n{}",
        mark(
            STATE,
            &format!(
                r#"{{"commit_sha":"{head}","status":"completed","has_any_findings":{blocks}}}"#
            )
        ),
        quiet(&answer.summary),
    );
    if !notes.is_empty() {
        state.push_str("\n\nNoted, holding nothing up:");
        for f in notes.iter().take(NOTES) {
            state.push_str(&format!(
                "\n- `{}`{}: {} {}",
                one_line(&quiet(&f.path)),
                f.line.map(|l| format!(":{l}")).unwrap_or_default(),
                f.severity.tag(),
                one_line(&quiet(&f.title)),
            ));
        }
        if notes.len() > NOTES {
            state.push_str(&format!("\n- and {} more.", notes.len() - NOTES));
        }
    }
    Ok(Plan {
        review,
        state,
        blocks,
    })
}

/// A mark as Conary finds it: `<!-- MARK PAYLOAD -->`, first in its body.
fn mark(name: &str, payload: &str) -> String {
    format!("<!-- {name} {payload} -->")
}

/// A finding's thread: on its own line if GitHub takes one there, else the
/// nearest line of its file that it does, else a line of the first file
/// that has one, the body saying where it's about. None with no line
/// anywhere.
fn thread(f: &Finding, files: &[File]) -> Option<Value> {
    let place = |file: &File, want: Option<u64>| -> Option<(u64, &'static str)> {
        let near = |lines: &std::collections::BTreeSet<u64>| match want {
            Some(w) if lines.contains(&w) => Some(w),
            Some(w) => lines.iter().copied().min_by_key(|l| l.abs_diff(w)),
            None => lines.first().copied(),
        };
        near(&file.right)
            .map(|l| (l, "RIGHT"))
            .or_else(|| file.left.first().map(|l| (*l, "LEFT")))
    };
    let own = files.iter().find(|x| x.name == f.path && !x.bare());
    let (file, (line, side)) = match own {
        Some(file) => (file, place(file, f.line)?),
        None => {
            let file = files.iter().find(|x| !x.bare())?;
            (file, place(file, None)?)
        }
    };
    let mut body = format!(
        "{} {}\n\n{}\n\n**A complete fix covers:** {}",
        f.severity.tag(),
        one_line(&quiet(&f.title)),
        quiet(&f.body),
        quiet(&f.covers),
    );
    let about = format!(
        "`{}`{}",
        one_line(&quiet(&f.path)),
        f.line.map(|l| format!(" line {l}")).unwrap_or_default()
    );
    if own.is_none() {
        body.push_str(&format!(
            "\n\n(About {about}, where the PR has no line a thread can go on.)"
        ));
    } else if side == "LEFT" || f.line.is_some_and(|l| l != line) {
        body.push_str(&format!("\n\n(About {about}.)"));
    }
    Some(json!({"path": file.name, "line": line, "side": side, "body": body}))
}

/// A title or a path as it goes up, once [`quiet`]: on one line, cut to
/// [`TITLE`]. Cutting what's quiet can't make a mark or a mention again.
fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut: String = line.chars().take(TITLE).collect();
    if cut.len() < line.len() {
        cut.push('…');
    }
    cut
}

/// Model text as it may go up: cut to [`LIMIT`], with no @-mention that
/// would notify anyone and no `<!--` that could open a mark of its own.
pub fn quiet(text: &str) -> String {
    let text = text.trim();
    let mut cut: String = text.chars().take(LIMIT).collect();
    if cut.len() < text.len() {
        cut.push('…');
    }
    let mut out = String::with_capacity(cut.len());
    let mut chars = cut.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '@'
            && chars
                .peek()
                .is_some_and(|n| n.is_alphanumeric() || *n == '_' || *n == '-')
        {
            out.push('\u{200b}');
        }
    }
    out.replace("<!--", "&lt;!--")
}

#[cfg(test)]
#[path = "post_tests.rs"]
mod tests;
