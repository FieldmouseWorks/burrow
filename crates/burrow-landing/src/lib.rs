//! burrow-landing: who lands each repository's PRs, conaryd or nobody,
//! moved as `settings landing OWNER/REPO conaryd` says (Conary#313). The
//! steward is gone (burrow#1310): any repo not given to conaryd is landed
//! by nobody, though Renovate still merges only where conaryd doesn't hold
//! a repo (`burrow-renovate`'s `run.rs`).
//!
//! It alone writes the record (`burrow_settings::landing`), conaryd's events
//! file (whose `repos` are the ones the record gives conaryd and whose
//! automated work is allowed, each with its own `flow_config`), and its own
//! `wake.json` for hold deadlines.
//!
//! Giving a repo to conaryd waits only if a run of Renovate holds
//! `renovateLock`, so Renovate never merges beside conaryd; taking a repo
//! off `burrow.landing.conaryd` removes it from conaryd at once without any
//! steward handover. When a repo held by conaryd is held back by a scoped
//! pipeline hold (`pipelineUntil`), `burrow-landing` books a wake at the
//! hold's deadline in `wake.json` and kicks `burrow-events` so the repo is
//! restored once the hold expires.

use burrow_settings::landing::{Holding, Owner, Record};
use conary_github::events::{FlowConfig, Runtime};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// burrow-settings' tracked file: the overlay, the record's path and
    /// the repos conaryd may have.
    pub settings: PathBuf,
    /// conaryd's files, where it runs for landing.
    pub conaryd: Option<Conaryd>,
    /// renovate-run's run lock, which each run of Renovate holds from
    /// before it reads the record until it has exited; none where Renovate
    /// doesn't run.
    pub renovate_lock: Option<PathBuf>,
    /// burrow-events wake file (`{"": deadline}`), written when a pipeline
    /// hold excludes a repo conaryd holds, and cleared once none does.
    #[serde(default)]
    pub wake: Option<PathBuf>,
    /// Loopback kick URL (`http://127.0.0.1:PORT/kick/landing`) to nudge
    /// burrow-events after updating `wake` from a path-triggered run.
    #[serde(default)]
    pub kick: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Conaryd {
    /// conaryd's events file as burrow renders it, for every repo conaryd
    /// may have, each with its flow configuration: checked against
    /// Conary's types as the machine is built.
    pub events_template: PathBuf,
    /// The events file conaryd reads: the template, narrowed to the repos
    /// it's given and their flow configurations.
    pub events: PathBuf,
    /// Counts the events file's publications, `N SHA256`: the count, and
    /// the hash of the file it counts. Written after each one so
    /// `conary-flow-given` restarts conaryd on every publication.
    pub serial: PathBuf,
    /// There while the events file gives conaryd a repo, and only then,
    /// holding the count of the publication that put it there: conaryd
    /// runs only while it is (`conary-flow`'s condition), so a machine that
    /// gives it nothing never starts it, nor needs what it reads (its
    /// credentials).
    pub given: PathBuf,
}

/// What one run changed, for its log and the tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Moved {
    /// Moves to conaryd that started: repo -> who it goes to.
    pub started: BTreeMap<String, Owner>,
    /// Pending moves cancelled before they completed.
    pub undone: BTreeSet<String>,
    /// Repos whose ownership changed: repo -> their new owner.
    pub moved: BTreeMap<String, Owner>,
    /// Repos waiting on a running Renovate pass to release its lock.
    pub waiting: BTreeSet<String>,
}

/// One run: updates `owners.json`, publishes `conaryd`'s events file, and
/// books a wake in `wake.json` if any held repo is paused by a scoped
/// pipeline hold. Fails, changing nothing, when the settings, the record,
/// or the template can't be read.
pub fn run(cfg: &Config) -> Result<Moved, String> {
    let settings: burrow_settings::Config = read_json(&cfg.settings)?;
    let path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let configured = settings.landing_owners()?;
    let admission = settings.snapshot()?;
    let allowed = |repo: &str| admission.decision(repo).allowed;
    let mut record = Record::read(&path)?;
    let template: Option<Runtime> = cfg
        .conaryd
        .as_ref()
        .map(|c| read_json(&c.events_template))
        .transpose()?;
    let mut moved = Moved::default();
    let now = burrow_settings::now();

    // Step 1: start moves to conaryd, cancel pending ones, and immediately
    // take off repos removed from `burrow.landing.conaryd`.
    let repos: BTreeSet<String> = configured
        .keys()
        .chain(record.repos.keys())
        .cloned()
        .collect();
    for repo in &repos {
        let want = configured.get(repo).copied().unwrap_or_default();
        let h = record.holding(repo);
        let next = match (want, h.owner, h.to) {
            (Owner::Conaryd, Owner::Steward, Some(Owner::Conaryd)) => continue,
            (Owner::Conaryd, Owner::Steward, _) => {
                moved.started.insert(repo.clone(), Owner::Conaryd);
                Holding {
                    to: Some(Owner::Conaryd),
                    generation: h.generation + 1,
                    since: now,
                    ..h
                }
            }
            (Owner::Conaryd, Owner::Conaryd, Some(_)) => {
                moved.undone.insert(repo.clone());
                Holding {
                    to: None,
                    generation: h.generation + 1,
                    since: now,
                    ..h
                }
            }
            (Owner::Steward, Owner::Conaryd, _) => {
                moved.moved.insert(repo.clone(), Owner::Steward);
                Holding {
                    owner: Owner::Steward,
                    to: None,
                    generation: h.generation + 1,
                    since: now,
                }
            }
            (Owner::Steward, Owner::Steward, Some(_)) => {
                moved.undone.insert(repo.clone());
                Holding {
                    to: None,
                    generation: h.generation + 1,
                    since: now,
                    ..h
                }
            }
            _ => continue,
        };
        record.repos.insert(repo.clone(), next);
    }
    publish(&record, &path, cfg, template.as_ref(), &allowed)?;

    // Step 2: complete moves to conaryd once no Renovate run holds its lock.
    let mut completed = false;
    for (repo, h) in record.repos.clone() {
        if h.to != Some(Owner::Conaryd) {
            continue;
        }
        if !renovate_quiet(cfg)? {
            moved.waiting.insert(repo);
            continue;
        }
        record.repos.insert(
            repo.clone(),
            Holding {
                owner: Owner::Conaryd,
                to: None,
                since: burrow_settings::now(),
                ..h
            },
        );
        moved.moved.insert(repo, Owner::Conaryd);
        completed = true;
    }
    if completed {
        publish(&record, &path, cfg, template.as_ref(), &allowed)?;
    }

    // Step 3: book a wake at the earliest scoped pipeline hold deadline
    // holding back any repo conaryd owns, or clear the wake when none does.
    let wake_at = record
        .repos
        .iter()
        .filter(|(_, h)| h.lands(Owner::Conaryd))
        .filter_map(|(repo, _)| admission.decision(repo).retry_at)
        .filter_map(|t| u64::try_from(t).ok())
        .min();
    book_wake(cfg, wake_at)?;

    Ok(moved)
}

fn book_wake(cfg: &Config, at: Option<u64>) -> Result<(), String> {
    let Some(path) = &cfg.wake else {
        return Ok(());
    };
    let body = at.map_or_else(|| "{}\n".to_owned(), |t| format!("{{\"\":{t}}}\n"));
    if std::fs::read(path).ok().as_deref() == Some(body.as_bytes()) {
        return Ok(());
    }
    replace(path, body.as_bytes())?;
    if at.is_some()
        && let Some(url) = &cfg.kick
        && let Err(e) = burrow_events::kick::kick(url, Duration::from_secs(5))
    {
        eprintln!("burrow-landing: couldn't kick {url}: {e}");
    }
    Ok(())
}

/// Whether no run of Renovate is under way: none holds renovate-run's run
/// lock. Its runs take turns on that one lock, each reading the record once
/// it has it, and the Renovate it runs holds it too until it exits; so with
/// the lock free, any run that read the record before this publication has
/// ended, and any later one merges nothing in the repo.
fn renovate_quiet(cfg: &Config) -> Result<bool, String> {
    let Some(path) = &cfg.renovate_lock else {
        return Ok(true);
    };
    let lock = match std::fs::File::open(path) {
        Ok(lock) => lock,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    match lock.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
    }
}

/// A publication as its serial names it, `N` or `N HASH`: its count and
/// the hash of the events file it counts.
#[derive(Debug, PartialEq)]
struct Serial {
    count: u64,
    hash: Option<String>,
}

fn read_serial(path: &Path) -> Result<Option<Serial>, String> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let mut words = s.split_whitespace();
            let count = words
                .next()
                .unwrap_or_default()
                .parse()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let hash = words.next().map(str::to_owned);
            Ok(Some(Serial { count, hash }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn hash_of(path: &Path) -> Result<String, String> {
    use sha2::Digest;
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(sha2::Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The record, then conaryd's events file from it: the repos the record
/// gives conaryd whose automated work is allowed, and no other. Written only
/// when it changes, since a change restarts conaryd.
fn publish(
    record: &Record,
    path: &Path,
    cfg: &Config,
    template: Option<&Runtime>,
    allowed: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    if Record::read(path).ok().as_ref() != Some(record) {
        record.write(path)?;
    }
    let (Some(c), Some(template)) = (&cfg.conaryd, template) else {
        return Ok(());
    };
    let events = &c.events;
    let mut runtime = template.clone();
    runtime.repos = record
        .repos
        .iter()
        .filter(|(repo, h)| h.lands(Owner::Conaryd) && allowed(repo))
        .map(|(repo, _)| {
            repo.parse()
                .map_err(|e| format!("{repo}: not a repository: {e}"))
        })
        .collect::<Result<_, String>>()?;
    if let FlowConfig::Each(_) = &template.flow_config {
        let mut files = BTreeMap::new();
        runtime
            .repos
            .retain(|repo| match template.flow_config.of(repo) {
                Ok(file) => {
                    files.insert(repo.to_string(), file.to_path_buf());
                    true
                }
                Err(e) => {
                    eprintln!("{repo}: not given to conaryd: {e}");
                    false
                }
            });
        runtime.flow_config = FlowConfig::Each(files);
    }
    let given = !runtime.repos.is_empty();
    let mut body = serde_json::to_vec_pretty(&runtime).map_err(|e| e.to_string())?;
    body.push(b'\n');
    if std::fs::read(events).ok().as_deref() != Some(&body[..]) {
        replace(events, &body)?;
    }
    let hash = hash_of(events)?;
    let last = read_serial(&c.serial)?;
    let count = last.as_ref().map_or(0, |l| l.count);
    let counted = last.is_some_and(|l| l.hash.as_deref() == Some(&hash));
    if counted && read_marker(&c.given)? == given.then_some(Some(count)) {
        return Ok(());
    }
    let next = count + 1;
    mark(&c.given, given.then_some(next))?;
    replace(&c.serial, format!("{next} {hash}\n").as_bytes())
}

/// Whether conaryd's marker is there, and the count it holds if it holds
/// one: a marker without one (put there by hand) is there all the same.
fn read_marker(path: &Path) -> Result<Option<Option<u64>>, String> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s.trim().parse().ok())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Puts the marker there, holding `count`, or takes it away.
fn mark(path: &Path, count: Option<u64>) -> Result<(), String> {
    match count {
        Some(n) => replace(path, format!("{n}\n").as_bytes()),
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("{}: {e}", path.display()))
            }
            _ => Ok(()),
        },
    }
}

fn replace(path: &Path, body: &[u8]) -> Result<(), String> {
    let pending = path.with_extension("pending");
    std::fs::write(&pending, body)
        .and_then(|()| std::fs::File::open(&pending)?.sync_all())
        .and_then(|()| std::fs::rename(&pending, path))
        .and_then(|()| {
            if let Some(parent) = path.parent() {
                std::fs::File::open(parent)?.sync_all()?;
            }
            Ok(())
        })
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Everything a run reads that something else writes, as it is now: two
/// that are the same mean nothing changed in between. Renovate's run lock
/// counts by whether it's free: its last close, which frees it, may come
/// while a run is under way and start none of its own.
pub fn inputs(cfg: &Config) -> Result<Vec<Option<Vec<u8>>>, String> {
    let settings: burrow_settings::Config = read_json(&cfg.settings)?;
    let overlay = match std::fs::read(&settings.overlay) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", settings.overlay.display())),
    };
    Ok(vec![overlay, Some(vec![u8::from(renovate_quiet(cfg)?)])])
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests;
