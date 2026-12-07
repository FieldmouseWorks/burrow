//! burrow-landing: who lands each repository's PRs, conaryd or nobody,
//! moved as `settings landing OWNER/REPO conaryd` says (Conary#313). The
//! steward is gone (burrow#1310): any repo not given to conaryd is landed
//! by nobody, though Renovate still merges only where conaryd doesn't hold
//! a repo (`burrow-deps`'s `renovate/run.rs`).
//!
//! It alone writes the record (`burrow_settings::landing`), conaryd's events
//! file (whose `repos` are the ones the record gives conaryd and whose
//! automated work is allowed, each with its own `flow_config`), and its own
//! `wake.json` for hold deadlines. A repo changes hands in two steps so
//! Renovate never merges alongside active Conary work:
//!
//! 1. The move starts: the record names who it goes to (`to`). Neither
//!    owner may land there while it drains, and `conaryd` is taken off
//!    its events file immediately when letting go.
//! 2. Once the letting-go side is quiet, the record completes the move:
//!    for `Owner::Steward`, once no run of Renovate holds `renovateLock`;
//!    for `Owner::Conaryd`, once `conaryd` has started again on the updated
//!    events publication (`started == serial`), no pass holds the repo's
//!    flow lock, and every worker under `data` has exited.
//!
//! When a repo held by conaryd is held back by a scoped pipeline hold
//! (`pipelineUntil`), `burrow-landing` books a wake at the hold's deadline
//! in `wake.json` and kicks `burrow-events` so the repo is restored once
//! the hold expires.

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
    /// The flow's data directory: its repositories' locks and workers.
    pub data: PathBuf,
    /// conaryd's files, where it runs for landing. Without them a repo the
    /// record still gives conaryd (its last one taken off at a deploy) is
    /// handed back once the workers it left have exited.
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
    /// the hash of the file it counts. Written after each one, so the
    /// number conaryd started on names one publication, never two that
    /// happen to hold the same repos; and a file replaced without its
    /// count (a run cut short between the two) is seen, and counted.
    pub serial: PathBuf,
    /// The serial conaryd last started on, written once it has
    /// (autoland/landing.nix's conary-flow-given).
    pub started: PathBuf,
    /// There while the events file gives conaryd a repo, and only then,
    /// holding the count of the publication that put it there: conaryd
    /// runs only while it is (conary-flow's condition), so a machine that
    /// gives it nothing never starts it, nor needs what it reads (its
    /// credentials).
    pub given: PathBuf,
}

/// How long a run waits for conaryd to let go of a repo: its pass to end
/// and each of its workers to exit. A worker's own deadline is the job or
/// proof timeout, so the unit's timeout bounds this, not the code.
pub struct Patience {
    pub lock: Duration,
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

/// One run: every repo whose configured owner differs from the record's
/// starts or ends its handover, every handover whose letting-go side is
/// quiet completes, and `wake.json` is updated for any scoped pipeline hold.
/// Fails, changing nothing, when the settings, the record, or the template
/// can't be read.
pub fn run(cfg: &Config, patience: &Patience) -> Result<Moved, String> {
    run_with_publish_hook(cfg, patience, &mut |_| {})
}

fn run_with_publish_hook(
    cfg: &Config,
    patience: &Patience,
    on_publish: &mut dyn FnMut(&Path),
) -> Result<Moved, String> {
    let settings: burrow_settings::Config = read_json(&cfg.settings)?;
    let path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let configured = settings.landing_owners()?;
    let admission = settings.snapshot()?;
    // The repo's own setting: the level gates conaryd by its layer and its
    // machine pause, never by taking repos off its events file.
    let allowed = |repo: &str| admission.repo_allowed(repo);
    let mut record = Record::read(&path)?;
    let template: Option<Runtime> = cfg
        .conaryd
        .as_ref()
        .map(|c| read_json(&c.events_template))
        .transpose()?;
    let mut moved = Moved::default();
    let now = burrow_settings::now();

    // Step 1: start or undo each handover the setting asks for.
    let repos: BTreeSet<String> = configured
        .keys()
        .chain(record.repos.keys())
        .cloned()
        .collect();
    for repo in &repos {
        let want = configured.get(repo).copied().unwrap_or_default();
        let h = record.holding(repo);
        let next = match h.to {
            None if h.owner != want => {
                moved.started.insert(repo.clone(), want);
                Holding {
                    to: Some(want),
                    generation: h.generation + 1,
                    since: now,
                    ..h
                }
            }
            Some(_) if h.owner == want => {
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
    // Published before anything waits on it: from here Renovate merges
    // nothing in a repo entering or leaving conaryd, and conaryd is no
    // longer given a repo it is letting go of.
    publish(&record, &path, cfg, template.as_ref(), &allowed, on_publish)?;

    // Step 2: each handover whose letting-go side is quiet completes.
    for (repo, h) in record.repos.clone() {
        let Some(to) = h.to else { continue };
        let quiet = match h.owner {
            Owner::Steward => renovate_quiet(cfg)?,
            Owner::Conaryd => restarted(cfg)? && conaryd_quiet(&cfg.data, &repo, patience)?,
        };
        if !quiet {
            moved.waiting.insert(repo);
            continue;
        }
        record.repos.insert(
            repo.clone(),
            Holding {
                owner: to,
                to: None,
                since: burrow_settings::now(),
                ..h
            },
        );
        moved.moved.insert(repo, to);
    }
    if !moved.moved.is_empty() {
        publish(&record, &path, cfg, template.as_ref(), &allowed, on_publish)?;
    }

    // Step 3: book a wake at the earliest scoped pipeline hold deadline
    // holding back any repo conaryd owns, or clear the wake when none does.
    let wake_at = record
        .repos
        .iter()
        .filter(|(_, h)| h.lands(Owner::Conaryd))
        .filter_map(|(repo, _)| admission.repo_retry_at(repo))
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

/// Whether conaryd has started since the events file's last publication,
/// which no longer lists a repo it's letting go of. With no conaryd
/// running for landing, there's none to start.
fn restarted(cfg: &Config) -> Result<bool, String> {
    let Some(c) = &cfg.conaryd else {
        return Ok(true);
    };
    // A publication whose count wasn't written yet is none conaryd can
    // have started on.
    let Some(serial) = read_serial(&c.serial)? else {
        return Ok(false);
    };
    let started = read_serial(&c.started)?.map(|s| s.count);
    Ok(serial.hash.as_deref() == Some(&hash_of(&c.events)?) && started == Some(serial.count))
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

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn hash_of(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(sha256_hex(&bytes))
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
    on_publish: &mut dyn FnMut(&Path),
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
    let hash = sha256_hex(&body);
    let events_differ = std::fs::read(events).ok().as_deref() != Some(&body[..]);
    let last = read_serial(&c.serial)?;
    let count = last.as_ref().map_or(0, |l| l.count);
    let counted = !events_differ && last.is_some_and(|l| l.hash.as_deref() == Some(&hash));
    if counted && read_marker(&c.given)? == given.then_some(Some(count)) {
        return Ok(());
    }
    let next = count + 1;
    // Order conaryd-given asymmetrically around conary-flow's ConditionPathExists:
    // - On grant (given == true): publish conaryd-events.json before exposing
    //   conaryd-given so conary-flow never starts on stale events.
    // - On take-away (given == false): remove conaryd-given before clearing
    //   conaryd-events.json so conary-flow cannot start on an empty events file.
    // Always write conaryd-events.serial last to trigger conary-flow-given.
    if given {
        if events_differ {
            replace(events, &body)?;
            on_publish(events);
        }
        mark(&c.given, Some(next))?;
        on_publish(&c.given);
    } else {
        mark(&c.given, None)?;
        on_publish(&c.given);
        if events_differ {
            replace(events, &body)?;
            on_publish(events);
        }
    }
    replace(&c.serial, format!("{next} {hash}\n").as_bytes())?;
    on_publish(&c.serial);
    Ok(())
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
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    std::fs::File::open(parent)
                        .and_then(|d| d.sync_all())
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {e}", path.display())),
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

/// Whether conaryd has let go of `repo`, which it's no longer given: no
/// pass of it holds the flow's repository lock, and every worker it
/// launched there has exited. Waits for both: a pass for at most
/// `patience.lock`, a worker until it exits.
fn conaryd_quiet(data: &Path, repo: &str, patience: &Patience) -> Result<bool, String> {
    let name: conary_core::op::Repo = repo
        .parse()
        .map_err(|e| format!("{repo}: not a repository: {e}"))?;
    // A repo conaryd never passed has no state to wait on, and opening it
    // would make its directory.
    if !data.join("flow").is_dir() {
        return Ok(true);
    }
    let started = std::time::Instant::now();
    let dir = loop {
        match conary_github::flow::Data::open(data, &name) {
            // Held now, no pass of it can be running; dropped at once, so
            // nothing of conaryd's waits on this run.
            Ok(held) => {
                break held
                    .path(0)
                    .parent()
                    .map(Path::to_path_buf)
                    .ok_or("the flow's directory has no parent")?;
            }
            Err(e) if started.elapsed() >= patience.lock => {
                return Err(format!(
                    "{repo}: conaryd's pass of it didn't end within {}s: {e}",
                    patience.lock.as_secs()
                ));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    let outstanding = conary_github::flow::jobs::outstanding(&dir).map_err(|e| e.to_string())?;
    let (ended, gone) = std::sync::mpsc::channel();
    for job in &outstanding {
        let ended = ended.clone();
        conary_github::flow::jobs::watch(
            job,
            std::sync::Arc::new(move || {
                let _ = ended.send(());
            }),
        )
        .map_err(|e| format!("{}: {e}", job.display()))?;
    }
    for _ in &outstanding {
        gone.recv().map_err(|e| e.to_string())?;
    }
    Ok(true)
}

/// Everything a run reads that something else writes, as it is now: two
/// that are the same mean nothing changed in between. Renovate's run lock
/// counts by whether it's free: its last close, which frees it, may come
/// while a run is under way and start none of its own.
pub fn inputs(cfg: &Config) -> Result<Vec<Option<Vec<u8>>>, String> {
    let settings: burrow_settings::Config = read_json(&cfg.settings)?;
    let mut inputs = [settings.overlay.as_path()]
        .into_iter()
        .chain(cfg.conaryd.as_ref().map(|c| c.started.as_path()))
        .map(|p| match std::fs::read(p) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", p.display())),
        })
        .collect::<Result<Vec<_>, String>>()?;
    inputs.push(Some(vec![u8::from(renovate_quiet(cfg)?)]));
    Ok(inputs)
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

pub mod kick;
pub mod watch;
mod watch_io;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod watch_tests;
