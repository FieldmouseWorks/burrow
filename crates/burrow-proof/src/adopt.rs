//! Re-adoption, run-folder metadata, and deduplication of live proof/prepare
//! runs across producer restarts: a surviving worker unit in `runs/` is
//! adopted at startup and joined when the flow re-delivers the matching
//! request, avoiding duplicate runs while preserving the original check run
//! and signed verdict.

use crate::work::{FAILED, Mode, PASSED, SPEC, Spec};
use burrow_producer::records::Record;
use burrow_producer::sign::Proof;
use burrow_producer::units::{Ended, UnitState, Units};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

/// Run folder file recording the `Records` entry id before publication.
pub(crate) const RECORD: &str = "record";

/// Run folder file storing the durable monotonic event timestamp (ns since
/// `UNIX_EPOCH`) for startup reconciliation ordering.
pub(crate) const EVENT: &str = "event";

/// Canonical identity of an in-flight proof or prepare run. Two requests with
/// the same key ask for the exact same check on the exact same commit, tree,
/// and recipe; a re-delivered request joins the live run instead of starting a
/// duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct RunKey {
    pub mode: Mode,
    pub repo: String,
    pub head: String,
    pub tree: String,
    pub check: String,
    pub recipe: String,
}

impl RunKey {
    pub(crate) fn from_spec(spec: &Spec) -> Self {
        Self {
            mode: spec.mode,
            repo: spec.repo.to_ascii_lowercase(),
            head: spec.head.clone(),
            tree: spec.tree.clone(),
            check: spec.check.clone(),
            recipe: serde_json::to_string(&spec.recipe).unwrap_or_default(),
        }
    }
}

/// A live run re-adopted at startup from a surviving worker unit.
pub(crate) struct Adopted {
    pub id: String,
    pub spec: Spec,
    /// The original uncommitted check-run record for `Mode::Proof`; `None` for
    /// `Mode::Prepare`.
    pub record: Option<Record<Proof>>,
}

/// A run folder on disk paired with a live surviving systemd unit during
/// startup reconciliation.
pub(crate) struct Candidate {
    pub id: String,
    pub path: PathBuf,
    pub spec: Spec,
    pub rec_id: Option<String>,
}

/// Result of classifying `runs/` folders against systemd's loaded units.
pub(crate) struct Classified {
    pub candidates: Vec<Candidate>,
    pub stale: Vec<PathBuf>,
    pub keep_records: HashSet<String>,
    pub kept_units: HashSet<String>,
}

pub(crate) fn classify(
    paths: Vec<PathBuf>,
    loaded: &HashSet<String>,
    units: &dyn Units,
) -> Result<Classified, String> {
    let mut candidates = Vec::new();
    let mut stale = Vec::new();
    let mut keep_records = HashSet::new();
    let mut kept_units = HashSet::new();
    for path in paths {
        let raw_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if raw_name.starts_with('.') || !loaded.contains(&raw_name) {
            stale.push(path);
            continue;
        }
        let spec = read_spec_required(&path)?;
        let adoptable_state = matches!(
            units.inspect(&raw_name)?,
            UnitState::Running | UnitState::Finished(Ended::Exited(PASSED | FAILED))
        );
        if !adoptable_state {
            stale.push(path);
            continue;
        }
        match spec.mode {
            Mode::Proof => {
                if let Some(rec_id) = read_record_id(&path)? {
                    keep_records.insert(rec_id.clone());
                    kept_units.insert(raw_name.clone());
                    candidates.push(Candidate {
                        id: raw_name,
                        path,
                        spec,
                        rec_id: Some(rec_id),
                    });
                } else {
                    stale.push(path);
                }
            }
            Mode::Prepare => {
                kept_units.insert(raw_name.clone());
                candidates.push(Candidate {
                    id: raw_name,
                    path,
                    spec,
                    rec_id: None,
                });
            }
        }
    }
    Ok(Classified {
        candidates,
        stale,
        keep_records,
        kept_units,
    })
}

pub(crate) fn try_write_event_stamp(run_dir: &Path, stamp: u128) -> Result<(), String> {
    let path = run_dir.join(EVENT);
    burrow_process::durable::write_private(&path, stamp.to_string().as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn write_event_stamp(run_dir: &Path, stamp: u128) {
    if !run_dir.is_dir() {
        return;
    }
    if let Err(e) = try_write_event_stamp(run_dir, stamp) {
        eprintln!("burrow-proof: failed to persist event time: {e}");
    }
}

pub(crate) fn run_event_time(path: &Path) -> Option<u128> {
    if let Ok(raw) = fs::read_to_string(path.join(EVENT))
        && let Ok(ns) = raw.trim().parse::<u128>()
    {
        return Some(ns);
    }
    for candidate in [path.join(RECORD), path.join(crate::LOG), path.join(SPEC)] {
        if let Ok(t) = fs::metadata(candidate).and_then(|m| m.modified())
            && let Ok(d) = t.duration_since(UNIX_EPOCH)
        {
            return Some(d.as_nanos());
        }
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

pub(crate) fn read_record_id(run_dir: &Path) -> Result<Option<String>, String> {
    let path = run_dir.join(RECORD);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let rec_id = raw.trim();
    if rec_id.is_empty() {
        return Err(format!("{}: empty record id", path.display()));
    }
    Ok(Some(rec_id.to_owned()))
}

pub(crate) fn run_record_published(
    run_dir: &Path,
    is_published: &dyn Fn(&str) -> std::io::Result<bool>,
) -> Result<bool, String> {
    let Some(rec_id) = read_record_id(run_dir)? else {
        return Ok(false);
    };
    is_published(&rec_id).map_err(|e| format!("record {rec_id}: {e}"))
}

pub(crate) fn read_spec_required(run_dir: &Path) -> Result<Spec, String> {
    let path = run_dir.join(SPEC);
    let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice::<Spec>(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Target slot of an adopted run (`(mode, repo, head, check)`): at most one
/// adopted run may occupy a given target so a replay with a changed recipe or
/// tree supersedes and cancels the stale adopted run instead of leaving it
/// orphaned.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TargetKey {
    pub mode: Mode,
    pub repo: String,
    pub head: String,
    pub check: String,
}

impl TargetKey {
    pub(crate) fn from_run_key(key: &RunKey) -> Self {
        Self {
            mode: key.mode,
            repo: key.repo.clone(),
            head: key.head.clone(),
            check: key.check.clone(),
        }
    }
}

/// Result of looking up a re-adopted run for an incoming request.
pub(crate) enum LiveMatch {
    /// Exact match on `(mode, repo, head, tree, check, recipe)`: join the live
    /// worker unit and its original record.
    Join(Adopted),
    /// Conflicting adopted run for the same `(mode, repo, head, check)` with a
    /// different recipe or tree: must be stopped and withdrawn before launching
    /// a new run.
    Conflict(Adopted),
    /// No adopted run exists for this target.
    None,
}

/// Synchronized table of live runs re-adopted at startup, awaiting a
/// re-delivered flow request to join them instead of launching a duplicate.
#[derive(Default)]
pub(crate) struct LiveRuns {
    adopted: Mutex<HashMap<TargetKey, Adopted>>,
}

impl LiveRuns {
    /// Remove any existing adopted run for `spec`'s target `(mode, repo, head,
    /// check)` so the caller can stop and withdraw it before installing a
    /// replacement.
    pub(crate) fn take_existing_for(&self, spec: &Spec) -> Option<Adopted> {
        let key = TargetKey::from_run_key(&RunKey::from_spec(spec));
        let mut map = self.adopted.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&key)
    }

    /// Insert an adopted run into `LiveRuns` (used after any displaced run for
    /// the same target has been stopped and withdrawn, or to restore a run
    /// whose stop/withdraw cleanup failed).
    pub(crate) fn insert(&self, adopted: Adopted) {
        let key = TargetKey::from_run_key(&RunKey::from_spec(&adopted.spec));
        let mut map = self.adopted.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(key, adopted);
    }

    /// Look up and remove any re-adopted run for `(mode, repo, head, check)`.
    /// Returns [`LiveMatch::Join`] when the recipe and tree match `key`
    /// exactly, or [`LiveMatch::Conflict`] when a stale adopted run for the
    /// same target must be stopped and withdrawn first.
    pub(crate) fn take_target(&self, key: &RunKey) -> LiveMatch {
        let target = TargetKey::from_run_key(key);
        let mut map = self.adopted.lock().unwrap_or_else(|e| e.into_inner());
        match map.remove(&target) {
            Some(adopted) if RunKey::from_spec(&adopted.spec) == *key => LiveMatch::Join(adopted),
            Some(stale) => LiveMatch::Conflict(stale),
            None => LiveMatch::None,
        }
    }

    #[cfg(test)]
    pub(crate) fn adopted_len(&self) -> usize {
        self.adopted.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}
