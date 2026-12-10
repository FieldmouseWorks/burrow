//! The bump a run was testing, kept for the pass after it: when main moves
//! under it, when it's killed, or when main has to go live first, the next
//! bump brings in what this one did (its flake.lock and Claude Code's
//! manifest, as its commit has them) rather than what's newest by then. So
//! the derivations of the VM tests main's move didn't touch stay the same,
//! and the memo has their results (memo.rs): a restart tests only what
//! changed. A fresh bump would take newer inputs, and test everything again.
//!
//! It's kept in `kept-bump`, as `COMMIT BASE EPOCH`: the bump's commit in
//! the clone, the main it was made on, and when its inputs were fetched,
//! once it builds whole (one short of an input that wouldn't fetch or
//! build isn't kept). It's for a day from then, and only while main hasn't
//! changed flake.lock or the manifest since BASE: then its pins could be
//! older than main's. A pass that ends any way but starting over or being
//! cut short (`nix-daemon` lost, a VM test or the run itself killed) is
//! done with it, and a forced run brings in none.

use std::fs;

use crate::memo::DAY;
use crate::status::epoch;
use crate::{Broke, Config, is_commit};

const FILE: &str = "kept-bump";

/// A bump kept for a later pass.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Kept {
    pub commit: String,
    /// When its inputs were fetched.
    pub since: i64,
}

/// That the bump `commit`, made on `base` from inputs fetched at `since`,
/// is kept for the pass after this one.
pub(crate) fn keep(cfg: &Config, commit: &str, base: &str, since: i64) -> Result<(), Broke> {
    fs::write(cfg.state.join(FILE), format!("{commit} {base} {since}\n"))
        .map_err(|e| Broke(format!("{FILE}: {e}")))
}

/// That no bump is kept.
pub(crate) fn forget(cfg: &Config) {
    let _ = fs::remove_file(cfg.state.join(FILE));
}

/// The bump kept for a bump on `main`, when there's one it may bring in:
/// from the last day, its commit in the clone, and main's flake.lock and
/// manifest as they were where it was made. One it may not is forgotten.
pub(crate) fn usable(cfg: &Config, main: &str) -> Option<Kept> {
    let text = fs::read_to_string(cfg.state.join(FILE)).ok()?;
    let found = read(&text).filter(|(kept, base)| {
        kept.since > epoch() - DAY
            && cfg
                .git_hushed(&["cat-file", "-e", &format!("{}^{{commit}}", kept.commit)])
                .is_ok()
            && cfg
                .git_hushed(
                    &[
                        &["diff", "--quiet", base, main, "--", "flake.lock"][..],
                        &manifest(cfg),
                    ]
                    .concat(),
                )
                .is_ok()
    });
    if found.is_none() {
        forget(cfg);
    }
    found.map(|(kept, _)| kept)
}

/// The kept bump's pins, in the clone's files (as a fetch leaves them, for
/// the bump to commit): false when they couldn't be.
pub(crate) fn bring(cfg: &Config, kept: &Kept) -> bool {
    let brought = cfg
        .git(
            &[
                &[
                    "restore",
                    "--source",
                    &kept.commit,
                    "--worktree",
                    "--",
                    "flake.lock",
                ][..],
                &manifest(cfg),
            ]
            .concat(),
        )
        .is_ok();
    if !brought {
        let _ = cfg.git(&["reset", "-q", "--hard"]);
    }
    brought
}

/// The manifest's path, when the flake pins Claude Code.
fn manifest(cfg: &Config) -> Vec<&str> {
    cfg.manifest.as_deref().into_iter().collect()
}

/// A kept bump as `keep` wrote it, and the main it was made on.
fn read(text: &str) -> Option<(Kept, &str)> {
    let mut f = text.split_whitespace();
    let (commit, base, since) = (f.next()?, f.next()?, f.next()?.parse().ok()?);
    (is_commit(commit) && is_commit(base) && f.next().is_none()).then(|| {
        (
            Kept {
                commit: commit.into(),
                since,
            },
            base,
        )
    })
}

#[cfg(test)]
#[path = "kept_tests.rs"]
mod tests;
