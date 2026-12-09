//! A run follows main. It takes origin's main when it begins, but the train
//! can land the PRs of one candidate seconds apart, each push starting a
//! run: the first one's main is a tree nobody gated, gone before its first
//! VM test. So before each VM test it asks for a slot for, inside that slot
//! just before the test starts, and before the switch, it looks at origin's
//! main again. When main has moved, it starts over from the new head
//! (run.rs's `once`), with the bump it was testing (kept.rs), and the memo
//! keeps what already passed, by tree and by derivation; nothing that ran
//! on the old one is counted against it.
//!
//! Inside the slot it's `vm-test` (check.rs) that looks, as the user: the
//! run, as root, isn't in there. A look that can't reach origin goes on:
//! it's no sign that main moved. It says it's in the slot first
//! (`IN_SLOT`), which ends the run's wait (limit.rs).

use std::path::Path;
use std::process::{Command, Stdio};

use crate::run::{End, Run, Step};
use crate::{Broke, Config};

/// What `vm-test` says on stdout first, as it starts: that it has its slot.
pub(crate) const IN_SLOT: &str = "in a slot";

impl Run<'_> {
    /// That origin's main is still the one this run took: it fetches it,
    /// and ends the run to start over (`End::Moved`) when it moved.
    pub(crate) fn still_main(&self) -> Step {
        still_main(self.cfg, &self.main)
    }
}

/// [`Run::still_main`], for a run on `cfg` that took `main`.
pub(crate) fn still_main(cfg: &Config, main: &str) -> Step {
    if let Err(why) = cfg.git(&["fetch", "-q", "origin", "main"]) {
        println!("{why}; going on with main as it was");
        return Ok(());
    }
    let now = cfg
        .git(&["rev-parse", "refs/remotes/origin/main"])
        .map_err(Broke)?;
    if now == main {
        Ok(())
    } else {
        Err(End::Moved(now))
    }
}

/// Where origin's main is now, fetched into the clone `work` by plain git
/// as whoever runs it, when that's past `main`: nothing when it's still
/// `main` or git couldn't say.
pub fn moved(work: &Path, main: &str) -> Option<String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(work)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
    };
    let Some(o) = git(&["fetch", "-q", "origin", "main"])
        .and_then(|_| git(&["rev-parse", "refs/remotes/origin/main"]))
    else {
        eprintln!("couldn't look at origin's main; going on");
        return None;
    };
    let now = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
    (now != main).then_some(now)
}

#[cfg(test)]
#[path = "follow_tests.rs"]
mod tests;
