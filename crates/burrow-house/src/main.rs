//! burrow-house, as burrow's house action runs it (`check`, for the PR its
//! event names) and as the flake gate runs it (`role-policy`, scanning Rust
//! and Nix sources for undeclared engine/model/effort policy pins;
//! `authors-once`, holding every Nix module to the single `burrow.authors`
//! door-authors option).

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use burrow_github::Gh;
use burrow_house::authors::{self, Options as AuthorsOptions};
use burrow_house::check::{self, Event};
use burrow_house::github::Real;
use burrow_house::policy::{self, Options};
use burrow_house::rules::AllowList;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("check") if args.len() == 1 => run_check(),
        Some("role-policy") => run_role_policy(&args[1..]),
        Some("authors-once") => run_authors_once(&args[1..]),
        _ => {
            eprintln!(
                "usage: burrow-house check\n       burrow-house role-policy [--scan PATH]... [--test-path PATH]... [ROOT]\n       burrow-house authors-once [--scan PATH]... [ROOT]"
            );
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

fn run_role_policy(args: &[String]) -> ExitCode {
    let (root, options) = match parse_role_policy_args(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    match policy::check_tree(&root, &options) {
        Ok(report) if report.findings.is_empty() => {
            println!("role-policy: ok ({} files checked)", report.files_checked);
            ExitCode::SUCCESS
        }
        Ok(report) => {
            for finding in &report.findings {
                eprintln!("{finding}");
            }
            eprintln!(
                "role-policy: {} violation(s) in {} files checked",
                report.findings.len(),
                report.files_checked
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn parse_role_policy_args(args: &[String]) -> Result<(PathBuf, Options), String> {
    let mut root: Option<PathBuf> = None;
    let mut paths = Vec::new();
    let mut test_paths: Option<Vec<String>> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scan" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "role-policy: --scan requires a path".to_owned())?;
                paths.push(value.clone());
                i += 2;
            }
            "--test-path" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "role-policy: --test-path requires a path".to_owned())?;
                let list = test_paths.get_or_insert_with(Vec::new);
                if !value.is_empty() {
                    list.push(value.clone());
                }
                i += 2;
            }
            flag if flag.starts_with('-') => {
                return Err(format!("role-policy: unknown option {flag:?}"));
            }
            pos => {
                if root.is_some() {
                    return Err(format!("role-policy: unexpected extra argument {pos:?}"));
                }
                root = Some(PathBuf::from(pos));
                i += 1;
            }
        }
    }
    let defaults = Options::default();
    let options = Options {
        paths: if paths.is_empty() {
            defaults.paths
        } else {
            paths
        },
        test_paths: test_paths.unwrap_or(defaults.test_paths),
    };
    Ok((root.unwrap_or_else(|| PathBuf::from(".")), options))
}

fn run_authors_once(args: &[String]) -> ExitCode {
    let (root, options) = match parse_authors_once_args(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    match authors::check_tree(&root, &options) {
        Ok(report) if report.findings.is_empty() => {
            println!("authors-once: ok ({} files checked)", report.files_checked);
            ExitCode::SUCCESS
        }
        Ok(report) => {
            for finding in &report.findings {
                eprintln!("{finding}");
            }
            eprintln!(
                "authors-once: {} violation(s) in {} files checked",
                report.findings.len(),
                report.files_checked
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn parse_authors_once_args(args: &[String]) -> Result<(PathBuf, AuthorsOptions), String> {
    let mut root: Option<PathBuf> = None;
    let mut paths = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--scan" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "authors-once: --scan requires a path".to_owned())?;
                paths.push(value.clone());
                i += 2;
            }
            flag if flag.starts_with('-') => {
                return Err(format!("authors-once: unknown option {flag:?}"));
            }
            pos => {
                if root.is_some() {
                    return Err(format!("authors-once: unexpected extra argument {pos:?}"));
                }
                root = Some(PathBuf::from(pos));
                i += 1;
            }
        }
    }
    let defaults = AuthorsOptions::default();
    let options = AuthorsOptions {
        paths: if paths.is_empty() {
            defaults.paths
        } else {
            paths
        },
    };
    Ok((root.unwrap_or_else(|| PathBuf::from(".")), options))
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
        growth: number("GROWTH")?,
        lines: number("LINES")?,
        model_names: match var("MODEL_NAMES")?.as_str() {
            "true" => true,
            "false" => false,
            other => return Err(format!("MODEL_NAMES: {other:?} isn't true or false")),
        },
        rust_first_allow: allow("RUST_FIRST_ALLOW")?,
        file_size_allow: allow("FILE_SIZE_ALLOW")?,
        repo,
        run_url,
    })
}
