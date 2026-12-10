//! HOST-switch: the running system changed with a dead man's switch.
//!
//! The new system goes live at once but is NOT made the boot default.
//! Unless HOST-confirm runs within the window, the previous system is
//! switched back in by itself. If the box hangs outright, a hardware
//! watchdog (if it has one) reboots it into the last confirmed generation.
//! So a change that cuts off SSH, Tailscale or Claude itself undoes itself.
//! An activation that hangs is killed three quarters of the way through the
//! window and reverted at once, so the old system is back before the window
//! ends.
//!
//! It won't put a system live whose nixpkgs is older than the running one's
//! (that would quietly undo security fixes) unless told
//! `--allow-downgrade`; it knows nixpkgs' date from /etc/burrow/inputs.json,
//! which burrow.switch.flakeInputs writes.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustix::fs::{Access, FlockOperation, access, flock};

use crate::{Broke, Config, as_recorded, canonical, complain, exit_of, ran, say};

/// What a switch exits with when it refuses a downgrade, before anything
/// changed (HOST-update tells it by this).
pub const DOWNGRADE: u8 = 3;

/// What a switch told `--unless-pending` exits with when a switch is
/// pending, and a confirm or an abort told the system it means when what's
/// pending is another: it changed nothing (HOST-update holds by it).
pub const PENDING: u8 = 4;

/// What a switch exits with when activation ran and failed or timed out
/// (HOST-update remembers it once reverted, and does not blame the tree
/// when the switch failed before activating).
pub const ACTIVATION: u8 = 5;

/// What switch-to-configuration exits with when someone else holds its
/// lock: it changed nothing.
const LOCKED: i32 = 11;

/// systemd-oomd (burrow.ops.oomd) never picks the switch's own units: a
/// killed revert would leave the unconfirmed system live with nothing left
/// to undo it, and a killed activation leaves it half switched.
const KEEP: &str = "--property=ManagedOOMPreference=omit";

#[derive(Debug, PartialEq, Eq)]
pub enum Word {
    /// Put a system live: built from a flake (the machine's, unless one's
    /// named), or one already built (`--toplevel`). Told
    /// `--unless-pending`, it doesn't when another switch is pending as it
    /// takes the lock: that one is someone's, mid-change.
    Switch {
        system: System,
        allow_downgrade: bool,
        unless_pending: bool,
    },
    /// What's pending.
    Status,
    /// A pending switch reverted now instead of waiting. Told the system
    /// it means, it doesn't when what's pending is another: a switch that
    /// replaced that one is someone's, mid-change.
    Abort(Option<PathBuf>),
    /// What the revert's units run: the confirmed system put back.
    RevertTo(PathBuf),
    /// What the activation's unit runs: record that activation began, then
    /// exec `switch-to-configuration test`.
    Activate(PathBuf),
    /// What the activation's unit runs as it stops, with the system it was
    /// putting live.
    ActivationStopped(PathBuf),
}

#[derive(Debug, PartialEq, Eq)]
pub enum System {
    Flake(Option<PathBuf>),
    Toplevel(PathBuf),
}

/// Its words, `--allow-downgrade` and `--unless-pending` anywhere among
/// them: nothing when they aren't.
pub fn parse(words: &[String]) -> Option<Word> {
    let flag = |f: &str| words.iter().any(|w| w == f);
    let (allow_downgrade, unless_pending) = (flag("--allow-downgrade"), flag("--unless-pending"));
    let words: Vec<&str> = words
        .iter()
        .map(String::as_str)
        .filter(|w| !matches!(*w, "--allow-downgrade" | "--unless-pending"))
        .collect();
    let path = |p: &str| (!p.is_empty()).then(|| PathBuf::from(p));
    let switch = |system| Word::Switch {
        system,
        allow_downgrade,
        unless_pending,
    };
    Some(match words[..] {
        [] => switch(System::Flake(None)),
        ["--status"] => Word::Status,
        ["--abort"] => Word::Abort(None),
        // The system it means, as a path from the root.
        ["--abort", p] if p.starts_with('/') => Word::Abort(Some(p.into())),
        ["--toplevel", p] => switch(System::Toplevel(path(p)?)),
        ["--revert-to", p] => Word::RevertTo(path(p)?),
        ["--activate", p] => Word::Activate(path(p)?),
        ["--activation-stopped", p] => Word::ActivationStopped(path(p)?),
        [dir] if !dir.starts_with('-') => switch(System::Flake(Some(path(dir)?))),
        _ => return None,
    })
}

/// How a unit runs HOST-switch itself: this binary, with its config.
pub struct Me {
    pub exe: PathBuf,
    pub config: PathBuf,
}

impl Me {
    /// As a command line, for a unit's ExecStopPost.
    fn line(&self, words: &[&Path]) -> String {
        let mut line = format!("{} {}", self.exe.display(), self.config.display());
        for w in words {
            line.push(' ');
            line.push_str(&w.to_string_lossy());
        }
        line
    }
}

/// Runs `word`, with `within` the window a switch waits for its confirm:
/// what it exits with, or why it broke.
pub fn run(cfg: &Config, me: &Me, within: &str, word: &Word) -> Result<u8, Broke> {
    match word {
        Word::Switch {
            system,
            allow_downgrade,
            unless_pending,
        } => switch(cfg, me, within, system, *allow_downgrade, *unless_pending),
        Word::Status => status(cfg),
        Word::Abort(mine) => abort(cfg, me, mine.as_deref()),
        Word::RevertTo(prev) => revert_to(cfg, prev),
        Word::Activate(new) => activate(cfg, new),
        Word::ActivationStopped(new) => activation_stopped(cfg, new),
    }
}

fn switch(
    cfg: &Config,
    me: &Me,
    within: &str,
    system: &System,
    allow_downgrade: bool,
    unless_pending: bool,
) -> Result<u8, Broke> {
    // As systemd reads the window, before anything: the revert's timer and
    // the activation's deadline both come from it.
    let Some(window) = microseconds(cfg, within) else {
        complain(&format!(
            "{}: {within}: not a time span systemd reads",
            cfg.switch
        ));
        return Ok(2);
    };
    // A system it built stays rooted until this returns: live by then, the
    // running system holds it.
    let (new, _root) = match system {
        System::Toplevel(path) => (
            fs::canonicalize(path).unwrap_or_else(|_| path.clone()),
            None,
        ),
        System::Flake(dir) => {
            let (new, root) = build(cfg, dir.as_deref().unwrap_or(&cfg.flake))?;
            (new, Some(root))
        }
    };
    if access(new.join("bin/switch-to-configuration"), Access::EXEC_OK).is_err() {
        complain(&format!("not a NixOS system: {}", new.display()));
        return Ok(1);
    }
    // Told `--unless-pending`, it decides under the lock it then holds
    // through the switch, so a switch that went pending while this one
    // built (someone's, mid-change) is seen and left be: not even said to
    // be "already running", which would have its caller confirm it.
    let held = if unless_pending {
        let lock = cfg.lock()?;
        if let Some(pending) = cfg.recorded("pending")? {
            complain(&format!(
                "{} is pending; not switching over it (it's someone's, mid-change)",
                pending.display()
            ));
            return Ok(PENDING);
        }
        Some(lock)
    } else {
        None
    };
    if new == cfg.running()? {
        say(&format!("already running {}", new.display()));
        return Ok(0);
    }
    if !allow_downgrade && stamp(&new) < stamp(&cfg.current) {
        complain(&format!(
            "refusing: {} is built from an older nixpkgs than the running system",
            new.display()
        ));
        complain(
            "(that would undo security fixes; pull origin/main first, or pass --allow-downgrade)",
        );
        return Ok(DOWNGRADE);
    }

    let _lock = match held {
        Some(lock) => lock,
        None => cfg.lock()?,
    };
    // The last *confirmed* system, even if an earlier switch is still
    // pending: read under the lock, as a confirm may have just moved it.
    let prev = canonical(&cfg.profile)?;
    // Any earlier pending switch disarmed; if its revert already fired, it
    // lands rather than being interrupted halfway through activating.
    cfg.systemctl_quiet(&["stop", &cfg.timer()]);
    cfg.wait_while(Config::reverting);
    // From here until the new revert timer is armed, any early return or
    // unwind re-arms the earlier pending switch's revert (or reverts now if
    // that won't arm), so an unconfirmed system is never left without one.
    let mut guard = RevertGuard::new(cfg, me, within, &prev);
    let before = Before::read(cfg)?;
    guard.before = Some(before);
    cfg.systemctl_quiet(&["reset-failed", &cfg.timer(), &cfg.service()]);
    cfg.remove("revert-failed")?;
    cfg.remove("activation-ran")?;
    cfg.write("prev", &prev)?;
    cfg.write("pending", &new)?;

    // The revert armed before anything is touched.
    arm(cfg, me, within, &prev)?;
    guard.disarm();

    run_activation(cfg, me, within, window, &new, &prev)
}

fn run_activation(
    cfg: &Config,
    me: &Me,
    within: &str,
    window: u64,
    new: &Path,
    prev: &Path,
) -> Result<u8, Broke> {
    // Activating in a unit of its own, so it finishes even if it restarts
    // whatever called it. switch-to-configuration holds the lock the revert
    // needs, so a hung activation would hold off the revert for good: it
    // gets three quarters of the window, and the rest is the revert's.
    // Killing it halfway leaves nothing behind: the revert picks up the
    // units it stopped from the list switch-to-configuration keeps in
    // /run/nixos, a start that never ends is stopped by the revert's own
    // activation, and tests/switch.nix holds them to that.
    // Run through `--activate` so a transient unit that never started
    // `switch-to-configuration` (e.g. a systemd-run/manager failure) does
    // not leave `activation-ran` and stays retryable (exit 1, not ACTIVATION).
    let activated = Command::new(&cfg.tools.systemd_run)
        .arg(format!("--unit={}-activate", cfg.switch))
        .args([KEEP, "--collect", "--wait", "--pipe", "--quiet"])
        .arg(format!("--property=RuntimeMaxSec={}us", window * 3 / 4))
        .arg("--property=TimeoutStopSec=5s")
        .arg(format!(
            "--property=ExecStopPost={}",
            me.line(&[Path::new("--activation-stopped"), new])
        ))
        .arg(&me.exe)
        .arg(&me.config)
        .arg("--activate")
        .arg(new)
        .stdin(Stdio::null())
        .status();
    let ran = cfg.recorded("activation-ran")?.as_deref() == Some(new);
    let _ = cfg.remove("activation-ran");
    let prev = prev.display();
    // The timer's gone once the revert has fired or the deadline started
    // it: the old system is coming back whatever the activation said.
    if cfg.show(&cfg.timer(), "SubState") != "waiting" {
        complain(&format!(
            "not kept: activating took too long for a {within} window, so it reverts to {prev}"
        ));
        return Ok(if ran { ACTIVATION } else { 1 });
    }
    let failed = match activated {
        Ok(s) => match exit_of(Ok(s)) {
            0 => None,
            LOCKED => Some(1),
            _ if ran => Some(ACTIVATION),
            _ => Some(1),
        },
        Err(_) => Some(1),
    };
    if let Some(rc) = failed {
        complain(&format!(
            "activation reported errors; it will revert in {within} unless you run {}",
            cfg.confirm
        ));
        return Ok(rc);
    }
    say(&format!("live: {}", new.display()));
    say(&format!(
        "run {} within {within} to keep it (and make it the boot default)",
        cfg.confirm
    ));
    Ok(0)
}

/// The revert's timer: back to `prev` in `within`.
fn arm(cfg: &Config, me: &Me, within: &str, prev: &Path) -> Result<(), Broke> {
    ran(Command::new(&cfg.tools.systemd_run)
        .arg(format!("--unit={}", cfg.revert))
        .arg(format!("--on-active={within}"))
        .args([
            "--timer-property=AccuracySec=1s",
            "--property=Type=oneshot",
            KEEP,
        ])
        .arg(format!("--setenv=PATH={}", cfg.path))
        .arg(&me.exe)
        .arg(&me.config)
        .arg("--revert-to")
        .arg(prev))
}

/// What was pending before a switch, and whether its revert had failed.
struct Before {
    pending: Option<PathBuf>,
    revert_failed: Option<PathBuf>,
}

impl Before {
    fn read(cfg: &Config) -> Result<Before, Broke> {
        Ok(Before {
            pending: cfg.recorded("pending")?,
            revert_failed: cfg.recorded("revert-failed")?,
        })
    }
}

/// Scope guard active between stopping an earlier pending switch's revert
/// timer and successfully arming the new one. Any early return or panic
/// restores the earlier state and re-arms its revert (or reverts now).
struct RevertGuard<'a> {
    cfg: &'a Config,
    me: &'a Me,
    within: &'a str,
    prev: &'a Path,
    before: Option<Before>,
    armed: bool,
}

impl<'a> RevertGuard<'a> {
    fn new(cfg: &'a Config, me: &'a Me, within: &'a str, prev: &'a Path) -> Self {
        Self {
            cfg,
            me,
            within,
            prev,
            before: None,
            armed: false,
        }
    }

    fn disarm(&mut self) {
        self.armed = true;
    }
}

impl Drop for RevertGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            return;
        }
        let result = match &self.before {
            Some(before) => not_armed(self.cfg, self.me, self.within, self.prev, before),
            None => not_armed_without_before(self.cfg, self.me, self.within, self.prev),
        };
        if let Err(Broke(why)) = result {
            complain(&format!("{}: {why}", self.cfg.switch));
        }
    }
}

/// A switch whose revert won't arm (or which errored after stopping the
/// earlier revert timer), taken back. With nothing unconfirmed live,
/// nothing's pending. Otherwise what was pending is again, and an earlier
/// switch that's still live keeps a revert: the one this switch stopped,
/// armed again with its window, or, when that won't arm either, the
/// confirmed system put back now, in a unit of its own as an abort's.
fn not_armed(
    cfg: &Config,
    me: &Me,
    within: &str,
    prev: &Path,
    before: &Before,
) -> Result<(), Broke> {
    let running = cfg.running()?;
    if running == prev {
        return cfg.remove("pending");
    }
    // Restore earlier state best-effort: a failing write/remove must never
    // skip re-arming the revert timer for the unconfirmed running system.
    for (name, was) in [
        ("pending", &before.pending),
        ("revert-failed", &before.revert_failed),
    ] {
        let same = cfg
            .recorded(name)
            .ok()
            .is_some_and(|now| now.as_ref() == was.as_ref());
        if same {
            continue;
        }
        let step = match was {
            Some(system) => cfg.write(name, system),
            None => cfg.remove(name),
        };
        if let Err(Broke(why)) = step {
            complain(&format!("{}: {why}", cfg.switch));
        }
    }
    // An earlier switch's revert that had fired and failed already stays
    // said, by status; one whose timer wasn't stopped still waits.
    if before.pending.as_deref() != Some(running.as_path())
        || before.revert_failed.is_some()
        || cfg.show(&cfg.timer(), "SubState") == "waiting"
    {
        return Ok(());
    }
    rearm_or_revert(cfg, me, within, prev, &running)
}

/// Recovery when `Before::read` itself failed after stopping the timer:
/// fail-closed for any unconfirmed running system whose pending state isn't
/// known absent and whose revert isn't already waiting or recorded failed.
fn not_armed_without_before(cfg: &Config, me: &Me, within: &str, prev: &Path) -> Result<(), Broke> {
    let running = cfg.running()?;
    if running == prev {
        return Ok(());
    }
    if matches!(cfg.recorded("pending"), Ok(None))
        || matches!(cfg.recorded("revert-failed"), Ok(Some(_)))
        || cfg.show(&cfg.timer(), "SubState") == "waiting"
    {
        return Ok(());
    }
    rearm_or_revert(cfg, me, within, prev, &running)
}

fn rearm_or_revert(
    cfg: &Config,
    me: &Me,
    within: &str,
    prev: &Path,
    running: &Path,
) -> Result<(), Broke> {
    let running = running.display();
    if arm(cfg, me, within, prev).is_ok() {
        complain(&format!(
            "{running} is still pending: it reverts in {within} unless you run {}",
            cfg.confirm
        ));
        return Ok(());
    }
    complain(&format!(
        "{running} is still unconfirmed, and its revert won't arm either: reverting to {} now",
        prev.display()
    ));
    let _ = revert_now(cfg, me, prev);
    // A revert that ran says itself how it went. One that couldn't start
    // is said as one that didn't get back.
    if cfg.running()? != prev && !matches!(cfg.recorded("revert-failed"), Ok(Some(_))) {
        if let Err(Broke(why)) = cfg.write("revert-failed", prev) {
            complain(&format!("{}: {why}", cfg.switch));
        }
        cfg.journal(
            "err",
            &format!("REVERT FAILED (it couldn't start): still running the unconfirmed {running}"),
        );
    }
    Ok(())
}

/// The window, in microseconds, as `systemd-analyze timespan` reads it:
/// nothing when it can't.
fn microseconds(cfg: &Config, within: &str) -> Option<u64> {
    let out = Command::new(&cfg.tools.systemd_analyze)
        .args(["timespan", within])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    // Its "μs:" line, which says "us:" outside a UTF-8 locale.
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
        let mut words = l.split_whitespace();
        match (words.next(), words.next()) {
            (Some(key), Some(value)) if key.ends_with("s:") => value.parse().ok(),
            _ => None,
        }
    })
}

/// The flake in `dir` built, as its checkout's owner (git refuses repos
/// owned by someone else): the system it built, and the root that holds it.
///
/// The system is a garbage collector's root from the moment nix makes it,
/// not a path nothing holds: a switch waits for the lock and for any revert
/// before it activates, and the store's daily collection, or one a build
/// starts when the disk runs low, could take it away in between, leaving
/// "not a NixOS system".
fn build(cfg: &Config, dir: &Path) -> Result<(PathBuf, Root), Broke> {
    let flake = canonical(dir)?;
    let owner = fs::metadata(&flake)
        .map_err(|e| crate::at(&flake, e))?
        .uid();
    let root = Root::new(cfg, owner)?;
    // runuser, not sudo: under systemd-run there are no setuid wrappers.
    let mut c = if owner == rustix::process::geteuid().as_raw() {
        Command::new(&cfg.tools.nix)
    } else {
        let as_user = burrow_process::as_user(&cfg.tools.runuser, &user_name(owner)?, &[]);
        burrow_process::prefixed(&as_user, &cfg.tools.nix)
    };
    c.args(["build", "--print-out-paths", "--out-link"])
        .arg(root.dir.join("system"))
        .arg(format!(
            "{}#nixosConfigurations.{}.config.system.build.toplevel",
            flake.display(),
            cfg.configuration
        ));
    let out = c
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| Broke(format!("{}: {e}", crate::shown(&c))))?;
    if !out.status.success() {
        return Err(Broke(format!("{}: {}", crate::shown(&c), out.status)));
    }
    Ok((String::from_utf8_lossy(&out.stdout).trim().into(), root))
}

/// Where one switch's build roots its system: STATE/built/PID, a dir of
/// its own (a switch's build runs before it takes the lock, so two may
/// build at once), the checkout owner's, as nix makes the root as them.
/// It goes when the switch is done; one a killed switch left goes as the
/// next switch builds, as no process has its PID any more (or with the
/// state dir, in /run, at the next boot).
struct Root {
    dir: PathBuf,
}

impl Root {
    fn new(cfg: &Config, owner: u32) -> Result<Root, Broke> {
        let built = cfg.state.join("built");
        let pid = std::process::id().to_string();
        for entry in fs::read_dir(&built).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if name == pid.as_str() || !Path::new("/proc").join(&name).exists() {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        let dir = built.join(pid);
        fs::create_dir_all(&dir).map_err(|e| crate::at(&dir, e))?;
        // The owner goes through both to their own dir.
        for d in [&cfg.state, &built] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o755))
                .map_err(|e| crate::at(d, e))?;
        }
        let root = Root { dir };
        // Only root hands a dir to someone else: a switch sudo didn't make
        // root (the tests') builds as itself or not at all.
        let me = rustix::process::geteuid();
        if me.is_root() && owner != me.as_raw() {
            rustix::fs::chown(&root.dir, Some(rustix::fs::Uid::from_raw(owner)), None)
                .map_err(|e| crate::at(&root.dir, e.into()))?;
        }
        Ok(root)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// The name of the user `uid`, from /etc/passwd.
fn user_name(uid: u32) -> Result<String, Broke> {
    let passwd = Path::new("/etc/passwd");
    let text = fs::read_to_string(passwd).map_err(|e| crate::at(passwd, e))?;
    named(&text, uid).ok_or_else(|| Broke(format!("no user {uid} in /etc/passwd")))
}

/// Who `uid` is in `passwd`, a passwd(5) file.
fn named(passwd: &str, uid: u32) -> Option<String> {
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() > 2 && f[2] == uid.to_string()).then(|| f[0].to_string())
    })
}

/// nixpkgs' commit time, as built into `system` (burrow.switch.flakeInputs):
/// 0 when it doesn't say.
fn stamp(system: &Path) -> i64 {
    fs::read(system.join("etc/burrow/inputs.json"))
        .ok()
        .and_then(|t| serde_json::from_slice::<serde_json::Value>(&t).ok())
        .and_then(|v| v["nixpkgs"]["lastModified"].as_i64())
        .unwrap_or(0)
}

fn status(cfg: &Config) -> Result<u8, Broke> {
    let shown = |name| {
        cfg.recorded(name)
            .ok()
            .flatten()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    };
    if cfg.file("revert-failed").exists() {
        say(&format!(
            "REVERT FAILED: still on the unconfirmed {};",
            cfg.running()?.display()
        ));
        say(&format!(
            "the last confirmed system is {} (see journalctl -t {})",
            shown("revert-failed"),
            cfg.switch
        ));
    }
    if cfg.reverting() {
        say(&format!("reverting to {} right now", shown("prev")));
    } else if let Some(pending) = cfg.recorded("pending")? {
        say(&format!("pending: {}", pending.display()));
        say(&format!("reverts to: {}", shown("prev")));
        // When it goes off.
        let timers = Command::new(&cfg.tools.systemctl)
            .args(["list-timers", &cfg.timer(), "--no-pager"])
            .stdin(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        if let Some(line) = timers.lines().nth(1) {
            say(line);
        }
    } else {
        say(&format!(
            "nothing pending; running {}",
            cfg.running()?.display()
        ));
    }
    Ok(0)
}

fn abort(cfg: &Config, me: &Me, mine: Option<&Path>) -> Result<u8, Broke> {
    let _lock = cfg.lock()?;
    let Some(pending) = cfg.recorded("pending")? else {
        say("nothing pending");
        return Ok(0);
    };
    // Decided under the lock, which a switch holds as it writes `pending`.
    if let Some(mine) = mine.map(as_recorded)
        && pending != mine
    {
        complain(&format!(
            "{} is pending, not {}; leaving it be (it's someone's, mid-change)",
            pending.display(),
            mine.display()
        ));
        return Ok(PENDING);
    }
    cfg.systemctl_quiet(&["stop", &cfg.timer()]);
    // A revert that already fired finishes on its own.
    cfg.wait_while(Config::reverting);
    if cfg.recorded("pending")?.is_none() {
        say("already reverted");
        return Ok(0);
    }
    let Some(prev) = cfg.recorded("prev")? else {
        return Err(Broke(format!(
            "{}: no confirmed system to go back to",
            cfg.file("prev").display()
        )));
    };
    // The revert's own exit, but never one that reads as the refusal.
    Ok(match u8::try_from(exit_of(revert_now(cfg, me, &prev))) {
        Ok(PENDING) | Err(_) => 1,
        Ok(rc) => rc,
    })
}

/// The revert, now, in a unit of its own: it outlives whatever started it,
/// even when putting `prev` back stops that.
fn revert_now(cfg: &Config, me: &Me, prev: &Path) -> std::io::Result<std::process::ExitStatus> {
    Command::new(&cfg.tools.systemd_run)
        .arg(format!("--unit={}-now", cfg.revert))
        .args([KEEP, "--collect", "--wait", "--pipe", "--quiet"])
        .arg(format!("--setenv=PATH={}", cfg.path))
        .arg(&me.exe)
        .arg(&me.config)
        .arg("--revert-to")
        .arg(prev)
        .status()
}

/// The confirmed system put back, as the revert's units run it when the
/// switch wasn't confirmed in time, or was aborted.
fn revert_to(cfg: &Config, prev: &Path) -> Result<u8, Broke> {
    // switch-to-configuration holds its lock while it activates, and
    // refuses at once (exit 11) while someone else holds it: the switch
    // being undone, when activating outlasts the window, or a confirm
    // writing the boot default. A refused activation changed nothing, and
    // the running system may not have moved yet, so that one is waited out
    // and prev put back.
    let mut began = false;
    let rc = loop {
        if let Ok(lock) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&cfg.activation_lock)
        {
            let _ = flock(&lock, FlockOperation::LockExclusive);
        }
        // When the revert got past whatever held it off and began: the
        // switch's own part of its window ends here, and the rest is how
        // long activating takes on this machine (tests/switch.nix).
        if !began {
            began = true;
            cfg.journal("notice", &format!("reverting to {}", prev.display()));
        }
        let rc = exit_of(
            Command::new(prev.join("bin/switch-to-configuration"))
                .arg("test")
                .stdin(Stdio::null())
                .status(),
        );
        if rc != LOCKED {
            break rc;
        }
    };
    // A unit failing to restart still counts as switched back (exit 4):
    // what matters is which system is live now.
    let running = fs::canonicalize(&cfg.current).unwrap_or_else(|_| cfg.current.clone());
    if running == prev {
        cfg.remove("pending")?;
        cfg.remove("revert-failed")?;
        cfg.journal(
            "warning",
            &format!(
                "not confirmed, reverted to {} (activation exit {rc})",
                prev.display()
            ),
        );
        Ok(0)
    } else {
        cfg.write("revert-failed", prev)?;
        cfg.journal(
            "err",
            &format!(
                "REVERT FAILED (exit {rc}): still running the unconfirmed {}",
                running.display()
            ),
        );
        Ok(1)
    }
}

/// What the activation's unit runs: record that activation began, then
/// replace itself with `switch-to-configuration test` so the unit's main
/// process, signals, and exit status are unchanged. If `exec` itself fails,
/// remove the marker so the failure stays retryable.
fn activate(cfg: &Config, new: &Path) -> Result<u8, Broke> {
    let script = new.join("bin/switch-to-configuration");
    cfg.write("activation-ran", new)?;
    let err = Command::new(&script)
        .arg("test")
        .stdin(Stdio::null())
        .exec();
    let _ = cfg.remove("activation-ran");
    Err(Broke(format!("{}: {err}", script.display())))
}

/// Run as the activation's unit stops. Past its deadline, if the timer
/// hasn't fired yet, the revert starts now: the timer would land it after
/// the window. A switch no longer pending (confirmed, aborted, reverted, or
/// replaced by a later switch) is settled: left be. A stop job the killed
/// activation left behind still holds up the revert's own job on that unit
/// until systemd's stop timeout ends it; a unit with none
/// (TimeoutStopSec=infinity) holds it for good, burrow#312.
fn activation_stopped(cfg: &Config, new: &Path) -> Result<u8, Broke> {
    let timed_out = std::env::var_os("SERVICE_RESULT").is_some_and(|r| r == "timeout");
    if timed_out
        && cfg.recorded("pending").ok().flatten().as_deref() == Some(new)
        && cfg.show(&cfg.timer(), "SubState") == "waiting"
    {
        cfg.journal(
            "warning",
            "activation killed: it hung past its deadline, reverting now",
        );
        // In this order: with the timer gone first, nothing would hold the
        // inactive transient service loaded.
        ran(Command::new(&cfg.tools.systemctl)
            .args(["start", "--no-block"])
            .arg(cfg.service()))?;
        ran(Command::new(&cfg.tools.systemctl)
            .arg("stop")
            .arg(cfg.timer()))?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(words: &[&str]) -> Option<Word> {
        parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn its_words_are_a_switch_its_status_an_abort_and_its_units() {
        let switch = |system, allow_downgrade| {
            Some(Word::Switch {
                system,
                allow_downgrade,
                unless_pending: false,
            })
        };
        assert_eq!(parsed(&[]), switch(System::Flake(None), false));
        assert_eq!(
            parsed(&["/etc/nixos"]),
            switch(System::Flake(Some("/etc/nixos".into())), false)
        );
        assert_eq!(
            parsed(&["--toplevel", "/nix/store/x"]),
            switch(System::Toplevel("/nix/store/x".into()), false)
        );
        // Anywhere on the line.
        assert_eq!(
            parsed(&["--allow-downgrade", "--toplevel", "/nix/store/x"]),
            switch(System::Toplevel("/nix/store/x".into()), true)
        );
        assert_eq!(
            parsed(&["--toplevel", "/nix/store/x", "--allow-downgrade"]),
            switch(System::Toplevel("/nix/store/x".into()), true)
        );
        assert_eq!(
            parsed(&["--allow-downgrade"]),
            switch(System::Flake(None), true)
        );
        assert_eq!(
            parsed(&[
                "--unless-pending",
                "--toplevel",
                "/nix/store/x",
                "--allow-downgrade"
            ]),
            Some(Word::Switch {
                system: System::Toplevel("/nix/store/x".into()),
                allow_downgrade: true,
                unless_pending: true,
            })
        );
        assert_eq!(parsed(&["--status"]), Some(Word::Status));
        assert_eq!(parsed(&["--abort"]), Some(Word::Abort(None)));
        assert_eq!(
            parsed(&["--abort", "/nix/store/n"]),
            Some(Word::Abort(Some("/nix/store/n".into())))
        );
        assert_eq!(
            parsed(&["--revert-to", "/nix/store/p"]),
            Some(Word::RevertTo("/nix/store/p".into()))
        );
        assert_eq!(
            parsed(&["--activate", "/nix/store/n"]),
            Some(Word::Activate("/nix/store/n".into()))
        );
        assert_eq!(
            parsed(&["--activation-stopped", "/nix/store/n"]),
            Some(Word::ActivationStopped("/nix/store/n".into()))
        );
        for words in [
            &["--toplevel"][..],
            &["--toplevel", ""],
            &["--revert-to"],
            &["--status", "now"],
            &["--abort", ""],
            &["--abort", "--status"],
            &["--abort", "result"],
            &["--abort", "/nix/store/n", "/nix/store/m"],
            &["-f"],
            &["--force"],
            &["a", "b"],
            &[""],
        ] {
            assert_eq!(parsed(words), None, "{words:?}");
        }
    }

    #[test]
    fn a_checkouts_owner_is_named_by_their_uid() {
        let passwd = "root:x:0:0::/root:/bin/sh\nsam:x:1000:100::/home/sam:/bin/sh\nbin:x:100:1000::/:/bin/sh\n";
        assert_eq!(named(passwd, 1000).as_deref(), Some("sam"));
        assert_eq!(named(passwd, 100).as_deref(), Some("bin"));
        assert_eq!(named(passwd, 0).as_deref(), Some("root"));
        assert_eq!(named(passwd, 10), None);
        assert_eq!(named("broken\n", 0), None);
    }
}
