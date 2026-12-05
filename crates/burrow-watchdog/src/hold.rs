//! No agent sits on a wait. When the stuck role's job finds a stall
//! legitimately waiting, it ends by naming what it waits on as a condition
//! the watchdog checks without a model, and a deadline:
//!
//! ```text
//! burrow-watchdog wait SOURCE KEY MINUTES CONDITION... WHY
//! ```
//!
//! CONDITION is one of `pr URL open|closed|merged` (the PR's state),
//! `label URL LABEL` (the label is on the issue or PR), `unit UNIT STATE`
//! (the unit's ActiveState) and `deployed REV` (the machine runs that
//! revision). Each pass reads it: while it holds and the deadline hasn't
//! come, nothing launches another job; once it changes, a job launches,
//! and once the deadline passes, the stuck issue hears. A reading that
//! can't be had holds: an unknown never ends a wait.

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::rule::github;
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
pub const SAID: &str =
    "pr URL open|closed|merged, label URL LABEL, unit UNIT STATE, or deployed REV";

impl Condition {
    /// The condition from its words, and the words after it (its why).
    pub fn parse<'a>(words: &'a [&'a str]) -> Result<(Condition, &'a [&'a str]), String> {
        let bad = || format!("a condition is {SAID}");
        let pr = |s: &str| {
            github(s)
                .map(|_| s.to_owned())
                .ok_or_else(|| format!("{s}: not a GitHub PR or issue"))
        };
        match words {
            ["pr", url, state, rest @ ..] if matches!(*state, "open" | "closed" | "merged") => {
                Ok((
                    Condition::Pr {
                        pr: pr(url)?,
                        state: (*state).to_owned(),
                    },
                    rest,
                ))
            }
            ["label", url, label, rest @ ..] if !label.is_empty() => Ok((
                Condition::Label {
                    issue: pr(url)?,
                    label: (*label).to_owned(),
                },
                rest,
            )),
            ["unit", unit, state, rest @ ..] if !unit.is_empty() && !state.is_empty() => Ok((
                Condition::Unit {
                    unit: (*unit).to_owned(),
                    state: (*state).to_owned(),
                },
                rest,
            )),
            ["deployed", rev, rest @ ..] if !rev.is_empty() => Ok((
                Condition::Deployed {
                    rev: (*rev).to_owned(),
                },
                rest,
            )),
            _ => Err(bad()),
        }
    }

    /// Whether it holds, given what was read of it now ([`World::reading`]).
    pub fn holds(&self, reading: &str) -> bool {
        match self {
            Condition::Pr { state, .. } | Condition::Unit { state, .. } => reading == state,
            Condition::Label { .. } => reading == "on",
            Condition::Deployed { rev } => reading == rev,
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

/// Whether a held stall still waits: its deadline to come and its condition
/// holding, or unread.
pub fn holding(world: &dyn World, hold: &Hold, now: f64) -> bool {
    now < hold.until
        && world
            .reading(&hold.on)
            .is_none_or(|reading| hold.on.holds(&reading))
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
        let (on, _) = Condition::parse(&["deployed", "abc123", "why"]).unwrap();
        assert!(on.holds("abc123") && !on.holds("def456"));
        let (on, _) =
            Condition::parse(&["label", "https://github.com/sam/r/issues/3", "blocked", "w"])
                .unwrap();
        assert!(on.holds("on") && !on.holds("off"));
        let (on, _) = Condition::parse(&["unit", "box-update.service", "activating", "w"]).unwrap();
        assert!(on.holds("activating") && !on.holds("inactive"));
        for bad in [
            &["pr", "sam/r#7", "draft", "w"][..],
            &["pr", "not a pr", "open", "w"],
            &["label", "sam/r#7", "", "w"],
            &["deployed", "", "w"],
            &["mood", "fine", "w"],
            &[],
        ] {
            assert!(Condition::parse(bad).is_err(), "{bad:?}");
        }
    }
}
