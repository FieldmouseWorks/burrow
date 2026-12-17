//! burrow-house, as burrow's house action runs it (`check`, for the PR its
//! event names).

use std::env;
use std::process::ExitCode;

use burrow_github::Gh;
use burrow_house::check::{self, Event};
use burrow_house::github::Real;
use burrow_house::rules::AllowList;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") if args.len() == 1 => run_check(),
        _ => {
            eprintln!("usage: burrow-house check");
            ExitCode::FAILURE
        }
    }
}

fn run_check() -> ExitCode {
    let ran = event().and_then(|event| {
        let gh = Real::new(event.repo.clone(), Gh::default());
        check::run(&event, &gh, &mut std::io::stdout().lock())
    });
    match ran {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn var(name: &str) -> Result<String, String> {
    env::var(name).map_err(|e| format!("{name}: {e}"))
}

fn number<T: std::str::FromStr>(name: &str) -> Result<T, String> {
    let value = var(name)?;
    value
        .parse()
        .map_err(|_| format!("{name}: {value:?} isn't a number"))
}

fn allow(name: &str) -> Result<AllowList, String> {
    let raw = match env::var(name) {
        Ok(v) => v,
        Err(env::VarError::NotPresent) => String::new(),
        Err(e) => return Err(format!("{name}: {e}")),
    };
    AllowList::parse(&raw).map_err(|e| format!("{name}: {e}"))
}

/// The event, from the action's environment and the runner's.
fn event() -> Result<Event, String> {
    let repo = var("GITHUB_REPOSITORY")?;
    let run_url = format!(
        "{}/{repo}/actions/runs/{}",
        var("GITHUB_SERVER_URL")?,
        var("GITHUB_RUN_ID")?
    );
    Ok(Event {
        number: number("NUMBER")?,
        head: var("HEAD_SHA")?,
        lines: number("LINES")?,
        file_size_allow: allow("FILE_SIZE_ALLOW")?,
        repo,
        run_url,
    })
}
