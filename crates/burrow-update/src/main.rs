//! burrow-update CONFIG [--force | status]: HOST-update (lib.rs), as
//! modules/updates.nix builds it in with its config. And, with no config,
//! `burrow-update vm-test WORK MAIN REFERENCE`, which a VM test runs
//! through in its heavy slot, as the user (check.rs).
//!
//!   HOST-update            one run; burrow-events starts one for each push
//!                          to main (or a watched input), and hourly
//!   HOST-update --force    the whole loop even if nothing upstream moved,
//!                          with nothing remembered of what failed before
//!   HOST-update status     what the last run did, and what's queued
//!
//! It needs root, for its state and to switch, so one started as anyone
//! else starts again through sudo. A run exits 1 when it failed, which is
//! its own to fix (a Claude job is on it), and 0 otherwise; 2 is a usage or
//! a config it can't take; and 3 when a VM test or activation failed its
//! trees (burrow_update::VERDICT), which its unit takes as a success.

use std::env;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::time::Duration;

use burrow_update::check::{VM_TEST, vm_test};
use burrow_update::limit::WORK_LIMIT;
use burrow_update::running::{IN_SLOT_RUN, in_slot_run};
use burrow_update::{Config, is_commit, run, status};

/// The word a HOST-update that isn't root starts again with, through sudo.
/// sudo makes it root. Where it doesn't (a runas default, or the tests'
/// stand-in), it runs as whoever it made it, rather than starting again for
/// ever.
const THROUGH_SUDO: &str = "__through-sudo";

#[derive(Debug, PartialEq)]
enum Word {
    Run { force: bool },
    Status,
}

/// What it's asked, after CONFIG: whether it came through sudo, and the
/// word; nothing when that isn't one.
fn parse(words: &[String]) -> Option<(bool, Word)> {
    let (through_sudo, words) = match words {
        [w, rest @ ..] if w == THROUGH_SUDO => (true, rest),
        _ => (false, words),
    };
    let word = match words {
        [] => Word::Run { force: false },
        [w] if w == "--force" => Word::Run { force: true },
        [w] if w == "status" => Word::Status,
        _ => return None,
    };
    Some((through_sudo, word))
}

fn main() -> ExitCode {
    // As the user, in a heavy slot: never through sudo, and no config.
    let raw: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    if raw.first().is_some_and(|w| w == IN_SLOT_RUN) {
        return ExitCode::from(in_slot_run(&raw[1..]));
    }
    if raw.first().is_some_and(|w| w == VM_TEST) {
        return match &raw[1..] {
            [work, main, reference]
                if main.to_str().is_some_and(is_commit) && reference.to_str().is_some() =>
            {
                ExitCode::from(vm_test(
                    Path::new(work),
                    &main.to_string_lossy(),
                    &reference.to_string_lossy(),
                ))
            }
            _ => {
                eprintln!("usage: burrow-update {VM_TEST} WORK MAIN REFERENCE");
                ExitCode::from(2)
            }
        };
    }
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((config, words)) = args.split_first() else {
        eprintln!("usage: burrow-update CONFIG [--force | status]");
        return ExitCode::from(2);
    };
    let mut cfg = match Config::read(Path::new(config)) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("burrow-update: {e}");
            return ExitCode::from(2);
        }
    };
    let Some((through_sudo, word)) = parse(words) else {
        eprintln!("usage: {} [--force | status]", cfg.update);
        return ExitCode::from(2);
    };
    if !through_sudo && !rustix::process::geteuid().is_root() {
        let exe = match env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("{}: its own path: {e}", cfg.update);
                return ExitCode::FAILURE;
            }
        };
        let e = Command::new(&cfg.tools.sudo)
            .arg("--")
            .arg(exe)
            .arg(config)
            .arg(THROUGH_SUDO)
            .args(words)
            .exec();
        eprintln!("{}: {}: {e}", cfg.update, cfg.tools.sudo.display());
        return ExitCode::FAILURE;
    }
    if let Some(said) = env::var_os(WORK_LIMIT) {
        match said.to_str().and_then(|s| s.parse().ok()) {
            Some(secs @ 1..) => cfg.work_limit = Some(Duration::from_secs(secs)),
            _ => {
                eprintln!("{}: {WORK_LIMIT}: not seconds to work in", cfg.update);
                return ExitCode::from(2);
            }
        }
    }
    match word {
        Word::Status => {
            let mut out = std::io::stdout().lock();
            match out
                .write_all(status::status(&cfg).as_bytes())
                .and_then(|()| out.flush())
            {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("{}: stdout: {e}", cfg.update);
                    ExitCode::FAILURE
                }
            }
        }
        Word::Run { force } => ExitCode::from(run::run(&cfg, &mut cfg.gh(), force)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(words: &[&str]) -> Option<(bool, Word)> {
        parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn its_words_are_a_run_forced_or_not_or_its_status() {
        assert_eq!(parsed(&[]), Some((false, Word::Run { force: false })));
        assert_eq!(
            parsed(&["--force"]),
            Some((false, Word::Run { force: true }))
        );
        assert_eq!(parsed(&["status"]), Some((false, Word::Status)));
        // Through sudo, the same words after its own.
        assert_eq!(
            parsed(&[THROUGH_SUDO, "--force"]),
            Some((true, Word::Run { force: true }))
        );
        assert_eq!(
            parsed(&[THROUGH_SUDO]),
            Some((true, Word::Run { force: false }))
        );
        for words in [
            &["go"][..],
            &["status", "--force"],
            &["--force", THROUGH_SUDO],
            &[THROUGH_SUDO, THROUGH_SUDO],
        ] {
            assert_eq!(parsed(words), None, "{words:?}");
        }
    }
}
