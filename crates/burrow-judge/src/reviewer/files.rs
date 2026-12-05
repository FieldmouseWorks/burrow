//! Where a thread can go: each file the PR changes, as GitHub lists them
//! (`GET pulls/N/files`, every page), with the lines its review comments
//! take on each side. Names come from GitHub's list, never out of a diff's
//! text, and the lines from each file's own patch.

use std::collections::BTreeSet;

use serde_json::Value;

/// A file the PR changes, and the lines a thread can go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub name: String,
    /// The head's side: lines added or kept as context.
    pub right: BTreeSet<u64>,
    /// The base's side: lines the PR deletes.
    pub left: BTreeSet<u64>,
}

impl File {
    /// Whether no thread can go on any line of it: a rename or mode change
    /// alone, a binary file, or one too big for GitHub to give its patch.
    pub fn bare(&self) -> bool {
        self.right.is_empty() && self.left.is_empty()
    }
}

/// Why the files can't be read: no review goes up, since read wrong a
/// finding could have nowhere to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread(pub String);

/// Each file in `pages` (the list pages GitHub gave, in order), or why
/// they can't be read: anything but a list of objects with a file name
/// each.
pub fn read(pages: &[Value]) -> Result<Vec<File>, Unread> {
    let mut out = vec![];
    for page in pages {
        let list = page
            .as_array()
            .ok_or_else(|| Unread("a page of the PR's files isn't a list".into()))?;
        for f in list {
            let name = f
                .get("filename")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| Unread("a file of the PR's has no name".into()))?;
            let (right, left) = match f.get("patch") {
                None | Some(Value::Null) => Default::default(),
                Some(Value::String(p)) => lines(p),
                Some(_) => return Err(Unread(format!("{name}'s patch isn't text"))),
            };
            out.push(File {
                name: name.to_owned(),
                right,
                left,
            });
        }
    }
    Ok(out)
}

/// A patch's lines on each side: the head's (context and added) and the
/// base's deleted ones, each counted from its hunk's start. A hunk whose
/// header can't be read counts none.
fn lines(patch: &str) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let (mut right, mut left) = (BTreeSet::new(), BTreeSet::new());
    let mut at: Option<(u64, u64)> = None;
    for x in patch.split('\n') {
        if let Some(head) = x.strip_prefix("@@ ") {
            at = start(head);
            continue;
        }
        let Some((old, new)) = at.as_mut() else {
            continue;
        };
        match x.chars().next() {
            Some('+') => {
                right.insert(*new);
                *new += 1;
            }
            Some('-') => {
                left.insert(*old);
                *old += 1;
            }
            Some(' ') => {
                right.insert(*new);
                *old += 1;
                *new += 1;
            }
            // "\ No newline at end of file", or the patch's end.
            _ => {}
        }
    }
    (right, left)
}

/// Where a hunk starts on each side, from its header after `@@ `:
/// `-OLD[,N] +NEW[,N] @@`.
fn start(head: &str) -> Option<(u64, u64)> {
    let mut parts = head.split(' ');
    let number = |s: &str| s.split(',').next()?.parse::<u64>().ok();
    let old = number(parts.next()?.strip_prefix('-')?)?;
    let new = number(parts.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
