//! `burrow-eval-reserve status`: what the coordinator holds right now, its
//! live leases, the machine's memory as it reads it, and what it has
//! learned, for an operator (or a timed-out run) to see who holds what.

use std::{fmt::Write as _, path::Path};

use serde::{Deserialize, Serialize};

use super::{
    LOCK_TIMEOUT, Viewer,
    admit::gib,
    daemon::{DaemonState, PeerCred, Request, Response},
    other_unspent,
    peaks::is_tree_key,
    server::send_request,
    watch_floor,
};

/// One live lease. `id`, `key` and `owner_pid` are `None` on another
/// user's lease, unless the caller is root or the coordinator's own user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseStatus {
    pub id: Option<String>,
    pub key: Option<String>,
    pub owner_pid: Option<u32>,
    #[serde(rename = "owner_uid")]
    pub owner: Option<u32>,
    /// Bytes reserved: the learned peak (or reserve floor) it was admitted
    /// at, raised to what it has used since.
    pub expected: i128,
    /// Bytes it used when it last said.
    pub actual: i128,
    pub observed_peak: i128,
    /// When it was admitted or last said what it used (ms since the epoch).
    pub created_ms: u64,
    pub age_ms: u64,
}

/// One learned key's peak.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeakStatus {
    pub key: String,
    /// The most of its recent samples, what a new run of it reserves.
    pub max: i128,
    pub samples: usize,
    pub updated_ms: u64,
}

/// What the coordinator has learned: how many keys, how many of them a
/// work tree's own (`tree:`), and each one, which only root and the
/// coordinator's own user see (`entries` is `None` to anyone else).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeaksStatus {
    pub total: usize,
    pub tree: usize,
    pub entries: Option<Vec<PeakStatus>>,
}

/// The coordinator's answer to `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalStatus {
    pub leases: Vec<LeaseStatus>,
    /// Bytes the live leases reserve and haven't used yet.
    pub unspent_bytes: i128,
    /// The machine's `MemAvailable`, `MemTotal`, and the headroom the
    /// coordinator keeps free on a shared host, or why it couldn't read them.
    pub room_bytes: Option<i128>,
    pub capacity_bytes: Option<i128>,
    pub headroom_bytes: Option<i128>,
    pub memory_error: Option<String>,
    pub peaks: PeaksStatus,
}

impl DaemonState {
    /// `status` for `peer`, after [`DaemonState::handle`] pruned dead leases.
    pub(super) fn status(&self, peer: PeerCred, now: u64) -> Response {
        let viewer = self.viewer(peer);
        let leases = self
            .leases
            .leases
            .iter()
            .map(|l| {
                let seen = viewer.sees(l);
                LeaseStatus {
                    id: seen.then(|| l.id.clone()),
                    key: seen.then(|| l.key.clone()),
                    owner_pid: seen.then_some(l.owner_pid),
                    owner: l.owner_uid,
                    expected: l.expected,
                    actual: l.actual,
                    observed_peak: l.observed_peak,
                    created_ms: l.created_ms,
                    age_ms: now.saturating_sub(l.created_ms),
                }
            })
            .collect();
        let (room_bytes, capacity_bytes, headroom_bytes, memory_error) = match self.host_memory() {
            Ok((room, cap)) => (Some(room), cap, Some(watch_floor(cap, true)), None),
            Err(why) => (None, None, None, Some(why)),
        };
        let entries = (viewer == Viewer::All).then(|| {
            self.peaks
                .peaks
                .iter()
                .map(|(key, e)| PeakStatus {
                    key: key.clone(),
                    max: e.max,
                    samples: e.recent.len(),
                    updated_ms: e.updated_ms,
                })
                .collect()
        });
        Response::Status(Box::new(EvalStatus {
            leases,
            unspent_bytes: other_unspent(&self.leases),
            room_bytes,
            capacity_bytes,
            headroom_bytes,
            memory_error,
            peaks: PeaksStatus {
                total: self.peaks.peaks.len(),
                tree: self.peaks.peaks.keys().filter(|k| is_tree_key(k)).count(),
                entries,
            },
        }))
    }
}

/// Asks the coordinator at `socket_path` for its [`EvalStatus`], failing on
/// any socket, permission, timeout or protocol error (a coordinator older
/// than `status` answers that the request is malformed).
pub fn socket_status(socket_path: &Path) -> Result<EvalStatus, String> {
    match send_request(socket_path, &Request::Status, LOCK_TIMEOUT) {
        Ok(Response::Status(status)) => Ok(*status),
        Ok(Response::Error { message, .. }) => Err(message),
        Ok(other) => Err(format!(
            "unexpected coordinator response to status: {other:?}"
        )),
        Err(e) => Err(format!("{}: {e}", socket_path.display())),
    }
}

fn age(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// `status` for a person: the memory line, each lease, and each learned
/// peak (persistent keys first), as `burrow-eval-reserve status` prints it.
pub fn render_status(status: &EvalStatus, now_ms: u64) -> String {
    let mut out = String::new();
    let n = status.leases.len();
    let _ = writeln!(
        out,
        "{n} active lease{}, {} reserved and not yet used",
        if n == 1 { "" } else { "s" },
        gib(status.unspent_bytes)
    );
    match (
        status.room_bytes,
        status.capacity_bytes,
        status.headroom_bytes,
    ) {
        (Some(room), cap, Some(headroom)) => {
            let _ = write!(out, "memory: {} available", gib(room));
            if let Some(cap) = cap {
                let _ = write!(out, " of {}", gib(cap));
            }
            let _ = writeln!(
                out,
                ", {} after reservations, headroom {}",
                gib(room - status.unspent_bytes),
                gib(headroom)
            );
        }
        _ => {
            let why = status.memory_error.as_deref().unwrap_or("unknown");
            let _ = writeln!(out, "memory: unreadable ({why})");
        }
    }
    for l in &status.leases {
        let owner = match l.owner {
            Some(n) => format!("uid {n}"),
            None => "uid unknown".to_owned(),
        };
        let who = match (&l.key, l.owner_pid) {
            (Some(key), Some(pid)) => format!("{key} (pid {pid}, {owner})"),
            _ => format!("another user's lease ({owner})"),
        };
        let _ = writeln!(
            out,
            "  {who}: {} reserved, {} used, {} peak, {} since it last said",
            gib(l.expected),
            gib(l.actual),
            gib(l.observed_peak),
            age(l.age_ms)
        );
    }
    let p = &status.peaks;
    let _ = writeln!(
        out,
        "peaks: {} learned ({} persistent, {} tree:)",
        p.total,
        p.total - p.tree,
        p.tree
    );
    match &p.entries {
        Some(entries) => {
            let mut sorted: Vec<&PeakStatus> = entries.iter().collect();
            sorted.sort_by_key(|e| (is_tree_key(&e.key), e.key.as_str()));
            for e in sorted {
                let _ = writeln!(
                    out,
                    "  {}: {} ({} sample{}, {} ago)",
                    e.key,
                    gib(e.max),
                    e.samples,
                    if e.samples == 1 { "" } else { "s" },
                    age(now_ms.saturating_sub(e.updated_ms))
                );
            }
        }
        None => {
            let _ = writeln!(
                out,
                "  (each key shows to root or the coordinator's own user)"
            );
        }
    }
    out
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
