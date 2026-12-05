//! The settings door's one write for every option the schema lets it
//! write ([`Write::Overlay`]): `set NAME VALUE --why TEXT` and `unset NAME
//! --why TEXT`. The value is checked against the option's kind and the
//! machine, written to the overlay under the settings lock, and logged with
//! its actor and reason. Any other option is refused with the reason the
//! schema declares for it. The older verbs (`allow`, `pause`, `pipeline
//! UNTIL`, `back`, `landing`) put their option's new value through the same
//! [`Config::put`], so neither can skip what the other checks.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::live::{self, Document as _};
use crate::schema::{self, Lasts, SETTINGS, Setting, Write};
use crate::show::{Origin, Reading};
use crate::{Config, Overlay, landing, now};

/// The options the overlay keeps, each its own field of it.
pub(crate) const REPOS: &str = "settings.repositoryOverrides";
pub(crate) const UNTIL: &str = "settings.pipelineUntil";
pub(crate) const LANDING: &str = "settings.landing";

pub(crate) const USAGE: &str = "settings set NAME VALUE --why TEXT | unset NAME --why TEXT";

/// One option's new value, as the overlay keeps it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Put {
    /// Each repo's own setting over `settings.allowed`, keyed lowercase.
    Repos(BTreeMap<String, bool>),
    /// Until when only the pipeline's repos may move; None for no hold.
    Until(Option<i64>),
    /// The repos given to conaryd, keyed lowercase.
    Landing(BTreeMap<String, landing::Owner>),
}

impl Put {
    /// NAME's VALUE, which its kind takes, as the overlay keeps it.
    fn parse(name: &str, value: &Value) -> Result<Self, String> {
        Ok(match name {
            REPOS => Put::Repos(repos(name, value)?),
            LANDING => Put::Landing(repos(name, value)?),
            UNTIL => Put::Until(match value {
                Value::Null => None,
                v => Some(
                    v.as_i64()
                        .ok_or_else(|| format!("{name}: {v} is past any Unix timestamp"))?,
                ),
            }),
            _ => return Err(format!("{name}: the overlay doesn't keep it")),
        })
    }
}

/// A map keyed by repo: every key OWNER/REPO, lowercase, and none twice.
fn repos<T: DeserializeOwned + PartialEq>(
    name: &str,
    value: &Value,
) -> Result<BTreeMap<String, T>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{name}: {value} is not an object"))?;
    let mut out = BTreeMap::new();
    for (key, v) in object {
        if !burrow_github::repo_name(key) {
            return Err(format!("{name}: {key} is not OWNER/REPO"));
        }
        let v: T = serde_json::from_value(v.clone()).map_err(|e| format!("{name}: {key}: {e}"))?;
        let repo = key.to_ascii_lowercase();
        if out.get(&repo).is_some_and(|had| *had != v) {
            return Err(format!("{name}: {repo} is given twice, differently"));
        }
        out.insert(repo, v);
    }
    Ok(out)
}

/// A `set` or `unset` the schema lets the door write.
pub(crate) struct Ask {
    pub(crate) setting: &'static Setting,
    lasts: Lasts,
    /// The value asked for, as JSON: the default for `unset`.
    value: Value,
    put: Put,
    why: String,
}

/// WORDS as a `set` or `unset`: None when they're neither, the reason
/// when they're refused before anything is read. A value split into words
/// (as the issue door splits a line) is joined again with single spaces.
pub(crate) fn ask(words: &[&str]) -> Option<Result<Ask, String>> {
    match words {
        [verb @ ("set" | "unset"), rest @ ..] => Some(parse(verb, rest)),
        _ => None,
    }
}

fn parse(verb: &str, rest: &[&str]) -> Result<Ask, String> {
    let usage = || format!("usage: {USAGE}");
    let at = rest.iter().position(|w| *w == "--why").ok_or_else(usage)?;
    let why = rest[at + 1..].join(" ");
    let (name, value) = rest[..at].split_first().ok_or_else(usage)?;
    if why.trim().is_empty() {
        return Err(usage());
    }
    let setting = schema::find(name)
        .ok_or_else(|| format!("{name}: not an option the settings schema declares"))?;
    let lasts = match setting.write {
        Write::Overlay(lasts) => lasts,
        Write::Refused(reason) => return Err(format!("{name} isn't changed by {verb}: {reason}")),
    };
    let value = match (verb, value) {
        ("unset", []) => setting
            .default_value()
            .ok_or_else(|| format!("{name}: its default is derived"))?,
        ("set", [_, ..]) => {
            let text = value.join(" ");
            serde_json::from_str(&text)
                .map_err(|e| format!("{name}: {text} is not a JSON value ({e})"))?
        }
        _ => return Err(usage()),
    };
    setting
        .kind
        .check(&value)
        .map_err(|e| format!("{name}: {e}"))?;
    let put = Put::parse(name, &value)?;
    Ok(Ask {
        setting,
        lasts,
        value,
        put,
        why,
    })
}

/// What `refused` and `landing OWNER/REPO steward` say of taking a repo
/// back from conaryd.
pub(crate) fn kept_by_conaryd(repo: &str) -> String {
    format!(
        "{repo} can't be handed back to the steward: the steward is gone (burrow#1310). \
         To stop conaryd landing it, pause it (settings pause {repo})."
    )
}

pub(crate) fn no_flow(repo: &str) -> String {
    format!("conaryd has no flow configuration for {repo}: add it to burrow.landing.conaryd first")
}

/// A pause is newer than any handoff in its repo: it revokes them.
pub(crate) fn revoke(state: &mut Overlay, repo: &str) {
    let prefix = format!("{repo}#");
    state.handoffs.retain(|pr, _| !pr.starts_with(&prefix));
}

/// NAME's value in STATE where the overlay sets it; None where it's the
/// default (an empty map, or no hold or one whose time has passed).
fn held(state: &Overlay, name: &str) -> Option<Value> {
    match name {
        REPOS => (!state.repos.is_empty()).then(|| json!(state.repos)),
        UNTIL => state
            .pipeline_until
            .filter(|t| *t > now())
            .map(|t| json!(t)),
        LANDING => (!state.landing.is_empty()).then(|| json!(state.landing)),
        _ => None,
    }
}

/// The door's answer to a change: the value now, where it comes from, and
/// how long it lasts.
fn said(setting: &Setting, lasts: Lasts, was: Option<Value>, now: Option<Value>) -> String {
    let default = setting.default_value().unwrap_or(Value::Null);
    let was = was.unwrap_or_else(|| default.clone());
    match now {
        Some(value) => format!(
            "{} is {value}, from the overlay (it was {was}). {}\n",
            setting.name,
            lasts.says()
        ),
        None => format!(
            "{} is its default, {default} (it was {was}). It stays so until it's set again: a deploy leaves the overlay as it is.\n",
            setting.name
        ),
    }
}

/// One line of the change log, as far as `settings show` reads it.
#[derive(Deserialize)]
struct Logged {
    at: i64,
    actor: String,
    change: Vec<String>,
}

/// The overlay option a logged change set, by its command line: `set` and
/// `unset` name it, the older verbs each have one.
fn logged_option(change: &[String]) -> Option<&'static str> {
    let words: Vec<&str> = change.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["set" | "unset", name, ..] => schema::find(name)
            .filter(|s| matches!(s.write, Write::Overlay(_)))
            .map(|s| s.name),
        ["allow" | "pause", _] => Some(REPOS),
        ["back"] => Some(UNTIL),
        ["pipeline", until] if until.parse::<i64>().is_ok() => Some(UNTIL),
        ["landing", _, _] => Some(LANDING),
        _ => None,
    }
}

/// The change log's last entry for each option the overlay keeps: when,
/// who, and the command line (a `set`'s reason with it). A line that
/// changed another document, or one a crash tore, names none.
fn last_logged(log: &Path) -> Result<BTreeMap<&'static str, String>, String> {
    let bytes = match std::fs::read(log) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", log.display())),
    };
    let mut last = BTreeMap::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        let Ok(entry) = serde_json::from_str::<Logged>(line) else {
            continue;
        };
        if let Some(name) = logged_option(&entry.change) {
            let when = crate::credit::stamp(entry.at);
            let what = entry.change.join(" ");
            last.insert(name, format!("{when} by {}: {what}", entry.actor));
        }
    }
    Ok(last)
}

impl Config {
    /// PUT checked against the machine and STATE, then put into STATE: the
    /// one place an option the overlay keeps is changed, by `set` or an
    /// older verb. The reason when it's refused, changing nothing.
    pub(crate) fn put(&self, state: &mut Overlay, put: Put) -> Result<(), String> {
        match put {
            Put::Repos(repos) => {
                let paused: Vec<&String> = repos
                    .iter()
                    .filter(|(repo, allowed)| !**allowed && state.repos.get(*repo) != Some(&false))
                    .map(|(repo, _)| repo)
                    .collect();
                for repo in paused {
                    revoke(state, repo);
                }
                state.repos = repos;
            }
            Put::Until(until) => {
                if until.is_some_and(|t| t <= now()) {
                    return Err("pipeline deadline must be in the future".into());
                }
                state.pipeline_until = until;
            }
            Put::Landing(given) => {
                use landing::Owner::Conaryd;
                // A repo given to conaryd stays given, whether or not a
                // later deploy took it off the repos conaryd may have.
                if let Some((repo, _)) = state
                    .landing
                    .iter()
                    .find(|(r, owner)| **owner == Conaryd && given.get(*r) != Some(&Conaryd))
                {
                    return Err(kept_by_conaryd(repo));
                }
                // One newly given goes to conaryd, never the steward, and
                // only where conaryd has a flow configuration for it.
                for (repo, owner) in &given {
                    if state.landing.get(repo) == Some(owner) {
                        continue;
                    }
                    if *owner != Conaryd {
                        return Err(kept_by_conaryd(repo));
                    }
                    if !self.may_have(repo) {
                        return Err(no_flow(repo));
                    }
                }
                state.landing = given;
            }
        }
        Ok(())
    }

    /// `set` or `unset`: the value put into the overlay under the settings
    /// lock, logged with ACTOR, the option, its value and the reason.
    pub(crate) fn change_set(
        &self,
        ask: Ask,
        args: &[String],
        actor: &str,
        receipt: Option<&str>,
    ) -> Result<String, String> {
        let name = ask.setting.name;
        let answer = live::write_audited(
            &self.overlay,
            &self.overlay.with_extension("lock"),
            &self.overlay.with_extension("log"),
            actor,
            receipt,
            args,
            |state: &mut Overlay| {
                let was = held(state, name);
                self.put(state, ask.put)?;
                let mut audit = Map::new();
                audit.insert("option".into(), json!(name));
                audit.insert("value".into(), ask.value);
                audit.insert("why".into(), json!(ask.why));
                Ok(live::Outcome {
                    answer: Some(said(ask.setting, ask.lasts, was, held(state, name))),
                    audit: Some(audit),
                })
            },
        )?;
        Ok(answer.unwrap_or_default())
    }

    /// Why the door would refuse this `set` or `unset` now, read before it
    /// asks under the lock, so a refusal is answered rather than failing
    /// the pass. None when it isn't one, when RECEIPT was answered already
    /// (asking gives that answer again), or when it would be written.
    pub fn set_refusal(&self, receipt: &Path, args: &[String]) -> Result<Option<String>, String> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let Some(ask) = ask(&words) else {
            return Ok(None);
        };
        let mut state = self.read()?;
        let key = receipt.to_string_lossy();
        if state.receipts().contains_key(key.as_ref()) || state.answer(&key)?.is_some() {
            return Ok(None);
        }
        match ask {
            Err(why) => Ok(Some(why)),
            Ok(ask) => Ok(self.put(&mut state, ask.put).err()),
        }
    }

    /// `settings show`'s line for each option the settings config holds:
    /// its value, its layer, and for one the overlay keeps, the change
    /// log's last entry for it. The config carries the flake's values but
    /// not whether the flake set them, so one equal to the schema's default
    /// reads as the default (`proj settings show` has the flake's word).
    pub(crate) fn options(&self) -> Result<String, String> {
        let state = self.read()?;
        let logged = last_logged(&self.overlay.with_extension("log"));
        let flake = |name: &str| match name {
            "settings.allowed" => Some(json!(self.allowed)),
            "landing.conaryd" => Some(json!(self.conaryd)),
            "settings.plugins.fallback" => Some(json!(self.plugin_fallback)),
            _ => None,
        };
        let readings: Vec<(&Setting, Reading)> = SETTINGS
            .iter()
            .filter_map(|s| match s.write {
                Write::Overlay(_) => Some((
                    s,
                    Reading::live(s.name, self.overlay.clone(), held(&state, s.name)),
                )),
                Write::Refused(_) => flake(s.name).map(|value| {
                    let origin = if s.default_value().as_ref() == Some(&value) {
                        Origin::Default
                    } else {
                        Origin::Flake
                    };
                    (s, Reading::new(s.name, value, origin))
                }),
            })
            .collect();
        let width = readings
            .iter()
            .map(|(s, _)| s.name.len())
            .max()
            .unwrap_or(0);
        let mut out = String::from("Options (set NAME VALUE --why TEXT, unset NAME --why TEXT):\n");
        for (s, r) in readings {
            // The live file these come from is the overlay.
            let layer = match r.origin {
                Origin::Live => "overlay",
                origin => origin.name(),
            };
            let last = match (&s.write, &logged) {
                (Write::Refused(_), _) => "deploy to change".to_owned(),
                (Write::Overlay(_), Ok(logged)) => logged
                    .get(s.name)
                    .map_or("no change logged".to_owned(), |e| format!("last: {e}")),
                (Write::Overlay(_), Err(e)) => format!("change log unreadable: {e}"),
            };
            out += &format!("{:width$}  {}  ({layer}; {last})\n", s.name, r.value);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
