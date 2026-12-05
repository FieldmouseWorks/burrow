//! No agent sits on a wait. When the stuck role's job finds a stall
//! legitimately waiting, it ends by naming what it waits on as a condition
//! the watchdog checks without a model, and a deadline:
//!
//! ```text
//! burrow-watchdog wait SOURCE KEY MINUTES CONDITION... WHY
//! ```
//!
//! CONDITION is one of `pr URL open|closed|merged` (the PR's state; a PR's
//! URL or `OWNER/REPO#N`, never an issue's), `label URL LABEL` (the label
//! is on the issue or PR), `unit UNIT STATE` (the unit's ActiveState) and
//! `deployed REV` (the machine runs that revision, named by 7 to 40 of its
//! hex digits). Each pass reads it: while it holds and the deadline hasn't
//! come, nothing launches another job; once it changes, a job launches,
//! and once the deadline passes, the stuck issue hears. A reading that
//! can't be had holds: an unknown never ends a wait. One that isn't there
//! (no such PR, issue or unit) reads `missing`, which holds nothing, so a
//! wait on it is refused, or launches a job once it's gone.

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::rule::{Names, named};
use crate::state::{Stall, State, load, save};
use crate::words::{clock, line};
use crate::world::World;
use crate::{MIN, WAIT_MAX};

/// What a stall legitimately waits on, as a job named it: what it reads
/// while it holds.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "on", rename_all = "camelCase")]
pub enum Condition {
    /// The PR is in this state: open, closed or merged.
    Pr { pr: String, state: String },
    /// The label is on the issue or PR.
    Label { issue: String, label: String },
    /// The unit's ActiveState is this.
    Unit { unit: String, state: String },
    /// The machine runs this revision of its flake.
    Deployed { rev: String },
}

/// A stall held on a condition: until its deadline, and why.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Hold {
    #[serde(flatten)]
    pub on: Condition,
    pub until: f64,
    pub why: String,
}

impl Hold {
    /// A hold named now for `minutes`, WAIT_MAX at most.
    pub fn new(on: Condition, minutes: u64, why: &str, now: f64) -> Hold {
        Hold {
            on,
            until: now + minutes.min(WAIT_MAX) as f64 * MIN,
            why: why.to_owned(),
        }
    }
}

/// The words a condition is named in, after `wait SOURCE KEY MINUTES`.
pub const SAID: &str = "pr PR open|closed|merged (a PR's URL, or OWNER/REPO#N), \
     label URL LABEL (an issue's or a PR's), unit UNIT STATE (its ActiveState), \
     or deployed REV (7 to 40 hex digits of it)";

/// A unit's ActiveState, as systemd has them.
const ACTIVE_STATES: [&str; 8] = [
    "active",
    "reloading",
    "inactive",
    "failed",
    "activating",
    "deactivating",
    "maintenance",
    "refreshing",
];

impl Condition {
    /// The condition from its words, and the words after it (its why).
    pub fn parse<'a>(words: &'a [&'a str]) -> Result<(Condition, &'a [&'a str]), String> {
        let bad = || format!("a condition is {SAID}");
        // What's read of each is what it names: a PR's state from GitHub's
        // pulls, which an issue isn't in; a label from its issues, which
        // has every PR too.
        let reference = |s: &str, pr: bool| match named(s) {
            Some((_, _, Names::Issue)) if pr => Err(format!("{s}: an issue, not a PR")),
            Some(_) => Ok(s.to_owned()),
            None if pr => Err(format!("{s}: not a GitHub PR")),
            None => Err(format!("{s}: not a GitHub PR or issue")),
        };
        match words {
            ["pr", url, state, rest @ ..] if matches!(*state, "open" | "closed" | "merged") => {
                Ok((
                    Condition::Pr {
                        pr: reference(url, true)?,
                        state: (*state).to_owned(),
                    },
                    rest,
                ))
            }
            ["label", url, label, rest @ ..] if !label.is_empty() => Ok((
                Condition::Label {
                    issue: reference(url, false)?,
                    label: (*label).to_owned(),
                },
                rest,
            )),
            ["unit", unit, state, rest @ ..] => {
                // A name systemd takes (never an option of systemctl's),
                // and only a state it has.
                let takes = |b: u8| b.is_ascii_alphanumeric() || b":-_.\\@".contains(&b);
                if unit.is_empty()
                    || unit.len() > 255
                    || unit.starts_with('-')
                    || !unit.bytes().all(takes)
                {
                    return Err(format!("{unit:?}: not a unit"));
                }
                if !ACTIVE_STATES.contains(state) {
                    return Err(format!(
                        "{state}: not a unit's state ({})",
                        ACTIVE_STATES.join(", ")
                    ));
                }
                Ok((
                    Condition::Unit {
                        unit: (*unit).to_owned(),
                        state: (*state).to_owned(),
                    },
                    rest,
                ))
            }
            ["deployed", rev, rest @ ..] => {
                if !(7..=40).contains(&rev.len()) || !rev.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(format!("{rev}: not a revision (7 to 40 hex digits)"));
                }
                Ok((
                    Condition::Deployed {
                        rev: rev.to_ascii_lowercase(),
                    },
                    rest,
                ))
            }
            _ => Err(bad()),
        }
    }

    /// Whether it holds, given what was read of it now ([`World::reading`]):
    /// `missing` (no such PR, issue or unit) never does.
    pub fn holds(&self, reading: &str) -> bool {
        match self {
            Condition::Pr { state, .. } | Condition::Unit { state, .. } => reading == state,
            Condition::Label { .. } => reading == "on",
            // The revision it runs, by as many of its digits as were named.
            Condition::Deployed { rev } => reading.to_ascii_lowercase().starts_with(rev.as_str()),
        }
    }

    /// It in words.
    pub fn says(&self) -> String {
        match self {
            Condition::Pr { pr, state } => format!("{pr} is {state}"),
            Condition::Label { issue, label } => format!("{issue} has the {label} label"),
            Condition::Unit { unit, state } => format!("{unit} is {state}"),
            Condition::Deployed { rev } => format!("the machine runs {rev}"),
        }
    }
}

/// Where a held stall's hold stands this pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Standing {
    /// Its condition holds, or can't be read, and its deadline is to come.
    Holds,
    /// Its condition no longer holds, or what it's on is gone: a job looks
    /// again, whether or not its deadline has come.
    Changed,
    /// Its deadline has come with its condition still holding, or unread.
    Expired,
}

/// Where `hold` stands: its condition read first, so one that changed by
/// its deadline is a change, never the deadline passing.
pub fn standing(world: &dyn World, hold: &Hold, now: f64) -> Standing {
    match world.reading(&hold.on) {
        Some(reading) if !hold.on.holds(&reading) => Standing::Changed,
        _ if now < hold.until => Standing::Holds,
        _ => Standing::Expired,
    }
}

/// The stall of SOURCE's KEY (- for the source itself) held: its job found
/// it legitimately waiting. What it did, or why not: a condition that
/// doesn't hold now isn't what it waits on.
pub fn wait(
    cfg: &Config,
    world: &dyn World,
    source: &str,
    key: &str,
    hold: &Hold,
) -> Result<String, String> {
    let key = if key == "-" { "" } else { key };
    let on = &hold.on;
    if let Some(reading) = world.reading(on)
        && !on.holds(&reading)
    {
        return Err(format!(
            "{} doesn't hold now (it reads {reading:?}): name what it's waiting on as it is now",
            on.says()
        ));
    }
    let mut saved: State = load(&cfg.state_dir, "state.json")?;
    let hit: Vec<&mut Stall> = saved
        .stalls
        .values_mut()
        .filter(|st| st.source == source && st.key == key)
        .collect();
    if hit.is_empty() {
        let shown = if key.is_empty() {
            "(the source itself)"
        } else {
            key
        };
        return Err(format!("no stall of {source} {shown}: nothing to hold"));
    }
    let mut said = Vec::new();
    for st in hit {
        st.hold = Some(hold.clone());
        said.push(format!(
            "waiting on {} until {}: {} ({})",
            on.says(),
            clock(hold.until),
            line(&st.item),
            hold.why
        ));
    }
    save(&cfg.state_dir, "state.json", &saved)?;
    Ok(said.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::Condition;

    #[test]
    fn conditions() {
        let (on, rest) = Condition::parse(&["pr", "sam/r#7", "open", "CI is running"]).unwrap();
        assert_eq!(
            on,
            Condition::Pr {
                pr: "sam/r#7".into(),
                state: "open".into()
            }
        );
        assert_eq!(rest, ["CI is running"]);
        assert!(on.holds("open") && !on.holds("merged"));
        assert!(!on.holds("missing"));
        let (on, _) =
            Condition::parse(&["pr", "https://github.com/sam/r/pull/7", "merged", "w"]).unwrap();
        assert!(on.holds("merged") && !on.holds("missing"));
        let (on, _) = Condition::parse(&["deployed", "ABC1234", "why"]).unwrap();
        assert!(on.holds("abc1234def5678") && on.holds("abc1234") && !on.holds("abc1235"));
        assert!(!on.holds("missing"));
        for url in [
            "https://github.com/sam/r/issues/3",
            "https://github.com/sam/r/pull/3",
            "sam/r#3",
        ] {
            let (on, _) = Condition::parse(&["label", url, "blocked", "w"]).unwrap();
            assert!(
                on.holds("on") && !on.holds("off") && !on.holds("missing"),
                "{url}"
            );
        }
        let (on, _) = Condition::parse(&["unit", "box-update.service", "activating", "w"]).unwrap();
        assert!(on.holds("activating") && !on.holds("inactive") && !on.holds("missing"));
        for bad in [
            &["pr", "sam/r#7", "draft", "w"][..],
            &["pr", "not a pr", "open", "w"],
            // An issue's URL is no PR's: its state is never read as one.
            &["pr", "https://github.com/sam/r/issues/7", "open", "w"],
            &["pr", "https://github.com/sam/r/pull/7/files", "open", "w"],
            &["pr", "https://github.com/sam/r/pull/7?w=1", "open", "w"],
            &["pr", "https://github.com/sam/r/pull/0", "open", "w"],
            &["label", "sam/r#7", "", "w"],
            &["label", "https://github.com/sam/r/issues/x", "blocked", "w"],
            &["unit", "--help", "active", "w"],
            &["unit", "box update.service", "active", "w"],
            &["unit", "box/update.service", "active", "w"],
            &["unit", "box-update.service", "running", "w"],
            &["deployed", "", "w"],
            &["deployed", "abc12", "w"],
            &["deployed", "main", "w"],
            &["mood", "fine", "w"],
            &[],
        ] {
            assert!(Condition::parse(bad).is_err(), "{bad:?}");
        }
    }
}
