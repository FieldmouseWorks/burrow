//! Pool key derivation and wire-compatible splittable-batch admission.

use std::{io, path::Path, sync::Arc};

use super::{
    Admit, LOCK_TIMEOUT, LeaseGuard, Pool, RESERVE, acquire_lock_timeout, admit_decision,
    current_creds, daemon, dir::Backend, guarded_admit_decision, now_ms, process_start_ticks,
};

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
        // Preserve wire compatibility with deployed daemons: reuse TryAcquire,
        // UnspentCommitments, and TryAcquireGuarded without new Request tags.
        let room = (req.room)().ok();
        let try_req = daemon::Request::TryAcquire {
            key: self.key.clone(),
            headroom: req.headroom,
            busy_local: req.busy_local,
            side_cap: req.side_cap,
            wait_elapsed_ms: req.wait_elapsed.as_millis() as u64,
            max_wait_ms: req.max_wait.as_millis() as u64,
            room,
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
            other => {
                return Err(io::Error::other(format!(
                    "unexpected coordinator reply: {other:?}"
                )));
            }
        };

        if req.busy_local > 0 {
            return Ok(SplittableAdmit::Wait);
        }

        let active_leases =
            match daemon::send_request(sock, &daemon::Request::UnspentCommitments, LOCK_TIMEOUT)? {
                daemon::Response::Commitments { active_leases, .. } => active_leases,
                other => return Err(daemon_reply_err(other)),
            };

        if active_leases > 0 {
            return match timed_out_err {
                Some(err) => Err(err),
                None => Ok(SplittableAdmit::Wait),
            };
        }

        let client_room = match (req.room)() {
            Ok(r) => r,
            Err(e) => {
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
                Ok(SplittableAdmit::Acquired(LeaseGuard::new(self.clone(), id)))
            }
            daemon::Response::Refused { message } => Ok(SplittableAdmit::Refused(message)),
            other => Err(daemon_reply_err(other)),
        }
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
    use std::path::PathBuf;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::thread;
    use std::time::{Duration, Instant};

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
    fn try_acquire_splittable_socket_acquires_if_room_frees_before_guarded_check() {
        let backend = socket_backend("repo:apart");
        let batch = backend.pool().with_key("repo:batch:8".into());
        let calls = AtomicUsize::new(0);
        let dynamic_room = || {
            // 1st call (TryAcquire) sees tight room -> daemon returns Wait with active_leases=0;
            // 2nd call (TryAcquireGuarded) sees sufficient room -> atomically Acquired.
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
