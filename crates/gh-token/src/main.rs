//! gh-token: GitHub App installation tokens for the processes that ask, from
//! a key they can't read.
//!
//!   gh-token answer --app-id ID --key FILE --cache DIR [--api URL]
//!       answer one request on stdin (answer.rs): the service's side
//!   gh-token token --app-id ID [--slug SLUG] [--api URL] [--bare] OWNER[/REPO]
//!       mint an installation token straight from the App's key
//!       (CREDENTIALS_DIRECTORY/app-key), as JSON or `--bare` token alone
//!   gh-token get OWNER[/REPO]
//!   gh-token git-credential get|store|erase
//!   gh-token gh GH [ARGS...]
//!       the askers' side (client.rs), through the socket GH_TOKEN_SOCKET
//!   gh-token git-remote REAL REMOTE URL
//!       git's http(s) helper REAL, with the App's login only (remote.rs)
//!
//! Each over the library (lib.rs). Exit status 75 is "ask again later":
//! GitHub, the network or the service wasn't there.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use gh_token::error::Error;
use gh_token::target::Target;
use gh_token::token::{self, Token};
use gh_token::{answer, client, remote};

const USAGE: &str = "usage: gh-token answer --app-id ID --key FILE --cache DIR [--api URL]
       gh-token token --app-id ID [--slug SLUG] [--api URL] [--bare] OWNER[/REPO]
       gh-token get OWNER[/REPO]
       gh-token git-credential get|store|erase
       gh-token gh GH [ARGS...]
       gh-token git-remote REAL REMOTE URL";

enum Stop {
    Error(Error),
    Usage(String),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Self::Error(e)
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Stop::Error(e)) => {
            eprintln!("gh-token: {e}");
            ExitCode::from(e.code())
        }
        Err(Stop::Usage(why)) => {
            eprintln!("gh-token: {why}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &[String]) -> Result<(), Stop> {
    let socket = std::env::var_os("GH_TOKEN_SOCKET")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let io = |e: io::Error| Error::unavailable(e.to_string());
    match args.first().map(String::as_str) {
        Some("answer") => {
            let config = answer_config(&args[1..])?;
            let quota = std::env::var_os("GH_TOKEN_QUOTA_DIR").map(|dir| gh_token::relay::Config {
                app: std::env::var("GH_TOKEN_APP_NAME").unwrap_or_default(),
                meters: dir.into(),
                kick: std::env::var("GH_TOKEN_QUOTA_KICK").ok(),
            });
            answer::answer_with_quota(
                &config,
                quota.as_ref(),
                io::stdin().lock(),
                io::stdout().lock(),
                now(),
            )
            .map_err(io)?;
            Ok(())
        }
        Some("token") => run_token(&args[1..]),
        Some("get") if args.len() == 2 => {
            let socket = socket.ok_or_else(|| Error::refused("GH_TOKEN_SOCKET isn't set"))?;
            println!("{}", client::fetch(&socket, &args[1])?);
            Ok(())
        }
        Some("git-credential") if args.len() == 2 => client::git_credential(
            &args[1],
            io::stdin().lock(),
            io::stdout().lock(),
            socket.as_deref(),
        )
        .map_err(io)
        .map_err(Stop::from),
        Some("gh") if args.len() >= 2 => {
            Err(client::gh(&args[1], &args[2..], socket.as_deref()).into())
        }
        Some("git-remote") if args.len() >= 2 => {
            Err(remote::run(&args[1], &args[2..], socket.as_deref()).into())
        }
        _ => Err(Error::refused(USAGE).into()),
    }
}

struct TokenArgs {
    app_id: u64,
    slug: Option<String>,
    api: String,
    bare: bool,
    asked: String,
}

fn parse_token_args(args: &[String]) -> Result<TokenArgs, Stop> {
    let mut app_id: Option<u64> = None;
    let mut slug = None;
    let mut api = "https://api.github.com".to_owned();
    let mut bare = 0usize;
    let mut positional: Vec<&str> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--bare" => bare += 1,
            "--app-id" => {
                let v = it
                    .next()
                    .ok_or_else(|| Stop::Usage("--app-id needs a value".into()))?;
                let id = v
                    .parse::<u64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or_else(|| Stop::Usage("--app-id is a positive number".into()))?;
                app_id = Some(id);
            }
            "--slug" => {
                let v = it
                    .next()
                    .ok_or_else(|| Stop::Usage("--slug needs a value".into()))?;
                slug = Some(v.clone());
            }
            "--api" => {
                let v = it
                    .next()
                    .ok_or_else(|| Stop::Usage("--api needs a value".into()))?;
                api.clone_from(v);
            }
            a if a.starts_with('-') => {
                return Err(Stop::Usage(format!("unexpected {a:?}")));
            }
            a => positional.push(a),
        }
    }
    let app_id = app_id.ok_or_else(|| Stop::Usage("--app-id is needed".into()))?;
    let (&[asked], 0 | 1) = (&positional[..], bare) else {
        return Err(Stop::Usage(
            "token takes OWNER, or OWNER/REPO with --bare".into(),
        ));
    };
    Ok(TokenArgs {
        app_id,
        slug,
        api,
        bare: bare == 1,
        asked: asked.to_owned(),
    })
}

fn run_token(args: &[String]) -> Result<(), Stop> {
    let parsed = parse_token_args(args)?;
    let owner = if parsed.bare {
        let Some(target) = Target::parse(&parsed.asked).filter(|t| t.repo.is_some()) else {
            return Err(Stop::Usage(format!("{:?} isn't OWNER/REPO", parsed.asked)));
        };
        target.owner
    } else {
        parsed.asked.clone()
    };
    let creds = std::env::var_os("CREDENTIALS_DIRECTORY")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            Error::refused(format!(
                "no token for {}: no CREDENTIALS_DIRECTORY: the App's key is a credential",
                parsed.asked
            ))
        })?;
    let proxy = ureq::Proxy::try_from_env();
    let app = token::app(&parsed.api, parsed.app_id, &creds, proxy)
        .map_err(|e| Error::refused(format!("no token for {}: {e}", parsed.asked)))?;
    match token::token(&app, &owner, now()) {
        Ok(Token::Minted(m)) => {
            if parsed.bare {
                println!("{}", m.token);
            } else {
                println!(
                    "{}",
                    serde_json::json!({"token": m.token, "expires": m.expires})
                );
            }
            Ok(())
        }
        Ok(Token::NotInstalled) => {
            let app_name = match &parsed.slug {
                Some(slug) => format!("the App {slug}"),
                None => "the App".to_owned(),
            };
            Err(Error::refused(format!("{app_name} isn't installed on {owner}")).into())
        }
        Err(e) => Err(Error {
            unavailable: e.unavailable,
            what: format!("no token for {}: {e}", parsed.asked),
        }
        .into()),
    }
}

fn answer_config(args: &[String]) -> Result<answer::Config, Error> {
    let mut config = answer::Config {
        api: "https://api.github.com".into(),
        proxy: ureq::Proxy::try_from_env(),
        app_id: 0,
        key: PathBuf::new(),
        cache: PathBuf::new(),
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().ok_or_else(|| Error::refused(USAGE))?;
        match flag.as_str() {
            "--api" => config.api.clone_from(value),
            "--app-id" => {
                config.app_id = value
                    .parse()
                    .map_err(|_| Error::refused("--app-id is a number"))?
            }
            "--key" => config.key = value.into(),
            "--cache" => config.cache = value.into(),
            _ => return Err(Error::refused(USAGE)),
        }
    }
    if config.app_id == 0
        || config.key.as_os_str().is_empty()
        || config.cache.as_os_str().is_empty()
    {
        return Err(Error::refused(USAGE));
    }
    Ok(config)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}
