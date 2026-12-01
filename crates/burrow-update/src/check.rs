//! A VM test, in one of the machine's heavy slots when it has them. A VM
//! test beside the machine's other gates and VM tests ran ten times its
//! usual length and past the test driver's hour; waiting for a slot happens
//! before the build starts, so it doesn't use up that hour, nor the run's
//! own limit (limit.rs). It waits ahead of other work (heavy's `--first`):
//! it's how a fix reaches the machine, and a run that went to the back of
//! the line for each test would see main move before its last.
//!
//! In its slot it's `vm-test`, a word of burrow-update's own that heavy runs
//! as the user: the run, as root, isn't in there. It looks at main again
//! (follow.rs; a slot can take longer to come than main takes to move),
//! evaluates the test's derivation, one evaluation at a time as the slot
//! has it, and says it. The run answers: `skip` when the memo has that
//! derivation's result (memo.rs), `build` otherwise, and only then is it
//! built.
//!
//! A test killed (a signal to the build or to its builder, an
//! out-of-memory kill, its slot's process gone) says nothing of its
//! derivation, and nothing of it is kept.

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::Config;
use crate::follow::{IN_SLOT, moved};
use crate::limit::Limit;
use crate::memo::{Memo, Verdict};
use crate::running::daemon_lost;

/// The word heavy runs a VM test through: `burrow-update vm-test WORK MAIN
/// REFERENCE`.
pub const VM_TEST: &str = "vm-test";

/// What `vm-test` says of the derivation it evaluated, before its build.
const DRV: &str = "drv ";
/// What it says when its evaluation was killed.
const KILLED: &str = "killed";
/// The run's answers.
const BUILD: &str = "build";
const SKIP: &str = "skip";
/// What `vm-test` exits with when it heard neither: an error, never a pass,
/// and below 128, so never read as a kill.
const UNANSWERED: u8 = 3;

/// How a VM test went: passed, failed, its derivation's result as the memo
/// has it (nothing built), lost `nix-daemon` mid-run, or was killed. The
/// last two say nothing about the tree or the test's reliability.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Check {
    Pass,
    Fail,
    Remembered(Verdict),
    DaemonLost,
    Killed,
}

/// A VM test's run, and the derivation it evaluated, when it got that far.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tested {
    pub check: Check,
    pub drv: Option<String>,
}

/// How the VM test `name` goes on `commit`, with all it says in `log`: in
/// a slot, not when origin's main has moved past `main` by the time it has
/// one, built only when `memo` has no result for its derivation, bounded to
/// `--max-jobs 1` so an aggregate check (`linkFarm` of VM tests) never boots
/// multiple VMs at once, and with the wait for its slot handed back to
/// `limit`.
pub(crate) fn run_check(
    cfg: &Config,
    limit: &Limit,
    memo: &Memo,
    name: &str,
    commit: &str,
    main: &str,
    log: &Path,
) -> Tested {
    let failed = Tested {
        check: Check::Fail,
        drv: None,
    };
    let Ok(out) = File::create(log) else {
        return failed;
    };
    let mut c = match &cfg.heavy {
        Some(heavy) => {
            let mut c = cfg.run_as_user(heavy);
            c.args(["--first", "--"]).arg(&cfg.program);
            c
        }
        None => cfg.run_as_user(&cfg.program),
    };
    let reference = format!(
        "git+file://{}?rev={commit}#checks.{}.{name}",
        cfg.work.display(),
        cfg.system
    );
    let Ok(mut child) = c
        .arg(VM_TEST)
        .arg(&cfg.work)
        .args([main, &reference])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(out)
        .spawn()
    else {
        return failed;
    };
    let mut drv = None;
    let mut remembered = None;
    // The answer that reached it: a success counts for what it was told.
    let mut sent = None;
    let mut killed = false;
    let said = child.stdout.take().and_then(|said| limit.wait(said));
    for line in said.into_iter().flat_map(|s| s.lines()) {
        let Ok(line) = line else { break };
        if line == KILLED {
            killed = true;
        } else if let Some(path) = line.strip_prefix(DRV) {
            remembered = memo.result_of_drv(path);
            let answer = if remembered.is_some() { SKIP } else { BUILD };
            if let Some(mut to) = child.stdin.take()
                && writeln!(to, "{answer}").is_ok()
            {
                sent = Some(answer);
            }
            drv = Some(path.to_string());
            break;
        }
    }
    drop(child.stdin.take());
    let status = child.wait();
    let check = match status {
        // runuser, which the run starts it through, says a signal as 128
        // and its number.
        Ok(s) if s.signal().is_some() || s.code().is_some_and(|c| c > 128) => Check::Killed,
        // A success it can't account for (no derivation said, its answer not
        // sent) is no pass: nothing it knows of was built.
        Ok(s) if s.success() => match (sent, remembered) {
            (Some(BUILD), None) => Check::Pass,
            (Some(SKIP), Some(v)) => Check::Remembered(v),
            _ => Check::Fail,
        },
        _ if killed || builder_killed(log) => Check::Killed,
        _ if daemon_lost(log) => Check::DaemonLost,
        _ => Check::Fail,
    };
    if let (Check::Remembered(v), Some(d)) = (&check, &drv) {
        said_remembered(memo, log, name, d, *v);
    }
    Tested { check, drv }
}

/// What a VM test whose result came from the memo says in `log`, which
/// nothing was built into: that, and for a failure the log of the run that
/// failed, so whatever reads it (a fix job's brief) sees what failed.
fn said_remembered(memo: &Memo, log: &Path, name: &str, drv: &str, v: Verdict) {
    let text = match v {
        Verdict::Pass => format!("{name}: {drv} passed in the last day; not built again.\n"),
        Verdict::Fail => {
            let kept = memo.drv_log(drv);
            match std::fs::read_to_string(&kept) {
                Ok(earlier) => format!(
                    "{name}: {drv} failed its test in the last day; not built again. The log of that run ({}):\n\n{earlier}",
                    kept.display()
                ),
                Err(_) => format!(
                    "{name}: {drv} failed its test in the last day; not built again, and the log of that run is gone.\n"
                ),
            }
        }
    };
    let written = std::fs::OpenOptions::new()
        .append(true)
        .open(log)
        .and_then(|mut f| f.write_all(text.as_bytes()));
    if let Err(e) = written {
        eprintln!("{}: {e}", log.display());
    }
}

/// Whether `log` says, in nix's own words (not a builder's output, which
/// nix prefixes with its name), that a builder was killed by a signal, as
/// an out-of-memory kill does: no test failed.
fn builder_killed(log: &Path) -> bool {
    std::fs::read_to_string(log).is_ok_and(|t| {
        t.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("Reason: builder failed due to signal")
                || (l.starts_with("error: builder for '") && l.contains("' failed due to signal"))
        })
    })
}

/// `vm-test`: says it's in its slot; unless origin's main has moved past
/// `main` (then it says so and exits 1), evaluates `reference`'s derivation
/// and says it; then builds it, all it says going to stderr (the test's
/// log), when the run answers `build` on stdin, or exits 0 when it answers
/// `skip`. Any other answer, or none, is an error (`UNANSWERED`): nothing
/// built is never a pass. An evaluation that fails exits 1, and one that
/// was killed says so first.
pub fn vm_test(work: &Path, main: &str, reference: &str) -> u8 {
    if let Err(e) = writeln!(std::io::stdout(), "{IN_SLOT}") {
        eprintln!("couldn't say it's in its slot: {e}");
    }
    if let Some(now) = moved(work, main) {
        eprintln!("main moved to {now}: not testing a tree on {main}");
        return 1;
    }
    let eval = Command::new("nix")
        .args(["eval", "--raw"])
        .arg(format!("{reference}.drvPath"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output();
    let drv = match eval {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            if o.status.signal().is_some() {
                println!("{KILLED}");
            }
            return 1;
        }
        Err(e) => {
            eprintln!("nix eval: {e}");
            return 127;
        }
    };
    if let Err(e) = writeln!(std::io::stdout(), "{DRV}{drv}") {
        eprintln!("couldn't say its derivation: {e}");
        return 1;
    }
    let mut answer = String::new();
    let read = std::io::stdin().lock().read_line(&mut answer);
    match (read, answer.trim_end()) {
        (Ok(_), SKIP) => return 0,
        (Ok(_), BUILD) => {}
        (read, said) => {
            let heard = match read {
                Ok(0) => "nothing".to_string(),
                Ok(_) => format!("{said:?}"),
                Err(e) => format!("an error ({e})"),
            };
            eprintln!(
                "vm-test: the run's answer was {heard}, not `{BUILD}` or `{SKIP}`: nothing built, and no pass"
            );
            return UNANSWERED;
        }
    }
    let log = match std::io::stderr().as_fd().try_clone_to_owned() {
        Ok(log) => log,
        Err(e) => {
            eprintln!("stderr: {e}");
            return 127;
        }
    };
    // The derivation, unless a garbage collection took it since: then the
    // test, evaluated again.
    let target = if Path::new(&drv).exists() {
        OsString::from(format!("{drv}^*"))
    } else {
        OsString::from(reference)
    };
    let e = Command::new("nix")
        .args(["build", "--no-link", "-L", "--max-jobs", "1"])
        .arg(target)
        .stdin(Stdio::null())
        .stdout(log)
        .exec();
    eprintln!("nix: {e}");
    127
}

#[cfg(test)]
#[path = "check_tests.rs"]
mod tests;
