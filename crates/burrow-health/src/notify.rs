//! HOST-notify: one GitHub issue per problem the owner should know about, in
//! the configured repo under its label. GitHub's app is how it reaches their
//! phone. Repeats of the same problem don't pile up: the issue gets at most
//! one comment a day, and it closes when the problem clears.
//!
//! ```text
//! HOST-notify open [--handled] KEY TITLE BODY
//! HOST-notify ensure [--handled] KEY TITLE BODY
//! HOST-notify close KEY [WHAT FIXED IT]
//! HOST-notify pending KEY
//! ```
//!
//! `ensure` opens an absent notice without the daily reminder that `open`
//! sends for a continuing problem. Both update an existing notice's title and
//! body when the facts change. It is safe to retry after an ambiguous reply.
//!
//! `--handled` says its caller has the problem in hand: it closes the notice
//! once it clears, with a Claude job of its own on it where there is one.
//! The issue is the record of that, not work to take: its body carries [`HANDLED`],
//! and [`handled`] is how the inbox knows to leave it alone.
//!
//! A notice someone closed by hand while its problem still stands isn't
//! posted again at once, or a closer that keeps closing it (a job ending
//! `proj done` on it, say) would loop: it waits a day from when the close
//! was seen, then comes back as a new issue that says the old one was closed.
//!
//! GitHub never fails the caller: a notice that can't be sent goes to the
//! journal and is dropped. With no repo, every notice only goes to the
//! journal. `pending` asks nothing of GitHub and answers with its exit
//! status: 0 while a notice this asked for may be open, 1 once GitHub has
//! shown it closed or it was never opened, so a caller can retry a close
//! until it has.

mod github;
pub mod redact;

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use burrow_github::{Api, Error};
use serde::Deserialize;

/// What modules/notify.nix tells it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// Its command's name (HOST-notify), which its journal lines carry.
    pub name: String,
    /// OWNER/NAME of the repo the issues go to; none for the journal only.
    pub repo: Option<String>,
    /// Who each issue is assigned to, so GitHub tells them.
    pub assignee: Option<String>,
    /// The label every notice asks for; an issue with another label isn't one.
    pub label: String,
    /// One file per notice it asked for, holding when it last said so.
    pub dir: PathBuf,
    /// The user whose gh can reach GitHub, and their home.
    pub user: String,
    pub home: PathBuf,
}

impl Config {
    pub fn read(path: &Path) -> Result<Config, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// What a caller asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Ask {
    Open {
        key: String,
        title: String,
        body: String,
        handled: bool,
    },
    /// Open if absent, with no daily reminders on retries.
    Ensure {
        key: String,
        title: String,
        body: String,
        handled: bool,
    },
    Close {
        key: String,
        what: String,
    },
    Pending {
        key: String,
    },
}

pub const USAGE: &str = "open [--handled] KEY TITLE BODY | ensure [--handled] KEY TITLE BODY | close KEY [WHAT] | pending KEY";

/// What a `--handled` notice's body ends with: hidden where GitHub shows it.
pub const HANDLED: &str = "<!-- burrow-notify: handled by its opener -->";

/// Whether an issue's `body` is a `--handled` notice's: its opener settles
/// it, with a job of its own where there is one, so nothing hands it to
/// another.
pub fn handled(body: &str) -> bool {
    body.lines().any(|l| l.trim() == HANDLED)
}

/// `body` as a notice's issue carries it.
fn marked(body: &str, handled: bool) -> String {
    if handled {
        format!("{body}\n\n{HANDLED}")
    } else {
        body.to_owned()
    }
}

impl Ask {
    /// The words after the config. A key names a file of its own, so it's
    /// never empty, `.`, `..` or a path.
    pub fn parse(args: &[String]) -> Result<Ask, String> {
        let usage = || format!("usage: {USAGE}");
        let (op, rest) = args.split_first().ok_or_else(usage)?;
        let (handled, rest) = match rest.split_first() {
            Some((flag, rest))
                if flag == "--handled" && ["open", "ensure"].contains(&op.as_str()) =>
            {
                (true, rest)
            }
            _ => (false, rest),
        };
        let (key, rest) = rest.split_first().ok_or_else(usage)?;
        if key.is_empty() || key == "." || key == ".." || key.contains('/') {
            return Err(format!("{key:?} can't be a notice's key: {}", usage()));
        }
        let key = key.clone();
        let nonempty = |s: &String| !s.is_empty();
        match (op.as_str(), rest) {
            ("open", [title, body]) if nonempty(title) && nonempty(body) => Ok(Ask::Open {
                key,
                title: title.clone(),
                body: body.clone(),
                handled,
            }),
            ("ensure", [title, body]) if nonempty(title) && nonempty(body) => Ok(Ask::Ensure {
                key,
                title: title.clone(),
                body: body.clone(),
                handled,
            }),
            ("close", []) => Ok(Ask::Close {
                key,
                what: "Cleared.".into(),
            }),
            ("close", [what]) => Ok(Ask::Close {
                key,
                what: if what.is_empty() {
                    "Cleared.".into()
                } else {
                    what.clone()
                },
            }),
            ("pending", []) => Ok(Ask::Pending { key }),
            _ => Err(usage()),
        }
    }

    pub fn key(&self) -> &str {
        match self {
            Ask::Open { key, .. }
            | Ask::Ensure { key, .. }
            | Ask::Close { key, .. }
            | Ask::Pending { key } => key,
        }
    }

    fn op(&self) -> &'static str {
        match self {
            Ask::Open { .. } => "open",
            Ask::Ensure { .. } => "ensure",
            Ask::Close { .. } => "close",
            Ask::Pending { .. } => "pending",
        }
    }
}

/// A journal line's priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Warning,
    Notice,
}

/// Where its lines go: systemd's journal.
pub trait Journal {
    fn log(&mut self, priority: Priority, line: &str);
}

/// A day: the most often an open issue hears again that its problem stands.
pub const DAY: u64 = 86_400;

/// Whether a notice this asked for may be open: its file is there.
pub fn pending(cfg: &Config, key: &str) -> bool {
    cfg.dir.join(key).exists()
}

/// Does what's asked. `now` is in seconds since the epoch. Whatever GitHub
/// does, the caller isn't failed: the journal says what went wrong.
pub fn run(cfg: &Config, ask: &Ask, api: &mut dyn Api, journal: &mut dyn Journal, now: u64) {
    let Some(repo) = cfg.repo.as_deref().filter(|r| !r.is_empty()) else {
        let words = match ask {
            Ask::Open {
                key, title, body, ..
            }
            | Ask::Ensure {
                key, title, body, ..
            } => vec![key.clone(), redact::redact(title), redact::redact(body)],
            Ask::Close { key, what } => vec![key.clone(), redact::redact(what)],
            Ask::Pending { key } => vec![key.clone()],
        };
        let priority = match ask {
            Ask::Open { .. } | Ask::Ensure { .. } => Priority::Warning,
            _ => Priority::Notice,
        };
        journal.log(
            priority,
            &format!("{} {} {}", cfg.name, ask.op(), words.join(" ")),
        );
        return;
    };
    let notices = Notices { cfg, repo, api };
    let done = match ask {
        Ask::Open {
            key,
            title,
            body,
            handled,
        } => notices.open(
            key,
            &redact::redact(title),
            &marked(&redact::redact(body), *handled),
            now,
            true,
        ),
        Ask::Ensure {
            key,
            title,
            body,
            handled,
        } => notices.open(
            key,
            &redact::redact(title),
            &marked(&redact::redact(body), *handled),
            now,
            false,
        ),
        Ask::Close { key, what } => notices.close(key, &redact::redact(what)),
        Ask::Pending { .. } => Ok(()),
    };
    if let Err(e) = done {
        journal.log(
            Priority::Warning,
            &format!(
                "{} {} {}: couldn't reach GitHub ({e})",
                cfg.name,
                ask.op(),
                ask.key()
            ),
        );
    }
}

struct Notices<'a> {
    cfg: &'a Config,
    repo: &'a str,
    api: &'a mut dyn Api,
}

impl Notices<'_> {
    fn open(self, key: &str, title: &str, body: &str, now: u64, remind: bool) -> Result<(), Error> {
        let Notices { cfg, repo, api } = self;
        let path = cfg.dir.join(key);
        let stamp = Stamp::read(&path);
        // Fails when GitHub can't be asked, so that's never taken for "no
        // issue", which would open a second one.
        let open = github::open_issues(api, repo, &cfg.label, key)?;
        let Some(first) = open.first() else {
            let mut body = body.to_owned();
            if let Some(closed) = stamp.issue {
                // Opened and shown open, and not closed by `close` (which
                // forgets the number first): someone closed it by hand.
                if !stamp.closed {
                    return Stamp {
                        said: now,
                        issue: Some(closed),
                        closed: true,
                    }
                    .write(&path);
                }
                if now.saturating_sub(stamp.said) <= DAY {
                    return Ok(());
                }
                body = format!(
                    "Posted again: #{closed} was closed by hand, but this still stands. It closes by itself once it clears.\n\n{body}"
                );
            }
            // Before the notice file: with no label there's no issue, and
            // nothing to close.
            github::label(api, repo, &cfg.label, &cfg.name)?;
            // Kept before it's asked for: GitHub can open the issue and the
            // answer still be lost, and then only this says it needs closing.
            Stamp {
                said: now,
                issue: None,
                closed: false,
            }
            .write(&path)?;
            let made = github::create(
                api,
                repo,
                &format!("[{key}] {title}"),
                &body,
                &cfg.label,
                cfg.assignee.as_deref().filter(|a| !a.is_empty()),
            )?;
            return Stamp {
                said: now,
                issue: Some(made),
                closed: false,
            }
            .write(&path);
        };
        let mut seen = Stamp {
            issue: Some(first.number),
            closed: false,
            ..stamp
        };
        if seen != stamp {
            seen.write(&path)?;
        }
        let wanted = format!("[{key}] {title}");
        if first.title != wanted || first.body != body {
            github::update(api, repo, first.number, &wanted, body)?;
        }
        if remind && now.saturating_sub(seen.said) > DAY {
            github::comment(api, repo, first.number, &format!("Still happening: {body}"))?;
            seen.said = now;
            seen.write(&path)?;
        }
        Ok(())
    }

    fn close(self, key: &str, what: &str) -> Result<(), Error> {
        let Notices { cfg, repo, api } = self;
        let path = cfg.dir.join(key);
        // Only what this asked for, so a clear notice asks GitHub nothing.
        if !path.exists() {
            return Ok(());
        }
        // Its issue forgotten before it's closed: a close whose answer is
        // lost isn't taken for one closed by hand.
        let stamp = Stamp::read(&path);
        if stamp.issue.is_some() {
            Stamp {
                issue: None,
                closed: false,
                ..stamp
            }
            .write(&path)?;
        }
        for n in github::open_issues(api, repo, &cfg.label, key)? {
            github::close(api, repo, n.number, what)?;
        }
        // Forgotten only once none is open, so a failed close is tried again
        // by the next one.
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(Error::said(format!("{}: {e}", path.display())))
            }
            _ => Ok(()),
        }
    }
}

/// A notice's file: when it was last said, the issue it was last seen open
/// as, and whether that issue has since been seen closed by hand. Written
/// `SAID [ISSUE [closed]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    said: u64,
    issue: Option<u64>,
    closed: bool,
}

impl Stamp {
    /// Said never, and no issue known, as far as its file can't say.
    fn read(path: &Path) -> Stamp {
        let text = fs::read_to_string(path).unwrap_or_default();
        let mut words = text.split_whitespace();
        let said = words.next().and_then(|w| w.parse().ok()).unwrap_or(0);
        let issue = words.next().and_then(|w| w.parse().ok());
        let closed = issue.is_some() && words.next() == Some("closed");
        Stamp {
            said,
            issue,
            closed,
        }
    }

    fn write(&self, path: &Path) -> Result<(), Error> {
        let mut text = self.said.to_string();
        if let Some(n) = self.issue {
            text.push_str(&format!(" {n}"));
            if self.closed {
                text.push_str(" closed");
            }
        }
        fs::write(path, format!("{text}\n"))
            .map_err(|e| Error::said(format!("{}: {e}", path.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_what_is_asked() {
        assert_eq!(
            Ask::parse(&words(&["open", "k", "Stuck", "It's stuck."])),
            Ok(Ask::Open {
                key: "k".into(),
                title: "Stuck".into(),
                body: "It's stuck.".into(),
                handled: false,
            })
        );
        assert_eq!(
            Ask::parse(&words(&[
                "ensure",
                "--handled",
                "k",
                "Stuck",
                "It's stuck."
            ])),
            Ok(Ask::Ensure {
                key: "k".into(),
                title: "Stuck".into(),
                body: "It's stuck.".into(),
                handled: true,
            })
        );
        for close in [&["close", "k"][..], &["close", "k", ""]] {
            assert_eq!(
                Ask::parse(&words(close)),
                Ok(Ask::Close {
                    key: "k".into(),
                    what: "Cleared.".into()
                })
            );
        }
        assert_eq!(
            Ask::parse(&words(&["close", "k", "Fixed."])),
            Ok(Ask::Close {
                key: "k".into(),
                what: "Fixed.".into()
            })
        );
        assert_eq!(
            Ask::parse(&words(&["pending", "advisory-LoK-web"])),
            Ok(Ask::Pending {
                key: "advisory-LoK-web".into()
            })
        );
        for bad in [
            &[][..],
            &["open"],
            &["open", "k", "Stuck"],
            &["open", "k", "", "body"],
            &["open", "k", "Stuck", ""],
            &["open", "k", "Stuck", "body", "more"],
            &["open", "--handled", "k", "Stuck"],
            &["pending", "--handled", "k"],
            &["close", "k", "Fixed.", "more"],
            &["pending", "k", "more"],
            &["shout", "k"],
            &["open", "", "Stuck", "body"],
            &["pending", "."],
            &["pending", ".."],
            &["pending", "a/b"],
            &["pending", "/etc/passwd"],
        ] {
            assert!(Ask::parse(&words(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn reads_only_what_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.json");
        let good = r#"{"name": "box-notify", "repo": "sam/homelab", "assignee": null,
                       "label": "updates", "dir": "/var/lib/burrow/notices",
                       "user": "sam", "home": "/home/sam"}"#;
        fs::write(&path, good).unwrap();
        let cfg = Config::read(&path).unwrap();
        assert_eq!(cfg.repo.as_deref(), Some("sam/homelab"));
        assert_eq!(cfg.dir, Path::new("/var/lib/burrow/notices"));
        fs::write(&path, good.replace("\"assignee\"", "\"asignee\"")).unwrap();
        assert!(Config::read(&path).unwrap_err().contains("unknown field"));
    }
}
