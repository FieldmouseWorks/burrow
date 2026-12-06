//! burrow-guard [--format claude|antigravity] CONFIG, as the host PreToolUse
//! hook runs it: the hook's JSON on stdin, and an allow/ask/deny decision on
//! stdout (or nothing for allow in Claude mode).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, SystemTime};

use burrow_engine_anthropic::guard::config::Config;
use burrow_engine_anthropic::guard::{Guard, HookFormat};
use serde_json::Value;

/// The one answer, whichever comes first: the guard's, or its deadline's.
static ANSWER: Once = Once::new();

fn peek_format(args: &[String]) -> HookFormat {
    match args {
        [flag, fmt, ..] if flag == "--format" && fmt == "antigravity" => HookFormat::Antigravity,
        _ => HookFormat::Claude,
    }
}

fn parse_args(args: &[String]) -> Result<(HookFormat, &Path), String> {
    match args {
        [path] => Ok((HookFormat::Claude, Path::new(path))),
        [flag, fmt, path] if flag == "--format" => {
            let format = HookFormat::parse(fmt)?;
            Ok((format, Path::new(path)))
        }
        _ => Err("usage: burrow-guard [--format claude|antigravity] CONFIG < HOOK-JSON".to_owned()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let format = peek_format(&args);
    // A guard that can't read what it guards asks, rather than let the command through with no undo and no question.
    let decision = check(&args).unwrap_or_else(|e| {
        Some(format.ask(&format!(
            "The guard couldn't check this command ({e}), so it asks."
        )))
    });
    ANSWER.call_once(|| {
        if let Some(d) = decision {
            println!("{d}");
        }
    });
}

/// Past `seconds`, the answer is a question, whatever the guard is stuck on
/// (a long command, git or zfs hanging, a loaded machine): the hook's timeout
/// would let the command run unchecked.
fn ask_after(seconds: u64, format: HookFormat) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(seconds));
        ANSWER.call_once(|| {
            let q = format!(
                "The guard couldn't check this command (no answer after {seconds} s), so it asks."
            );
            println!("{}", format.ask(&q));
            std::process::exit(0);
        });
    });
}

fn check(args: &[String]) -> Result<Option<Value>, String> {
    let (format, path) = parse_args(args)?;
    let config = Config::load(path)?;
    ask_after(config.ask_after_seconds, format);
    let mut input = Vec::new();
    std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|e| format!("stdin: {e}"))?;
    let hook = format.parse_hook(&input)?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let guard = Guard {
        config: &config,
        mark: runtime.join("burrow-guard-last-snapshot"),
    };
    if let Some(reason) = guard.refusal(&hook) {
        return Ok(Some(format.deny(&reason)));
    }
    Ok(guard
        .check(&hook, SystemTime::now())
        .map_or_else(|| format.allow(), |q| Some(format.ask(&q))))
}
