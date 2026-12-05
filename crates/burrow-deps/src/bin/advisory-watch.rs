//! `advisory-watch CONFIG [report | not-affected]` (advisory_watch.rs). A pass needs
//! root, for its state and to run the scans and the jobs as the user, so
//! one started as anyone else starts again through sudo; a report, and the
//! whitelist vulnix is handed, only read.

use std::env;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

use burrow_deps::advisory_watch::{Config, not_affected, pass, state};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((config, words)) = args.split_first() else {
        eprintln!("usage: advisory-watch CONFIG [report | not-affected]");
        return ExitCode::from(2);
    };
    let cfg = match Config::read(Path::new(config)) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("advisory-watch: {e}");
            return ExitCode::from(2);
        }
    };
    match words {
        [] => one_pass(&cfg, config, false),
        [w] if w == THROUGH_SUDO => one_pass(&cfg, config, true),
        [w] if w == "report" => print(state::report(&cfg.state)),
        [w] if w == "not-affected" => print(Ok(not_affected::whitelist(&cfg.not_affected))),
        _ => {
            eprintln!("usage: advisory-watch [report | not-affected]");
            ExitCode::from(2)
        }
    }
}

/// The word a pass that isn't root starts again with, through sudo. sudo
/// makes it root. Where it doesn't (a runas default, or the tests'
/// stand-in), the pass runs as whoever it made it, rather than starting
/// again for ever.
const THROUGH_SUDO: &str = "__through-sudo";

fn one_pass(cfg: &Config, config: &str, through_sudo: bool) -> ExitCode {
    if !through_sudo && !rustix::process::geteuid().is_root() {
        let exe = match env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("advisory-watch: its own path: {e}");
                return ExitCode::FAILURE;
            }
        };
        let e = Command::new(&cfg.tools.sudo)
            .arg("--")
            .arg(exe)
            .arg(config)
            .arg(THROUGH_SUDO)
            .exec();
        eprintln!("advisory-watch: {}: {e}", cfg.tools.sudo.display());
        return ExitCode::FAILURE;
    }
    let held = match state::lock(&cfg.state) {
        Ok(Some(held)) => held,
        Ok(None) => {
            println!("advisory-watch: another pass is running, so this one does nothing");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("advisory-watch: {e}");
            return ExitCode::FAILURE;
        }
    };
    let done = pass::run(cfg);
    drop(held);
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("advisory-watch: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What a word that only reads says, on stdout.
fn print(text: Result<String, String>) -> ExitCode {
    let text = match text {
        Ok(text) => text,
        Err(e) => {
            eprintln!("advisory-watch: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        eprintln!("advisory-watch: stdout: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
