//! HOST-update in Rust: one run of it (run.rs), as root, with what it runs
//! (git, gh, nix, proj, claude) run as the machine's user through runuser,
//! and what it keeps between runs in its state dir, which is root's. What it
//! runs as root, it runs by path.
//!
//! - run.rs: the run, in order: a clean copy of main, whether the box runs
//!   it, the bump, the build, then
//! - vm_checks.rs: the VM tests, and the security fixes that can go live
//!   without one main fails too
//! - live.rs: live, with the dead man's switch, healthy and confirmed
//! - bump.rs: what's new upstream, brought into the clone and committed
//! - memo.rs: what a run remembers of trees it built and tested, and of
//!   the VM tests' derivations
//! - kept.rs: the bump a run was testing, kept for the run after it
//! - running.rs: what the machine runs, against what HEAD builds, and what
//!   a run found live
//! - push.rs: what went live, onto main
//! - check.rs: a VM test, in a heavy slot where the machine has them,
//!   built unless the memo has its derivation's result
//! - limit.rs: the time a run has to work in, which its waits for slots
//!   don't use up
//! - follow.rs: main looked at again before each VM test and the switch,
//!   and the run started over when it moved
//! - dispatch.rs: a problem, handed to a Claude job and told to the owner
//! - train.rs: HOST-update's own PR, in a repo whose PRs land through its
//!   merge train
//! - pins.rs: pin files rebuilt onto bump commits before VM tests run
//! - status.rs: what a run did, said and kept

use std::ffi::{OsStr, OsString};
use std::process::{Command, Stdio};

use burrow_github::Gh;

mod bump;
pub mod check;
pub mod config;
mod covers;
mod dispatch;
mod follow;
mod kept;
pub mod limit;
mod live;
mod memo;
pub mod pins;
mod push;
pub mod run;
pub mod running;
pub mod status;
mod train;
mod vm_checks;

#[cfg(test)]
#[path = "testing_tests.rs"]
mod testing;

pub use config::{Config, Covers, Train};

/// Something a run needed broke: it stops there, says why and exits 1.
#[derive(Debug, PartialEq, Eq)]
pub struct Broke(pub String);

/// A run's exit when a VM test or activation failed its trees. It's said
/// and handed to a Claude job, and the memo would answer the same for the
/// same trees, so HOST-update's unit counts it a success
/// (modules/updates.nix's SuccessExitStatus): nothing retries it or takes
/// the unit for broken, and the next run is the next event's. Any other
/// failure exits 1 and is retried, a main that doesn't build too: that's
/// built afresh.
pub const VERDICT: u8 = 3;

impl Config {
    /// What runs a program as the user, ahead of the program: runuser, with
    /// the user's home and runtime dir, and the PATH it's given.
    pub fn as_user(&self) -> Vec<OsString> {
        vec![
            self.runuser.clone().into(),
            "-u".into(),
            self.user.clone().into(),
            "--".into(),
            "env".into(),
            format!("HOME={}", self.home).into(),
            format!("XDG_RUNTIME_DIR=/run/user/{}", self.uid).into(),
            format!("PATH={}", self.path).into(),
        ]
    }

    /// gh, as the user: the machine's gh, which takes the token of the
    /// account a call is about.
    pub fn gh(&self) -> Gh {
        Gh {
            via: self.as_user(),
            ..Gh::default()
        }
    }

    /// git in HOST-update's clone (`work`), as the user: what it printed,
    /// less its trailing newlines, or why it didn't. What it says on stderr
    /// goes to HOST-update's own, the journal.
    pub fn git(&self, args: &[&str]) -> Result<String, String> {
        self.git_with(args, Stdio::inherit())
    }

    /// git, with nothing said on stderr: for a failure the caller says
    /// in words of its own, as a refused push or a merge that conflicts.
    pub fn git_hushed(&self, args: &[&str]) -> Result<String, String> {
        self.git_with(args, Stdio::null())
    }

    fn git_with(&self, args: &[&str], stderr: Stdio) -> Result<String, String> {
        let out = self
            .run_as_user("git")
            .arg("-C")
            .arg(&self.work)
            .args(args)
            .stdin(Stdio::null())
            .stderr(stderr)
            .output()
            .map_err(|e| format!("{}: {e}", self.runuser.display()))?;
        if !out.status.success() {
            return Err(format!("git {}: {}", args.join(" "), out.status));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .trim_end_matches('\n')
            .to_string())
    }

    /// `program`, to run as the user (`as_user`), its arguments still to
    /// come.
    pub fn run_as_user(&self, program: impl AsRef<OsStr>) -> Command {
        let [runuser, rest @ ..] = &self.as_user()[..] else {
            unreachable!("as_user starts with runuser")
        };
        let mut c = Command::new(runuser);
        c.args(rest).arg(program);
        c
    }

    /// What HOST-update recorded in its state file `name`, less its trailing
    /// newlines: nothing when there's no such file, as `cat` reads it.
    pub fn recorded(&self, name: &str) -> String {
        std::fs::read_to_string(self.state.join(name))
            .unwrap_or_default()
            .trim_end_matches('\n')
            .to_string()
    }
}

/// Whether `s` is a full commit id, as git prints one: 40 lowercase hex
/// digits, or 64 in a SHA-256 repo.
pub fn is_commit(s: &str) -> bool {
    [40, 64].contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `s` is a name a run gives a step: a VM test's (an attribute of
/// the flake's checks) or a problem's (a file in jobs/). Letters, digits,
/// - and _, and not -first, so it's neither a path nor an option.
pub fn is_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// The last line a program printed when it went, as `| tail -n1` takes it,
/// or nothing when it failed or printed none.
pub fn last_line(out: std::io::Result<std::process::Output>) -> Option<String> {
    let out = out.ok().filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().last()?.to_string()).filter(|l| !l.is_empty())
}
