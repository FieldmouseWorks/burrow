//! The one stall rule (docs/CANON.md, "proj's design", 5): a stall is a
//! predicate over the waits the sources record, checked here for all of
//! them. A wait is stalled when it was released and the work hasn't moved
//! within the grace, when it can never end, or when it's past its deadline.
//! A wait the owner chose (a paused repo) is none of these: it's handed
//! back as a condition, shown, and never escalated.
//!
//! What ends a wait is its source's to check (proj's `Wait::ended`): a
//! source says what it found beside each item ([`Waiting`]), and the rule
//! reads that and nothing else of the source. Only a cycle is the rule's own
//! to find, since only the rule reads every source: a wait on a PR whose
//! own wait names the job that waits on it is one, wherever each is kept.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::PROJ;
use crate::watch::{Item, Waiting};
use crate::words::clock;

/// Which of the three a stall is: the stuck role is told, and the stuck
/// issue says it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    /// Its wait can never end: a cycle, a wait on what doesn't exist, or a
    /// wait that names nothing.
    CantEnd,
    /// What ends its wait came about, and the work hasn't moved since.
    Released,
    /// Past its deadline.
    Overdue,
}

impl Kind {
    /// The kind, in words.
    pub fn says(self) -> &'static str {
        match self {
            Kind::CantEnd => "can't end",
            Kind::Released => "released but not moving",
            Kind::Overdue => "overdue",
        }
    }
}

/// What the rule says of one item.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// The owner's pause, in words: shown, never a stall.
    Paused(String),
    /// A stall, of this kind, and why, in words.
    Stall(Kind, String),
    /// Not a stall: looked at again by then.
    Waiting(f64),
}

/// One item as the rule reads it.
#[derive(Clone, Copy, Debug)]
pub struct Read<'a> {
    pub source: &'a str,
    pub key: &'a str,
    pub item: &'a Item,
    pub waiting: &'a Waiting,
}

/// The rule over every item at once (a cycle can run across sources), in
/// their order. `grace` is how long a released wait has to move.
pub fn judge(all: &[Read], grace: f64, now: f64) -> Vec<Verdict> {
    let cycles = cycles(all);
    all.iter()
        .enumerate()
        .map(|(i, r)| one(r, cycles.get(&i), grace, now))
        .collect()
}

/// One item: paused first, then each kind, the surest first.
fn one(r: &Read, cycle: Option<&String>, grace: f64, now: f64) -> Verdict {
    if let Some(why) = &r.waiting.paused {
        return Verdict::Paused(why.clone());
    }
    if let Some(why) = r.waiting.never.as_ref().or(cycle) {
        return Verdict::Stall(Kind::CantEnd, why.clone());
    }
    if let Some(at) = r.waiting.released
        && now >= at + grace
    {
        return Verdict::Stall(
            Kind::Released,
            format!(
                "what ends its wait came about at {}, and it hasn't moved since",
                clock(at)
            ),
        );
    }
    if now >= r.item.due {
        return Verdict::Stall(
            Kind::Overdue,
            format!("it should have moved on by {}", clock(r.item.due)),
        );
    }
    Verdict::Waiting(
        r.waiting
            .released
            .map_or(r.item.due, |at| r.item.due.min(at + grace)),
    )
}

/// A PR or an issue as `OWNER/REPO#N`, case-blind, from its URL or as it's
/// already written; anything else as it's written. What a source names and
/// what another links compare this way.
pub fn reference(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if let Some((repo, n)) = github(s) {
        return format!("{}#{n}", repo.to_lowercase());
    }
    s.to_owned()
}

/// A GitHub PR's or issue's repo and number, from its URL
/// (`https://github.com/OWNER/REPO/pull/N`, or `/issues/N`) or `OWNER/REPO#N`.
pub fn github(s: &str) -> Option<(String, u64)> {
    named(s).map(|(repo, n, _)| (repo, n))
}

/// What a GitHub reference says it names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Names {
    /// A PR's URL.
    Pull,
    /// An issue's URL.
    Issue,
    /// `OWNER/REPO#N`: a PR or an issue, GitHub's numbers being one series.
    Either,
}

/// [`github`]'s repo and number, and what the reference says it names.
pub fn named(s: &str) -> Option<(String, u64, Names)> {
    let s = s.trim().trim_end_matches('/');
    let (repo, n, names) = match s.strip_prefix("https://github.com/") {
        Some(rest) => {
            let mut parts = rest.split('/');
            let (owner, name, kind, n) =
                (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
            let names = match kind {
                "pull" => Names::Pull,
                "issues" => Names::Issue,
                _ => return None,
            };
            if parts.next().is_some() {
                return None;
            }
            (format!("{owner}/{name}"), n, names)
        }
        None => {
            let (repo, n) = s.split_once('#')?;
            (repo.to_owned(), n, Names::Either)
        }
    };
    let (owner, name) = repo.split_once('/')?;
    let word = |w: &str| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    // Digits alone, and never 0: GitHub numbers from 1.
    let number = (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse::<u64>().ok())
        .flatten()
        .filter(|&n| n > 0)?;
    (word(owner) && word(name)).then_some((repo, number, names))
}

/// What an item is, as another's wait names it: `job:ID` for proj's job ID,
/// and a PR or issue by its link for any other source's item, which is
/// that PR's own wait. A proj job's link is only what it's about, which
/// another job may be about too, so it's never the job.
fn identity(r: &Read) -> Option<String> {
    if r.source == PROJ {
        Some(format!("job:{}", r.key))
    } else {
        r.item.link.as_deref().map(reference)
    }
}

/// Each item on a cycle of waits, and why, in words: the item it waits on
/// whose own wait comes back to it.
fn cycles(all: &[Read]) -> BTreeMap<usize, String> {
    let mut by: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, r) in all.iter().enumerate() {
        if let Some(id) = identity(r) {
            by.entry(id).or_default().push(i);
        }
    }
    let next: Vec<Vec<usize>> = all
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let mut to: Vec<usize> = r
                .waiting
                .wait_on
                .iter()
                .filter_map(|w| by.get(&reference(w)))
                .flatten()
                .copied()
                .filter(|&j| j != i)
                .collect();
            to.sort_unstable();
            to.dedup();
            to
        })
        .collect();
    let reaches = |from: usize, to: usize| {
        let mut seen = BTreeSet::from([from]);
        let mut todo = vec![from];
        while let Some(at) = todo.pop() {
            if at == to {
                return true;
            }
            todo.extend(next[at].iter().filter(|&&j| seen.insert(j)));
        }
        false
    };
    let mut out = BTreeMap::new();
    for (i, to) in next.iter().enumerate() {
        if let Some(&j) = to.iter().find(|&&j| reaches(j, i)) {
            out.insert(
                i,
                format!(
                    "it waits on {}, whose own wait comes back to it",
                    crate::words::line(all[j].item)
                ),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{github, reference};

    #[test]
    fn references() {
        for s in [
            "https://github.com/Sam/R/pull/7",
            "https://github.com/sam/r/issues/7/",
            "sam/r#7",
            " SAM/r#7 ",
        ] {
            assert_eq!(reference(s), "sam/r#7", "{s}");
        }
        assert_eq!(
            github("https://github.com/sam/r/pull/7"),
            Some(("sam/r".into(), 7))
        );
        for s in [
            "job:web-1",
            "https://github.com/sam/r/compare/a...b",
            "https://github.com/sam/r/pull/7/files",
            "https://github.com/sam/r/pull/7?w=1",
            "https://github.com/sam/r/pull/7#discussion_r1",
            "https://github.com/sam/r/pull/0",
            "https://github.com/sam/r/pull/+7",
            "sam#7",
            "sam/r#x",
            "https://example.com/sam/r/pull/7",
        ] {
            assert_eq!(github(s), None, "{s}");
            assert_eq!(reference(s), s.trim_end_matches('/'), "{s}");
        }
    }
}
