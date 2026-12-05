//! Queue state, persisted ask recovery, and filesystem helpers for
//! `burrow-reviewer`.

use crate::reviewer::config::pr_key;
use crate::reviewer::socket::AskRequest;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

/// A validated review ask persisted under `state/queue/<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueuedAsk {
    pub(crate) id: String,
    pub(crate) repo: String,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) round: u64,
    #[serde(default)]
    pub(crate) since: Option<String>,
    pub(crate) priority: u8,
    pub(crate) enqueued_ns: u64,
}

impl QueuedAsk {
    /// Return whether this queued ask matches an incoming `AskRequest`.
    pub(crate) fn matches(&self, req: &AskRequest) -> bool {
        self.repo.eq_ignore_ascii_case(&req.repo)
            && self.pr == req.pr
            && self.head == req.head
            && self.round == req.round
            && self.since == req.since
    }
}

/// Metadata and cancellation handle for an in-flight worker look.
pub(crate) struct RunningLook {
    pub(crate) ask_id: String,
    pub(crate) head: String,
    pub(crate) round: u64,
    pub(crate) since: Option<String>,
    pub(crate) cancel: Arc<AtomicBool>,
}

/// Shared in-memory queue of pending asks and currently running looks.
#[derive(Default)]
pub(crate) struct QueueState {
    pub(crate) pending: Vec<QueuedAsk>,
    pub(crate) running: BTreeMap<String, RunningLook>,
}

impl QueueState {
    /// Pop the highest-priority admitted ask whose PR has no running look and
    /// register it as running.
    pub(crate) fn take_next(
        &mut self,
        admit: impl Fn(&str) -> bool,
    ) -> Option<(QueuedAsk, Arc<AtomicBool>)> {
        let idx = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, q)| !self.running.contains_key(&pr_key(&q.repo, q.pr)) && admit(&q.repo))
            .min_by_key(|(_, q)| (q.priority, q.enqueued_ns))
            .map(|(i, _)| i)?;
        let ask = self.pending.swap_remove(idx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.insert(
            pr_key(&ask.repo, ask.pr),
            RunningLook {
                ask_id: ask.id.clone(),
                head: ask.head.clone(),
                round: ask.round,
                since: ask.since.clone(),
                cancel: cancel.clone(),
            },
        );
        Some((ask, cancel))
    }
}

/// Return sorted `.json` paths currently stored under `state/posting`.
pub(crate) fn posting_files(state: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = state.join("posting");
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    Ok(files)
}

/// Load persisted asks from `state/queue/*.json`, keeping only the newest ask
/// per PR and removing corrupt or superseded queue files.
pub(crate) fn load_persisted_asks(state: &Path) -> Result<Vec<QueuedAsk>, String> {
    let dir = state.join("queue");
    let mut by_pr: BTreeMap<String, (QueuedAsk, PathBuf)> = BTreeMap::new();
    for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(ask) = serde_json::from_slice::<QueuedAsk>(&bytes) else {
            let _ = fs::remove_file(&path);
            continue;
        };
        let key = pr_key(&ask.repo, ask.pr);
        if let Some((prev, prev_path)) = by_pr.get(&key) {
            if (ask.enqueued_ns, &ask.id) > (prev.enqueued_ns, &prev.id) {
                let _ = fs::remove_file(prev_path);
                by_pr.insert(key, (ask, path));
            } else {
                let _ = fs::remove_file(&path);
            }
        } else {
            by_pr.insert(key, (ask, path));
        }
    }
    Ok(by_pr.into_values().map(|(q, _)| q).collect())
}

/// Write `bytes` to `path` and set exact Unix permission bits `mode`.
pub(crate) fn write_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    fs::write(path, bytes)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(mode)))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Current UNIX timestamp in nanoseconds (saturated to `u64::MAX`).
pub(crate) fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

/// Current UNIX timestamp in seconds (saturated to `i64::MAX`).
pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}

/// Guard that recursively deletes its directory path on drop if still armed.
pub(crate) struct RemoveDirOnDrop(pub(crate) Option<PathBuf>);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}
