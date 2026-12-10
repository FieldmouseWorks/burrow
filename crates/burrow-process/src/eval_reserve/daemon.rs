//! Trusted coordinator state mediating shared evaluation reservations: the
//! requests the socket (server.rs) carries and how the state answers them.

use std::{
    fs::File,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{
    ACTUAL_UPDATE_STEP, EvalStatus, FLOOR, HEARTBEAT_INTERVAL_MS, LeaseFile, LeaseRecord, NEXT_SEQ,
    RESERVE, Viewer, admit_decision, cgroup,
    dir::{self, acquire_flock, current_creds, proc_hides_other_users, read_json_file},
    durable_write, guarded_admit_decision, host_room_and_capacity_from, now_ms, other_unspent,
    peaks::{DynamicPeakLimiter, DynamicPeakPlan, PeakFile},
    process_start_ticks, prune_dead, read_tree_rss_bytes, retry_admit_decision, splittable,
    watch_floor,
};

const MAX_LEASES_PER_UID: usize = 64;
const MAX_TOTAL_LEASES: usize = 256;
const MAX_KEY_LEN: usize = 256;
const FALLBACK_MAX_PEAK_CAP: i128 = 64 << 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Request {
    Expected {
        key: String,
    },
    TryAcquire {
        key: String,
        headroom: i128,
        busy_local: usize,
        side_cap: usize,
        wait_elapsed_ms: u64,
        max_wait_ms: u64,
        #[serde(default)]
        room: Option<i128>,
    },
    TryAcquireRetry {
        key: String,
        headroom: i128,
        wait_elapsed_ms: u64,
        max_wait_ms: u64,
        #[serde(default)]
        room: Option<i128>,
    },
    TryAcquireGuarded {
        key: String,
        headroom: i128,
        what: String,
        #[serde(default)]
        room: Option<i128>,
    },
    TryAcquireSplittable(splittable::SplittableRequest),
    UpdateActual {
        id: String,
        held: i128,
    },
    RecordPeak {
        key: String,
        #[serde(default)]
        lease_id: Option<String>,
        peak: i128,
    },
    HasOtherActive {
        id: String,
    },
    Release {
        id: String,
    },
    UnspentCommitments,
    /// What the coordinator holds now ([`super::status`]).
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Response {
    Expected {
        expected: Option<i128>,
    },
    Acquired {
        id: String,
    },
    Wait,
    Refused {
        message: String,
    },
    Bool {
        value: bool,
    },
    Commitments {
        unspent_bytes: i128,
        active_leases: usize,
    },
    Ok,
    Error {
        kind: String,
        message: String,
    },
    Status(Box<EvalStatus>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PeerCred {
    pub(super) pid: u32,
    pub(super) uid: u32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct DaemonConfig {
    pub(super) trust_client_room: bool,
    pub(super) meminfo_path: Option<PathBuf>,
    pub(super) proc_root: Option<PathBuf>,
}

impl DaemonConfig {
    pub(super) fn production() -> Self {
        Self {
            trust_client_room: false,
            meminfo_path: None,
            proc_root: Some(PathBuf::from("/proc")),
        }
    }
}

pub(super) struct DaemonState {
    state_dir: PathBuf,
    _lock: File,
    pub(super) leases: LeaseFile,
    pub(super) peaks: PeakFile,
    config: DaemonConfig,
    dynamic_peaks: DynamicPeakLimiter,
    /// The coordinator's own user, which like root sees every lease by name.
    own_uid: Option<u32>,
}

impl DaemonState {
    pub(super) fn open(state_dir: &Path, config: DaemonConfig) -> io::Result<Self> {
        let lock = acquire_flock(state_dir, Duration::from_secs(5))?;
        let leases_path = state_dir.join("leases.json");
        let peaks_path = state_dir.join("peaks.json");
        let mut leases: LeaseFile = read_json_file(&leases_path)?;
        let before = leases.leases.len();
        let my_uid = current_creds().map(|c| c.euid);
        let hidepid = proc_hides_other_users();
        prune_dead(&mut leases, my_uid, hidepid, now_ms());
        if leases.leases.len() != before {
            durable_write(&leases_path, &serde_json::to_vec(&leases)?)?;
        }
        let peaks: PeakFile = read_json_file(&peaks_path)?;
        Ok(Self {
            state_dir: state_dir.to_path_buf(),
            _lock: lock,
            leases,
            peaks,
            config,
            dynamic_peaks: DynamicPeakLimiter::default(),
            own_uid: my_uid,
        })
    }

    /// What `peer` may see of other owners' leases: all of them for root
    /// and the coordinator's own user, else only its own uid's by name.
    pub(super) fn viewer(&self, peer: PeerCred) -> Viewer {
        if peer.uid == 0 || Some(peer.uid) == self.own_uid {
            Viewer::All
        } else {
            Viewer::Uid(peer.uid)
        }
    }

    pub(super) fn handle(&mut self, peer: PeerCred, req: Request) -> Response {
        let now = now_ms();
        let my_uid = current_creds().map(|c| c.euid);
        let hidepid = proc_hides_other_users();
        let before = self.leases.leases.len();
        prune_dead(&mut self.leases, my_uid, hidepid, now);
        if self.leases.leases.len() != before
            && let Err(e) = self.save_leases()
        {
            return io_err_response(&e);
        }

        match req {
            Request::Expected { key } => {
                if let Err(resp) = validate_key(&key) {
                    return resp;
                }
                Response::Expected {
                    expected: self.peaks.expected(&key, self.min_reserve()),
                }
            }
            Request::TryAcquire {
                key,
                headroom,
                busy_local,
                side_cap,
                wait_elapsed_ms,
                max_wait_ms,
                room,
            } => self.handle_try_acquire(
                peer,
                &key,
                headroom,
                busy_local,
                side_cap,
                Duration::from_millis(wait_elapsed_ms),
                Duration::from_millis(max_wait_ms),
                room,
                now,
            ),
            Request::TryAcquireRetry {
                key,
                headroom,
                wait_elapsed_ms,
                max_wait_ms,
                room,
            } => self.handle_try_acquire_retry(
                peer,
                &key,
                headroom,
                Duration::from_millis(wait_elapsed_ms),
                Duration::from_millis(max_wait_ms),
                room,
                now,
            ),
            Request::TryAcquireGuarded {
                key,
                headroom,
                what,
                room,
            } => self.handle_try_acquire_guarded(peer, &key, headroom, &what, room, now),
            Request::TryAcquireSplittable(req) => {
                splittable::handle_try_acquire_splittable(self, peer, req, now)
            }
            Request::UpdateActual { id, held } => self.handle_update_actual(peer, &id, held, now),
            Request::RecordPeak {
                key,
                lease_id,
                peak,
            } => self.handle_record_peak(peer, &key, lease_id.as_deref(), peak, now),
            Request::HasOtherActive { id } => Response::Bool {
                value: self.leases.leases.iter().any(|l| l.id != id),
            },
            Request::Release { id } => self.handle_release(peer, &id),
            Request::UnspentCommitments => Response::Commitments {
                unspent_bytes: other_unspent(&self.leases),
                active_leases: self.leases.leases.len(),
            },
            Request::Status => self.status(peer, now),
        }
    }

    fn save_leases(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.leases)?;
        durable_write(&self.state_dir.join("leases.json"), &bytes)
    }

    fn save_peaks(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.peaks)?;
        durable_write(&self.state_dir.join("peaks.json"), &bytes)
    }

    pub(super) fn resolve_room_and_headroom(
        &self,
        peer: PeerCred,
        client_room: Option<i128>,
        client_headroom: i128,
    ) -> (Result<i128, String>, i128, i128) {
        if self.config.trust_client_room {
            let room = client_room.ok_or_else(|| "missing room in request".to_owned());
            return (room, client_headroom, RESERVE);
        }
        let path = self
            .config
            .meminfo_path
            .as_deref()
            .unwrap_or_else(|| Path::new("/proc/meminfo"));
        match host_room_and_capacity_from(path) {
            Ok((free, cap)) => {
                let min_host_floor = watch_floor(cap, true);
                let host_headroom = client_headroom.max(min_host_floor);
                let min_reserve = reserve_floor(cap);
                let Some(cr) = client_room else {
                    return (
                        Err("caller memory limit is unknown".to_owned()),
                        host_headroom,
                        min_reserve,
                    );
                };
                let client_floor = client_headroom.max(FLOOR.min(min_host_floor));
                let (mut best_room, mut best_floor) =
                    if cr.saturating_sub(client_floor) < free.saturating_sub(host_headroom) {
                        (cr, client_floor)
                    } else {
                        (free, host_headroom)
                    };
                if let Some(proc_root) = self.config.proc_root.as_deref() {
                    match cgroup::peer_cgroup_room(proc_root, peer.pid, free, cap) {
                        Ok(Some((peer_free, peer_cap))) => {
                            let peer_floor = client_headroom
                                .max(watch_floor(peer_cap, true).min(min_host_floor));
                            if peer_free.saturating_sub(peer_floor)
                                < best_room.saturating_sub(best_floor)
                            {
                                best_room = peer_free;
                                best_floor = peer_floor;
                            }
                        }
                        Ok(None) => {}
                        Err(e) => return (Err(e), host_headroom, min_reserve),
                    }
                }
                (Ok(best_room), best_floor, min_reserve)
            }
            Err(e) => (Err(e), client_headroom.max(FLOOR), RESERVE),
        }
    }

    /// The machine's `MemAvailable` and `MemTotal`, as the coordinator reads them.
    pub(super) fn host_memory(&self) -> Result<(i128, Option<i128>), String> {
        let path = self
            .config
            .meminfo_path
            .as_deref()
            .unwrap_or_else(|| Path::new("/proc/meminfo"));
        host_room_and_capacity_from(path)
    }

    fn host_capacity(&self) -> Option<i128> {
        self.host_memory().ok().and_then(|(_, cap)| cap)
    }

    fn min_reserve(&self) -> i128 {
        if self.config.trust_client_room {
            RESERVE
        } else {
            reserve_floor(self.host_capacity())
        }
    }

    pub(super) fn check_lease_caps(&self, uid: u32) -> Result<(), Response> {
        if self.leases.leases.len() >= MAX_TOTAL_LEASES {
            return Err(err_response(
                "permission_denied",
                "machine-wide active evaluation lease limit reached",
            ));
        }
        let uid_count = self
            .leases
            .leases
            .iter()
            .filter(|l| l.owner_uid == Some(uid))
            .count();
        if uid_count >= MAX_LEASES_PER_UID {
            return Err(err_response(
                "permission_denied",
                "per-user active evaluation lease limit reached",
            ));
        }
        Ok(())
    }

    pub(super) fn insert_lease(
        &mut self,
        peer: PeerCred,
        key: &str,
        expected: i128,
        now: u64,
    ) -> Response {
        let start = process_start_ticks(peer.pid).unwrap_or(0);
        let id = format!(
            "{}-{}-{now}",
            peer.pid,
            NEXT_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        self.leases.leases.push(LeaseRecord {
            id: id.clone(),
            owner_pid: peer.pid,
            owner_start: start,
            owner_uid: Some(peer.uid),
            key: key.to_owned(),
            expected,
            actual: 0,
            created_ms: now,
            observed_peak: 0,
            peak_recorded: false,
        });
        if let Err(e) = self.save_leases() {
            self.leases.leases.pop();
            return io_err_response(&e);
        }
        Response::Acquired { id }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_try_acquire(
        &mut self,
        peer: PeerCred,
        key: &str,
        headroom: i128,
        busy_local: usize,
        side_cap: usize,
        wait_elapsed: Duration,
        max_wait: Duration,
        client_room: Option<i128>,
        now: u64,
    ) -> Response {
        if let Err(resp) = validate_key(key).and_then(|()| self.check_lease_caps(peer.uid)) {
            return resp;
        }
        if busy_local >= side_cap && busy_local > 0 {
            return Response::Wait;
        }
        let (room, eff_headroom, min_reserve) =
            self.resolve_room_and_headroom(peer, client_room, headroom);
        match admit_decision(
            &self.leases,
            &self.peaks,
            key,
            &room,
            eff_headroom,
            busy_local,
            wait_elapsed,
            max_wait,
            true,
            min_reserve,
            self.viewer(peer),
        ) {
            Ok(Some(expected)) => self.insert_lease(peer, key, expected, now),
            Ok(None) => Response::Wait,
            Err(e) => io_err_response(&e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_try_acquire_retry(
        &mut self,
        peer: PeerCred,
        key: &str,
        headroom: i128,
        wait_elapsed: Duration,
        max_wait: Duration,
        client_room: Option<i128>,
        now: u64,
    ) -> Response {
        if let Err(resp) = validate_key(key).and_then(|()| self.check_lease_caps(peer.uid)) {
            return resp;
        }
        let (room, eff_headroom, min_reserve) =
            self.resolve_room_and_headroom(peer, client_room, headroom);
        match retry_admit_decision(
            &self.leases,
            &self.peaks,
            key,
            &room,
            eff_headroom,
            wait_elapsed,
            max_wait,
            true,
            min_reserve,
            self.viewer(peer),
        ) {
            Ok(Some(expected)) => self.insert_lease(peer, key, expected, now),
            Ok(None) => Response::Wait,
            Err(e) => io_err_response(&e),
        }
    }

    fn handle_try_acquire_guarded(
        &mut self,
        peer: PeerCred,
        key: &str,
        headroom: i128,
        what: &str,
        client_room: Option<i128>,
        now: u64,
    ) -> Response {
        if let Err(resp) = validate_key(key).and_then(|()| self.check_lease_caps(peer.uid)) {
            return resp;
        }
        let (room, eff_headroom, min_reserve) =
            self.resolve_room_and_headroom(peer, client_room, headroom);
        match guarded_admit_decision(
            &self.leases,
            &self.peaks,
            key,
            room,
            eff_headroom,
            what,
            true,
            min_reserve,
        ) {
            Ok(expected) => self.insert_lease(peer, key, expected, now),
            Err(message) => Response::Refused { message },
        }
    }

    fn handle_update_actual(&mut self, peer: PeerCred, id: &str, held: i128, now: u64) -> Response {
        let Some(pos) = self.leases.leases.iter().position(|l| l.id == id) else {
            return err_response("permission_denied", "unknown evaluation lease");
        };
        let lease = &self.leases.leases[pos];
        if lease.owner_uid != Some(peer.uid) || lease.owner_pid != peer.pid {
            return err_response(
                "permission_denied",
                "evaluation lease belongs to another owner",
            );
        }
        let ceiling = read_tree_rss_bytes(peer.pid).max(0);
        let clamped = held.clamp(0, ceiling);
        let prev_actual = self.leases.leases[pos].actual;
        let prev_expected = self.leases.leases[pos].expected;
        let prev_observed = self.leases.leases[pos].observed_peak;
        let prev_created = self.leases.leases[pos].created_ms;
        {
            let lease = &mut self.leases.leases[pos];
            lease.actual = clamped;
            if clamped > lease.observed_peak {
                lease.observed_peak = clamped;
            }
            if clamped > lease.expected {
                lease.expected = clamped;
            }
            if clamped != prev_actual
                || lease.expected != prev_expected
                || now.saturating_sub(prev_created) >= HEARTBEAT_INTERVAL_MS
            {
                lease.created_ms = now;
            }
        }
        let changed = self.leases.leases[pos].actual != prev_actual
            || self.leases.leases[pos].expected != prev_expected
            || self.leases.leases[pos].observed_peak != prev_observed
            || self.leases.leases[pos].created_ms != prev_created;
        if changed && let Err(e) = self.save_leases() {
            let lease = &mut self.leases.leases[pos];
            lease.actual = prev_actual;
            lease.expected = prev_expected;
            lease.observed_peak = prev_observed;
            lease.created_ms = prev_created;
            return io_err_response(&e);
        }
        Response::Ok
    }

    fn handle_record_peak(
        &mut self,
        peer: PeerCred,
        key: &str,
        lease_id: Option<&str>,
        peak: i128,
        now: u64,
    ) -> Response {
        if let Err(resp) = validate_key(key) {
            return resp;
        }
        let dynamic = dir::is_dynamic_uid(peer.uid);
        let mut lease_idx = None;
        if let Some(lid) = lease_id {
            let Some(pos) = self.leases.leases.iter().position(|l| l.id == lid) else {
                return err_response(
                    "permission_denied",
                    "unknown evaluation lease for record_peak",
                );
            };
            let lease = &self.leases.leases[pos];
            if lease.owner_uid != Some(peer.uid)
                || lease.owner_pid != peer.pid
                || lease.key != key
                || lease.peak_recorded
            {
                return err_response(
                    "permission_denied",
                    "evaluation lease cannot record peak for this caller or key",
                );
            }
            lease_idx = Some(pos);
        } else if dynamic {
            return err_response(
                "permission_denied",
                "dynamic users must record peaks through an owned evaluation lease",
            );
        }

        let effective_peak = match lease_idx {
            Some(pos) if dynamic => {
                let observed = self.leases.leases[pos]
                    .observed_peak
                    .max(read_tree_rss_bytes(peer.pid).max(0));
                peak.clamp(0, observed.saturating_add(ACTUAL_UPDATE_STEP))
            }
            Some(pos) => peak.max(self.leases.leases[pos].observed_peak),
            None => peak,
        };
        let cap = self.host_capacity();
        let min_reserve = if self.config.trust_client_room {
            RESERVE
        } else {
            reserve_floor(cap)
        };
        let max_peak = cap.unwrap_or(FALLBACK_MAX_PEAK_CAP).max(min_reserve);
        let bounded = effective_peak.clamp(min_reserve, max_peak);

        let dynamic_plan = if dynamic {
            let key_present = self.peaks.expected(key, min_reserve).is_some();
            match self
                .dynamic_peaks
                .plan(peer.uid, key, bounded, key_present, now)
            {
                Ok(plan) => Some(plan),
                Err(msg) => return err_response("permission_denied", msg),
            }
        } else {
            None
        };

        if dynamic_plan != Some(DynamicPeakPlan::Noop) {
            let peaks_backup = self.peaks.clone();
            if let Some(DynamicPeakPlan::Raise { prev }) = dynamic_plan {
                self.peaks
                    .raise_sample(key, prev, bounded, min_reserve, now);
            } else if let Err(why) = self.peaks.learn(key, bounded, min_reserve, now, !dynamic) {
                return err_response("permission_denied", why);
            }
            if let Err(e) = self.save_peaks() {
                self.peaks = peaks_backup;
                return io_err_response(&e);
            }
            if let Some(plan) = dynamic_plan {
                self.dynamic_peaks.commit(peer.uid, key, plan, bounded, now);
            }
        }
        if let Some(pos) = lease_idx {
            self.leases.leases[pos].peak_recorded = true;
            if let Err(e) = self.save_leases() {
                self.leases.leases[pos].peak_recorded = false;
                return io_err_response(&e);
            }
        }
        Response::Ok
    }

    fn handle_release(&mut self, peer: PeerCred, id: &str) -> Response {
        let Some(pos) = self.leases.leases.iter().position(|l| l.id == id) else {
            return Response::Ok;
        };
        let lease = &self.leases.leases[pos];
        if lease.owner_uid != Some(peer.uid) || lease.owner_pid != peer.pid {
            return err_response("permission_denied", "cannot release another owner's lease");
        }
        let removed = self.leases.leases.remove(pos);
        if let Err(e) = self.save_leases() {
            self.leases.leases.insert(pos, removed);
            return io_err_response(&e);
        }
        Response::Ok
    }
}

fn reserve_floor(capacity: Option<i128>) -> i128 {
    match capacity.filter(|&c| c > 0) {
        Some(cap) => RESERVE.min((cap / 4).max(1)),
        None => RESERVE,
    }
}

pub(super) fn validate_key(key: &str) -> Result<(), Response> {
    if key.is_empty() || key.len() > MAX_KEY_LEN || !key.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(err_response(
            "invalid_input",
            "evaluation key must be 1..=256 printable non-whitespace ASCII bytes",
        ));
    }
    Ok(())
}

pub(super) fn err_response(kind: &str, message: impl Into<String>) -> Response {
    Response::Error {
        kind: kind.to_owned(),
        message: message.into(),
    }
}

pub(super) fn io_err_response(err: &io::Error) -> Response {
    let kind = match err.kind() {
        ErrorKind::TimedOut => "timed_out",
        ErrorKind::PermissionDenied => "permission_denied",
        ErrorKind::InvalidInput => "invalid_input",
        ErrorKind::InvalidData => "invalid_data",
        _ => "other",
    };
    err_response(kind, err.to_string())
}

pub(super) fn parse_error_kind(kind: &str) -> ErrorKind {
    match kind {
        "timed_out" => ErrorKind::TimedOut,
        "permission_denied" => ErrorKind::PermissionDenied,
        "invalid_input" => ErrorKind::InvalidInput,
        "invalid_data" => ErrorKind::InvalidData,
        _ => ErrorKind::Other,
    }
}

#[cfg(test)]
#[path = "daemon_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "daemon_dynamic_tests.rs"]
mod dynamic_tests;
