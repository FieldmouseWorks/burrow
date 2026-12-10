//! Owner notices projected from external sources (such as `conary-flow`'s
//! one-way-door requests and flow owner notices): deduplicated durably in
//! `state.json`, published via `notify ensure` only when new or changed,
//! closed via `notify close` once cleared, and written to
//! `owner-notices.json` as sorted `[why, line, desc]` digest entries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::RENOTIFY;
use crate::config::Config;
use crate::state::State;
use crate::words::clock;
use crate::world::World;

/// One owner notice as a source's projection file carries it.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct NoticeItem {
    /// Stable deduplication key within the source (e.g., FP10 subject key for
    /// a one-way-door request, or `(kind, repo, pr)` for a flow notice).
    pub key: String,
    pub repo: String,
    pub pr: u64,
    /// Short kind word (`r2`, `outside`, `judge`, `label`, `no_reviewer`, `open_over_day`).
    pub kind: String,
    /// When the owner was first asked, in Unix seconds.
    pub since: f64,
    /// Short subject label (`PR #42 in sam/r`).
    pub what: String,
    /// Link to the PR or item, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// One-line reason the owner is asked.
    pub why: String,
    /// Optional extra detail (such as a judge's reason).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Optional approval marker for doors that take one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    /// Optional FP10 subject key for structured consumers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<Subject>,
}

/// FP10 subject key for a one-way-door owner request.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct Subject {
    pub door: String,
    pub repo: String,
    pub pr: u64,
    pub scope: String,
}

/// Persisted state of one tracked owner notice in `state.json`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Tracked {
    pub source: String,
    pub key: String,
    pub item: NoticeItem,
    /// Digest of the last rendered `(title, body)` sent to `notify`.
    pub fingerprint: String,
    /// When `notify ensure` was last called for this notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<f64>,
    /// Whether `notify pending` confirmed the notice is recorded locally.
    #[serde(default)]
    pub confirmed: bool,
    /// Digest entry `[why, line, desc]` for `owner-notices.json`.
    pub entry: [String; 3],
}

/// Outcome of reading one owner-notice projection file.
enum ReadFile {
    /// File not created yet: no notices from this source.
    Missing,
    /// Parsed cleanly.
    Ok(BTreeMap<String, NoticeItem>),
    /// File exists but could not be read or parsed: fail closed by preserving
    /// previously tracked notices for this source rather than closing them.
    Unreadable(String),
}

fn read_file(path: &Path) -> ReadFile {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ReadFile::Missing,
        Err(e) => return ReadFile::Unreadable(format!("{}: {e}", path.display())),
    };
    let got: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return ReadFile::Unreadable(format!("{}: {e}", path.display())),
    };
    let Some(notices) = got.get("notices").and_then(serde_json::Value::as_object) else {
        return ReadFile::Unreadable(format!("{}: missing notices object", path.display()));
    };
    let mut out = BTreeMap::new();
    for (k, v) in notices {
        if k.is_empty() {
            return ReadFile::Unreadable(format!("{}: empty notice key", path.display()));
        }
        let mut item = match serde_json::from_value::<NoticeItem>(v.clone()) {
            Ok(item) => item,
            Err(e) => {
                return ReadFile::Unreadable(format!("{}: notice {k:?}: {e}", path.display()));
            }
        };
        if item.key.is_empty() {
            item.key = k.clone();
        }
        out.insert(k.clone(), item);
    }
    ReadFile::Ok(out)
}

/// Stable `notify` key for one owner notice: safe filename, deterministic
/// across passes and restarts.
pub fn notify_key(source: &str, key: &str) -> String {
    let id = format!("{source}\t{key}");
    let hex: String = Sha256::digest(id.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("owner-{}", &hex[..12])
}

fn fingerprint(title: &str, body: &str) -> String {
    Sha256::digest(format!("{title}\0{body}").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn digest_entry(item: &NoticeItem) -> [String; 3] {
    let linked = match &item.link {
        Some(link) => format!("[{}]({link})", item.what),
        None => item.what.clone(),
    };
    let desc = match item.detail.as_deref().filter(|d| !d.is_empty()) {
        Some(detail) => format!("{detail}; since {}", clock(item.since)),
        None => format!("since {}", clock(item.since)),
    };
    [item.why.clone(), linked, desc]
}

fn render(cfg: &Config, item: &NoticeItem) -> (String, String) {
    let title: String = format!("Needs {}: {} ({})", cfg.owner, item.what, item.kind)
        .chars()
        .take(200)
        .collect();
    let head = match &item.link {
        Some(link) => format!("{} ({link})", item.what),
        None => item.what.clone(),
    };
    let mut body = format!(
        "{head} needs {}'s attention: {} (since {}).",
        cfg.owner,
        item.why,
        clock(item.since)
    );
    if let Some(detail) = item.detail.as_deref().filter(|d| !d.is_empty()) {
        body.push_str(&format!("\n\nDetail: {detail}"));
    }
    if let Some(marker) = item.marker.as_deref().filter(|m| !m.is_empty()) {
        body.push_str(&format!(
            "\n\nTo approve this revision, include this marker in your review:\n```\n{marker}\n```"
        ));
    }
    body.push_str(&format!(
        "\n\n`burrow-watchdog status` on {} shows current waits and owner notices.",
        cfg.host
    ));
    (title, body)
}

enum RepoAdmission {
    Allowed,
    Paused,
    Unreadable(String),
}

fn repo_admission(cfg: &Config, repo: &str) -> RepoAdmission {
    let Some(settings) = &cfg.settings else {
        return RepoAdmission::Allowed;
    };
    match settings.allows(repo) {
        Ok(true) => RepoAdmission::Allowed,
        Ok(false) => RepoAdmission::Paused,
        Err(e) => RepoAdmission::Unreadable(e),
    }
}

/// Reconcile active owner notices from `cfg.owner_notices` against durable
/// state, publishing new or changed notices once via `notify ensure`, closing
/// cleared ones via `notify close` until confirmed, and returning the sorted
/// deduplicated digest entries plus any retry wake deadlines.
pub fn sync(
    cfg: &Config,
    world: &dyn World,
    state: &mut State,
    now: f64,
) -> (Vec<[String; 3]>, Vec<f64>) {
    let (active, preserve) = collect_active(cfg);
    let mut wakes = reconcile_cleared(cfg, world, state, &active, &preserve, now);
    for (id, (source, item)) in active {
        if let Some(wake) = publish_one(cfg, world, state, id, source, item, now) {
            wakes.push(wake);
        }
    }
    let mut digest: Vec<[String; 3]> = state
        .owner_notices
        .values()
        .map(|tr| tr.entry.clone())
        .collect();
    digest.sort();
    digest.dedup();
    (digest, wakes)
}

fn collect_active(cfg: &Config) -> (BTreeMap<String, (String, NoticeItem)>, BTreeSet<String>) {
    let mut active = BTreeMap::new();
    let mut preserve = BTreeSet::new();
    for (source, path) in &cfg.owner_notices {
        match read_file(path) {
            ReadFile::Missing => {
                // Non-authoritative for clearing: cold start has no tracked
                // notices, while a temporary absence after tracking preserves
                // open alerts until a valid file explicitly reports them gone.
                preserve.insert(source.clone());
            }
            ReadFile::Unreadable(e) => {
                crate::say!("owner notices unread, keeping existing state: {e}");
                preserve.insert(source.clone());
            }
            ReadFile::Ok(items) => {
                for (key, item) in items {
                    match repo_admission(cfg, &item.repo) {
                        RepoAdmission::Allowed => {
                            let id = format!("{source}\t{key}");
                            active.insert(id, (source.clone(), item));
                        }
                        RepoAdmission::Paused => {}
                        RepoAdmission::Unreadable(e) => {
                            crate::say!(
                                "owner notices: settings unread for {}, keeping existing state: {e}",
                                item.repo
                            );
                            preserve.insert(source.clone());
                        }
                    }
                }
            }
        }
    }
    (active, preserve)
}

fn reconcile_cleared(
    cfg: &Config,
    world: &dyn World,
    state: &mut State,
    active: &BTreeMap<String, (String, NoticeItem)>,
    preserve: &BTreeSet<String>,
    now: f64,
) -> Vec<f64> {
    let gone: Vec<String> = state
        .owner_notices
        .iter()
        .filter(|(id, tr)| !preserve.contains(&tr.source) && !active.contains_key(*id))
        .map(|(id, _)| id.clone())
        .collect();
    for id in gone {
        let tr = state.owner_notices.remove(&id).expect("tracked notice");
        crate::say!("owner notice cleared: {} ({})", tr.item.what, tr.item.kind);
        if tr.told.is_some() {
            state.closing_owner_notices.insert(id, tr);
        }
    }
    let back: Vec<String> = state
        .closing_owner_notices
        .keys()
        .filter(|id| active.contains_key(*id))
        .cloned()
        .collect();
    for id in back {
        let mut tr = state
            .closing_owner_notices
            .remove(&id)
            .expect("closing notice");
        // When a notifier is active, a prior close attempt may have partially
        // completed before the notice reappeared: clear `told` so `publish_one`
        // immediately re-confirms via `notify ensure`. When notifications are
        // disabled, preserve `told` so a subsequent clear still retains the
        // pending close until a notifier is re-enabled.
        if !cfg.notify.is_empty() {
            tr.told = None;
        }
        tr.confirmed = false;
        state.owner_notices.insert(id, tr);
    }
    let mut wakes = Vec::new();
    if !cfg.notify.is_empty() {
        state.closing_owner_notices.retain(|_, tr| {
            let nkey = notify_key(&tr.source, &tr.key);
            world.notify(&["close", &nkey, "Cleared."]);
            let still_open = world.notify(&["pending", &nkey]) != Some(1);
            if still_open {
                wakes.push(now + RENOTIFY);
            }
            still_open
        });
    }
    wakes
}

fn publish_one(
    cfg: &Config,
    world: &dyn World,
    state: &mut State,
    id: String,
    source: String,
    item: NoticeItem,
    now: f64,
) -> Option<f64> {
    let (title, body) = render(cfg, &item);
    let fp = fingerprint(&title, &body);
    let entry = digest_entry(&item);
    let nkey = notify_key(&source, &item.key);
    let existing = state.owner_notices.get(&id);
    if existing.is_some_and(|tr| {
        tr.fingerprint == fp && (cfg.notify.is_empty() || (tr.confirmed && tr.told.is_some()))
    }) {
        if let Some(tr) = state.owner_notices.get_mut(&id) {
            tr.item = item;
            tr.entry = entry;
        }
        return None;
    }
    let retry_due = existing
        .and_then(|tr| tr.told)
        .is_none_or(|told| now >= told + RENOTIFY)
        || existing.is_none_or(|tr| tr.fingerprint != fp);
    let (mut told, mut confirmed) = existing
        .map(|tr| (tr.told, tr.confirmed))
        .unwrap_or((None, false));
    let mut wake = None;
    if cfg.notify.is_empty() {
        // Keep unconfirmed while notifications are disabled so enabling a
        // notifier in a later deployment delivers the active notice once.
        confirmed = false;
    } else if retry_due {
        crate::say!("owner notice ({}): {}", item.kind, item.what);
        // --handled: the watchdog closes it when it clears, so the inbox
        // never sorts it into a job of its own.
        let sent = world.notify(&["ensure", "--handled", &nkey, &title, &body]);
        told = Some(now);
        confirmed = sent == Some(0) && world.notify(&["pending", &nkey]) == Some(0);
        if !confirmed {
            wake = Some(now + RENOTIFY);
        }
    } else if let Some(last) = told {
        wake = Some(last + RENOTIFY);
    }
    state.owner_notices.insert(
        id,
        Tracked {
            source,
            key: item.key.clone(),
            item,
            fingerprint: fp,
            told,
            confirmed,
            entry,
        },
    );
    wake
}

/// Status lines describing active owner notices, without modifying state.
pub fn status_lines(state: &State) -> Vec<String> {
    let mut out = Vec::new();
    for tr in state.owner_notices.values() {
        let state_word = if tr.confirmed && tr.told.is_some() {
            "notified"
        } else if tr.told.is_some() {
            "pending delivery"
        } else {
            "recorded"
        };
        out.push(format!(
            "owner notice ({}, {state_word}): {}: {}",
            tr.item.kind, tr.item.what, tr.item.why
        ));
    }
    for tr in state.closing_owner_notices.values() {
        out.push(format!(
            "owner notice cleared, closing: {} ({})",
            tr.item.what, tr.item.kind
        ));
    }
    out
}
