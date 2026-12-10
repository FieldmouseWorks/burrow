//! Trusted Unix-socket coordinator mediating shared evaluation reservations.

use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File},
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixDatagram, UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{
    ACTUAL_UPDATE_STEP, FLOOR, HEARTBEAT_INTERVAL_MS, LOCK_TIMEOUT, LeaseFile, LeaseRecord,
    NEXT_SEQ, RESERVE, admit_decision, cgroup,
    dir::{self, acquire_flock, current_creds, proc_hides_other_users, read_json_file},
    durable_write, guarded_admit_decision, host_room_and_capacity_from, now_ms, other_unspent,
    peaks::{DynamicPeakLimiter, DynamicPeakPlan, PeakFile},
    process_start_ticks, prune_dead, read_tree_rss_bytes, retry_admit_decision, splittable,
    watch_floor,
};

/// Default Unix socket path for machine-wide evaluation coordination.
pub const DEFAULT_SOCKET: &str = "/run/burrow-eval/reserve.sock";

const MAX_REQUEST_BYTES: u64 = 4096;
const SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_INFLIGHT_TOTAL: usize = 32;
const MAX_INFLIGHT_PER_UID: usize = 8;
const MAX_LEASES_PER_UID: usize = 64;
const MAX_TOTAL_LEASES: usize = 256;
const MAX_PEAK_KEYS: usize = 256;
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
}

/// Live machine-wide evaluation/build reservations reported by `burrow-eval-reserve`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvalCommitments {
    pub unspent_bytes: i128,
    pub active_leases: usize,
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
        })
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

    fn host_capacity(&self) -> Option<i128> {
        let path = self
            .config
            .meminfo_path
            .as_deref()
            .unwrap_or_else(|| Path::new("/proc/meminfo"));
        host_room_and_capacity_from(path)
            .ok()
            .and_then(|(_, cap)| cap)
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
            } else {
                if !self.peaks.peaks.contains_key(key) && self.peaks.peaks.len() >= MAX_PEAK_KEYS {
                    if dynamic {
                        return err_response(
                            "permission_denied",
                            "dynamic user cannot evict existing evaluation peak keys",
                        );
                    }
                    self.peaks.evict_oldest();
                }
                self.peaks.record(key, bounded, min_reserve, now);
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

fn err_response(kind: &str, message: impl Into<String>) -> Response {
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

fn bind_socket(socket_path: &Path) -> io::Result<UnixListener> {
    let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "evaluation reservation socket needs a parent directory",
        ));
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)?;
    match fs::symlink_metadata(socket_path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(socket_path)?,
        Ok(_) => {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "{}: existing path is not a Unix socket",
                    socket_path.display()
                ),
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}

fn notify_ready() {
    let Some(notify_socket) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) else {
        return;
    };
    if notify_socket.to_string_lossy().starts_with('@') {
        return;
    }
    if let Ok(sock) = UnixDatagram::unbound() {
        let _ = sock.send_to(b"READY=1", notify_socket);
    }
}

#[derive(Default)]
struct InflightTracker {
    total: usize,
    by_uid: HashMap<u32, usize>,
}

impl InflightTracker {
    fn try_enter(&mut self, uid: u32) -> bool {
        if self.total >= MAX_INFLIGHT_TOTAL {
            return false;
        }
        let count = self.by_uid.get(&uid).copied().unwrap_or(0);
        if count >= MAX_INFLIGHT_PER_UID {
            return false;
        }
        self.total += 1;
        *self.by_uid.entry(uid).or_default() += 1;
        true
    }

    fn leave(&mut self, uid: u32) {
        self.total = self.total.saturating_sub(1);
        if let Some(count) = self.by_uid.get_mut(&uid) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.by_uid.remove(&uid);
            }
        }
    }
}

struct InflightGuard {
    tracker: Arc<Mutex<InflightTracker>>,
    uid: u32,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.tracker.lock().unwrap().leave(self.uid);
    }
}

fn peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
    let cred = rustix::net::sockopt::socket_peercred(stream)?;
    let pid = u32::try_from(cred.pid.as_raw_nonzero().get()).map_err(|_| {
        io::Error::new(
            ErrorKind::PermissionDenied,
            "invalid peer process identifier",
        )
    })?;
    Ok(PeerCred {
        pid,
        uid: cred.uid.as_raw(),
    })
}

fn handle_client(
    mut stream: UnixStream,
    peer: PeerCred,
    state: &Arc<Mutex<DaemonState>>,
    _guard: InflightGuard,
) {
    let _ = stream.set_read_timeout(Some(SERVER_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SERVER_IO_TIMEOUT));
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream.take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    let resp = match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) if !line.ends_with('\n') && line.len() >= MAX_REQUEST_BYTES as usize => {
            err_response("invalid_input", "evaluation request exceeds maximum size")
        }
        Ok(_) => match serde_json::from_str::<Request>(line.trim_end()) {
            Ok(req) => state.lock().unwrap().handle(peer, req),
            Err(e) => err_response("invalid_data", format!("malformed evaluation request: {e}")),
        },
        Err(e) => io_err_response(&e),
    };
    if let Ok(mut encoded) = serde_json::to_vec(&resp) {
        encoded.push(b'\n');
        let _ = stream.write_all(&encoded);
        let _ = stream.flush();
    }
}

/// Starts the trusted evaluation reservation coordinator, serving requests on
/// `socket_path` and persisting lock/lease/peak state under `state_dir`.
pub fn serve(socket_path: &Path, state_dir: &Path) -> io::Result<()> {
    serve_with_stop(
        socket_path,
        state_dir,
        DaemonConfig::production(),
        None,
        None,
    )
}

pub(super) fn serve_with_stop(
    socket_path: &Path,
    state_dir: &Path,
    config: DaemonConfig,
    stop: Option<&AtomicBool>,
    ready: Option<&AtomicBool>,
) -> io::Result<()> {
    let state = Arc::new(Mutex::new(DaemonState::open(state_dir, config)?));
    let listener = bind_socket(socket_path)?;
    if stop.is_some() {
        listener.set_nonblocking(true)?;
    } else {
        notify_ready();
    }
    if let Some(r) = ready {
        r.store(true, Ordering::Release);
    }
    let inflight = Arc::new(Mutex::new(InflightTracker::default()));
    loop {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            let _ = fs::remove_file(socket_path);
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let Ok(peer) = peer_cred(&stream) else {
                    continue;
                };
                if !inflight.lock().unwrap().try_enter(peer.uid) {
                    continue;
                }
                let guard = InflightGuard {
                    tracker: inflight.clone(),
                    uid: peer.uid,
                };
                let state = state.clone();
                std::thread::spawn(move || handle_client(stream, peer, &state, guard));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && stop.is_some() => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Validates that `path` is a real Unix domain socket (never a symlink) inside
/// a non-world-writable directory.
pub(super) fn validate_socket_path(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::PermissionDenied,
                "evaluation reservation socket has no parent directory",
            )
        })?;
    let pmeta = fs::symlink_metadata(parent)?;
    if !pmeta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "evaluation reservation socket parent is not a real directory",
        ));
    }
    let pmode = pmeta.mode() & 0o7777;
    if (pmode & 0o002) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("evaluation reservation socket parent has unsafe mode {pmode:#o}"),
        ));
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "evaluation reservation path is not a Unix socket",
        ));
    }
    Ok(())
}

pub(super) fn send_request(
    socket_path: &Path,
    req: &Request,
    timeout: Duration,
) -> io::Result<Response> {
    validate_socket_path(socket_path)?;
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut encoded = serde_json::to_vec(req)?;
    encoded.push(b'\n');
    stream.write_all(&encoded)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "evaluation reservation coordinator closed connection without replying",
        ));
    }
    serde_json::from_str::<Response>(line.trim_end())
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

/// Queries the trusted evaluation reservation coordinator at `socket_path`
/// for live unspent memory commitments across all active leases, failing
/// closed on any socket, permission, timeout, or protocol error.
pub fn socket_commitments(socket_path: &Path) -> Result<EvalCommitments, String> {
    match send_request(socket_path, &Request::UnspentCommitments, LOCK_TIMEOUT) {
        Ok(Response::Commitments {
            unspent_bytes,
            active_leases,
        }) => Ok(EvalCommitments {
            unspent_bytes: unspent_bytes.max(0),
            active_leases,
        }),
        Ok(Response::Error { message, .. }) => Err(message),
        Ok(other) => Err(format!(
            "unexpected coordinator response to unspent_commitments: {other:?}"
        )),
        Err(e) => Err(format!("{}: {e}", socket_path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::super::peaks::{
        DYNAMIC_PEAK_COALESCE_MS, MAX_PEAK_KEYS_PER_DYNAMIC_UID, PEAK_WINDOW,
    };
    use super::*;
    use crate::eval_reserve::{Admit, Pool};
    use std::thread;

    const G: i128 = 1 << 30;

    struct RunningDaemon {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for RunningDaemon {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn start_daemon(socket: PathBuf, state_dir: PathBuf, config: DaemonConfig) -> RunningDaemon {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let ready_bg = ready.clone();
        let sock_bg = socket.clone();
        let handle = thread::spawn(move || {
            serve_with_stop(
                &sock_bg,
                &state_dir,
                config,
                Some(&stop_bg),
                Some(&ready_bg),
            )
            .unwrap();
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if ready.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.load(Ordering::Acquire), "daemon socket ready");
        assert!(validate_socket_path(&socket).is_ok(), "daemon socket valid");
        RunningDaemon {
            stop,
            handle: Some(handle),
        }
    }

    fn try_req(key: &str, headroom: i128, room: Option<i128>) -> Request {
        Request::TryAcquire {
            key: key.to_owned(),
            headroom,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed_ms: 0,
            max_wait_ms: 5000,
            room,
        }
    }

    fn acquire_ok(daemon: &mut DaemonState, peer: PeerCred, key: &str) -> String {
        match daemon.handle(peer, try_req(key, 2 * G, Some(64 * G))) {
            Response::Acquired { id } => id,
            other => panic!("expected Acquired for {key}, got {other:?}"),
        }
    }

    #[test]
    fn socket_daemon_coordinates_multiple_pools_and_persists_peaks_across_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("run/reserve.sock");
        let state = tmp.path().join("state");
        let cfg = DaemonConfig {
            trust_client_room: true,
            ..DaemonConfig::default()
        };
        let daemon = start_daemon(sock.clone(), state.clone(), cfg.clone());

        let pool_a = Pool::at_socket(sock.clone(), "repo:a:apart".into());
        let pool_b = Pool::at_socket(sock.clone(), "repo:b:apart".into());

        // Learn 6G peak via active lease on pool_b.
        let room = || Ok(10 * G);
        let req = Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        };
        let lb = pool_b.try_acquire(&req).unwrap().unwrap();
        lb.record_peak(6 * G);
        drop(lb);
        assert_eq!(pool_b.expected(), Some(6 * G));

        // Restart daemon and verify peaks survived in 0700 state dir.
        drop(daemon);
        let _daemon2 = start_daemon(sock.clone(), state.clone(), cfg);
        assert_eq!(pool_b.expected(), Some(6 * G));

        let holder_b = pool_b.try_acquire(&req).unwrap().unwrap();
        assert!(!holder_b.has_other_active_leases());
        assert!(pool_a.try_acquire(&req).unwrap().is_none());

        let guard_err = pool_a
            .try_acquire_guarded(|| Ok(10 * G), 2 * G, "bulk eval")
            .unwrap_err();
        assert!(guard_err.contains("under 4G reserve"), "{guard_err}");

        drop(holder_b);
        let holder_a = pool_a.try_acquire_retry(&req).unwrap().unwrap();
        assert!(!holder_a.has_other_active_leases());
        drop(holder_a);
    }

    #[test]
    fn socket_daemon_enforces_owner_isolation_rss_clamp_and_spoof_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 16777216 kB\nMemAvailable: 10485760 kB\n",
        )
        .unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo.clone()),
                proc_root: None,
            },
        )
        .unwrap();

        let alice = PeerCred {
            pid: std::process::id(),
            uid: 61_200,
        };
        let host = PeerCred {
            pid: std::process::id(),
            uid: 1000,
        };
        let host_lease = acquire_ok(&mut daemon, host, "bob:apart");

        fs::write(
            &meminfo,
            "MemTotal: 16777216 kB\nMemAvailable: 7340032 kB\n",
        )
        .unwrap();
        assert!(matches!(
            daemon.handle(alice, try_req("alice:apart", 0, Some(128 * G))),
            Response::Wait
        ));
        for req in [
            Request::Release {
                id: host_lease.clone(),
            },
            Request::UpdateActual {
                id: host_lease.clone(),
                held: 10 * G,
            },
        ] {
            assert!(matches!(
                daemon.handle(alice, req),
                Response::Error { ref kind, .. } if kind == "permission_denied"
            ));
        }
        assert!(matches!(
            daemon.handle(host, Request::Release { id: host_lease }),
            Response::Ok
        ));

        fs::write(
            &meminfo,
            "MemTotal: 16777216 kB\nMemAvailable: 16777216 kB\n",
        )
        .unwrap();
        let alice_lease = acquire_ok(&mut daemon, alice, "alice:apart");
        assert!(matches!(
            daemon.handle(
                alice,
                Request::UpdateActual {
                    id: alice_lease.clone(),
                    held: 100 * G
                }
            ),
            Response::Ok
        ));
        let actual = daemon.leases.leases[0].actual;
        assert!(
            actual > 0 && actual < G,
            "expected clamped RSS, got {actual}"
        );
        assert!(matches!(
            daemon.handle(alice, Request::Release { id: alice_lease }),
            Response::Ok
        ));
    }

    #[test]
    fn socket_daemon_enforces_record_peak_validation_and_caps() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 2147483648 kB\nMemAvailable: 2147483648 kB\n",
        )
        .unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo.clone()),
                proc_root: None,
            },
        )
        .unwrap();

        let alice = PeerCred {
            pid: std::process::id(),
            uid: 61_200,
        };
        let host = PeerCred {
            pid: std::process::id(),
            uid: 1000,
        };
        let alice_lease = acquire_ok(&mut daemon, alice, "alice:apart");
        assert!(matches!(
            daemon.handle(alice, Request::RecordPeak { key: "poison:apart".into(), lease_id: None, peak: 64 * G }),
            Response::Error { ref kind, .. } if kind == "permission_denied"
        ));
        fs::write(
            &meminfo,
            "MemTotal: 16777216 kB\nMemAvailable: 16777216 kB\n",
        )
        .unwrap();
        assert!(matches!(
            daemon.handle(
                alice,
                Request::RecordPeak {
                    key: "alice:apart".into(),
                    lease_id: Some(alice_lease.clone()),
                    peak: 900 * G
                }
            ),
            Response::Ok
        ));
        assert_eq!(daemon.peaks.expected("alice:apart", RESERVE), Some(RESERVE));
        assert!(matches!(
            daemon.handle(
                host,
                Request::RecordPeak {
                    key: "host:apart".into(),
                    lease_id: None,
                    peak: 900 * G
                }
            ),
            Response::Ok
        ));
        assert_eq!(daemon.peaks.expected("host:apart", RESERVE), Some(16 * G));
        assert!(matches!(
            daemon.handle(alice, Request::RecordPeak { key: "alice:apart".into(), lease_id: Some(alice_lease.clone()), peak: 8 * G }),
            Response::Error { ref kind, .. } if kind == "permission_denied"
        ));
        assert!(matches!(
            daemon.handle(alice, Request::Expected { key: "bad key\nwith space".into() }),
            Response::Error { ref kind, .. } if kind == "invalid_input"
        ));
        assert!(matches!(
            daemon.handle(alice, Request::Release { id: alice_lease }),
            Response::Ok
        ));

        let uid_capped = PeerCred {
            pid: std::process::id(),
            uid: 2000,
        };
        fs::write(
            &meminfo,
            "MemTotal: 2147483648 kB\nMemAvailable: 2147483648 kB\n",
        )
        .unwrap();
        for i in 0..MAX_LEASES_PER_UID {
            assert!(matches!(
                daemon.handle(
                    uid_capped,
                    try_req(&format!("cap:{i}"), 2 * G, Some(2048 * G))
                ),
                Response::Acquired { .. }
            ));
        }
        assert!(matches!(
            daemon.handle(uid_capped, try_req("cap:overflow", 2 * G, Some(2048 * G))),
            Response::Error { ref kind, .. } if kind == "permission_denied"
        ));
    }

    #[test]
    fn socket_daemon_enforces_headroom_for_first_lease_on_shared_host() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 16777216 kB\nMemAvailable: 5242880 kB\n",
        )
        .unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo.clone()),
                proc_root: None,
            },
        )
        .unwrap();
        let host = PeerCred {
            pid: std::process::id(),
            uid: 1000,
        };
        assert!(matches!(
            daemon.handle(
                host,
                Request::RecordPeak {
                    key: "warm:apart".into(),
                    lease_id: None,
                    peak: 4 * G
                }
            ),
            Response::Ok
        ));
        let retry_req = |key: &str, elapsed| Request::TryAcquireRetry {
            key: key.to_owned(),
            headroom: 2 * G,
            wait_elapsed_ms: elapsed,
            max_wait_ms: 5000,
            room: Some(16 * G),
        };
        let acq_req = |key: &str, elapsed| {
            let mut r = try_req(key, 2 * G, Some(16 * G));
            if let Request::TryAcquire {
                ref mut wait_elapsed_ms,
                ..
            } = r
            {
                *wait_elapsed_ms = elapsed;
            }
            r
        };
        for check in [0u8, 1] {
            if check == 1 {
                fs::remove_file(&meminfo).unwrap();
            }
            for key in ["cold:apart", "warm:apart"] {
                assert!(matches!(
                    daemon.handle(host, acq_req(key, 0)),
                    Response::Wait
                ));
                assert!(matches!(
                    daemon.handle(host, acq_req(key, 5000)),
                    Response::Error { ref kind, .. } if kind == "timed_out"
                ));
            }
            assert!(matches!(
                daemon.handle(host, retry_req("warm:apart", 0)),
                Response::Wait
            ));
            assert!(matches!(
                daemon.handle(host, retry_req("warm:apart", 5000)),
                Response::Error { ref kind, .. } if kind == "timed_out"
            ));
            assert!(matches!(
                daemon.handle(
                    host,
                    Request::TryAcquireGuarded {
                        key: "whole:whole".into(),
                        headroom: 2 * G,
                        what: "bulk".into(),
                        room: Some(16 * G)
                    }
                ),
                Response::Refused { .. }
            ));
        }
        fs::write(
            &meminfo,
            "MemTotal: 16777216 kB\nMemAvailable: 7340032 kB\n",
        )
        .unwrap();
        assert!(matches!(
            daemon.handle(host, acq_req("cold:apart", 0)),
            Response::Acquired { .. }
        ));
    }

    #[test]
    fn socket_daemon_serializes_cold_key_probes_across_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n",
        )
        .unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo),
                proc_root: None,
            },
        )
        .unwrap();
        let alice = PeerCred {
            pid: std::process::id(),
            uid: 61_200,
        };
        let bob = PeerCred {
            pid: std::process::id(),
            uid: 61_201,
        };
        let lease_a = acquire_ok(&mut daemon, alice, "repo:cold:apart");

        assert!(matches!(
            daemon.handle(bob, try_req("repo:cold:apart", 2 * G, Some(32 * G))),
            Response::Wait
        ));
        assert!(matches!(
            daemon.handle(bob, Request::TryAcquire {
                key: "repo:cold:apart".into(), headroom: 2 * G, busy_local: 0, side_cap: 1,
                wait_elapsed_ms: 5000, max_wait_ms: 5000, room: Some(32 * G),
            }),
            Response::Error { ref kind, .. } if kind == "timed_out"
        ));
        assert!(matches!(
            daemon.handle(
                bob,
                Request::TryAcquireRetry {
                    key: "repo:cold:apart".into(),
                    headroom: 2 * G,
                    wait_elapsed_ms: 0,
                    max_wait_ms: 5000,
                    room: Some(32 * G),
                }
            ),
            Response::Wait
        ));
        assert!(matches!(
            daemon.handle(bob, Request::TryAcquireRetry {
                key: "repo:cold:apart".into(), headroom: 2 * G,
                wait_elapsed_ms: 5000, max_wait_ms: 5000, room: Some(32 * G),
            }),
            Response::Error { ref kind, .. } if kind == "timed_out"
        ));

        assert!(matches!(
            daemon.handle(
                alice,
                Request::RecordPeak {
                    key: "repo:cold:apart".into(),
                    lease_id: Some(lease_a),
                    peak: 4 * G,
                }
            ),
            Response::Ok
        ));
        assert!(matches!(
            daemon.handle(bob, try_req("repo:cold:apart", 2 * G, Some(32 * G))),
            Response::Acquired { .. }
        ));
    }

    #[test]
    fn update_actual_refreshes_lease_age_after_heartbeat_interval() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n",
        )
        .unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo),
                proc_root: None,
            },
        )
        .unwrap();
        let peer = PeerCred {
            pid: std::process::id(),
            uid: 61_205,
        };
        let lease_id = acquire_ok(&mut daemon, peer, "repo:long:apart");
        let backdated = daemon.leases.leases[0]
            .created_ms
            .saturating_sub(HEARTBEAT_INTERVAL_MS + 1000);
        daemon.leases.leases[0].created_ms = backdated;

        assert!(matches!(
            daemon.handle(
                peer,
                Request::UpdateActual {
                    id: lease_id,
                    held: 0,
                }
            ),
            Response::Ok
        ));
        let refreshed = daemon.leases.leases[0].created_ms;
        assert!(refreshed > backdated);
        let disk: LeaseFile = read_json_file(&state.join("leases.json")).unwrap();
        assert_eq!(disk.leases[0].created_ms, refreshed);
    }

    #[test]
    fn socket_daemon_enforces_caller_cgroup_limit_and_unknown_room_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 52428800 kB\n",
        )
        .unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo.clone()),
                proc_root: None,
            },
        )
        .unwrap();
        let host = PeerCred {
            pid: std::process::id(),
            uid: 1000,
        };
        assert!(matches!(
            daemon.handle(
                host,
                Request::RecordPeak {
                    key: "cg:warm".into(),
                    lease_id: None,
                    peak: 4 * G,
                }
            ),
            Response::Ok
        ));

        for room in [Some(5 * G), None] {
            assert!(matches!(
                daemon.handle(host, try_req("cg:warm", 2 * G, room)),
                Response::Wait
            ));
            let mut timed = try_req("cg:warm", 2 * G, room);
            if let Request::TryAcquire {
                ref mut wait_elapsed_ms,
                ..
            } = timed
            {
                *wait_elapsed_ms = 5000;
            }
            assert!(matches!(
                daemon.handle(host, timed),
                Response::Error { ref kind, .. } if kind == "timed_out"
            ));
            assert!(matches!(
                daemon.handle(
                    host,
                    Request::TryAcquireRetry {
                        key: "cg:warm".into(),
                        headroom: 2 * G,
                        wait_elapsed_ms: 0,
                        max_wait_ms: 5000,
                        room,
                    }
                ),
                Response::Wait
            ));
            assert!(matches!(
                daemon.handle(
                    host,
                    Request::TryAcquireGuarded {
                        key: "cg:warm".into(),
                        headroom: 2 * G,
                        what: "bulk".into(),
                        room,
                    }
                ),
                Response::Refused { .. }
            ));
        }

        assert!(matches!(
            daemon.handle(host, try_req("cg:warm", 2 * G, Some(9 * G))),
            Response::Acquired { .. }
        ));
        assert!(matches!(
            daemon.handle(host, try_req("cg:warm", 2 * G, Some(9 * G))),
            Response::Wait
        ));

        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 5242880 kB\n",
        )
        .unwrap();
        assert!(matches!(
            daemon.handle(host, try_req("cg:warm", 2 * G, Some(500 * G))),
            Response::Wait
        ));
    }

    #[test]
    fn socket_commitments_reports_live_unspent_and_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("run/reserve.sock");
        let state = tmp.path().join("state");
        let _daemon = start_daemon(
            sock.clone(),
            state,
            DaemonConfig {
                trust_client_room: true,
                ..DaemonConfig::default()
            },
        );
        assert_eq!(
            socket_commitments(&sock).unwrap(),
            EvalCommitments {
                unspent_bytes: 0,
                active_leases: 0,
            }
        );

        let pool = Pool::at_socket(sock.clone(), "repo:commitments:apart".into());
        let room = || Ok(16 * G);
        let req = Admit {
            room: &room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        };
        let lease = pool.try_acquire(&req).unwrap().unwrap();
        assert_eq!(
            socket_commitments(&sock).unwrap(),
            EvalCommitments {
                unspent_bytes: 4 * G,
                active_leases: 1,
            }
        );

        drop(lease);
        assert_eq!(
            socket_commitments(&sock).unwrap(),
            EvalCommitments {
                unspent_bytes: 0,
                active_leases: 0,
            }
        );

        let missing = tmp.path().join("run/missing.sock");
        assert!(socket_commitments(&missing).is_err());
    }

    #[test]
    fn socket_daemon_scales_reserve_and_floor_on_small_hosts() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        let cap: i128 = 1_000_000 * 1024;
        fs::write(&meminfo, "MemTotal: 1000000 kB\nMemAvailable: 700000 kB\n").unwrap();
        let mut daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo.clone()),
                proc_root: None,
            },
        )
        .unwrap();
        let host = PeerCred {
            pid: std::process::id(),
            uid: 1000,
        };
        let floor = watch_floor(Some(cap), true);
        let id = match daemon.handle(host, try_req("small:one", floor, Some(700_000 * 1024))) {
            Response::Acquired { id } => id,
            other => panic!("expected 1 GiB host admission, got {other:?}"),
        };
        assert!(matches!(
            daemon.handle(host, try_req("small:two", floor, Some(700_000 * 1024))),
            Response::Wait
        ));
        assert!(matches!(
            daemon.handle(
                host,
                Request::RecordPeak {
                    key: "small:one".into(),
                    lease_id: Some(id.clone()),
                    peak: 32 << 20,
                }
            ),
            Response::Ok
        ));
        assert!(matches!(
            daemon.handle(host, Request::Release { id }),
            Response::Ok
        ));
        match daemon.handle(
            host,
            Request::Expected {
                key: "small:one".into(),
            },
        ) {
            Response::Expected { expected: Some(e) } => {
                assert!(e > 0 && e < 300 << 20, "unexpected scaled reserve: {e}");
            }
            other => panic!("expected scaled peak, got {other:?}"),
        }
        let id2 = match daemon.handle(host, try_req("small:one", floor, Some(700_000 * 1024))) {
            Response::Acquired { id } => id,
            other => panic!("expected warm small-host admission, got {other:?}"),
        };
        assert!(matches!(
            daemon.handle(host, Request::Release { id: id2 }),
            Response::Ok
        ));

        fs::write(&meminfo, "MemTotal: 1000000 kB\nMemAvailable: 450000 kB\n").unwrap();
        assert!(matches!(
            daemon.handle(host, try_req("small:one", floor, Some(450_000 * 1024))),
            Response::Wait
        ));
        fs::write(&meminfo, "MemTotal: 1000000 kB\nMemAvailable: 700000 kB\n").unwrap();
        let mut none_timed = try_req("small:one", floor, None);
        if let Request::TryAcquire {
            ref mut wait_elapsed_ms,
            ..
        } = none_timed
        {
            *wait_elapsed_ms = 5000;
        }
        assert!(matches!(
            daemon.handle(host, none_timed),
            Response::Error { ref kind, .. } if kind == "timed_out"
        ));
    }

    fn open_32g_daemon() -> (tempfile::TempDir, PathBuf, DaemonState) {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 33554432 kB\nMemAvailable: 33554432 kB\n",
        )
        .unwrap();
        let daemon = DaemonState::open(
            &state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo),
                proc_root: None,
            },
        )
        .unwrap();
        (tmp, state, daemon)
    }

    fn record_dynamic_peak(
        daemon: &mut DaemonState,
        peer: PeerCred,
        key: &str,
        observed: i128,
        req_peak: i128,
    ) -> Response {
        let lease_id = acquire_ok(daemon, peer, key);
        if observed > 0 {
            daemon
                .leases
                .leases
                .iter_mut()
                .find(|l| l.id == lease_id)
                .unwrap()
                .observed_peak = observed;
        }
        let resp = daemon.handle(
            peer,
            Request::RecordPeak {
                key: key.into(),
                lease_id: Some(lease_id.clone()),
                peak: req_peak,
            },
        );
        assert!(matches!(
            daemon.handle(peer, Request::Release { id: lease_id }),
            Response::Ok
        ));
        resp
    }

    #[test]
    fn socket_daemon_coalesces_dynamic_peak_updates_without_stopping_learning() {
        let (_tmp, state, mut daemon) = open_32g_daemon();
        let alice = PeerCred {
            pid: std::process::id(),
            uid: 61_200,
        };
        let host = PeerCred {
            pid: std::process::id(),
            uid: 1000,
        };

        for _ in 0..15 {
            assert!(matches!(
                record_dynamic_peak(&mut daemon, alice, "gate:apart", 0, G),
                Response::Ok
            ));
        }
        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "gate:apart", 7 * G, 7 * G),
            Response::Ok
        ));
        assert_eq!(daemon.peaks.expected("gate:apart", RESERVE), Some(7 * G));
        assert_eq!(daemon.peaks.peaks["gate:apart"].recent.len(), 1);

        for _ in 0..20 {
            assert!(matches!(
                record_dynamic_peak(&mut daemon, alice, "gate:apart", 0, G),
                Response::Ok
            ));
        }
        assert_eq!(daemon.peaks.expected("gate:apart", RESERVE), Some(7 * G));
        assert_eq!(daemon.peaks.peaks["gate:apart"].recent.len(), 1);

        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "gate:apart", 9 * G, 9 * G),
            Response::Ok
        ));
        assert_eq!(daemon.peaks.expected("gate:apart", RESERVE), Some(9 * G));
        assert_eq!(daemon.peaks.peaks["gate:apart"].recent.len(), 1);
        let disk: PeakFile = read_json_file(&state.join("peaks.json")).unwrap();
        assert_eq!(disk.expected("gate:apart", RESERVE), Some(9 * G));

        let host_peak = Request::RecordPeak {
            key: "shared:apart".into(),
            lease_id: None,
            peak: 10 * G,
        };
        assert!(matches!(daemon.handle(host, host_peak), Response::Ok));
        for _ in 0..(PEAK_WINDOW + 4) {
            assert!(matches!(
                record_dynamic_peak(&mut daemon, alice, "shared:apart", 0, G),
                Response::Ok
            ));
        }
        assert_eq!(daemon.peaks.expected("shared:apart", RESERVE), Some(10 * G));
        assert_eq!(daemon.peaks.peaks["shared:apart"].recent.len(), 2);

        let expired_step = DYNAMIC_PEAK_COALESCE_MS + 1000;
        daemon
            .dynamic_peaks
            .backdate_window(alice.uid, "shared:apart", expired_step);
        assert!(matches!(
            record_dynamic_peak(&mut daemon, alice, "shared:apart", 0, G),
            Response::Ok
        ));
        assert_eq!(daemon.peaks.peaks["shared:apart"].recent.len(), 3);
        assert_eq!(daemon.peaks.expected("shared:apart", RESERVE), Some(10 * G));

        for _ in 0..PEAK_WINDOW {
            daemon
                .dynamic_peaks
                .backdate_window(alice.uid, "shared:apart", expired_step);
            assert!(matches!(
                record_dynamic_peak(&mut daemon, alice, "shared:apart", 0, G),
                Response::Ok
            ));
        }
        assert_eq!(daemon.peaks.peaks["shared:apart"].recent.len(), PEAK_WINDOW);
        assert_eq!(
            daemon.peaks.expected("shared:apart", RESERVE),
            Some(RESERVE)
        );
    }

    #[test]
    fn socket_daemon_caps_distinct_dynamic_keys_per_window() {
        let (_tmp, _state, mut daemon) = open_32g_daemon();
        let bob = PeerCred {
            pid: std::process::id(),
            uid: 61_201,
        };
        for i in 0..MAX_PEAK_KEYS_PER_DYNAMIC_UID {
            assert!(matches!(
                record_dynamic_peak(&mut daemon, bob, &format!("dyn:{i}:apart"), 0, G),
                Response::Ok
            ));
        }
        assert!(matches!(
            record_dynamic_peak(&mut daemon, bob, "dyn:overflow:apart", 0, G),
            Response::Error { ref kind, .. } if kind == "permission_denied"
        ));
        assert!(matches!(
            record_dynamic_peak(&mut daemon, bob, "dyn:0:apart", 6 * G, 6 * G),
            Response::Ok
        ));
        assert_eq!(daemon.peaks.expected("dyn:0:apart", RESERVE), Some(6 * G));
    }

    #[test]
    fn socket_daemon_resamples_peer_cgroup_room_during_serialized_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("run/reserve.sock");
        let state = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        // Plenty of host RAM (64 GiB total, 50 GiB available) so the caller's
        // tighter 12 GiB cgroup is the binding constraint.
        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 52428800 kB\n",
        )
        .unwrap();

        let cgroup_root = tmp.path().join("sys-cgroup");
        let job_cg = cgroup_root.join("job");
        fs::create_dir_all(&job_cg).unwrap();
        fs::write(job_cg.join("memory.max"), format!("{}\n", 12 * G)).unwrap();
        fs::write(job_cg.join("memory.current"), format!("{}\n", 3 * G)).unwrap();
        fs::write(job_cg.join("memory.stat"), "inactive_file 0\n").unwrap();

        let proc_root = tmp.path().join("proc");
        let self_proc = proc_root.join("self");
        let peer_proc = proc_root.join(std::process::id().to_string());
        fs::create_dir_all(&self_proc).unwrap();
        fs::create_dir_all(&peer_proc).unwrap();
        fs::write(self_proc.join("cgroup"), "0::/\n").unwrap();
        fs::write(
            self_proc.join("mountinfo"),
            format!(
                "28 1 0:25 / {} rw,nosuid,nodev,noexec - cgroup2 cgroup2 rw\n",
                cgroup_root.display()
            ),
        )
        .unwrap();
        fs::write(peer_proc.join("cgroup"), "0::/job\n").unwrap();

        let _daemon = start_daemon(
            sock.clone(),
            state,
            DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo),
                proc_root: Some(proc_root),
            },
        );

        let pool = Pool::at_socket(sock, "cg:socket:apart".into());
        let stale_room = || Ok(9 * G);
        let req = Admit {
            room: &stale_room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 4,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        };

        // Initially 9 GiB is free in the 12 GiB cgroup: admission succeeds.
        let initial = pool.try_acquire(&req).unwrap().unwrap();
        initial.record_peak(4 * G);
        drop(initial);

        // Now cgroup memory usage grows to 7 GiB (leaving only 5 GiB free, so
        // 5G - 4G = 1G < 2G headroom), while the client still passes its stale
        // pre-queue 9 GiB reading across initial, retry, and guarded socket paths.
        fs::write(job_cg.join("memory.current"), format!("{}\n", 7 * G)).unwrap();

        assert!(
            pool.try_acquire(&req).unwrap().is_none(),
            "socket try_acquire over-admitted on stale pre-queue cgroup room"
        );
        assert!(
            pool.try_acquire_retry(&req).unwrap().is_none(),
            "socket try_acquire_retry over-admitted on stale pre-queue cgroup room"
        );
        assert!(
            pool.try_acquire_guarded(stale_room, 2 * G, "bulk eval")
                .is_err(),
            "socket try_acquire_guarded over-admitted on stale pre-queue cgroup room"
        );

        // Once usage drops back to 3 GiB (9 GiB free), all three paths admit.
        fs::write(job_cg.join("memory.current"), format!("{}\n", 3 * G)).unwrap();
        drop(pool.try_acquire(&req).unwrap().expect("initial fits"));
        drop(pool.try_acquire_retry(&req).unwrap().expect("retry fits"));
        drop(
            pool.try_acquire_guarded(stale_room, 2 * G, "bulk eval")
                .expect("guarded fits"),
        );

        // Missing or unreadable peer cgroup while cgroups exist must fail closed.
        fs::remove_file(peer_proc.join("cgroup")).unwrap();
        let timed_req = Admit {
            room: &stale_room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 4,
            wait_elapsed: Duration::from_secs(5),
            max_wait: Duration::from_secs(5),
        };
        assert_eq!(
            pool.try_acquire(&timed_req).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert_eq!(
            pool.try_acquire_retry(&timed_req).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        assert!(
            pool.try_acquire_guarded(stale_room, 2 * G, "bulk eval")
                .is_err()
        );
    }
}
