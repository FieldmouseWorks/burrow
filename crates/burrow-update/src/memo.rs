//! What a run remembers of trees it built, VM-tested, and tried to activate:
//! a tree that failed to build isn't tried again for a day, nor a VM test
//! run again on a tree it passed or failed for a day, and a main or bump
//! that failed activation and reverted isn't tried again until main or an
//! input it was built from changes. A forced run (`--force`) remembers
//! nothing.
//!
//! A VM test's result is kept by its derivation too, for a day, so a tree
//! that builds the same test (main moved on with something the test doesn't
//! read) isn't tested again, nor a derivation that failed its test tried
//! again blindly. A pass counts for its day whether or not the store still
//! holds the test's output: a garbage collection takes the output away, not
//! the fact that it passed. Only a test that ran and passed or failed is
//! kept: one that was killed, or lost `nix-daemon`, says nothing of its
//! derivation (check.rs). A failure's log is kept with it
//! (`logs/drv-NAME.log`), so a tree that comes to the same derivation later
//! says what failed rather than nothing.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::status::epoch;
use crate::{Broke, Config};

/// How long a tree's build or VM test is remembered.
pub(crate) const DAY: i64 = 86_400;

/// The VM tests' results by derivation: `DRV pass|fail EPOCH CHECK`.
const DRV_RESULTS: &str = "drv-results";

/// How a VM test went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
}

impl Verdict {
    fn word(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "fail",
        }
    }
}

pub struct Memo<'a> {
    pub cfg: &'a Config,
    pub force: bool,
}

impl Memo<'_> {
    /// Whether HEAD's tree failed `what` (a build) in the last day.
    pub fn failed_before(&self, what: &str) -> bool {
        if self.force {
            return false;
        }
        let Some(tree) = self.tree("HEAD") else {
            return false;
        };
        let key = format!("{what}:{tree}");
        let since = epoch() - DAY;
        lines(self.cfg, "failed-trees").any(|l| {
            let mut f = l.split_whitespace();
            f.next() == Some(key.as_str())
                && f.next()
                    .and_then(|t| t.parse::<i64>().ok())
                    .is_some_and(|t| t > since)
        })
    }

    /// That HEAD's tree failed `what`, now.
    pub fn failed(&self, what: &str) -> Result<(), Broke> {
        let tree = self.tree("HEAD").unwrap_or_default();
        self.failed_tree(what, &tree)
    }

    /// That `tree` failed `what`, now.
    pub fn failed_tree(&self, what: &str, tree: &str) -> Result<(), Broke> {
        append(
            self.cfg,
            "failed-trees",
            &format!("{what}:{tree} {}", epoch()),
        )
    }

    /// How the VM test `check` went on `commit`'s tree in the last day, its
    /// last result when it ran more than once: nothing when it didn't run.
    pub fn result_of(&self, check: &str, commit: &str) -> Option<Verdict> {
        if self.force {
            return None;
        }
        let key = format!("{check}:{}", self.tree(commit)?);
        last_result(self.cfg, "check-results", &key)
    }

    /// That the VM test `check` went `result` on `commit`'s tree, now.
    pub fn record(&self, check: &str, commit: &str, result: Verdict) -> Result<(), Broke> {
        let tree = self.tree(commit).unwrap_or_default();
        append(
            self.cfg,
            "check-results",
            &format!("{check}:{tree} {} {}", result.word(), epoch()),
        )
    }

    /// How a VM test went whose derivation is `drv`, in the last day, its
    /// last result when it ran more than once: nothing when it didn't run.
    pub fn result_of_drv(&self, drv: &str) -> Option<Verdict> {
        if self.force {
            return None;
        }
        last_result(self.cfg, DRV_RESULTS, drv)
    }

    /// That the VM test `check`, whose derivation is `drv`, went `result`,
    /// now, with what it said in `log`, which a failure keeps (`drv_log`).
    pub fn record_drv(
        &self,
        check: &str,
        drv: &str,
        result: Verdict,
        log: &Path,
    ) -> Result<(), Broke> {
        if result == Verdict::Fail {
            let kept = self.drv_log(drv);
            fs::copy(log, &kept).map_err(|e| Broke(format!("{}: {e}", kept.display())))?;
        }
        append(
            self.cfg,
            DRV_RESULTS,
            &format!("{drv} {} {} {check}", result.word(), epoch()),
        )
    }

    /// Where the log of the run that failed the derivation `drv` is kept.
    pub fn drv_log(&self, drv: &str) -> PathBuf {
        let name = Path::new(drv).file_name().map_or_else(
            || drv.replace('/', "-"),
            |n| n.to_string_lossy().into_owned(),
        );
        self.cfg.state.join("logs").join(format!("drv-{name}.log"))
    }

    /// Whether `(main, HEAD^{tree})` failed activation and reverted before.
    /// Remembered without expiry until `main` or an input changes (or
    /// `--force` forgets what failed before).
    pub fn activation_failed(&self, main: &str) -> bool {
        if self.force {
            return false;
        }
        let Some(tree) = self.tree("HEAD") else {
            return false;
        };
        let key = format!("{main}:{tree}");
        lines(self.cfg, "activation-failed").any(|l| l.trim() == key)
    }

    /// Record that `(main, HEAD^{tree})` failed activation and reverted.
    pub fn failed_activation(&self, main: &str) -> Result<(), Broke> {
        let Some(tree) = self.tree("HEAD") else {
            return Ok(());
        };
        let key = format!("{main}:{tree}");
        if lines(self.cfg, "activation-failed").any(|l| l.trim() == key) {
            return Ok(());
        }
        append(self.cfg, "activation-failed", &key)
    }

    pub(crate) fn tree(&self, commit: &str) -> Option<String> {
        self.cfg
            .git(&["rev-parse", &format!("{commit}^{{tree}}")])
            .ok()
    }
}

/// How many runs in a row the VM test `check` has passed first time, now one
/// more (`passed`) or none.
pub fn clean(cfg: &Config, check: &str, passed: bool) -> Result<u32, Broke> {
    let name = format!("clean-{check}");
    let n = if passed {
        cfg.recorded(&name).parse::<u32>().unwrap_or(0) + 1
    } else {
        0
    };
    fs::write(cfg.state.join(&name), format!("{n}\n"))
        .map_err(|e| Broke(format!("{name}: {e}")))?;
    Ok(n)
}

/// The last result in the state file `name` whose first field is `key`,
/// from the last day: as awk's `$1 == k && $3 > since { r = $2 }` has it,
/// the last matching line's word, which may be neither.
fn last_result(cfg: &Config, name: &str, key: &str) -> Option<Verdict> {
    let since = epoch() - DAY;
    lines(cfg, name)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let fresh = f
                .get(2)
                .and_then(|t| t.parse::<i64>().ok())
                .is_some_and(|t| t > since);
            (f.first() == Some(&key) && fresh).then(|| match f.get(1) {
                Some(&"pass") => Some(Verdict::Pass),
                Some(&"fail") => Some(Verdict::Fail),
                _ => None,
            })
        })
        .last()
        .flatten()
}

fn lines<'a>(cfg: &Config, name: &str) -> impl Iterator<Item = String> + 'a {
    fs::read_to_string(cfg.state.join(name))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect::<Vec<_>>()
        .into_iter()
}

/// `line` on the end of the state file `name`, in one write: VM tests
/// running at once (vm_checks.rs) append to the same files, and a line
/// written in pieces could be split by another's.
fn append(cfg: &Config, name: &str, line: &str) -> Result<(), Broke> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(cfg.state.join(name))
        .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()))
        .map_err(|e| Broke(format!("{name}: {e}")))
}

#[cfg(test)]
#[path = "memo_tests.rs"]
mod tests;
