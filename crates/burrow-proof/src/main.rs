//! `burrow-proof start|run|end DIR`: a proof run, its folder DIR (lib.rs).
//! The steward's pass runs `start`; the unit it starts runs `run`, then
//! `end`; `run` has each command `enter` its fence. `burrow-proof work
//! CONFIG ID` is a run of the proof producer's, in its worker's unit.

use std::path::Path;
use std::process::ExitCode;

use burrow_process::fence::enter;
use burrow_proof::end::{Ended, end};
use burrow_proof::eval;
use burrow_proof::fence::Cgroups;
use burrow_proof::plugin::Config;
use burrow_proof::run::run;
use burrow_proof::start::start;
use burrow_proof::work::{BROKE, hold, note, slot, work};

const USAGE: &str = "usage:
  burrow-proof start DIR        start the run DIR/build.json says, in its unit
  burrow-proof run DIR          the unit's own process: each check's command
  burrow-proof end DIR          the unit's ExecStopPost: its worktrees removed, DIR/end.json
  burrow-proof eval-start DIR   start the proof derivation eval DIR/build.json says, in its unit
  burrow-proof eval-run DIR     the eval unit's process (enters heavy when set)
  burrow-proof eval-work DIR    the eval work itself: nix eval + outputs into DIR/ran.json
  burrow-proof eval-end DIR     the eval unit's ExecStopPost: DIR/end.json and repo kick
  burrow-proof work CONFIG ID   a proof producer's run ID, in its worker's unit: its exit is how it came out
  burrow-proof enter FENCE -- PROGRAM [ARG...]   PROGRAM, inside the cgroup FENCE";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Asked for by each verb that needs it, so a work's failure to find
    // it is the work's own (no verdict), never exit 1, which is a fail.
    let exe = || std::env::current_exe().map_err(|e| format!("which program this is: {e}"));
    let done = match args.as_slice() {
        [word, dir] if word == "start" => {
            exe().and_then(|exe| start(Path::new(dir), &exe, Path::new("systemd-run")))
        }
        [word, dir] if word == "run" => exe()
            .and_then(Cgroups::own)
            .and_then(|mut fences| run(Path::new(dir), &mut fences)),
        [word, dir] if word == "end" => end(Path::new(dir), &Ended::from_env()).map(drop),
        [word, dir] if word == "eval-start" => {
            exe().and_then(|exe| eval::start(Path::new(dir), &exe, Path::new("systemd-run")))
        }
        [word, dir] if word == "eval-run" => exe().and_then(|exe| eval::run(Path::new(dir), &exe)),
        [word, dir] if word == "eval-work" => eval::work(Path::new(dir)),
        [word, dir] if word == "eval-end" => {
            eval::end(Path::new(dir), &Ended::from_env()).map(drop)
        }
        [word, config, id] if word == "work" => {
            // Its only exits are its own three, which its unit keeps
            // (autoland/proof.nix): a panic is the machine failing too,
            // and why goes to its run's log, where the producer reads it,
            // once it knows where that is.
            let cfg = match Config::read(Path::new(config)) {
                Ok(cfg) => cfg,
                Err(why) => {
                    eprintln!("burrow-proof: {why}");
                    return ExitCode::from(BROKE);
                }
            };
            let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // A build holds one heavy slot from its first nix call to
                // its end: itself again, in the slot.
                let in_slot = std::env::var_os("HEAVY_SLOT").is_some_and(|s| !s.is_empty());
                if let Some(heavy) = slot(cfg.bench(), id, in_slot) {
                    return Ok(hold(cfg.bench(), id, &heavy, &exe()?, Path::new(config)));
                }
                let mut fences = Cgroups::own(exe()?)?;
                Ok(work(cfg.bench(), id, &mut fences))
            }))
            .unwrap_or_else(|panic| Err(panicked(panic.as_ref())));
            return ExitCode::from(code.unwrap_or_else(|why| {
                eprintln!("burrow-proof: {why}");
                note(cfg.bench(), id, &why);
                BROKE
            }));
        }
        [word, fence, dashes, program, rest @ ..] if word == "enter" && dashes == "--" => {
            let e = enter(Path::new(fence), program, rest);
            eprintln!("burrow-proof: enter {fence}: {program}: {e}");
            // What a shell says of a command it can't run.
            return ExitCode::from(126);
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => failed(&why),
    }
}

fn failed(why: &str) -> ExitCode {
    eprintln!("burrow-proof: {why}");
    ExitCode::FAILURE
}

/// Why a worker panicked, as its panic said it.
fn panicked(panic: &(dyn std::any::Any + Send)) -> String {
    let said = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    match said {
        Some(said) => format!("its worker panicked: {said}"),
        None => "its worker panicked".into(),
    }
}
