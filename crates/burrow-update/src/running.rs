//! What the machine runs, against what HEAD builds. Every system is stamped
//! with the commit it's built from (its configuration revision), so two
//! builds of the same tree from different commits are different store
//! paths, and the stamp alone doesn't say which commits are live.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

use crate::Config;
use crate::follow::IN_SLOT;
use crate::limit::Limit;

/// The word `heavy` runs a toplevel build through when the run has a work
/// limit: announces [`IN_SLOT`] on stdout, then execs `nix` with the rest.
pub const IN_SLOT_RUN: &str = "in-slot";

/// heavy's words ahead of what it runs: a slot ahead of other work
/// (`--first`), held with no ceiling of heavy's own (`--timeout 0`). The
/// run's work limit (limit.rs) bounds a build or a VM test as it bounds the
/// run, and the machine's default ceiling, shorter than that, would stop
/// one the run has the time for.
pub(crate) const HEAVY: [&str; 4] = ["--first", "--timeout", "0", "--"];

/// Whether heavy stopped what it ran at its slot's ceiling
/// ([`burrow_heavy::TIMED_OUT`]), which says nothing of what it ran.
pub(crate) fn timed_out(status: ExitStatus) -> bool {
    status.code() == Some(i32::from(burrow_heavy::TIMED_OUT))
}

/// How a `nix` run through [`run_nix_stdout`] went, when it didn't.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ran {
    /// It failed, or couldn't start: what nix said is in its log.
    Failed,
    /// heavy stopped it at its slot's ceiling ([`timed_out`]): nothing of
    /// the tree.
    Stopped,
}

/// What a run says when heavy stopped its build ([`Build::Stopped`]).
pub(crate) const STOPPED: &str = "heavy stopped the build at its slot's time limit";

/// Announces that the heavy slot has been acquired, then execs `nix` with
/// `args`.
pub fn in_slot_run(args: &[OsString]) -> u8 {
    if let Err(e) = writeln!(std::io::stdout(), "{IN_SLOT}") {
        eprintln!("couldn't say it's in its slot: {e}");
    }
    let _ = std::io::stdout().flush();
    let e = Command::new("nix").args(args).exec();
    eprintln!("nix: {e}");
    127
}

/// What the machine runs, as a run found it when it began: the system
/// (`current`, a store path) and the commit it's stamped with, when that's
/// one (`rev`, which a build from a dirty checkout ends in -dirty).
pub struct Running {
    pub current: String,
    pub rev: Option<String>,
}

impl Running {
    /// What runs: the system, and its stamp (as nixos-version says it), or
    /// none when that isn't a commit. A stamp that isn't 40 hex digits, with
    /// -dirty or not, is none, since it goes into a Nix expression as it
    /// is; nothing at all is a system with no stamp.
    pub fn parse(current: &str, rev: &str) -> Option<Running> {
        let commit = rev.strip_suffix("-dirty").unwrap_or(rev);
        let rev = match rev {
            "" => None,
            _ if commit.len() == 40
                && commit
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                Some(rev.to_string())
            }
            _ => return None,
        };
        Some(Running {
            current: current.to_string(),
            rev,
        })
    }
}

/// What to do with a system that runs already (`runs_already`).
#[derive(Debug, PartialEq, Eq)]
pub enum Already {
    /// A bump of HOST-update's own that it put live itself, through the
    /// switch and the health check: push it to main, once the VM tests pass
    /// on HEAD's tree. (Never in a train repo, where a bump isn't switched
    /// to.)
    Up,
    /// One someone else put live: hold it until main has it.
    Hold,
    /// Nothing new: nothing to do.
    Current,
}

/// How a `nix build` went: its store path, a flake/build failure, or a
/// `nix-daemon` disconnect or heavy's stop that says nothing about the
/// tree.
pub enum Build {
    Ok(String),
    Failed,
    DaemonLost,
    /// heavy stopped it at its slot's ceiling ([`timed_out`]).
    Stopped,
}

/// HEAD's system, built: its store path, or nothing when it doesn't build.
/// What nix says goes to logs/build.log, in place of the last build's, each
/// build's own output as it comes: burrow-dispatch takes a write there for
/// the run at work, so a long build (a patched package from source) isn't a
/// stall while it builds.
///
/// The system is a garbage collector's root from the moment nix makes it
/// (`built`), not a path nothing holds: a run checks it for many minutes
/// before it switches, and the store's daily collection, or one a build
/// starts when the disk runs low, can take it away in between (it did on
/// 2026-11-23, and the switch found no system there).
pub fn build(cfg: &Config) -> Option<String> {
    build_in(cfg, None)
}

/// [`build`], handing any wait for a `heavy` slot back to `limit`.
pub(crate) fn build_in(cfg: &Config, limit: Option<&Limit>) -> Option<String> {
    match build_checked_in(cfg, limit) {
        Build::Ok(path) => Some(path),
        Build::Failed | Build::DaemonLost | Build::Stopped => None,
    }
}

/// [`build`], distinguishing a `nix-daemon` disconnect from a flake failure.
pub fn build_checked(cfg: &Config) -> Build {
    build_checked_in(cfg, None)
}

/// [`build_checked`], handing any wait for a `heavy` slot back to `limit`.
pub(crate) fn build_checked_in(cfg: &Config, limit: Option<&Limit>) -> Build {
    let log_path = cfg.state.join("logs/build.log");
    let Ok(log) =
        File::create(&log_path).map_err(|e| eprintln!("{}: logs/build.log: {e}", cfg.update))
    else {
        return Build::Failed;
    };
    let toplevel = format!(
        "{}#nixosConfigurations.{}.config.system.build.toplevel",
        cfg.work.display(),
        cfg.configuration
    );
    let out_link = built(cfg);
    let out_link_s = out_link.to_string_lossy();
    match run_nix_build(
        cfg,
        limit,
        log,
        &[
            "build",
            "-L",
            "--print-out-paths",
            "--out-link",
            &out_link_s,
            &toplevel,
        ],
    ) {
        Ok(path) => Build::Ok(path),
        Err(Ran::Stopped) => Build::Stopped,
        Err(Ran::Failed) if daemon_lost(&log_path) => Build::DaemonLost,
        Err(Ran::Failed) => Build::Failed,
    }
}

pub(crate) fn daemon_lost(log: &std::path::Path) -> bool {
    let Ok(text) = fs::read_to_string(log) else {
        return false;
    };
    text.lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(5)
        .any(|l| {
            l.starts_with("error: ")
                && [
                    "Connection reset by peer",
                    "Broken pipe",
                    "unexpected end-of-file",
                    "cannot connect to socket",
                ]
                .iter()
                .any(|p| l.contains(p))
        })
}

/// The root that holds the last system a run built: beside the run's
/// checkout, which is the user's to write in as nix runs as them, and out
/// of its tree, so git never sees it.
pub fn built(cfg: &Config) -> PathBuf {
    let mut link = cfg.work.clone().into_os_string();
    link.push(".system");
    link.into()
}

/// Whether HEAD's system is the one running, apart from the commit it's
/// stamped with. (A build from a dirty checkout, then committed, differs
/// only there.) A comparison that can't be made, HEAD unread or the build
/// failed, is no.
pub fn same_as_running(cfg: &Config, run: &Running) -> bool {
    same_as_running_in(cfg, None, run)
}

pub(crate) fn same_as_running_in(cfg: &Config, limit: Option<&Limit>, run: &Running) -> bool {
    let Ok(head) = cfg.git(&["rev-parse", "HEAD"]) else {
        return false;
    };
    let Ok(log) = OpenOptions::new()
        .append(true)
        .create(true)
        .open(cfg.state.join("logs/build.log"))
    else {
        return false;
    };
    let stamp = run
        .rev
        .as_ref()
        .map_or_else(|| "null".to_string(), |r| format!("\"{r}\""));
    let expr = format!(
        "
    let f = builtins.getFlake \"git+file://{work}?rev={head}\"; in
    (f.nixosConfigurations.{config}.extendModules {{
      modules = [ ({{ lib, ... }}: {{ system.configurationRevision = lib.mkForce {stamp}; }}) ];
    }}).config.system.build.toplevel",
        work = cfg.work.display(),
        config = cfg.configuration,
    );
    let out = run_nix_build(
        cfg,
        limit,
        log,
        &[
            "build",
            "--impure",
            "--no-link",
            "-L",
            "--print-out-paths",
            "--expr",
            &expr,
        ],
    );
    out.is_ok_and(|out| out == run.current)
}

/// Whether main, `main` and checked out, is what runs: the system stamped
/// with it, the one a run put live as that main while it still runs, or one
/// that's the same apart from its stamp. Each asks of the system that runs:
/// a run's record of what it put live says nothing once anyone has switched
/// since (a rollback, or a trial boot that fell back).
pub fn main_runs(cfg: &Config, run: &Running, main: &str) -> bool {
    main_runs_in(cfg, None, run, main)
}

pub(crate) fn main_runs_in(cfg: &Config, limit: Option<&Limit>, run: &Running, main: &str) -> bool {
    run.rev.as_deref() == Some(main)
        || (cfg.recorded("deployed-main") == main && cfg.recorded("deployed") == run.current)
        || same_as_running_in(cfg, limit, run)
}

/// Whether `new`, HEAD's system, runs already, and if so what to do with it.
/// It runs already when it's that very system, or, when HEAD is a commit
/// this run made (`made`: a bump),
/// the same one apart from its stamp. Each run makes that commit afresh, at
/// its own time, so its stamp never matches the one an earlier run put
/// live, even when nothing that runs differs. (Of HEAD as main itself, the
/// run asked before building, unless it's forced.)
///
/// What runs already is put up only once HOST-update put that system live
/// itself (its record in `deployed`).
pub fn runs_already(cfg: &Config, run: &Running, new: &str, made: bool) -> Option<Already> {
    runs_already_in(cfg, None, run, new, made)
}

pub(crate) fn runs_already_in(
    cfg: &Config,
    limit: Option<&Limit>,
    run: &Running,
    new: &str,
    made: bool,
) -> Option<Already> {
    if new != run.current && !(made && same_as_running_in(cfg, limit, run)) {
        return None;
    }
    Some(if !made {
        Already::Current
    } else if cfg.recorded("deployed") == run.current {
        Already::Up
    } else {
        Already::Hold
    })
}

/// How far main is live once a run has put HEAD live: up to `main`, the
/// main it started from, or, when HEAD is on main as it went live (pushed as
/// it was, or main itself), up to HEAD.
pub fn live_through(cfg: &Config, main: &str) -> String {
    match cfg.git(&["rev-parse", "HEAD"]) {
        Ok(head) if cfg.recorded("deployed-main") == head => head,
        _ => main.to_string(),
    }
}

/// That every commit of main up to `main` is in `running`, the system that
/// runs: what a run found, for burrow-dispatch, which counts main's commits
/// past it as not live yet (live.json). The stamp can't say it: a system
/// that runs already keeps an older commit's. It names the system, so a switch to another since, by anyone,
/// leaves it saying nothing. Written whole, or not at all.
pub fn live_at(cfg: &Config, main: &str, running: &str) -> Result<(), String> {
    let live = cfg.state.join("live.json");
    let new = cfg.state.join("live.json.new");
    let text = serde_json::json!({"main": main, "running": running}).to_string() + "\n";
    fs::write(&new, text)
        .and_then(|()| fs::rename(&new, &live))
        .map_err(|e| format!("{}: {e}", live.display()))
}

/// Whether a run found `run` live as a main (live.json) that `main` has
/// since moved past, or is: a PR someone put live by hand, found to be
/// main's once it landed (same_as_running), stays on main when main moves on,
/// though its stamp, the PR's own commit, is no ancestor of main once the PR
/// lands squashed. A record that can't be read, of another system, or of a
/// main the clone doesn't have behind `main`, is no.
pub fn was_main(cfg: &Config, run: &Running, main: &str) -> bool {
    let Ok(text) = fs::read(cfg.state.join("live.json")) else {
        return false;
    };
    let Ok(live) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return false;
    };
    let (Some(was), Some(running)) = (live["main"].as_str(), live["running"].as_str()) else {
        return false;
    };
    running == run.current
        && crate::is_commit(was)
        && cfg
            .git_hushed(&["merge-base", "--is-ancestor", was, main])
            .is_ok()
}

/// Runs `nix` with `args` as the user, its stderr to `log`, taking a `heavy`
/// slot ([`HEAVY`], matching `check.rs`) when the machine has them (#1607).
/// When `limit` is given, waiting for the slot is handed back to the work
/// limit via [`IN_SLOT_RUN`].
fn run_nix_build(
    cfg: &Config,
    limit: Option<&Limit>,
    log: File,
    args: &[&str],
) -> Result<String, Ran> {
    let out = run_nix_stdout(cfg, limit, log, args)?;
    out.lines()
        .rev()
        .find(|l| !l.is_empty())
        .map(String::from)
        .ok_or(Ran::Failed)
}

/// Runs `nix` with `args` as the user, its stderr to `log`, taking a `heavy`
/// slot when configured, and returns all stdout on success.
pub(crate) fn run_nix_stdout(
    cfg: &Config,
    limit: Option<&Limit>,
    log: File,
    args: &[&str],
) -> Result<String, Ran> {
    // What heavy's exit says, when nix didn't pass.
    let ran = |status: ExitStatus| {
        if cfg.heavy.is_some() && timed_out(status) {
            Ran::Stopped
        } else {
            Ran::Failed
        }
    };
    let bytes = match (&cfg.heavy, limit) {
        (Some(heavy), Some(limit)) => {
            let mut c = cfg.run_as_user(heavy);
            let mut child = c
                .args(HEAVY)
                .arg(&cfg.program)
                .arg(IN_SLOT_RUN)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(log)
                .spawn()
                .map_err(|_| Ran::Failed)?;
            let said = child.stdout.take().and_then(|s| limit.wait(s));
            let mut buf = Vec::new();
            let read_ok = said.is_some_and(|mut said| said.read_to_end(&mut buf).is_ok());
            let status = child.wait().map_err(|_| Ran::Failed)?;
            if !status.success() {
                return Err(ran(status));
            }
            if !read_ok {
                return Err(Ran::Failed);
            }
            buf
        }
        (Some(heavy), None) => {
            let mut c = cfg.run_as_user(heavy);
            c.args(HEAVY)
                .arg("nix")
                .args(args)
                .stdin(Stdio::null())
                .stderr(log);
            let out = c.output().map_err(|_| Ran::Failed)?;
            if !out.status.success() {
                return Err(ran(out.status));
            }
            out.stdout
        }
        (None, _) => {
            let mut c = cfg.run_as_user("nix");
            c.args(args).stdin(Stdio::null()).stderr(log);
            let out = c.output().map_err(|_| Ran::Failed)?;
            if !out.status.success() {
                return Err(Ran::Failed);
            }
            out.stdout
        }
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
#[path = "running_tests.rs"]
mod tests;
