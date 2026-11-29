//! `burrow-upkeep CONFIG settle|branches|watch ...`, a repo's upkeep, with
//! the App's token for the repo's owner in GH_TOKEN; `verdict`, which reads
//! what Codex's GitHub connector said of one of its PRs; `ci`, which owns
//! the CI verdict and cancelled workflow recovery; `tracked`, which runs a
//! red check again once what tracks its cause outside the PR closes;
//! `token`, which mints that token, and with `--bare` is Conary's token
//! command (conaryd's and `cn`'s, as the App); and `hooks`, a full pass's
//! webhooks, which mints its own. The steward's passes ran them; with the
//! steward gone (burrow#1310) only `token` runs, until upkeep has a pass of
//! its own (burrow#1303). What it says of itself goes to stderr.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use burrow_github::Gh;
use burrow_upkeep::branches::{self, Git};
use burrow_upkeep::ci;
use burrow_upkeep::config::Config;
use burrow_upkeep::hook::{self, Hooks};
use burrow_upkeep::pass::{Out, Pass, Proj};
use burrow_upkeep::settle::Repo;
use burrow_upkeep::token::{self, Installations, Token};
use burrow_upkeep::tracked;
use burrow_upkeep::verdict::{self, Asked};
use gh_token::app::Minted;
use serde::de::DeserializeOwned;
use serde_json::json;

const USAGE: &str = "usage:
  burrow-upkeep CONFIG token OWNER
      a token of the App's installation on OWNER, minted with its key
      (systemd's credential app-key), and when it expires, as JSON on
      stdout; exit status 75 when GitHub can't be asked just now
  burrow-upkeep CONFIG token OWNER/REPO --bare
      the same token, for the repo's owner, alone on stdout: Conary's token
      command (conaryd's, cn's); --bare may come before OWNER/REPO, as
      Conary adds the repo last
  burrow-upkeep CONFIG settle OWNER/REPO --now SECONDS [--private] [--empty] [--dry]
      the repo's labels, settings and webhook, if they're due, as of the
      pass's time: what failed and a rate limit's reset, as JSON on stdout;
      --private, --empty: the repo is private, has no commit yet
  burrow-upkeep CONFIG hooks --now SECONDS
      a full pass's webhooks: the projects' repos', the ones off the repos
      no longer seen to, and the App's own, as the App's installation on
      each owner; a JSON object on stdin lists the repos the pass sees to
      (seen) and the projects' repos (projects): what failed and a rate
      limit's reset, as JSON on stdout
  burrow-upkeep CONFIG branches OWNER/REPO --now SECONDS --default BRANCH [--full] [--dry]
      the repo's branches nothing needs any more, deleted, leaving those its
      open PRs have (head and base), a JSON list on stdin: what's stuck and
      the pass to book, as JSON on stdout; --default, its default branch;
      --full, a full pass's look, which tries again what GitHub said no to
  burrow-upkeep CONFIG verdict OWNER/REPO --now SECONDS [--dry]
      what Codex's GitHub connector last said of a PR's head, read from its
      summary comment and reviews; a JSON object on stdin gives the head and
      the PR's reviews and comments: the verdict (none, running, clean or
      findings), when, and its rounds with findings, or why it couldn't
      tell, as JSON on stdout
  burrow-upkeep CONFIG tracked OWNER/REPO --now SECONDS [--dry]
      a head whose fix job found its red check's cause outside the PR; a
      JSON object on stdin gives what tracks it (tracker, OWNER/REPO#N):
      whether it's open, when it closed, or that GitHub has none, as the
      App on the tracker's owner reads it; given also when it closed
      (closed) and the head's CI as `ci` is asked (ci), each red check's
      run that last started before then asked to run again whole: what was
      asked, what's going, what GitHub refused and what ran since, as JSON
      on stdout
  burrow-upkeep CONFIG ci OWNER/REPO --now SECONDS [--dry]
      the head's CI verdict and cancelled workflow recovery; a JSON object
      on stdin supplies the PR's GraphQL nodes, proof names, moved paths,
      and whether to read remotely and recover: the verdict (state, names,
      docs lane) and rate limit as JSON; exit 75 on unanswered GitHub calls
  burrow-upkeep CONFIG watch OWNER/REPO --now SECONDS [--searched N] [--dry]
      the repo's dashboard and quarantine, as of the pass's time: what's
      stuck, the pass to book and the jobs to start, as JSON on stdout;
      --searched, how many repos the pass has searched for a dashboard
  --dry: a status run's, with state of its own";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Stop::Usage(why)) => {
            eprintln!("burrow-upkeep: {why}\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Stop::Failed(why)) => {
            eprintln!("burrow-upkeep: {why}");
            ExitCode::FAILURE
        }
        Err(Stop::Later(why)) => {
            eprintln!("burrow-upkeep: {why}");
            // sysexits' EX_TEMPFAIL, as gh-token's: ask again later.
            ExitCode::from(75)
        }
    }
}

enum Stop {
    Usage(String),
    Failed(String),
    Later(String),
}

/// What follows the words: --now (required) and --dry, then each word's
/// own (`own`: the flag, and its word).
#[derive(Default)]
struct Flags {
    now: f64,
    dry: bool,
    searched: Option<usize>,
    private: bool,
    empty: bool,
    default: Option<String>,
    full: bool,
    own: Vec<(String, &'static str)>,
}

fn flags(rest: &[String]) -> Result<Flags, Stop> {
    let mut f = Flags::default();
    let mut now = None;
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .ok_or_else(|| Stop::Usage(format!("{flag} needs a value")))
        };
        match flag.as_str() {
            "--now" => {
                let v = value()?;
                now = Some(
                    v.parse::<f64>()
                        .ok()
                        .filter(|t| t.is_finite() && *t > 0.0)
                        .ok_or_else(|| Stop::Usage(format!("--now {v:?} isn't a time")))?,
                );
            }
            "--searched" => {
                let v = value()?;
                f.searched = Some(
                    v.parse()
                        .map_err(|_| Stop::Usage(format!("--searched {v:?} isn't a count")))?,
                );
            }
            "--default" => f.default = Some(value()?.clone()),
            "--dry" => f.dry = true,
            "--private" => f.private = true,
            "--empty" => f.empty = true,
            "--full" => f.full = true,
            _ => return Err(Stop::Usage(format!("unexpected {flag:?}"))),
        }
        let word = match flag.as_str() {
            "--searched" => "watch",
            "--private" | "--empty" => "settle",
            "--default" | "--full" => "branches",
            _ => continue,
        };
        f.own.push((flag.clone(), word));
    }
    f.now = now.ok_or_else(|| Stop::Usage("--now is needed".into()))?;
    Ok(f)
}

#[expect(clippy::too_many_lines, reason = "subcommand dispatch")]
fn run(args: &[String]) -> Result<(), Stop> {
    let (config, words) = args
        .split_first()
        .ok_or_else(|| Stop::Usage("no config".into()))?;
    if let [word, rest @ ..] = words
        && word == "token"
    {
        return token_word(config, rest);
    }
    if let [word, rest @ ..] = words
        && word == "hooks"
    {
        return hooks(config, rest);
    }
    let (word, repo, rest) = match words {
        [word, repo, rest @ ..] => (word.as_str(), repo.as_str(), rest),
        _ => return Err(Stop::Usage("no word and repo".into())),
    };
    if !burrow_github::repo_name(repo) {
        return Err(Stop::Usage(format!("{repo:?} isn't OWNER/REPO")));
    }
    if !["settle", "branches", "watch", "verdict", "ci", "tracked"].contains(&word) {
        return Err(Stop::Usage(format!("no word {word:?}")));
    }
    let f = flags(rest)?;
    if let Some((flag, its)) = f.own.iter().find(|(_, its)| *its != word) {
        return Err(Stop::Usage(format!("{flag} is {its}'s")));
    }
    let asked = match word {
        "verdict" => Some(stdin::<Asked>(
            "the PR's head, reviews and comments, as a JSON object on stdin",
        )?),
        _ => None,
    };
    let open = match word {
        "branches" => Some(stdin::<BTreeSet<String>>(
            "the open PRs' branches, as a JSON list on stdin",
        )?),
        _ => None,
    };
    let ci = if word == "ci" {
        Some(stdin::<ci::Ask>("the PR's CI, as a JSON object on stdin")?)
    } else {
        None
    };
    let tracking = if word == "tracked" {
        Some(stdin::<tracked::Ask>(
            "what tracks the cause and the head's CI, as a JSON object on stdin",
        )?)
    } else {
        None
    };
    let cfg = Config::read(Path::new(config)).map_err(Stop::Failed)?;
    let mut proj = Proj {
        bin: cfg.proj.clone(),
        dry: f.dry,
    };
    let mut p = Pass {
        cfg: &cfg,
        repo,
        now: f.now,
        dry: f.dry,
        searched: f.searched.unwrap_or(0),
        api: &mut Gh::default(),
        jobs: &mut proj,
        out: Out::default(),
    };
    let out = match (word, open) {
        ("ci", _) => {
            let ask = ci
                .as_ref()
                .ok_or_else(|| Stop::Usage("no CI to classify".into()))?;
            let verdict = ci::check(&mut p, ask).map_err(|e| {
                if e.unanswered {
                    Stop::Later(e.why)
                } else {
                    Stop::Failed(e.why)
                }
            })?;
            json!({"ci": verdict, "limited": p.out.limited})
        }
        ("tracked", _) => {
            let ask = tracking
                .as_ref()
                .ok_or_else(|| Stop::Usage("no tracker to read".into()))?;
            let got = tracked::tracked(&mut p, ask).map_err(|e| {
                if e.unanswered {
                    Stop::Later(e.why)
                } else {
                    Stop::Failed(e.why)
                }
            })?;
            json!({"tracked": got, "limited": p.out.limited})
        }
        ("settle", _) => {
            let repo = Repo {
                private: f.private,
                empty: f.empty,
            };
            burrow_upkeep::settle(&mut p, &repo, || secret(&creds()?));
            json!({"failed": p.out.failed, "limited": p.out.limited})
        }
        ("verdict", _) => {
            let Some(asked) = &asked else {
                return Err(Stop::Usage("no PR to read".into()));
            };
            match verdict::said(asked) {
                Ok(said) => json!({"said": said, "why": null, "limited": null}),
                Err(why) => json!({"said": null, "why": why, "limited": null}),
            }
        }
        ("branches", Some(open)) => {
            let default = f
                .default
                .ok_or_else(|| Stop::Usage("--default is needed".into()))?;
            if let Some(b) = &cfg.branches {
                let repo = branches::Repo {
                    default: &default,
                    open: &open,
                    full: f.full,
                };
                branches::watch(&mut p, b, &repo, &mut Git { bin: "git".into() });
            }
            let o = &p.out;
            json!({"stuck": o.stuck, "wake": o.wake, "failed": o.failed, "limited": o.limited})
        }
        _ => {
            burrow_upkeep::watch(&mut p);
            serde_json::to_value(&p.out).map_err(|e| Stop::Failed(e.to_string()))?
        }
    };
    println!("{out}");
    Ok(())
}

/// What the word is handed on stdin, `what` it is: the open PRs' branches,
/// none of which is deleted, the PR whose verdict is read, or the repos a
/// full pass's hooks are about. What isn't stops the word before it starts.
fn stdin<T: DeserializeOwned>(what: &str) -> Result<T, Stop> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| Stop::Failed(format!("stdin: {e}")))?;
    serde_json::from_str(&text).map_err(|e| Stop::Usage(format!("{what}: {e}")))
}

/// systemd's credentials for the pass: the App's key (app-key) and the
/// hooks' secret (webhook).
fn creds() -> Result<PathBuf, String> {
    std::env::var_os("CREDENTIALS_DIRECTORY")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            "no CREDENTIALS_DIRECTORY: the App's key and the hooks' secret are credentials".into()
        })
}

/// The hooks' secret, burrow-events': GitHub signs each delivery with it.
fn secret(creds: &Path) -> Result<String, String> {
    let path = creds.join("webhook");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("the hooks' secret, {}: {e}", path.display()))?;
    Ok(text.trim().to_string())
}

/// Unix seconds, by the clock: what the App's JWTs and tokens are judged by.
fn clock() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// A full pass's hooks (hook.rs), as the App: on stdout, what failed and a
/// rate limit's reset. A status run has no secret, and no hooks to change.
fn hooks(config: &str, rest: &[String]) -> Result<(), Stop> {
    let f = flags(rest)?;
    if let Some((flag, its)) = f.own.first() {
        return Err(Stop::Usage(format!("{flag} is {its}'s")));
    }
    if f.dry {
        return Err(Stop::Usage(
            "hooks has no status run: it changes what it looks at".into(),
        ));
    }
    let repos: hook::Repos =
        stdin("the repos the pass sees to and the projects', as a JSON object on stdin")?;
    let cfg = Config::read(Path::new(config)).map_err(Stop::Failed)?;
    let creds = creds().map_err(Stop::Failed)?;
    let secret = secret(&creds).map_err(Stop::Failed)?;
    let app = token::app(&cfg, &creds, ureq::Proxy::try_from_env())
        .map_err(|e| Stop::Failed(e.to_string()))?;
    let now = clock();
    let mut owners = Installations {
        app: &app,
        now,
        gh: HashMap::new(),
    };
    let mut h = Hooks {
        cfg: &cfg,
        now: f.now,
        secret: &secret,
        owners: &mut owners,
        app: &app,
        clock: now,
        out: Out::default(),
        said: vec![],
    };
    h.run(&repos);
    println!(
        "{}",
        json!({"failed": h.out.failed, "limited": h.out.limited})
    );
    Ok(())
}

/// `token`: the App's token for OWNER's repos and when it expires, as
/// JSON (the steward's common.py), or with `--bare` the token alone for
/// OWNER/REPO's owner, as Conary's token command prints it (its
/// conary-github tokens.rs). Conary adds the repo after the command's own
/// words, so `--bare` goes on either side of it. Nothing on stdout but
/// the token.
fn token_word(config: &str, rest: &[String]) -> Result<(), Stop> {
    let bare = rest.iter().filter(|a| *a == "--bare").count();
    let named: Vec<&String> = rest.iter().filter(|a| *a != "--bare").collect();
    let (&[asked], 0 | 1) = (&named[..], bare) else {
        return Err(Stop::Usage(
            "token takes OWNER, or OWNER/REPO with --bare".into(),
        ));
    };
    let owner = if bare == 1 {
        if !burrow_github::repo_name(asked) {
            return Err(Stop::Usage(format!("{asked:?} isn't OWNER/REPO")));
        }
        asked.split('/').next().unwrap_or_default()
    } else {
        asked.as_str()
    };
    let cfg = Config::read(Path::new(config)).map_err(Stop::Failed)?;
    let m = app_token(&cfg, owner, asked)?;
    if bare == 1 {
        println!("{}", m.token);
    } else {
        println!("{}", json!({"token": m.token, "expires": m.expires}));
    }
    Ok(())
}

/// The App's token for `owner`, as of the clock now, `asked` for (what
/// its failures name). An owner the App isn't installed on has none:
/// GitHub's answer, said as such.
fn app_token(cfg: &Config, owner: &str, asked: &str) -> Result<Minted, Stop> {
    let creds: OsString = creds()
        .map_err(|e| Stop::Failed(format!("no token for {asked}: {e}")))?
        .into();
    let proxy = ureq::Proxy::try_from_env();
    let app = token::app(cfg, Path::new(&creds), proxy)
        .map_err(|e| Stop::Failed(format!("no token for {asked}: {e}")))?;
    match token::token(&app, owner, clock()) {
        Ok(Token::Minted(m)) => Ok(m),
        Ok(Token::NotInstalled) => Err(Stop::Failed(format!(
            "the App {} isn't installed on {owner}",
            cfg.app.slug
        ))),
        Err(e) if e.unavailable => Err(Stop::Later(format!("no token for {asked}: {e}"))),
        Err(e) => Err(Stop::Failed(format!("no token for {asked}: {e}"))),
    }
}
