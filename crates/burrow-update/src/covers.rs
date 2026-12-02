//! Asking `cn gate-reuse covers` whether the merge train already attested a
//! passing gate covering the run's VM tests on the exact tree (burrow#1686).
//!
//! Fails closed everywhere: if `covers` is unconfigured, `cn` is missing or
//! exits non-zero (including an older `cn` without `gate-reuse covers`), prints
//! malformed JSON, or answers `miss` or `unknown`, nothing is trusted and the
//! uncovered checks run locally (memoized by `drvPath`).

use std::collections::BTreeMap;
use std::process::Stdio;

use serde_json::Value;

use crate::Config;
use crate::config::Covers;

/// The verdict `cn gate-reuse covers` prints on stdout, or why it couldn't
/// be trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    /// One attested pass on the exact tree covers every named check.
    Hit { run: String },
    /// No attested pass covers all named checks.
    Miss { why: String },
    /// Could not verify (GitHub/ledger/config unavailable or repo unlisted).
    Unknown { why: String },
    /// Invocation failed, exited non-zero, or produced malformed output.
    Error(String),
}

/// Whether `s` is a 40-character lowercase hex SHA-1 object id, as `cn`
/// requires for `--commit` and `--tree`.
fn is_sha1_hex(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `s` is a valid bare check name for `--checks`: non-empty, no
/// surrounding whitespace, and no comma separator.
fn is_check_name(s: &str) -> bool {
    !s.is_empty() && s.trim() == s && !s.contains(',')
}

/// Whether `s` looks like a non-empty HTTP(S) run URL.
fn is_run_url(s: &str) -> bool {
    (s.starts_with("https://") || s.starts_with("http://"))
        && s.len() > "https://".len()
        && !s.chars().any(char::is_whitespace)
}

/// Parse one JSON line printed by `cn gate-reuse covers` on stdout.
/// Anything other than a single valid JSON object matching the contract fails
/// closed as [`Answer::Error`].
pub(crate) fn parse_answer(stdout: &[u8]) -> Answer {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return Answer::Error("non-UTF-8 output from `cn gate-reuse covers`".into());
    };
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Answer::Error("empty output from `cn gate-reuse covers`".into());
    }
    if trimmed.contains('\n') {
        return Answer::Error("expected one JSON line from `cn gate-reuse covers`".into());
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return Answer::Error("malformed JSON from `cn gate-reuse covers`".into());
    };
    match map.get("evidence").and_then(Value::as_str) {
        Some("hit") => match map.get("run").and_then(Value::as_str) {
            Some(run) if is_run_url(run) => Answer::Hit {
                run: run.to_owned(),
            },
            _ => Answer::Error("`hit` answer missing valid `run` URL".into()),
        },
        Some("miss") => match map.get("why").and_then(Value::as_str) {
            Some(why) if !why.is_empty() => Answer::Miss {
                why: why.to_owned(),
            },
            _ => Answer::Error("`miss` answer missing `why`".into()),
        },
        Some("unknown") => match map.get("why").and_then(Value::as_str) {
            Some(why) if !why.is_empty() => Answer::Unknown {
                why: why.to_owned(),
            },
            _ => Answer::Error("`unknown` answer missing `why`".into()),
        },
        Some(other) => Answer::Error(format!("unrecognized evidence {other:?}")),
        None => Answer::Error("missing `evidence` field in JSON".into()),
    }
}

/// Query `cn gate-reuse covers` as `cfg.user` for `checks` on `(commit, tree)`.
pub(crate) fn ask(
    cfg: &Config,
    covers: &Covers,
    commit: &str,
    tree: &str,
    checks: &[String],
) -> Answer {
    if !is_sha1_hex(commit) || !is_sha1_hex(tree) {
        return Answer::Error("commit or tree is not a 40-char lowercase hex object id".into());
    }
    if checks.is_empty() || checks.iter().any(|c| !is_check_name(c)) {
        return Answer::Error("invalid check list for `cn gate-reuse covers`".into());
    }
    let joined = checks.join(",");
    let output = cfg
        .run_as_user(&covers.cn)
        .args(["gate-reuse", "covers", "--config"])
        .arg(&covers.config)
        .arg("--ledger")
        .arg(&covers.ledger)
        .args([
            "--repo",
            &covers.repo,
            "--commit",
            commit,
            "--tree",
            tree,
            "--checks",
            &joined,
        ])
        .stdin(Stdio::null())
        .output();
    let out = match output {
        Ok(out) => out,
        Err(e) => return Answer::Error(format!("{}: {e}", covers.cn.display())),
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.lines().next().map(str::trim).unwrap_or("");
        return Answer::Error(if detail.is_empty() {
            format!("`cn gate-reuse covers` exited with {}", out.status)
        } else {
            format!(
                "`cn gate-reuse covers` exited with {}: {detail}",
                out.status
            )
        });
    }
    parse_answer(&out.stdout)
}

/// Whether a `miss` reason rules out every check on this commit/tree at once,
/// so per-check probing cannot possibly find a covered subset.
fn whole_tree_miss(why: &str) -> bool {
    why.starts_with("no passed check run on ")
        || why.starts_with("GitHub has no commit ")
        || why.contains(" holds tree ")
        || why == "the commit or the tree isn't an object id"
}

/// Which checks in `pending` are covered by an attested train pass on
/// `(commit, tree)`, mapped to the attested run URL.
///
/// Queries all `pending` checks in one call first. On a `hit`, every check is
/// covered. On `unknown` or an invocation/parse error, fails closed immediately.
/// On a `miss` with multiple checks (that isn't a whole-tree miss), probes each
/// check individually so covered checks can be skipped while uncovered checks
/// still run locally.
pub(crate) fn covered(
    cfg: &Config,
    commit: &str,
    tree: &str,
    pending: &[String],
) -> BTreeMap<String, String> {
    let mut hits = BTreeMap::new();
    let Some(covers) = &cfg.covers else {
        return hits;
    };
    if pending.is_empty() {
        return hits;
    }
    match ask(cfg, covers, commit, tree, pending) {
        Answer::Hit { run } => {
            for c in pending {
                hits.insert(c.clone(), run.clone());
            }
        }
        Answer::Unknown { why } => {
            eprintln!("gate-reuse covers: unknown ({why}); running VM tests locally");
        }
        Answer::Error(why) => {
            eprintln!("gate-reuse covers: failed ({why}); running VM tests locally");
        }
        Answer::Miss { why } => {
            if pending.len() == 1 || whole_tree_miss(&why) {
                println!("gate-reuse covers: miss ({why}); running VM tests locally");
                return hits;
            }
            for c in pending {
                match ask(cfg, covers, commit, tree, std::slice::from_ref(c)) {
                    Answer::Hit { run } => {
                        hits.insert(c.clone(), run);
                    }
                    Answer::Miss { why } => {
                        println!("gate-reuse covers: {c} uncovered ({why}); running locally");
                    }
                    Answer::Unknown { why } => {
                        eprintln!(
                            "gate-reuse covers: {c} unknown ({why}); running remaining VM tests locally"
                        );
                        break;
                    }
                    Answer::Error(why) => {
                        eprintln!(
                            "gate-reuse covers: {c} failed ({why}); running remaining VM tests locally"
                        );
                        break;
                    }
                }
            }
        }
    }
    hits
}

#[cfg(test)]
#[path = "covers_tests.rs"]
mod tests;
