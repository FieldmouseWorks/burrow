//! burrow-watchdog, as modules/watchdog.nix runs it: a pass with no
//! arguments, or `status`, or `wait SOURCE KEY MINUTES CONDITION... WHY`
//! (crate::hold). WATCHDOG_CONFIG names its config.

use std::process::ExitCode;

use burrow_watchdog::config::Config;
use burrow_watchdog::hold::{Condition, Hold, SAID, wait};
use burrow_watchdog::ladder::{run, status};
use burrow_watchdog::now;
use burrow_watchdog::world::Real;

fn usage() -> String {
    format!(
        "usage: burrow-watchdog [status | wait SOURCE KEY MINUTES CONDITION... WHY], CONDITION {SAID}"
    )
}

fn main() -> ExitCode {
    match command(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn command(args: &[String]) -> Result<(), String> {
    let cfg = Config::load()?;
    let now = now();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args == ["status"] {
        println!("{}", status(&cfg, now));
        return Ok(());
    }
    let holding = match args[..] {
        [] => None,
        ["wait", source, key, minutes, ref rest @ ..]
            if !minutes.is_empty() && minutes.bytes().all(|b| b.is_ascii_digit()) =>
        {
            let (on, why) = Condition::parse(rest).map_err(|e| format!("{e}\n{}", usage()))?;
            let [why] = why else {
                return Err(usage());
            };
            let minutes = minutes.parse().map_err(|_| usage())?;
            Some((source, key, Hold::new(on, minutes, why, now)))
        }
        _ => return Err(usage()),
    };
    // One at a time: a pass and a hold each rewrite the state.
    let _held = burrow_watchdog::state::lock(&cfg.state_dir)?;
    let world = Real::new(&cfg);
    match holding {
        Some((source, key, hold)) => {
            println!("{}", wait(&cfg, &world, source, key, &hold)?);
            Ok(())
        }
        None => run(&cfg, &world, now),
    }
}
