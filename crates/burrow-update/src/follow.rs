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
//! it's no sign that main moved. It still reads where the clone has
//! origin's main, which another look may have fetched since the run took
//! it. It says it's in the slot first (`IN_SLOT`), which ends the run's
//! wait (limit.rs).
//!
//! VM tests run on lanes at once (vm_checks.rs), so the run's looks and
//! each `vm-test`'s can come together, and two fetches into one clone race
//! for its ref of origin's main: the one that loses fails. So a look
//! fetches only while it holds the clone's own directory locked
//! ([`fetching`]), the run's threads and `vm-test`'s processes alike.

use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::run::{End, Run, Step};
use crate::{Broke, Config};

/// What `vm-test` says on stdout first, as it starts: that it has its slot.
pub(crate) const IN_SLOT: &str = "in a slot";

/// How long a look waits for another's fetch into the same clone: past
/// that, it fetches all the same.
const FETCH_WAIT: Duration = Duration::from_secs(300);

impl Run<'_> {
    /// That origin's main is still the one this run took: it fetches it,
    /// and ends the run to start over (`End::Moved`) when it moved.
    pub(crate) fn still_main(&self) -> Step {
        still_main(self.cfg, &self.main)
    }
}

/// [`Run::still_main`], for a run on `cfg` that took `main`.
pub(crate) fn still_main(cfg: &Config, main: &str) -> Step {
    let fetched = fetching(&cfg.work, || cfg.git(&["fetch", "-q", "origin", "main"]));
    if let Err(why) = &fetched {
        println!("{why}; going on with main as the clone has it");
    }
    let now = match cfg.git(&["rev-parse", "refs/remotes/origin/main"]) {
        Ok(now) => now,
        Err(_) if fetched.is_err() => return Ok(()),
        Err(why) => return Err(End::Broke(Broke(why))),
    };
    if now == main {
        Ok(())
    } else {
        Err(End::Moved(now))
    }
}

/// Where origin's main is now, fetched into the clone `work` by plain git
/// as whoever runs it, when that's past `main`: nothing when it's still
/// `main` or git couldn't say. A fetch that fails still reads where the
/// clone has it.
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
    if fetching(work, || git(&["fetch", "-q", "origin", "main"])).is_none() {
        eprintln!("couldn't fetch origin's main; reading it as the clone has it");
    }
    let Some(o) = git(&["rev-parse", "refs/remotes/origin/main"]) else {
        eprintln!("couldn't look at origin's main; going on");
        return None;
    };
    let now = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
    (now != main).then_some(now)
}

/// `fetch`, while no other look fetches into the clone `work`: the lock is
/// on the clone's directory, which root and the user can both open and
/// neither has to make, and it goes with the look's own descriptor, never
/// to the git it runs.
fn fetching<T>(work: &Path, fetch: impl FnOnce() -> T) -> T {
    let held = File::open(work)
        .and_then(|dir| burrow_process::lock::lock_exclusive(&dir, FETCH_WAIT).map(|()| dir));
    if let Err(e) = &held {
        eprintln!("{}: {e}; fetching all the same", work.display());
    }
    let fetched = fetch();
    drop(held);
    fetched
}

#[cfg(test)]
#[path = "follow_tests.rs"]
mod tests;
