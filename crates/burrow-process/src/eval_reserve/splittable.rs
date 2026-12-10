//! Pool key derivation and wire-compatible splittable-batch admission.

use std::{io, path::Path, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

use super::{
    Admit, LOCK_TIMEOUT, LeaseGuard, Pool, RESERVE, acquire_lock_timeout, admit_decision,
    current_creds, daemon, dir::Backend, guarded_admit_decision, now_ms, process_start_ticks,
    server,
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
        match server::send_request(sock, &splittable_req, LOCK_TIMEOUT)? {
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
        let timed_out_err = match server::send_request(sock, &try_req, LOCK_TIMEOUT)? {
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
        match server::send_request(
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
        match server::send_request(sock, &retry_req, LOCK_TIMEOUT)? {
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
    match server::send_request(sock, &daemon::Request::UnspentCommitments, LOCK_TIMEOUT)? {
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
#[path = "splittable_tests.rs"]
mod tests;
