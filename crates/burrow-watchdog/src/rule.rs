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

/// Each item on a cycle of waits that can't end, and why, in words: the
/// item it waits on whose own wait comes back to it, or itself.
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
                // A name only this item answers to is its own wait, which
                // nothing else can end. One another item answers to as well
                // (a PR two sources each keep an item for) is that item's.
                .flat_map(|on| {
                    let others = on.iter().any(|&j| j != i);
                    on.iter().copied().filter(move |&j| !others || j != i)
                })
                .collect();
            to.sort_unstable();
            to.dedup();
            to
        })
        .collect();
    // Any one of an item's waits ending ends it (an await on two PRs
    // resumes on either), so only an item whose every wait is on one that
    // can't move either is trapped. A name no item answers to (a check, a
    // PR no source keeps an item for) is a way out, as is an item with one:
    // each is peeled until none is left to peel, and only what's left can
    // be on a cycle that can't end.
    let mut trapped: Vec<bool> = all
        .iter()
        .map(|r| {
            let on = &r.waiting.wait_on;
            !on.is_empty() && on.iter().all(|w| by.contains_key(&reference(w)))
        })
        .collect();
    while let Some(i) = (0..all.len()).find(|&i| trapped[i] && next[i].iter().any(|&j| !trapped[j]))
    {
        trapped[i] = false;
    }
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
    for (i, to) in next.iter().enumerate().filter(|&(i, _)| trapped[i]) {
        if let Some(&j) = to.iter().find(|&&j| reaches(j, i)) {
            let why = if j == i {
                "it waits on itself, and nothing else can end that".to_owned()
            } else {
                format!(
                    "it waits on {}, whose own wait comes back to it",
                    crate::words::line(all[j].item)
                )
            };
            out.insert(i, why);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{Kind, Read, Verdict, github, judge, reference};
    use crate::PROJ;
    use crate::watch::{Item, Waiting};

    /// An item as a test gives it: source, key, link, what it waits on, and
    /// whether it's paused.
    type Given<'a> = (&'a str, &'a str, Option<&'a str>, &'a [&'a str], bool);

    /// What the rule says of each item, each far from its deadline and
    /// released by nothing, so a cycle is all it can find.
    fn judged(items: &[Given]) -> Vec<Verdict> {
        let kept: Vec<(Item, Waiting)> = items
            .iter()
            .map(|&(_, key, link, on, paused)| {
                let item = Item {
                    what: key.into(),
                    due: 1e12,
                    link: link.map(Into::into),
                    ..Item::default()
                };
                let waiting = Waiting {
                    wait_on: on.iter().map(|&w| w.into()).collect(),
                    paused: paused.then(|| "the owner's pause".into()),
                    ..Waiting::default()
                };
                (item, waiting)
            })
            .collect();
        let all: Vec<Read> = items
            .iter()
            .zip(&kept)
            .map(|(&(source, key, ..), (item, waiting))| Read {
                source,
                key,
                item,
                waiting,
            })
            .collect();
        judge(&all, 300.0, 0.0)
    }

    fn cant_end(v: &Verdict) -> Option<&str> {
        match v {
            Verdict::Stall(Kind::CantEnd, why) => Some(why),
            _ => None,
        }
    }

    // A wait on its own wait is a cycle of one: a job on itself, or a PR's
    // item on that PR when no other item is it. A PR another source keeps
    // an item for too is that item, and waiting on it is no cycle, even
    // when that item can't move either: it waits on a cycle from outside.
    #[test]
    fn a_wait_on_itself_cant_end() {
        const PR: &str = "https://github.com/sam/r/pull/7";
        const ITSELF: Option<&str> = Some("it waits on itself, and nothing else can end that");
        let got = judged(&[
            (PROJ, "a", Some(PR), &["job:a"], false),
            ("flow", "sam/r#7", Some(PR), &[PR], false),
        ]);
        for v in &got {
            assert_eq!(cant_end(v), ITSELF, "{got:?}");
        }
        let got = judged(&[
            ("flow", "sam/r#7", Some(PR), &["sam/r#7"], false),
            ("steward", "7", Some(PR), &["job:a"], false),
            (PROJ, "a", None, &["job:a"], false),
        ]);
        assert!(matches!(got[0], Verdict::Waiting(_)), "{got:?}");
        assert!(matches!(got[1], Verdict::Waiting(_)), "{got:?}");
        assert_eq!(cant_end(&got[2]), ITSELF, "{got:?}");
    }

    // Around three jobs, each on the cycle can't end, and one that waits on
    // the cycle without being on it is left to its deadline. A cycle through
    // a paused job is one still: the pause lifted, its wait comes back.
    #[test]
    fn a_cycle_of_more_and_one_through_a_pause() {
        let got = judged(&[
            (PROJ, "a", None, &["job:b"], false),
            (PROJ, "b", None, &["job:c"], false),
            (PROJ, "c", None, &["job:a"], false),
            (PROJ, "d", None, &["job:a"], false),
        ]);
        for v in &got[..3] {
            assert!(
                cant_end(v).is_some_and(|why| why.contains("whose own wait comes back to it")),
                "{got:?}"
            );
        }
        assert!(matches!(got[3], Verdict::Waiting(_)), "{got:?}");
        let got = judged(&[
            (PROJ, "a", None, &["job:b"], false),
            (PROJ, "b", None, &["job:a"], true),
        ]);
        assert!(cant_end(&got[0]).is_some(), "{got:?}");
        assert!(matches!(got[1], Verdict::Paused(_)), "{got:?}");
    }

    // An await ends with any one of its targets. A job on two, one waiting
    // back on it and one that can move (a PR no source keeps, or a job that
    // waits on nothing it names), can end, and so can the one waiting on it.
    // On two that both wait back on it, none of the three can.
    #[test]
    fn an_await_on_two_ends_with_either() {
        for y in ["sam/r#9", "job:y"] {
            let got = judged(&[
                (PROJ, "j", None, &["job:x", y], false),
                (PROJ, "x", None, &["job:j"], false),
                (PROJ, "y", None, &[], false),
            ]);
            assert!(
                got.iter().all(|v| matches!(v, Verdict::Waiting(_))),
                "{y}: {got:?}"
            );
        }
        let got = judged(&[
            (PROJ, "j", None, &["job:x", "job:y"], false),
            (PROJ, "x", None, &["job:j"], false),
            (PROJ, "y", None, &["job:j"], false),
        ]);
        assert!(got.iter().all(|v| cant_end(v).is_some()), "{got:?}");
    }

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
