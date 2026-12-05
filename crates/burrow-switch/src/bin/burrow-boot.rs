//! burrow-boot CONFIG WORD: HOST-boot (boot.rs), as modules/switch.nix builds
//! it in with its config.
//!
//!   HOST-boot default SYSTEM   make SYSTEM the boot default if its boot bits
//!                              came up here before; otherwise keep the
//!                              default and queue a trial (HOST-confirm says
//!                              this)
//!   HOST-boot trial [--deadline | --force]
//!                              reboot into the queued trial once, if the box
//!                              is idle (--deadline: or it's been queued two
//!                              days, as the daily timer starts it; --force:
//!                              whatever work is running)
//!   HOST-boot check            after a boot: settle the trial, remember what
//!                              came up
//!   HOST-boot [status]
//!
//! It needs root, for its state and GRUB's, so one started as anyone else
//! starts again through sudo. It exits 1 when something it needed broke, and
//! 2 on a usage or a config it can't take.

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use burrow_switch::boot::{self, Busy, Config, Word};
use burrow_switch::{Broke, THROUGH_SUDO, as_root};

/// What it's asked, after CONFIG: whether it came through sudo, and the
/// word; nothing when that isn't one.
fn parse(words: &[String]) -> Option<(bool, Word)> {
    let (through_sudo, words) = match words {
        [w, rest @ ..] if w == THROUGH_SUDO => (true, rest),
        _ => (false, words),
    };
    let word = match words {
        [] => Word::Status,
        [w] if w == "status" => Word::Status,
        [w] if w == "watch" => Word::Watch,
        [w] if w == "check" => Word::Check,
        [w] if w == "trial" => Word::Trial(Busy::Waits),
        [w, f] if w == "trial" && f == "--deadline" => Word::Trial(Busy::Deadline),
        [w, f] if w == "trial" && f == "--force" => Word::Trial(Busy::Ignored),
        [w, system] if w == "default" && !system.is_empty() => Word::Default(PathBuf::from(system)),
        _ => return None,
    };
    Some((through_sudo, word))
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((config, words)) = args.split_first() else {
        eprintln!("usage: burrow-boot CONFIG WORD");
        return ExitCode::from(2);
    };
    let cfg = match Config::read(Path::new(config)) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("burrow-boot: {e}");
            return ExitCode::from(2);
        }
    };
    let Some((through_sudo, word)) = parse(words) else {
        eprintln!(
            "usage: {} default SYSTEM | trial [--deadline | --force] | check | status",
            cfg.boot
        );
        return ExitCode::from(2);
    };
    if let Some(why) = as_root(&cfg.tools.sudo, config, through_sudo, words) {
        eprintln!("{}: {why}", cfg.boot);
        return ExitCode::FAILURE;
    }
    match boot::run(&cfg, &word) {
        Ok(code) => ExitCode::from(code),
        Err(Broke(why)) => {
            eprintln!("{}: {why}", cfg.boot);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(words: &[&str]) -> Option<(bool, Word)> {
        parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn its_words_are_default_trial_check_and_status() {
        assert_eq!(parsed(&[]), Some((false, Word::Status)));
        assert_eq!(parsed(&["status"]), Some((false, Word::Status)));
        assert_eq!(parsed(&["check"]), Some((false, Word::Check)));
        assert_eq!(parsed(&["trial"]), Some((false, Word::Trial(Busy::Waits))));
        assert_eq!(
            parsed(&["trial", "--deadline"]),
            Some((false, Word::Trial(Busy::Deadline)))
        );
        assert_eq!(
            parsed(&["trial", "--force"]),
            Some((false, Word::Trial(Busy::Ignored)))
        );
        assert_eq!(
            parsed(&["default", "/nix/store/x"]),
            Some((false, Word::Default("/nix/store/x".into())))
        );
        // Through sudo, the same words after its own.
        assert_eq!(
            parsed(&[THROUGH_SUDO, "trial", "--force"]),
            Some((true, Word::Trial(Busy::Ignored)))
        );
        assert_eq!(parsed(&[THROUGH_SUDO]), Some((true, Word::Status)));
        for words in [
            &["go"][..],
            &["default"],
            &["default", ""],
            &["default", "/a", "/b"],
            &["trial", "-f"],
            &["trial", "--force", "--force"],
            &["trial", "--deadline", "--force"],
            &["trial", "--force", "--deadline"],
            &["status", "now"],
            &["check", "--force"],
            &["--force", "trial"],
            &[THROUGH_SUDO, THROUGH_SUDO],
        ] {
            assert_eq!(parsed(words), None, "{words:?}");
        }
    }
}
