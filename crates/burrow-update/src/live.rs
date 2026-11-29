//! Live, with the dead man's switch; healthy, or straight back. A system a
//! run found live already went through this when it went live.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use burrow_switch::switch::{ACTIVATION, DOWNGRADE, PENDING};

use crate::Broke;
use crate::dispatch::{open, settled};
use crate::run::{End, Run, Step, name};
use crate::status::Outcome;

/// How taking back a switch (`HOST-switch --abort`) went.
enum Back {
    /// Reverted cleanly (or nothing was pending).
    Reverted,
    /// Another switch replaced this one, and stays.
    Replaced,
    /// The abort itself failed; the dead man's switch reverts it.
    Failed,
}

/// How long the health check waits for the box to settle after a switch,
/// in seconds.
const SETTLE: &str = "180";

impl Run<'_> {
    /// Whether the system that runs is a bump the updater before this one
    /// put live itself (its record in `deployed`) and left unmerged: the
    /// commit it's stamped with is one the clone has and main doesn't. That
    /// takes positive evidence: no stamp, a stamp the clone can't read, or
    /// any failed query is not it. Going back to main from such a bump can
    /// be a downgrade the switch would refuse for ever, so then, and only
    /// then, it's allowed. Anything else (a rollback main itself carries, a
    /// first install, a system someone else switched to) keeps the switch's
    /// check.
    fn leaves_old_bump(&self) -> bool {
        let run = &self.running;
        let Some(rev) = run.rev.as_deref() else {
            return false;
        };
        self.cfg.train.is_some()
            && run.current == self.cfg.recorded("deployed")
            && run.rev.as_deref() != Some(self.cfg.recorded("deployed-main").as_str())
            && self
                .cfg
                .git_hushed(&["cat-file", "-e", &format!("{rev}^{{commit}}")])
                .is_ok()
            && self.not_ancestor(rev)
    }

    /// That git positively says `rev` is no ancestor of main: exit status 1
    /// of `merge-base --is-ancestor`. A failure to ask (a missing object, a
    /// traversal or execution error) says nothing.
    fn not_ancestor(&self, rev: &str) -> bool {
        self.cfg
            .run_as_user("git")
            .arg("-C")
            .arg(&self.cfg.work)
            .args(["merge-base", "--is-ancestor", rev, &self.main])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.code() == Some(1))
    }

    pub(crate) fn go_live(&mut self) -> Step {
        // A bump in a train repo isn't switched to: it goes live after it
        // lands, as main.
        if self.live || (self.changed && self.cfg.train.is_some()) {
            return Ok(());
        }
        let cfg = self.cfg;
        // The system that runs is a bump the updater before this one left
        // live, and its healthy PR is open: switching back to main would let
        // that updater ride it again, and this one return, for ever. It
        // waits for the PR to land (once, for this hand-over). A stuck PR
        // doesn't wait: the next run replaces it, but only once main runs.
        if let (Some(n), true) = (self.behind, self.leaves_old_bump()) {
            return Err(self.end(
                Outcome::Held,
                &format!(
                    "{} runs a bump the updater before this one put live, and its PR #{n} is open; holding until it lands",
                    cfg.host
                ),
            ));
        }
        // Never a main origin has moved past: the run starts over from the
        // new one, which is what goes live.
        self.still_main()?;
        let tools = &cfg.tools;
        let log = cfg.state.join("logs/switch.log");
        let before = cfg.state.join("health-before");
        let snapped = Command::new(&tools.health)
            .arg("snapshot")
            .arg(&before)
            .status()
            .is_ok_and(|s| s.success());
        if !snapped {
            return Err(Broke(format!("{} snapshot: failed", name(&tools.health))).into());
        }
        let claude_before = self.claude_version();
        let (out, err) = to(&log, false)?;
        let mut switch_cmd = Command::new(&tools.switch);
        switch_cmd
            .env("BURROW_CONFIRM_WITHIN", &cfg.within)
            // Decided under the switch's own lock: one that went pending
            // while this built is someone's, mid-change, and stays.
            .args(["--toplevel", &self.new, "--unless-pending"]);
        if self.leaves_old_bump() {
            switch_cmd.arg("--allow-downgrade");
        }
        let switched = switch_cmd
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .status()
            .ok();
        let switch = name(&tools.switch);
        let what = self.what()?;
        match switched.and_then(|s| if s.success() { Some(0) } else { s.code() }) {
            Some(0) => {}
            // Nothing to take back: what's pending isn't this run's.
            Some(c) if c == i32::from(PENDING) => {
                return Err(self.end(
                    Outcome::Held,
                    &format!("a {switch} went pending while it built; trying again next run"),
                ));
            }
            Some(c) if c == i32::from(DOWNGRADE) => {
                let e = self.end(
                    Outcome::Failed,
                    "the switch refused it as a downgrade; nothing changed",
                );
                self.dispatch(
                    "switch",
                    &format!(
                        "{}: {switch} refused {} ({what}) as built from an older nixpkgs than the running system, so nothing went live. The output is {}. Find out why the new system looks older (each reads nixpkgs' date from its /etc/burrow/inputs.json) and fix it. {}",
                        cfg.update,
                        self.new,
                        log.display(),
                        self.rules
                    ),
                );
                return Err(e);
            }
            Some(c) if c == i32::from(ACTIVATION) => {
                let (back, e) = match self.back(&log) {
                    Back::Reverted => {
                        if let Err(Broke(why)) = self.memo.failed_activation(&self.main) {
                            eprintln!("{}: {why}", cfg.update);
                        }
                        ("reverted", self.verdict("activation failed; reverted"))
                    }
                    Back::Replaced => {
                        let back = "a switch since replaced it, and stays";
                        (
                            back,
                            self.end(Outcome::Failed, &format!("activation failed; {back}")),
                        )
                    }
                    Back::Failed => {
                        let back = "abort failed; it reverts by itself";
                        (
                            back,
                            self.end(Outcome::Failed, &format!("activation failed; {back}")),
                        )
                    }
                };
                self.dispatch(
                    "activation",
                    &format!(
                        "{}: switching to {} ({what}) failed during activation; {back}. The output is {}; journalctl has the rest. Fix it. {}",
                        cfg.update,
                        self.new,
                        log.display(),
                        self.rules
                    ),
                );
                return Err(e);
            }
            _ => {
                // Failed before activation (for example, the revert wouldn't
                // arm, or switch-to-configuration was locked) or exited
                // unexpectedly: take back anything pending without blaming the
                // tree, so a transient switch error is retried.
                let back = match self.back(&log) {
                    Back::Reverted => "reverted",
                    Back::Replaced => "a switch since replaced it, and stays",
                    Back::Failed => "abort failed; it reverts by itself",
                };
                let e = self.end(Outcome::Failed, &format!("switch failed; {back}"));
                self.dispatch(
                    "switch",
                    &format!(
                        "{}: switching to {} ({what}) failed before activation completed; {back}. The output is {}; journalctl has the rest. Fix it. {}",
                        cfg.update,
                        self.new,
                        log.display(),
                        self.rules
                    ),
                );
                return Err(e);
            }
        }
        let compared = Command::new(&tools.health)
            .arg("compare")
            .arg(&before)
            .arg(SETTLE)
            .stdin(Stdio::null())
            .output();
        let (healthy, said) = compared.map_or((false, String::new()), |o| {
            let said = String::from_utf8_lossy(&o.stdout)
                .trim_end_matches('\n')
                .to_string();
            (o.status.success(), said)
        });
        if healthy {
            // What it didn't count against the switch (what can't pass
            // while a check fails, such as the Remote Control servers while
            // Claude Code isn't logged in) goes in the journal; the
            // heartbeat tells the owner about the failing check itself.
            for line in said.lines().skip(1) {
                self.warn(&format!("not the switch's doing: {line}"));
            }
        } else {
            let bad = said;
            if matches!(self.back(&log), Back::Replaced) {
                // What it measured was partly that one's: nothing to say
                // about its own.
                return Err(self.replaced());
            }
            let e = self.end(
                Outcome::Failed,
                &format!("unhealthy after the switch ({bad}); reverted"),
            );
            self.dispatch(
                "health",
                &format!(
                    "{} switched {} to {} ({what}) and these regressed: {bad}. It reverted right away. Find out why (journalctl, the unit logs, a diff of the two systems: nix store diff-closures {} {}) and fix it. {}",
                    cfg.update,
                    cfg.host,
                    self.new,
                    self.running.current,
                    self.new,
                    self.rules
                ),
            );
            open(
                cfg,
                "health",
                "An update broke something and was rolled back",
                &format!(
                    "{} switched to {what} and then: {bad}. {} went straight back to the previous system. A Claude job is on it; this closes when an update goes through.",
                    cfg.update, cfg.host
                ),
            );
            return Err(e);
        }

        // Claude Code itself: if it changed, it still answers. A failure
        // here is noted, not reverted: it can be Anthropic's side as easily
        // as ours.
        if self.claude_version() != claude_before && !self.claude_answers() {
            self.warn("warning: the new Claude Code didn't answer a one-line prompt");
        }

        let (out, err) = to(&log, true)?;
        let confirmed = Command::new(&tools.confirm)
            .arg(&self.new)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .status()
            .ok()
            .and_then(|s| s.code());
        if confirmed == Some(i32::from(PENDING)) {
            return Err(self.replaced());
        }
        if confirmed != Some(0) {
            return Err(self.end(
                Outcome::Failed,
                &format!(
                    "health was fine but {} failed; it reverts by itself",
                    name(&tools.confirm)
                ),
            ));
        }
        for key in ["switch", "activation", "health"] {
            settled(cfg, key, "An update went through.");
        }
        if self.untested.is_empty() {
            settled(cfg, "untested", "An update passed every VM test again.");
        }
        Ok(())
    }

    /// Its own switch taken back, saying so in its log: whatever that says,
    /// the dead man's switch reverts it in the end.
    fn back(&self, log: &Path) -> Back {
        let mut c = Command::new(&self.cfg.tools.switch);
        c.args(["--abort", &self.new]).stdin(Stdio::null());
        if let Ok((out, err)) = to(log, true) {
            c.stdout(out).stderr(err);
        }
        match c.status().ok().and_then(|s| s.code()) {
            Some(0) => Back::Reverted,
            Some(c) if c == i32::from(PENDING) => Back::Replaced,
            _ => Back::Failed,
        }
    }

    /// Its switch replaced by another before it was kept: the run holds,
    /// neither keeping nor taking back what's pending, and tries again.
    fn replaced(&self) -> End {
        self.end(
            Outcome::Held,
            &format!(
                "a {} replaced its switch before it was kept; trying again next run",
                name(&self.cfg.tools.switch)
            ),
        )
    }

    /// Claude Code's version, as the user runs it: nothing when it doesn't
    /// say.
    fn claude_version(&self) -> String {
        self.cfg
            .run_as_user("claude")
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim_end_matches('\n')
                    .to_string()
            })
            .unwrap_or_default()
    }

    /// Whether Claude Code answers a one-line prompt, in the user's home,
    /// within two minutes.
    fn claude_answers(&self) -> bool {
        let out = self
            .cfg
            .run_as_user("timeout")
            .args([
                "120",
                "claude",
                "-p",
                "Reply with the single word OK.",
                "--max-turns",
                "1",
            ])
            .current_dir(&self.cfg.home)
            .stdin(Stdio::null())
            .output();
        out.is_ok_and(|o| {
            String::from_utf8_lossy(&o.stdout).contains("OK")
                || String::from_utf8_lossy(&o.stderr).contains("OK")
        })
    }

    /// `line`, in the journal as a warning of HOST-update's.
    fn warn(&self, line: &str) {
        let cfg = self.cfg;
        let logged = Command::new(&cfg.tools.logger)
            .args(["-t", &cfg.update, "-p", "warning"])
            .stdin(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                if let Some(mut stdin) = c.stdin.take() {
                    writeln!(stdin, "{line}")?;
                }
                c.wait()
            });
        if !logged.is_ok_and(|s| s.success()) {
            eprintln!("{line}");
        }
    }
}

/// The switch's log, for a program's stdout and stderr both, as `>LOG 2>&1`
/// has it: from scratch, or after what's in it (`>>`).
fn to(log: &Path, append: bool) -> Result<(File, File), Broke> {
    let broke = |e: std::io::Error| Broke(format!("{}: {e}", log.display()));
    let out = OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(log)
        .map_err(broke)?;
    let err = out.try_clone().map_err(broke)?;
    Ok((out, err))
}
