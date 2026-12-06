//! `burrow-landing CONFIG`: one handover run (lib.rs says what it does),
//! started by modules/autoland/landing.nix whenever the settings change, at
//! boot and at each deploy.
//!
//! `burrow-landing watch [--check] CONFIG`: project `conary-flow` state into
//! `burrow-watchdog`'s watch file and owner-notices projection.
//!
//! `burrow-landing kick [--check] CONFIG [OWNER/REPO]`: run `cn flow kick` for
//! a `conaryd`-held repository and refresh its watch projection.
use std::process::ExitCode;
use std::time::Duration;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["watch", "--check", config] => check_watch(config),
        ["watch", config] => run_watch(config),
        ["kick", "--check", config] => check_kick(config),
        ["kick", config] => run_kick(config, None),
        ["kick", config, repo] => run_kick(config, Some(repo)),
        [config] if !config.starts_with('-') => run_handover(config),
        _ => {
            eprintln!(
                "usage: burrow-landing CONFIG | burrow-landing watch [--check] CONFIG | burrow-landing kick [--check] CONFIG [OWNER/REPO]"
            );
            ExitCode::from(2)
        }
    }
}

fn read_cfg<T: serde::de::DeserializeOwned>(path: &str) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{path}: {e}"))
}

fn check_watch(config: &str) -> ExitCode {
    match read_cfg::<burrow_landing::watch::WatchConfig>(config).and_then(|c| c.validate()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow-landing watch: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_watch(config: &str) -> ExitCode {
    let cfg = match read_cfg::<burrow_landing::watch::WatchConfig>(config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("burrow-landing watch: {e}");
            return ExitCode::FAILURE;
        }
    };
    match burrow_landing::watch::run(&cfg) {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow-landing watch: {e}");
            ExitCode::from(e.exit_code())
        }
    }
}

fn check_kick(config: &str) -> ExitCode {
    match read_cfg::<burrow_landing::kick::KickConfig>(config).and_then(|c| c.validate()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow-landing kick: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_kick(config: &str, repo: Option<&str>) -> ExitCode {
    let target = repo.unwrap_or("all held repos");
    let res = read_cfg::<burrow_landing::kick::KickConfig>(config).and_then(|c| match repo {
        Some(r) => burrow_landing::kick::run(&c, r),
        None => burrow_landing::kick::run_all(&c),
    });
    match res {
        Ok(burrow_landing::kick::Outcome::Kicked) => {
            println!("{target}: kicked conary-flow");
            ExitCode::SUCCESS
        }
        Ok(burrow_landing::kick::Outcome::BelowLayer) => {
            println!("{target}: skipped kick (pipeline below train)");
            ExitCode::SUCCESS
        }
        Ok(burrow_landing::kick::Outcome::Skipped(why)) => {
            println!("{target}: skipped kick ({why})");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("burrow-landing kick: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_handover(config: &str) -> ExitCode {
    let result = read_cfg::<burrow_landing::Config>(config).and_then(|cfg| {
        // A change that comes while a run is under way may start none of
        // its own (its path unit's start merges into this one), so a run
        // goes again until what it reads stayed the same throughout.
        let mut moved = burrow_landing::Moved::default();
        loop {
            let before = burrow_landing::inputs(&cfg)?;
            let this = burrow_landing::run(
                &cfg,
                // A pass is minutes at most; a worker is waited for
                // until it exits, under the unit's own timeout.
                &burrow_landing::Patience {
                    lock: Duration::from_secs(600),
                },
            )?;
            moved.started.extend(this.started);
            moved.undone.extend(this.undone);
            moved.moved.extend(this.moved);
            moved.waiting = this.waiting;
            if burrow_landing::inputs(&cfg)? == before {
                return Ok(moved);
            }
        }
    });
    match result {
        Ok(moved) => {
            for (repo, to) in &moved.started {
                println!("{repo}: handing its landing over to {}", to.name());
            }
            for repo in &moved.undone {
                println!("{repo}: set back before its handover was done; its owner carries on");
            }
            for (repo, to) in &moved.moved {
                println!("{repo}: landed by {} from now", to.name());
            }
            for repo in &moved.waiting {
                println!("{repo}: waiting for its owner to let go of its work there");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("burrow-landing: {e}");
            ExitCode::FAILURE
        }
    }
}
