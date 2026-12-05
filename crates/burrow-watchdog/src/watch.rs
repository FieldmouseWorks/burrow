//! The sources' watch files, and what the one stall rule ([`crate::rule`])
//! finds stalled in them.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Config, Source};
use crate::rule::{Kind, Read, Verdict, judge};
use crate::words::clock;

/// What a source waits on, as its watch file has it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Item {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub what: String,
    /// What it waits on now, and since when: a new phase is progress.
    pub phase: String,
    pub since: f64,
    /// When it should have moved on by: infinite for none, which a source
    /// may leave out only when its rule has something else to read
    /// ([`entry`]), and which JSON keeps as null.
    #[serde(deserialize_with = "deadline")]
    pub due: f64,
    pub link: Option<String>,
    /// The burrow-events pass to kick for it: HANDLER[/OWNER/REPO].
    pub kick: Option<String>,
    /// A turn waiting for a slot in proj's line (proj's job_wait), which a job
    /// of its own would only join.
    #[serde(default)]
    pub line: bool,
    /// The job that takes the stuck issue (proj run --unstick): what's on
    /// that issue is its to move, so its own stall is the owner's.
    #[serde(default)]
    pub unstick: bool,
    /// What it waits on is a Claude job its source handed it to, queued or at
    /// work: out of usage, that can't move it ([`Item::needs_claude`]).
    #[serde(default)]
    pub claude: bool,
    /// Its deadline is read from local state that moves without a pass (a
    /// run's log writes), so a deadline the source wrote before then may be
    /// stale: after a kick it's a stall only once the source has written its
    /// file again ([`Overdue::at`]). It's also a run at work on the item,
    /// so no stall of the item's is over until it has ended ([`Watch`]).
    #[serde(default)]
    pub refresh: bool,
}

/// A deadline, null for none (JSON has no infinity).
fn deadline<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.unwrap_or(f64::INFINITY))
}

impl Item {
    /// Whether only a Claude can move it, a turn in proj's line or a job its
    /// source handed it to: out of usage, it's held rather than a stall. What
    /// else stalls meanwhile (a source stuck itself, a turn past its
    /// deadline) is a failure of its own.
    pub fn needs_claude(&self) -> bool {
        self.line || self.claude
    }
}

/// What a source with typed waits (proj's) says of an item's wait beside
/// its deadline, for the one stall rule ([`crate::rule`]). A source that
/// says none of it has only its deadline read.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Waiting {
    /// The wait, in a word or two (`await URL`, `job ID`, `policy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    /// What it waits on, by reference: a PR or issue (its URL, or
    /// `OWNER/REPO#N`), or `job:ID` for proj's job ID. Any one of them ending
    /// ends the wait, so it can't end only when every one is an item that
    /// can't either, around a cycle back to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait_on: Vec<String>,
    /// When what ends its wait came about, or comes about by the clock (a
    /// quota's reset): it should have moved on by the grace after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<f64>,
    /// Why nothing can end its wait, as its source found it: a wait that
    /// names nothing, or names a job or a slot that doesn't exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub never: Option<String>,
    /// The owner's pause it waits on, in words: shown, and never a stall.
    /// A paused item has no deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
}

/// An item and what its source says of its wait, as a watch file has them.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Entry {
    #[serde(flatten)]
    pub item: Item,
    #[serde(flatten)]
    pub waiting: Waiting,
}

impl Entry {
    /// The entry as a watch file has it: one with no deadline leaves it out.
    pub fn json(&self) -> Value {
        let mut v = serde_json::json!(self);
        if !self.item.due.is_finite()
            && let Some(o) = v.as_object_mut()
        {
            o.remove("due");
        }
        v
    }
}

/// A stall the rule found: its item, which of the three it is, and why; or
/// a source stuck itself (`key` ""), overdue.
#[derive(Clone, Debug, PartialEq)]
pub struct Overdue {
    pub source: String,
    pub key: String,
    pub item: Item,
    /// When its source last wrote the file it is in.
    pub at: f64,
    pub kind: Kind,
    /// Why it's that kind, in words, and its wait in a word or two.
    pub said: String,
    pub wait: Option<String>,
}

/// An item the owner's pause holds: shown, never a stall.
#[derive(Clone, Debug, PartialEq)]
pub struct Paused {
    pub source: String,
    pub key: String,
    pub item: Item,
    /// What the pause waits for, in words.
    pub said: String,
}

/// A watch file whole, as its source writes it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct File {
    /// When the source wrote it.
    pub at: f64,
    pub items: BTreeMap<String, Item>,
}

/// A source's watch file: when it was written, and its entries. None when
/// there's none to read (not written yet, or half of one).
pub fn watched(src: &Source) -> Option<(f64, BTreeMap<String, Entry>)> {
    entries(&src.file)
}

/// The watch file at `path`, its malformed items left out: a source reads
/// its own last one this way too.
pub fn read(path: &Path) -> Option<(f64, BTreeMap<String, Item>)> {
    let (at, all) = entries(path)?;
    Some((at, all.into_iter().map(|(k, e)| (k, e.item)).collect()))
}

/// The watch file at `path` with what each item says of its wait, its
/// malformed items left out.
pub fn entries(path: &Path) -> Option<(f64, BTreeMap<String, Entry>)> {
    let got: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let at = got.get("at").and_then(Value::as_number)?.as_f64()?;
    let items = got.get("items")?.as_object()?;
    Some((
        at,
        items
            .iter()
            .filter(|(key, _)| !key.is_empty())
            .filter_map(|(key, it)| Some((key.clone(), entry(it)?)))
            .collect(),
    ))
}

/// One item of a watch file and what it says of its wait; None when it's
/// malformed, which leaves it out. Only one whose source says something
/// else of its wait for the rule to read (paused, released, or why it can't
/// end) may have no deadline.
pub fn entry(it: &Value) -> Option<Entry> {
    let text = |k| it.get(k).and_then(Value::as_str).map(str::to_owned);
    let number = |k| {
        it.get(k)
            .and_then(Value::as_number)
            .and_then(|n| n.as_f64())
    };
    let waiting = Waiting {
        wait: text("wait"),
        wait_on: it
            .get("wait_on")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        released: number("released"),
        never: text("never"),
        paused: text("paused"),
    };
    let due = match number("due") {
        Some(due) => due,
        None if waiting.paused.is_some()
            || waiting.released.is_some()
            || waiting.never.is_some() =>
        {
            f64::INFINITY
        }
        None => return None,
    };
    Some(Entry {
        item: item(it, due)?,
        waiting,
    })
}

/// The item of a watch file's entry, with its deadline.
fn item(it: &Value, due: f64) -> Option<Item> {
    let text = |k| it.get(k).and_then(Value::as_str).map(str::to_owned);
    let number = |k| {
        it.get(k)
            .and_then(Value::as_number)
            .and_then(|n| n.as_f64())
    };
    Some(Item {
        repo: text("repo"),
        what: text("what")?,
        phase: text("phase")?,
        since: number("since")?,
        due,
        link: text("link"),
        kick: text("kick"),
        line: it.get("line").and_then(Value::as_bool).unwrap_or(false),
        unstick: it.get("unstick").and_then(Value::as_bool).unwrap_or(false),
        claude: it.get("claude").and_then(Value::as_bool).unwrap_or(false),
        refresh: it.get("refresh").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// A stall: the item, in the phase it entered at `since`. A new phase is
/// another stall, from the first step, but for one that clears and is back,
/// in the same phase or under the same sid, while more time a job gave it
/// still runs (ladder's `resting`).
pub fn sid(source: &str, key: &str, since: f64) -> String {
    format!("{source}\t{key}\t{since:.0}")
}

/// What the sources' files say, all read at once.
pub struct Watch {
    /// Every stall there is now, by sid.
    pub found: BTreeMap<String, Overdue>,
    /// What the owner's pause holds: shown, never a stall.
    pub paused: Vec<Paused>,
    /// When the rule next has an item to look at again.
    pub due: Option<f64>,
    /// Each `(source, key)` a run is at work on (`refresh`), overdue or not,
    /// with its current `link`: a stall of one hasn't moved until that run has
    /// ended or its compare base has moved on to a newer deployed commit.
    pub under_way: BTreeMap<(String, String), Option<String>>,
}

impl Watch {
    /// Whether an existing stall is still held by a run currently under way.
    /// Two differing GitHub `/compare/<base>...<head>` bases mean the deployed
    /// commit moved on before the next run started, so the old stall has
    /// cleared; a head-only change (such as a default-branch rename) still
    /// holds it.
    pub fn still_under_way(&self, source: &str, key: &str, link: Option<&str>) -> bool {
        let Some(cur) = self.under_way.get(&(source.to_owned(), key.to_owned())) else {
            return false;
        };
        match (
            link.and_then(compare_base),
            cur.as_deref().and_then(compare_base),
        ) {
            (Some(was), Some(now)) => was == now,
            _ => true,
        }
    }
}

/// The base ref of a GitHub `/compare/<base>...<head>` (or `..`) URL.
fn compare_base(link: &str) -> Option<&str> {
    let rest = link.split_once("/compare/")?.1;
    let rest = rest.split(['?', '#']).next()?;
    let (base, head) = rest.split_once("...").or_else(|| rest.split_once(".."))?;
    (!base.is_empty() && !head.is_empty()).then_some(base)
}

/// Repository work the settings stopped is the owner's pause, not a machine
/// failure: the entry says so, to be shown as one. Legacy PR snapshots are
/// known by their source-owned key (`OWNER/REPO#N`) as well.
pub fn settings_pause(cfg: &Config, key: &str, e: &mut Entry) {
    let repo = e.item.repo.clone().or_else(|| {
        key.split_once('#')
            .map(|(repo, _)| repo.to_owned())
            .filter(|r| r.contains('/'))
    });
    if let Some(repo) = repo
        && e.waiting.paused.is_none()
        && !cfg
            .settings
            .as_ref()
            .is_some_and(|s| s.allows(&repo).unwrap_or(false))
    {
        e.waiting.paused = Some(format!("the settings to let {repo}'s work move"));
    }
}

/// A source stuck itself: it should have written its file again by `stale`
/// after `at`, and hasn't (or never has, unless it `wrote`).
fn stuck(name: &str, src: &Source, at: f64, stale: f64, wrote: bool) -> Overdue {
    let phase = if wrote {
        format!("its watch file hasn't changed since {}", clock(at))
    } else {
        format!("it has written no watch file since {}", clock(at))
    };
    Overdue {
        source: name.to_owned(),
        key: String::new(),
        item: Item {
            repo: None,
            what: src.about.clone(),
            phase,
            since: at,
            due: at + stale,
            link: None,
            kick: src.kick.clone(),
            line: false,
            unstick: false,
            claude: false,
            refresh: false,
        },
        at,
        kind: Kind::Overdue,
        said: format!("it should have written again by {}", clock(at + stale)),
        wait: None,
    }
}

/// What every source waits on now, through the one rule (its grace,
/// `releasedGrace`). A source with no watch file to read is noted in
/// `missing`, since when.
pub fn overdue(cfg: &Config, now: f64, missing: &mut BTreeMap<String, f64>) -> Watch {
    let mut found = BTreeMap::new();
    let mut under_way = BTreeMap::new();
    let mut due: Vec<f64> = Vec::new();
    let mut read: Vec<(String, String, Entry, f64)> = Vec::new();
    for (name, src) in &cfg.sources {
        let got = watched(src);
        let at = match &got {
            Some((at, _)) => {
                missing.remove(name);
                *at
            }
            None => *missing.entry(name.clone()).or_insert(now),
        };
        if let Some(stale) = src.stale {
            if now >= at + stale {
                // Stuck itself: what it waits on is frozen with it.
                found.insert(
                    sid(name, "", at),
                    stuck(name, src, at, stale, got.is_some()),
                );
                continue;
            }
            due.push(at + stale);
        }
        for (key, mut e) in got.map(|(_, items)| items).unwrap_or_default() {
            settings_pause(cfg, &key, &mut e);
            if e.item.refresh {
                under_way.insert((name.clone(), key.clone()), e.item.link.clone());
            }
            read.push((name.clone(), key, e, at));
        }
    }
    let reads: Vec<Read> = read
        .iter()
        .map(|(source, key, e, _)| Read {
            source,
            key,
            item: &e.item,
            waiting: &e.waiting,
        })
        .collect();
    let verdicts = judge(&reads, cfg.released_grace, now);
    let mut paused = Vec::new();
    for ((source, key, e, at), verdict) in read.into_iter().zip(verdicts) {
        match verdict {
            Verdict::Paused(said) => paused.push(Paused {
                source,
                key,
                item: e.item,
                said,
            }),
            Verdict::Stall(kind, said) => {
                found.insert(
                    sid(&source, &key, e.item.since),
                    Overdue {
                        source,
                        key,
                        item: e.item,
                        at,
                        kind,
                        said,
                        wait: e.waiting.wait,
                    },
                );
            }
            Verdict::Waiting(at) if at.is_finite() => due.push(at),
            Verdict::Waiting(_) => (),
        }
    }
    Watch {
        found,
        paused,
        due: due.into_iter().reduce(f64::min),
        under_way,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::{Watch, compare_base, sid, watched};
    use crate::config::Source;

    // What a source writes that isn't an item is left out, and a file that
    // isn't a watch file is none.
    #[test]
    fn bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = Source {
            file: dir.path().join("w.json"),
            about: "x".into(),
            look: "y".into(),
            kick: None,
            stale: None,
        };
        let ok = r#"{"what": "x", "phase": "y", "since": 1, "due": 2, "link": 5, "kick": null}"#;
        std::fs::write(
            &src.file,
            format!(
                r#"{{"at": 9, "items": {{"a": "no", "b": {{"what": "x", "phase": "y", "since": "1", "due": 2}},
                    "": {ok}, "c": {ok}, "d": {{"what": "x", "phase": "y", "since": true, "due": 2}}}}}}"#
            ),
        )
        .unwrap();
        let (at, items) = watched(&src).unwrap();
        assert_eq!(at, 9.0);
        assert_eq!(items.keys().collect::<Vec<_>>(), ["c"]);
        assert_eq!(items["c"].item.link, None);
        for bad in [
            "{half",
            r#"{"at": true, "items": {}}"#,
            r#"{"at": 1, "items": []}"#,
            r#"{"items": {}}"#,
            "[]",
        ] {
            std::fs::write(&src.file, bad).unwrap();
            assert_eq!(watched(&src), None, "{bad}");
        }
        let none = Source {
            file: PathBuf::from("/nonexistent/w.json"),
            ..src
        };
        assert_eq!(watched(&none), None);
    }

    // A stall's name rounds its phase's start to the second, as the Python
    // watchdog's did: a stall it left carries on.
    #[test]
    fn sids() {
        assert_eq!(
            sid("autoland", "sam/r#7", 1799989200.4),
            "autoland\tsam/r#7\t1799989200"
        );
        assert_eq!(sid("autoland", "", 1799989200.6), "autoland\t\t1799989201");
    }

    #[test]
    fn compare_base_extracts_only_the_base_ref() {
        assert_eq!(
            compare_base("https://github.com/sam/r/compare/aaaa1111...main"),
            Some("aaaa1111")
        );
        assert_eq!(
            compare_base("https://github.com/sam/r/compare/aaaa1111...trunk?expand=1#files"),
            Some("aaaa1111")
        );
        assert_eq!(
            compare_base("https://github.com/sam/r/compare/aaaa1111..main"),
            Some("aaaa1111")
        );
        for bad in [
            "https://github.com/sam/r",
            "https://github.com/sam/r/compare/",
            "https://github.com/sam/r/compare/main",
            "https://github.com/sam/r/compare/...main",
            "https://github.com/sam/r/compare/aaaa1111...",
            "https://github.com/sam/r/compare/foo?bar=...baz",
        ] {
            assert_eq!(compare_base(bad), None, "{bad}");
        }
    }

    #[test]
    fn still_under_way_compares_only_the_deployed_base() {
        let watch_with = |cur: Option<&str>| Watch {
            found: BTreeMap::new(),
            paused: Vec::new(),
            due: None,
            under_way: BTreeMap::from([(
                ("dispatch".into(), "deploy/sam/r".into()),
                cur.map(str::to_owned),
            )]),
        };
        let old = Some("https://github.com/sam/r/compare/aaaa1111...main");

        // Same base with a renamed default branch still holds the stall.
        let renamed = watch_with(Some("https://github.com/sam/r/compare/aaaa1111...trunk"));
        assert!(renamed.still_under_way("dispatch", "deploy/sam/r", old));

        // Advancing the base clears the stall.
        let advanced = watch_with(Some("https://github.com/sam/r/compare/bbbb2222...trunk"));
        assert!(!advanced.still_under_way("dispatch", "deploy/sam/r", old));

        // Non-compare or malformed links conservatively hold the stall.
        let root = watch_with(Some("https://github.com/sam/r"));
        assert!(root.still_under_way("dispatch", "deploy/sam/r", old));
        let bare = watch_with(Some("https://github.com/sam/r/compare/"));
        assert!(bare.still_under_way("dispatch", "deploy/sam/r", old));
    }
}
