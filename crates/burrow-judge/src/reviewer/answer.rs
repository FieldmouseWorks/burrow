//! What a look answers, read whole or not at all: a list of findings and a
//! summary, each finding with everything the brief asks of it. Anything
//! else, a missing list included, is no review, never a clean one, so a
//! look that can't be read says nothing.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How much a finding holds a merge up, as the brief grades it
/// (`burrow_producer::brief::review`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    P0,
    P1,
    P2,
    P3,
}

impl Severity {
    /// Its tag, as Conary's reviewer protocol reads it from a thread.
    pub fn tag(self) -> &'static str {
        match self {
            Self::P0 => "[P0]",
            Self::P1 => "[P1]",
            Self::P2 => "[P2]",
            Self::P3 => "[P3]",
        }
    }

    /// Whether it goes up as a thread, which holds the merge until it's
    /// fixed or answered. A P3 goes in the summary only.
    pub fn blocks(self) -> bool {
        self != Self::P3
    }
}

/// One finding, as the answer gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub path: String,
    /// The line at the head it's about, or none (`null`) for the file as a
    /// whole. The key is required all the same, as `schema()` says: serde
    /// would read a missing `Option` as none.
    #[serde(deserialize_with = "required")]
    pub line: Option<u64>,
    pub severity: Severity,
    pub title: String,
    pub body: String,
    /// What a complete fix has to hold.
    pub covers: String,
}

/// An `Option` whose key must be there, `null` or not.
fn required<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Option::deserialize(d)
}

/// A look's whole answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub findings: Vec<Finding>,
    pub summary: String,
}

impl Answer {
    /// Whether it found anything that holds the merge: what the state
    /// comment says, from the answer itself, never from what GitHub took.
    pub fn blocks(&self) -> bool {
        self.findings.iter().any(|f| f.severity.blocks())
    }
}

/// Why an answer is no review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotAReview(pub String);

impl std::fmt::Display for NotAReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not a review: {}", self.0)
    }
}

/// The answer in `text`, or why it's no review: anything but exactly the
/// object the brief asks for, with a path that names a file in the
/// repository, a line from 1, and a title, body and summary that say
/// something. A finding that holds the merge must say what its fix covers.
pub fn read(text: &str) -> Result<Answer, NotAReview> {
    let answer: Answer =
        serde_json::from_str(text.trim()).map_err(|e| NotAReview(e.to_string()))?;
    if answer.summary.trim().is_empty() {
        return Err(NotAReview("its summary is empty".into()));
    }
    for (n, f) in answer.findings.iter().enumerate() {
        let n = n + 1;
        if !relative(&f.path) {
            return Err(NotAReview(format!(
                "finding {n}'s path isn't one in the repository: {:?}",
                f.path
            )));
        }
        if f.line == Some(0) {
            return Err(NotAReview(format!("finding {n}'s line is 0")));
        }
        if f.title.trim().is_empty() || f.body.trim().is_empty() {
            return Err(NotAReview(format!("finding {n} has no title or no body")));
        }
        if f.severity.blocks() && f.covers.trim().is_empty() {
            return Err(NotAReview(format!(
                "finding {n} doesn't say what its fix covers"
            )));
        }
    }
    Ok(answer)
}

/// A path from the repository's root that stays in it.
fn relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains(['\0', '\n', '\r', '\\'])
        && path
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// The answer's shape as JSON Schema, for an engine that's held to one: the
/// same shape [`read`] takes, which still checks what a schema can't.
pub fn schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["findings", "summary"],
        "properties": {
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "line", "severity", "title", "body", "covers"],
                    "properties": {
                        "path": {"type": "string", "minLength": 1},
                        "line": {"type": ["integer", "null"], "minimum": 1},
                        "severity": {"enum": ["P0", "P1", "P2", "P3"]},
                        "title": {"type": "string", "minLength": 1},
                        "body": {"type": "string", "minLength": 1},
                        "covers": {"type": "string"}
                    }
                }
            },
            "summary": {"type": "string", "minLength": 1}
        }
    })
}

#[cfg(test)]
#[path = "answer_tests.rs"]
mod tests;
