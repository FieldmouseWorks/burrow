//! Pool key derivation and wire-compatible splittable-batch admission.

use std::{io, path::Path, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

use super::{
    Admit, LOCK_TIMEOUT, LeaseGuard, Pool, RESERVE, acquire_lock_timeout, admit_decision,
    current_creds, daemon, dir::Backend, guarded_admit_decision, now_ms, process_start_ticks,
};

/// Wire payload for atomic splittable admission on the coordinator socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SplittableRequest {
    pub(super) key: String,
    pub(super) headroom: i128,
    pub(super) busy_local: usize,
    pub(super) side_cap: usize,
    pub(super) wait_elapsed_ms: u64,
    pub(super) max_wait_ms: u64,
    pub(super) what: String,
    #[serde(default)]
    pub(super) room: Option<i128>,
}

/// Handles [`daemon::Request::TryAcquireSplittable`] atomically under the
/// coordinator's state lock, mirroring the local `Dir`/`Memory` admission path.
pub(super) fn handle_try_acquire_splittable(
    state: &mut daemon::DaemonState,
    peer: daemon::PeerCred,
    req: SplittableRequest,
    now: u64,
) -> daemon::Response {
    if let Err(resp) =
        daemon::validate_key(&req.key).and_then(|()| state.check_lease_caps(peer.uid))
    {
        return resp;
    }
    if req.busy_local >= req.side_cap && req.busy_local > 0 {
        return daemon::Response::Wait;
    }
    let (room, eff_headroom, min_reserve) =
        state.resolve_room_and_headroom(peer, req.room, req.headroom);
    if req.busy_local == 0 && state.leases.leases.is_empty() {
        return match guarded_admit_decision(
            &state.leases,
            &state.peaks,
            &req.key,
            room,
            eff_headroom,
            &req.what,
            true,
            min_reserve,
        ) {
            Ok(expected) => state.insert_lease(peer, &req.key, expected, now),
            Err(message) => daemon::Response::Refused { message },
        };
    }
    match admit_decision(
        &state.leases,
        &state.peaks,
        &req.key,
        &room,
        eff_headroom,
        req.busy_local,
        Duration::from_millis(req.wait_elapsed_ms),
        Duration::from_millis(req.max_wait_ms),
        true,
        min_reserve,
    ) {
        Ok(Some(expected)) => state.insert_lease(peer, &req.key, expected, now),
        Ok(None) => daemon::Response::Wait,
        Err(e) => daemon::io_err_response(&e),
    }
}

/// Result of trying to admit one splittable evaluation batch.
#[derive(Debug)]
pub enum SplittableAdmit {
    /// Lease acquired; caller may evaluate the batch at its current size.
    Acquired(LeaseGuard),
    /// Another lease or local evaluation is active and memory is currently
    /// insufficient; caller should wait and retry.
    Wait,
    /// No other lease or local evaluation is active on a shared pool and
    /// available memory cannot satisfy the reserve + headroom; caller should
    /// split the batch instead of waiting until `max_wait`.
    Refused(String),
}

enum LocalSplittableOutcome {
    Acquired(String),
    Wait,
    Refused(String),
}

impl Pool {
    /// Returns a pool handle sharing this pool's underlying reservation backend
    /// and shared-host mode under a distinct learned-peak `key`.
    pub fn with_key(&self, key: String) -> Self {
        Self {
            key,
            backend: Arc::clone(&self.backend),
            shared: self.shared,
        }
    }

    /// Tries to reserve memory for a splittable evaluation batch.
    ///
    /// Unlike [`Self::try_acquire`], when the pool is shared, `busy_local == 0`,
    /// no other leases are active, and `room - expected < headroom` (or `room`
    /// is unknown), this returns [`SplittableAdmit::Refused`] immediately so the
    /// caller can split the batch instead of waiting until `max_wait`. When
    /// another lease or local evaluation is active, it returns
    /// [`SplittableAdmit::Wait`] (failing closed with
    /// [`io::ErrorKind::TimedOut`] at `req.max_wait` when `busy_local == 0`).
    pub fn try_acquire_splittable(
        &self,
        req: &Admit<'_>,
        what: &str,
    ) -> io::Result<SplittableAdmit> {
        if req.busy_local >= req.side_cap && req.busy_local > 0 {
            return Ok(SplittableAdmit::Wait);
        }
        if let Backend::Socket(sock) = &*self.backend {
            return self.try_acquire_splittable_socket(sock, req, what);
        }
        let pid = std::process::id();
        let start = process_start_ticks(pid).unwrap_or(0);
        let owner_uid = current_creds().map(|c| c.euid);
        let now = now_ms();
        let lock_timeout = acquire_lock_timeout(req);
        let outcome = self.with_state_timeout(true, lock_timeout, |leases, peaks| {
            let room = (req.room)();
            let expected = if self.shared && req.busy_local == 0 && leases.leases.is_empty() {
                match guarded_admit_decision(
                    leases,
                    peaks,
                    &self.key,
                    room,
                    req.headroom,
                    what,
                    true,
                    RESERVE,
                ) {
                    Ok(expected) => expected,
                    Err(msg) => return Ok(LocalSplittableOutcome::Refused(msg)),
                }
            } else {
                match admit_decision(
                    leases,
                    peaks,
                    &self.key,
                    &room,
                    req.headroom,
                    req.busy_local,
                    req.wait_elapsed,
                    req.max_wait,
                    self.shared,
                    RESERVE,
                )? {
                    Some(expected) => expected,
                    None => return Ok(LocalSplittableOutcome::Wait),
                }
            };
            let id = self.push_lease(leases, expected, pid, start, owner_uid, now);
            Ok(LocalSplittableOutcome::Acquired(id))
        })?;
        Ok(match outcome {
            LocalSplittableOutcome::Acquired(id) => {
                SplittableAdmit::Acquired(LeaseGuard::new(self.clone(), id))
            }
            LocalSplittableOutcome::Wait => SplittableAdmit::Wait,
            LocalSplittableOutcome::Refused(msg) => SplittableAdmit::Refused(msg),
        })
    }

    fn try_acquire_splittable_socket(
        &self,
        sock: &Path,
        req: &Admit<'_>,
        what: &str,
    ) -> io::Result<SplittableAdmit> {
        let room = (req.room)().ok();
        let splittable_req = daemon::Request::TryAcquireSplittable(SplittableRequest {
            key: self.key.clone(),
            headroom: req.headroom,
            busy_local: req.busy_local,
            side_cap: req.side_cap,
            wait_elapsed_ms: req.wait_elapsed.as_millis() as u64,
            max_wait_ms: req.max_wait.as_millis() as u64,
            what: what.to_owned(),
            room,
        });
        match daemon::send_request(sock, &splittable_req, LOCK_TIMEOUT)? {
            daemon::Response::Acquired { id } => {
                Ok(SplittableAdmit::Acquired(LeaseGuard::new(self.clone(), id)))
            }
            daemon::Response::Refused { message } => Ok(SplittableAdmit::Refused(message)),
            daemon::Response::Wait => Ok(SplittableAdmit::Wait),
            daemon::Response::Error { kind, message } => {
                let err_kind = daemon::parse_error_kind(&kind);
                if err_kind == io::ErrorKind::InvalidData {
                    self.try_acquire_splittable_legacy(sock, req, what, room)
                } else {
                    Err(io::Error::new(err_kind, message))
                }
            }
            other => Err(daemon_reply_err(other)),
        }
    }

    fn try_acquire_splittable_legacy(
        &self,
        sock: &Path,
        req: &Admit<'_>,
        what: &str,
        initial_room: Option<i128>,
    ) -> io::Result<SplittableAdmit> {
        let try_req = daemon::Request::TryAcquire {
            key: self.key.clone(),
            headroom: req.headroom,
            busy_local: req.busy_local,
            side_cap: req.side_cap,
            wait_elapsed_ms: req.wait_elapsed.as_millis() as u64,
            max_wait_ms: req.max_wait.as_millis() as u64,
            room: initial_room,
        };
        let timed_out_err = match daemon::send_request(sock, &try_req, LOCK_TIMEOUT)? {
            daemon::Response::Acquired { id } => {
                return Ok(SplittableAdmit::Acquired(LeaseGuard::new(self.clone(), id)));
            }
            daemon::Response::Refused { message } => {
                return Ok(SplittableAdmit::Refused(message));
            }
            daemon::Response::Wait => None,
            daemon::Response::Error { kind, message } => {
                let err_kind = daemon::parse_error_kind(&kind);
                if err_kind == io::ErrorKind::TimedOut && req.busy_local == 0 {
                    Some(io::Error::new(err_kind, message))
                } else {
                    return Err(io::Error::new(err_kind, message));
                }
            }
            other => return Err(daemon_reply_err(other)),
        };

        if req.busy_local > 0 {
            return Ok(SplittableAdmit::Wait);
        }

        if active_lease_count(sock)? > 0 {
            return wait_or_timed_out(timed_out_err);
        }

        let client_room = match (req.room)() {
            Ok(r) => r,
            Err(e) => {
                if active_lease_count(sock)? > 0 {
                    return wait_or_timed_out(timed_out_err);
                }
                return Ok(SplittableAdmit::Refused(format!(
                    "{what}: memory limit is unknown ({e})"
                )));
            }
        };
        match daemon::send_request(
            sock,
            &daemon::Request::TryAcquireGuarded {
                key: self.key.clone(),
                headroom: req.headroom,
                what: what.to_owned(),
                room: Some(client_room),
            },
            LOCK_TIMEOUT,
        )? {
            daemon::Response::Acquired { id } => {
                let guard = LeaseGuard::new(self.clone(), id);
                if guard.has_other_active_leases() {
                    drop(guard);
                    return self.retry_try_acquire_after_race(
                        sock,
                        req,
                        client_room,
                        timed_out_err,
                    );
                }
                Ok(SplittableAdmit::Acquired(guard))
            }
            daemon::Response::Refused { message } => {
                if active_lease_count(sock)? > 0 {
                    return wait_or_timed_out(timed_out_err);
                }
                Ok(SplittableAdmit::Refused(message))
            }
            other => Err(daemon_reply_err(other)),
        }
    }

    fn retry_try_acquire_after_race(
        &self,
        sock: &Path,
        req: &Admit<'_>,
        client_room: i128,
        timed_out_err: Option<io::Error>,
    ) -> io::Result<SplittableAdmit> {
        let retry_req = daemon::Request::TryAcquire {
            key: self.key.clone(),
            headroom: req.headroom,
            busy_local: req.busy_local,
            side_cap: req.side_cap,
            wait_elapsed_ms: req.wait_elapsed.as_millis() as u64,
            max_wait_ms: req.max_wait.as_millis() as u64,
            room: Some(client_room),
        };
        match daemon::send_request(sock, &retry_req, LOCK_TIMEOUT)? {
            daemon::Response::Acquired { id } => {
                Ok(SplittableAdmit::Acquired(LeaseGuard::new(self.clone(), id)))
            }
            daemon::Response::Refused { message } => Ok(SplittableAdmit::Refused(message)),
            daemon::Response::Wait => wait_or_timed_out(timed_out_err),
            other => Err(daemon_reply_err(other)),
        }
    }
}

fn active_lease_count(sock: &Path) -> io::Result<usize> {
    match daemon::send_request(sock, &daemon::Request::UnspentCommitments, LOCK_TIMEOUT)? {
        daemon::Response::Commitments { active_leases, .. } => Ok(active_leases),
        other => Err(daemon_reply_err(other)),
    }
}

fn wait_or_timed_out(timed_out_err: Option<io::Error>) -> io::Result<SplittableAdmit> {
    match timed_out_err {
        Some(err) => Err(err),
        None => Ok(SplittableAdmit::Wait),
    }
}

fn daemon_reply_err(resp: daemon::Response) -> io::Error {
    match resp {
        daemon::Response::Error { kind, message } => {
            io::Error::new(daemon::parse_error_kind(&kind), message)
        }
        other => io::Error::other(format!("unexpected coordinator reply: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval_reserve::MemoryState;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::{
        Barrier, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::thread;
    use std::time::{Duration, Instant};

    type LegacyHook = Arc<dyn Fn(&daemon::Request, &mut daemon::DaemonState) + Send + Sync>;

    fn start_legacy_daemon(socket: PathBuf, state_dir: PathBuf, hook: LegacyHook) -> RunningDaemon {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let ready_bg = ready.clone();
        let sock_bg = socket.clone();
        let handle = thread::spawn(move || {
            let cfg = daemon::DaemonConfig {
                trust_client_room: true,
                ..daemon::DaemonConfig::default()
            };
            let state = Arc::new(Mutex::new(
                daemon::DaemonState::open(&state_dir, cfg).unwrap(),
            ));
            if let Some(parent) = sock_bg.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let _ = fs::remove_file(&sock_bg);
            let listener = UnixListener::bind(&sock_bg).unwrap();
            listener.set_nonblocking(true).unwrap();
            ready_bg.store(true, Ordering::Release);
            let uid = current_creds().map_or(0, |c| c.euid);
            let peer = daemon::PeerCred {
                pid: std::process::id(),
                uid,
            };
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let read_stream = stream.try_clone().unwrap();
                        let mut reader = BufReader::new(read_stream);
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            continue;
                        }
                        let trimmed = line.trim_end();
                        let resp = match serde_json::from_str::<serde_json::Value>(trimmed) {
                            Ok(val)
                                if val
                                    .as_object()
                                    .is_some_and(|m| m.contains_key("try_acquire_splittable")) =>
                            {
                                daemon::Response::Error {
                                    kind: "invalid_data".to_owned(),
                                    message: "malformed evaluation request: unknown variant `try_acquire_splittable`".to_owned(),
                                }
                            }
                            _ => match serde_json::from_str::<daemon::Request>(trimmed) {
                                Ok(req) => {
                                    let mut guard = state.lock().unwrap();
                                    hook(&req, &mut guard);
                                    guard.handle(peer, req)
                                }
                                Err(e) => daemon::Response::Error {
                                    kind: "invalid_data".to_owned(),
                                    message: format!("malformed evaluation request: {e}"),
                                },
                            },
                        };
                        let mut encoded = serde_json::to_vec(&resp).unwrap();
                        encoded.push(b'\n');
                        let _ = stream.write_all(&encoded);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => panic!("legacy test listener failed: {e}"),
                }
            }
            let _ = fs::remove_file(&sock_bg);
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if ready.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.load(Ordering::Acquire), "legacy daemon socket ready");
        RunningDaemon {
            stop,
            handle: Some(handle),
        }
    }

    fn legacy_socket_backend(key: &str, hook: LegacyHook) -> TestBackend {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("run/reserve.sock");
        let state = tmp.path().join("state");
        let daemon = start_legacy_daemon(sock.clone(), state, hook);
        let pool = Pool::at_socket(sock, key.to_owned());
        TestBackend::Socket {
            _tmp: tmp,
            _daemon: daemon,
            pool,
        }
    }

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

    fn start_daemon(socket: PathBuf, state_dir: PathBuf) -> RunningDaemon {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let ready_bg = ready.clone();
        let sock_bg = socket.clone();
        let cfg = daemon::DaemonConfig {
            trust_client_room: true,
            ..daemon::DaemonConfig::default()
        };
        let handle = thread::spawn(move || {
            daemon::serve_with_stop(&sock_bg, &state_dir, cfg, Some(&stop_bg), Some(&ready_bg))
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if ready.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.load(Ordering::Acquire), "daemon socket ready");
        assert!(
            daemon::validate_socket_path(&socket).is_ok(),
            "daemon socket valid"
        );
        RunningDaemon {
            stop,
            handle: Some(handle),
        }
    }

    enum TestBackend {
        MemoryShared(Pool),
        MemoryEphemeral(Pool),
        Dir {
            _tmp: tempfile::TempDir,
            pool: Pool,
        },
        Socket {
            _tmp: tempfile::TempDir,
            _daemon: RunningDaemon,
            pool: Pool,
        },
    }

    impl TestBackend {
        fn pool(&self) -> &Pool {
            match self {
                Self::MemoryShared(p)
                | Self::MemoryEphemeral(p)
                | Self::Dir { pool: p, .. }
                | Self::Socket { pool: p, .. } => p,
            }
        }
    }

    fn memory_shared(key: &str) -> TestBackend {
        TestBackend::MemoryShared(Pool {
            key: key.to_owned(),
            backend: Arc::new(Backend::Memory(Mutex::new(MemoryState::default()))),
            shared: true,
        })
    }

    fn memory_ephemeral(key: &str) -> TestBackend {
        TestBackend::MemoryEphemeral(Pool::ephemeral(key.to_owned()))
    }

    fn dir_backend(key: &str) -> TestBackend {
        let tmp = tempfile::tempdir().unwrap();
        let pool = Pool::in_dir(tmp.path().to_path_buf(), key.to_owned());
        TestBackend::Dir { _tmp: tmp, pool }
    }

    fn socket_backend(key: &str) -> TestBackend {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("run/reserve.sock");
        let state = tmp.path().join("state");
        let daemon = start_daemon(sock.clone(), state);
        let pool = Pool::at_socket(sock, key.to_owned());
        TestBackend::Socket {
            _tmp: tmp,
            _daemon: daemon,
            pool,
        }
    }

    fn all_backends(key: &str) -> Vec<(&'static str, TestBackend)> {
        vec![
            ("memory_shared", memory_shared(key)),
            ("memory_ephemeral", memory_ephemeral(key)),
            ("dir", dir_backend(key)),
            ("socket", socket_backend(key)),
        ]
    }

    fn shared_backends(key: &str) -> Vec<(&'static str, TestBackend)> {
        vec![
            ("memory_shared", memory_shared(key)),
            ("dir", dir_backend(key)),
            ("socket", socket_backend(key)),
        ]
    }

    fn admit(room: &dyn Fn() -> Result<i128, String>, max_wait: Duration) -> Admit<'_> {
        Admit {
            room,
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed: Duration::ZERO,
            max_wait,
        }
    }

    #[test]
    fn with_key_shares_leases_and_isolates_peaks_across_backends() {
        for (name, backend) in all_backends("repo:apart") {
            let base = backend.pool();
            let batch_8 = base.with_key("repo:batch:8".into());
            let batch_4 = base.with_key("repo:batch:4".into());
            assert_eq!(batch_8.is_shared(), base.is_shared(), "{name}");
            assert_eq!(batch_4.is_shared(), base.is_shared(), "{name}");

            // Record a 6G peak on batch_8 and verify base and batch_4 remain unseen.
            let roomy = || Ok(20 * G);
            let l8 = batch_8
                .try_acquire(&admit(&roomy, Duration::from_secs(5)))
                .unwrap()
                .expect(name);
            l8.record_peak(6 * G);
            drop(l8);
            assert_eq!(batch_8.expected(), Some(6 * G), "{name}");
            assert_eq!(base.expected(), None, "{name}");
            assert_eq!(batch_4.expected(), None, "{name}");

            // Active lease on batch_8 counts against batch_4's available room.
            let held_8 = batch_8
                .try_acquire(&admit(&roomy, Duration::from_secs(5)))
                .unwrap()
                .expect(name);
            assert!(!held_8.has_other_active_leases(), "{name}");

            let tight = || Ok(10 * G);
            assert!(
                matches!(
                    batch_4
                        .try_acquire_splittable(&admit(&tight, Duration::from_secs(5)), "batch")
                        .unwrap(),
                    SplittableAdmit::Wait
                ),
                "{name}: expected Wait when batch_8 holds 6G out of 10G"
            );

            // When room fits both 6G (batch_8) + 4G (batch_4) + 2G headroom, both coexist.
            let SplittableAdmit::Acquired(held_4) = batch_4
                .try_acquire_splittable(&admit(&roomy, Duration::from_secs(5)), "batch")
                .unwrap()
            else {
                panic!("{name}: expected Acquired when room is 20G");
            };
            assert!(held_8.has_other_active_leases(), "{name}");
            assert!(held_4.has_other_active_leases(), "{name}");
        }
    }

    #[test]
    fn try_acquire_splittable_waits_while_another_lease_or_local_work_is_active() {
        for (name, backend) in all_backends("repo:apart") {
            let base = backend.pool();
            let batch = base.with_key("repo:batch:8".into());
            let roomy = || Ok(16 * G);
            let tight = || Ok(3 * G);
            let unreadable = || Err("meminfo missing".to_owned());

            // 1. Another active machine lease forces Wait even when room is tight or unreadable.
            let holder = base
                .try_acquire(&admit(&roomy, Duration::from_secs(5)))
                .unwrap()
                .expect(name);
            assert!(
                matches!(
                    batch
                        .try_acquire_splittable(&admit(&tight, Duration::from_secs(5)), "batch")
                        .unwrap(),
                    SplittableAdmit::Wait
                ),
                "{name}: active lease + tight room must Wait"
            );
            assert!(
                matches!(
                    batch
                        .try_acquire_splittable(
                            &admit(&unreadable, Duration::from_secs(5)),
                            "batch"
                        )
                        .unwrap(),
                    SplittableAdmit::Wait
                ),
                "{name}: active lease + unreadable room must Wait"
            );
            let timed_out = batch
                .try_acquire_splittable(&admit(&tight, Duration::ZERO), "batch")
                .unwrap_err();
            assert_eq!(
                timed_out.kind(),
                io::ErrorKind::TimedOut,
                "{name}: active lease at max_wait must fail closed with TimedOut"
            );
            drop(holder);

            // 2. Local busy work (busy_local > 0) forces Wait on an empty pool when room is tight.
            let local_busy = Admit {
                room: &tight,
                headroom: 2 * G,
                busy_local: 1,
                side_cap: 2,
                wait_elapsed: Duration::ZERO,
                max_wait: Duration::from_secs(5),
            };
            assert!(
                matches!(
                    batch.try_acquire_splittable(&local_busy, "batch").unwrap(),
                    SplittableAdmit::Wait
                ),
                "{name}: busy_local > 0 + tight room must Wait"
            );
        }
    }

    #[test]
    fn try_acquire_splittable_refuses_immediately_on_empty_shared_pool_when_tight() {
        for (name, backend) in shared_backends("repo:apart") {
            let batch = backend.pool().with_key("repo:batch:8".into());
            let tight_default = || Ok(5 * G);
            let unreadable = || Err("no meminfo".to_owned());

            // Even with a 30-minute max_wait (and with max_wait == 0), refusal is immediate.
            for wait in [Duration::from_secs(30 * 60), Duration::ZERO] {
                let started = Instant::now();
                let res = batch
                    .try_acquire_splittable(&admit(&tight_default, wait), "batch eval")
                    .unwrap();
                assert!(started.elapsed() < Duration::from_secs(1), "{name}");
                match res {
                    SplittableAdmit::Refused(msg) => {
                        assert!(msg.contains("batch eval"), "{name}: {msg}");
                        assert!(msg.contains("under 4G reserve"), "{name}: {msg}");
                    }
                    other => panic!("{name}: expected Refused, got {other:?}"),
                }
            }

            // Unreadable room on an empty shared pool also refuses immediately.
            let res = batch
                .try_acquire_splittable(
                    &admit(&unreadable, Duration::from_secs(30 * 60)),
                    "batch eval",
                )
                .unwrap();
            match res {
                SplittableAdmit::Refused(msg) => {
                    assert!(msg.contains("memory limit is unknown"), "{name}: {msg}");
                }
                other => panic!("{name}: expected Refused on unreadable room, got {other:?}"),
            }

            // Learned peak (6G) is respected when computing room - expected < headroom.
            let roomy = || Ok(20 * G);
            let SplittableAdmit::Acquired(guard) = batch
                .try_acquire_splittable(&admit(&roomy, Duration::from_secs(5)), "batch eval")
                .unwrap()
            else {
                panic!("{name}: expected Acquired");
            };
            guard.record_peak(6 * G);
            drop(guard);

            let tight_for_6g = || Ok(7 * G);
            match batch
                .try_acquire_splittable(&admit(&tight_for_6g, Duration::from_secs(5)), "batch eval")
                .unwrap()
            {
                SplittableAdmit::Refused(msg) => {
                    assert!(msg.contains("under 6G reserve"), "{name}: {msg}");
                }
                other => panic!("{name}: expected Refused for 6G peak, got {other:?}"),
            }
        }
    }

    #[test]
    fn try_acquire_splittable_socket_evaluates_room_once_atomically() {
        let backend = socket_backend("repo:apart");
        let batch = backend.pool().with_key("repo:batch:8".into());
        let calls = AtomicUsize::new(0);
        let dynamic_room = || {
            calls.fetch_add(1, Ordering::AcqRel);
            Ok(5 * G)
        };
        let res = batch
            .try_acquire_splittable(&admit(&dynamic_room, Duration::from_secs(5)), "batch eval")
            .unwrap();
        assert!(matches!(res, SplittableAdmit::Refused(_)));
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn try_acquire_splittable_legacy_acquires_if_room_frees_before_guarded_check() {
        let backend = legacy_socket_backend("repo:apart", Arc::new(|_, _| {}));
        let batch = backend.pool().with_key("repo:batch:8".into());
        let calls = AtomicUsize::new(0);
        let dynamic_room = || {
            // 1st call (TryAcquire) sees tight room -> legacy daemon returns Wait with active_leases=0;
            // 2nd call (TryAcquireGuarded) sees sufficient room -> Acquired.
            if calls.fetch_add(1, Ordering::AcqRel) == 0 {
                Ok(5 * G)
            } else {
                Ok(10 * G)
            }
        };
        let res = batch
            .try_acquire_splittable(&admit(&dynamic_room, Duration::from_secs(5)), "batch eval")
            .unwrap();
        assert!(matches!(res, SplittableAdmit::Acquired(_)));
        assert_eq!(calls.load(Ordering::Acquire), 2);
    }

    #[test]
    fn try_acquire_splittable_socket_serializes_concurrent_cold_key_clients() {
        let backend = socket_backend("repo:apart");
        let pool = backend.pool().with_key("repo:cold-race:8".into());
        for wait in [Duration::from_secs(5), Duration::ZERO] {
            let barrier = Arc::new(Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let p = pool.clone();
                    let b = barrier.clone();
                    thread::spawn(move || {
                        let roomy = || Ok(32 * G);
                        b.wait();
                        p.try_acquire_splittable(&admit(&roomy, wait), "cold race")
                    })
                })
                .collect();
            let mut acquired = Vec::new();
            let mut waited = 0;
            let mut timed_out = 0;
            for h in handles {
                match h.join().unwrap() {
                    Ok(SplittableAdmit::Acquired(g)) => acquired.push(g),
                    Ok(SplittableAdmit::Wait) => waited += 1,
                    Ok(SplittableAdmit::Refused(msg)) => {
                        panic!("unexpected Refused during concurrent cold race: {msg}")
                    }
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => timed_out += 1,
                    Err(e) => panic!("unexpected error: {e}"),
                }
            }
            assert_eq!(acquired.len(), 1, "exactly one cold probe may run");
            if wait.is_zero() {
                assert_eq!(timed_out, 1);
            } else {
                assert_eq!(waited, 1);
            }
            drop(acquired);
        }

        // Once the cold key records a peak, two concurrent clients both fit in 32G.
        let roomy = || Ok(32 * G);
        let SplittableAdmit::Acquired(first) = pool
            .try_acquire_splittable(&admit(&roomy, Duration::from_secs(5)), "warm")
            .unwrap()
        else {
            panic!("expected Acquired");
        };
        first.record_peak(4 * G);
        let SplittableAdmit::Acquired(_second) = pool
            .try_acquire_splittable(&admit(&roomy, Duration::from_secs(5)), "warm")
            .unwrap()
        else {
            panic!("warmed key must admit second concurrent client when room fits");
        };
    }

    #[test]
    fn try_acquire_splittable_socket_never_refuses_under_concurrent_tight_room_race() {
        let backend = socket_backend("repo:apart");
        let warm = backend.pool().with_key("repo:tight-race:8".into());
        let roomy = || Ok(32 * G);
        let SplittableAdmit::Acquired(seed) = warm
            .try_acquire_splittable(&admit(&roomy, Duration::from_secs(5)), "seed")
            .unwrap()
        else {
            panic!("seed acquire");
        };
        seed.record_peak(8 * G);
        drop(seed);

        for wait in [Duration::from_secs(5), Duration::ZERO] {
            let barrier = Arc::new(Barrier::new(2));
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let p = warm.clone();
                    let b = barrier.clone();
                    thread::spawn(move || {
                        // 16G fits one 8G batch + 2G headroom, never two.
                        let fit_one = || Ok(16 * G);
                        b.wait();
                        p.try_acquire_splittable(&admit(&fit_one, wait), "tight race")
                    })
                })
                .collect();
            let mut acquired = Vec::new();
            let mut waited = 0;
            let mut timed_out = 0;
            for h in handles {
                match h.join().unwrap() {
                    Ok(SplittableAdmit::Acquired(g)) => acquired.push(g),
                    Ok(SplittableAdmit::Wait) => waited += 1,
                    Ok(SplittableAdmit::Refused(msg)) => {
                        panic!("concurrent lease must not emit Refused: {msg}")
                    }
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => timed_out += 1,
                    Err(e) => panic!("unexpected error: {e}"),
                }
            }
            assert_eq!(acquired.len(), 1);
            if wait.is_zero() {
                assert_eq!(timed_out, 1);
            } else {
                assert_eq!(waited, 1);
            }
            drop(acquired);
        }
    }

    #[test]
    fn handle_try_acquire_splittable_non_trusting_covers_tight_cold_and_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().join("state");
        let meminfo = tmp.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 5242880 kB\n",
        )
        .unwrap();
        let mut daemon = daemon::DaemonState::open(
            &state_dir,
            daemon::DaemonConfig {
                trust_client_room: false,
                meminfo_path: Some(meminfo.clone()),
                proc_root: None,
            },
        )
        .unwrap();
        let alice = daemon::PeerCred {
            pid: std::process::id(),
            uid: 61_300,
        };
        let bob = daemon::PeerCred {
            pid: std::process::id(),
            uid: 61_301,
        };
        let req = |key: &str, max_wait_ms: u64, room: Option<i128>| SplittableRequest {
            key: key.to_owned(),
            headroom: 2 * G,
            busy_local: 0,
            side_cap: 2,
            wait_elapsed_ms: 0,
            max_wait_ms,
            what: "batch".to_owned(),
            room,
        };

        // 1. Tight empty pool refuses immediately regardless of max_wait.
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, alice, req("cold:1", 5000, Some(32 * G)), 1),
            daemon::Response::Refused { .. }
        ));
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, alice, req("cold:1", 0, Some(32 * G)), 1),
            daemon::Response::Refused { .. }
        ));

        // 2. Unreadable room (caller room None) on empty pool refuses immediately.
        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 33554432 kB\n",
        )
        .unwrap();
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, alice, req("cold:1", 5000, None), 1),
            daemon::Response::Refused { .. }
        ));

        // 3. Unseen key admitted once, then second client on same unseen key waits / times out.
        let daemon::Response::Acquired { id: holder } =
            handle_try_acquire_splittable(&mut daemon, alice, req("cold:1", 5000, Some(32 * G)), 2)
        else {
            panic!("expected first cold key acquire");
        };
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, bob, req("cold:1", 5000, Some(32 * G)), 3),
            daemon::Response::Wait
        ));
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, bob, req("cold:1", 0, Some(32 * G)), 3),
            daemon::Response::Error { ref kind, .. } if kind == "timed_out"
        ));

        // 4. While holder is active, unreadable room and tight room wait / time out (never Refused).
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, bob, req("other:1", 5000, None), 3),
            daemon::Response::Wait
        ));
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, bob, req("other:1", 0, None), 3),
            daemon::Response::Error { ref kind, .. } if kind == "timed_out"
        ));
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, bob, req("other:1", 5000, Some(4 * G)), 3),
            daemon::Response::Wait
        ));
        assert!(matches!(
            handle_try_acquire_splittable(&mut daemon, bob, req("other:1", 0, Some(4 * G)), 3),
            daemon::Response::Error { ref kind, .. } if kind == "timed_out"
        ));

        let _ = daemon.handle(alice, daemon::Request::Release { id: holder });
    }

    #[test]
    fn try_acquire_splittable_legacy_blocks_toctou_cold_key_double_admission() {
        for wait in [Duration::from_secs(5), Duration::ZERO] {
            let phase = Arc::new(AtomicUsize::new(0));
            let phase_hook = phase.clone();
            let peer_bob = daemon::PeerCred {
                pid: std::process::id(),
                uid: 61_401,
            };
            let hook: LegacyHook = Arc::new(move |req, state| {
                if matches!(req, daemon::Request::TryAcquireGuarded { .. })
                    && phase_hook
                        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    // Race: Bob acquires the same unseen key before Alice's TryAcquireGuarded!
                    let resp = state.handle(
                        peer_bob,
                        daemon::Request::TryAcquire {
                            key: "repo:cold-toctou".into(),
                            headroom: 2 * G,
                            busy_local: 0,
                            side_cap: 2,
                            wait_elapsed_ms: 0,
                            max_wait_ms: 5000,
                            room: Some(32 * G),
                        },
                    );
                    assert!(matches!(resp, daemon::Response::Acquired { .. }));
                }
            });
            let backend = legacy_socket_backend("repo:apart", hook);
            let pool = backend.pool().with_key("repo:cold-toctou".into());
            let calls = AtomicUsize::new(0);
            let room = || {
                if calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    Ok(5 * G)
                } else {
                    Ok(32 * G)
                }
            };

            let res = pool.try_acquire_splittable(&admit(&room, wait), "cold toctou");
            if wait.is_zero() {
                let err = res.expect_err("expected TimedOut when Bob holds same unseen key");
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            } else {
                assert!(
                    matches!(res.unwrap(), SplittableAdmit::Wait),
                    "expected Wait when Bob holds same unseen key"
                );
            }
            assert_eq!(phase.load(Ordering::Acquire), 1);
        }
    }

    #[test]
    fn try_acquire_splittable_legacy_admits_different_key_after_toctou_race() {
        let phase = Arc::new(AtomicUsize::new(0));
        let phase_hook = phase.clone();
        let peer_bob = daemon::PeerCred {
            pid: std::process::id(),
            uid: 61_403,
        };
        let hook: LegacyHook = Arc::new(move |req, state| {
            if matches!(req, daemon::Request::TryAcquireGuarded { .. })
                && phase_hook
                    .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let resp = state.handle(
                    peer_bob,
                    daemon::Request::TryAcquire {
                        key: "repo:other-key".into(),
                        headroom: 2 * G,
                        busy_local: 0,
                        side_cap: 2,
                        wait_elapsed_ms: 0,
                        max_wait_ms: 5000,
                        room: Some(32 * G),
                    },
                );
                assert!(matches!(resp, daemon::Response::Acquired { .. }));
            }
        });
        let backend = legacy_socket_backend("repo:apart", hook);
        let pool = backend.pool().with_key("repo:alice-key".into());
        let calls = AtomicUsize::new(0);
        let room = || {
            if calls.fetch_add(1, Ordering::AcqRel) == 0 {
                Ok(5 * G)
            } else {
                Ok(32 * G)
            }
        };
        let res = pool
            .try_acquire_splittable(&admit(&room, Duration::from_secs(5)), "different key race")
            .unwrap();
        assert!(matches!(res, SplittableAdmit::Acquired(_)));
        assert_eq!(phase.load(Ordering::Acquire), 1);
    }

    #[test]
    fn try_acquire_splittable_legacy_converts_toctou_refused_to_wait_or_timed_out() {
        for wait in [Duration::from_secs(5), Duration::ZERO] {
            let phase = Arc::new(AtomicUsize::new(0));
            let phase_hook = phase.clone();
            let peer_bob = daemon::PeerCred {
                pid: std::process::id(),
                uid: 61_402,
            };
            let hook: LegacyHook = Arc::new(move |req, state| {
                if matches!(req, daemon::Request::TryAcquireGuarded { .. })
                    && phase_hook
                        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    // Race: Bob acquires an 8G lease right after UnspentCommitments saw 0.
                    let resp = state.handle(
                        peer_bob,
                        daemon::Request::TryAcquire {
                            key: "repo:warm-toctou".into(),
                            headroom: 2 * G,
                            busy_local: 0,
                            side_cap: 2,
                            wait_elapsed_ms: 0,
                            max_wait_ms: 5000,
                            room: Some(16 * G),
                        },
                    );
                    assert!(matches!(resp, daemon::Response::Acquired { .. }));
                }
            });
            let backend = legacy_socket_backend("repo:apart", hook);
            let warm = backend.pool().with_key("repo:warm-toctou".into());
            let roomy = || Ok(32 * G);
            let SplittableAdmit::Acquired(seed) = warm
                .try_acquire_splittable(&admit(&roomy, Duration::from_secs(5)), "seed")
                .unwrap()
            else {
                panic!("seed acquire");
            };
            seed.record_peak(8 * G);
            drop(seed);

            let calls = AtomicUsize::new(0);
            let room = || {
                // 1st call (TryAcquire): 5G -> Wait (or TimedOut when max_wait == 0).
                // UnspentCommitments sees 0 -> 2nd call (TryAcquireGuarded): 16G ->
                // Bob's 8G race causes 16G - 8G - 8G < 2G -> Refused -> converted to Wait/TimedOut!
                if calls.fetch_add(1, Ordering::AcqRel) == 0 {
                    Ok(5 * G)
                } else {
                    Ok(16 * G)
                }
            };
            let res = warm.try_acquire_splittable(&admit(&room, wait), "warm toctou");
            if wait.is_zero() {
                let err = res.expect_err("expected TimedOut when Bob holds 8G out of 16G");
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            } else {
                assert!(
                    matches!(res.unwrap(), SplittableAdmit::Wait),
                    "expected Wait instead of spurious Refused when Bob holds 8G"
                );
            }
            assert_eq!(phase.load(Ordering::Acquire), 1);
        }
    }

    #[test]
    fn try_acquire_splittable_legacy_unreadable_room_waits_when_concurrent_lease_appears() {
        for wait in [Duration::from_secs(5), Duration::ZERO] {
            let backend = legacy_socket_backend("repo:apart", Arc::new(|_, _| {}));
            let pool = backend.pool().with_key("repo:unreadable-toctou".into());
            let peer_pool = backend.pool().with_key("repo:peer-holder".into());
            let calls = AtomicUsize::new(0);
            let held_guard = Mutex::new(None);
            let room = || {
                let n = calls.fetch_add(1, Ordering::AcqRel);
                if n == 1 {
                    // Race right after UnspentCommitments returned 0, before fallback Refused.
                    let g = peer_pool
                        .try_acquire(&admit(&|| Ok(32 * G), Duration::from_secs(5)))
                        .unwrap();
                    assert!(g.is_some());
                    *held_guard.lock().unwrap() = g;
                }
                Err("meminfo missing".to_owned())
            };
            let res = pool.try_acquire_splittable(&admit(&room, wait), "unreadable toctou");
            if wait.is_zero() {
                let err = res.expect_err("expected TimedOut when peer lease appeared");
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            } else {
                assert!(
                    matches!(res.unwrap(), SplittableAdmit::Wait),
                    "expected Wait when peer lease appeared"
                );
            }
            drop(held_guard);
        }
    }

    #[test]
    fn try_acquire_splittable_unshared_empty_pool_admits_lone_batch() {
        let backend = memory_ephemeral("repo:apart");
        let batch = backend.pool().with_key("repo:batch:8".into());
        let tight = || Ok(3 * G);
        let unreadable = || Err("no meminfo".to_owned());

        let SplittableAdmit::Acquired(guard) = batch
            .try_acquire_splittable(&admit(&tight, Duration::from_secs(5)), "batch eval")
            .unwrap()
        else {
            panic!("unshared empty pool must admit lone splittable batch even when tight");
        };

        // Once the lone batch holds a lease, a second tight attempt waits instead of admitting or refusing.
        assert!(matches!(
            batch
                .try_acquire_splittable(&admit(&tight, Duration::from_secs(5)), "batch eval")
                .unwrap(),
            SplittableAdmit::Wait
        ));
        drop(guard);

        // Unreadable room also admits when the unshared pool is empty.
        assert!(matches!(
            batch
                .try_acquire_splittable(&admit(&unreadable, Duration::from_secs(5)), "batch eval")
                .unwrap(),
            SplittableAdmit::Acquired(_)
        ));
    }
}
