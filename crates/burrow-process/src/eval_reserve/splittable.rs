//! Pool key derivation and wire-compatible splittable-batch admission.

use std::{io, path::Path, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

use super::{
    Admit, LOCK_TIMEOUT, LeaseFile, LeaseGuard, Pool, RESERVE, Viewer, acquire_lock_timeout,
    admit_decision, current_creds, daemon, dir::Backend, guarded_admit_decision, now_ms,
    peaks::PeakFile, process_start_ticks, server,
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

/// What a shared pool answers a splittable batch while nothing of the
/// caller's own runs (`busy_local == 0`).
enum SharedSplit {
    Admit(i128),
    Wait,
    Refuse(String),
}

/// A splittable batch on a shared pool with nothing of the caller's own
/// running: a second evaluation of an unseen key while another evaluation
/// of that key is still learning its first peak waits for it (two blind
/// runs of one unseen key could each need far more than the reserve), and
/// is refused once `max_wait` has passed, to be split rather than fail the
/// run. Any other is checked at once against the room the live leases leave
/// ([`guarded_admit_decision`] over `room - unspent`): admitted if it fits
/// with `headroom` to spare, refused if it doesn't or `room` is unknown, so
/// `batch::bisect` splits it rather than waiting out `max_wait` for room the
/// peers may never free while it waits.
#[allow(clippy::too_many_arguments)]
fn shared_split_decision(
    leases: &LeaseFile,
    peaks: &PeakFile,
    key: &str,
    room: Result<i128, String>,
    headroom: i128,
    what: &str,
    wait_elapsed: Duration,
    max_wait: Duration,
    min_reserve: i128,
) -> SharedSplit {
    let unseen = peaks.expected(key, min_reserve).is_none();
    if unseen && leases.leases.iter().any(|l| l.key == key) {
        return if wait_elapsed < max_wait {
            SharedSplit::Wait
        } else {
            SharedSplit::Refuse(unseen_refusal(what, key, max_wait))
        };
    }
    match guarded_admit_decision(leases, peaks, key, room, headroom, what, true, min_reserve) {
        Ok(expected) => SharedSplit::Admit(expected),
        Err(message) => SharedSplit::Refuse(message),
    }
}

fn unseen_refusal(what: &str, key: &str, max_wait: Duration) -> String {
    format!(
        "{what}: {key} is unseen and another evaluation of it was still learning its peak after {}s",
        max_wait.as_secs()
    )
}

/// Handles [`daemon::Request::TryAcquireSplittable`] atomically under the
/// coordinator's state lock, mirroring the local `Dir`/`Memory` admission path
/// of a shared pool.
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
    let wait_elapsed = Duration::from_millis(req.wait_elapsed_ms);
    let max_wait = Duration::from_millis(req.max_wait_ms);
    if req.busy_local == 0 {
        return match shared_split_decision(
            &state.leases,
            &state.peaks,
            &req.key,
            room,
            eff_headroom,
            &req.what,
            wait_elapsed,
            max_wait,
            min_reserve,
        ) {
            SharedSplit::Admit(expected) => state.insert_lease(peer, &req.key, expected, now),
            SharedSplit::Wait => daemon::Response::Wait,
            SharedSplit::Refuse(message) => daemon::Response::Refused { message },
        };
    }
    match admit_decision(
        &state.leases,
        &state.peaks,
        &req.key,
        &room,
        eff_headroom,
        req.busy_local,
        wait_elapsed,
        max_wait,
        true,
        min_reserve,
        state.viewer(peer),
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
    /// The caller's own evaluations are running (or, on a shared pool, a
    /// second evaluation of an unseen key is waiting for the first to learn
    /// its peak; on an unshared pool, any lease holds the room); caller
    /// should wait and retry.
    Wait,
    /// On a shared pool with nothing of the caller's own running, the batch
    /// can't fit in the room the live leases leave (or that room is unknown),
    /// or its unseen key's first evaluation outlasted `max_wait`; caller
    /// should split the batch instead of waiting.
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
    /// Unlike [`Self::try_acquire`], on a shared pool with `busy_local == 0`
    /// it never waits for room other evaluations' leases might free: a batch
    /// that doesn't fit beside them with `headroom` to spare (or whose room
    /// is unknown) gets [`SplittableAdmit::Refused`] at once, so the caller
    /// splits it instead of waiting until `max_wait`. Only a second
    /// evaluation of an unseen key whose first is still running waits, and is
    /// refused at `max_wait`, never [`io::ErrorKind::TimedOut`]. With local
    /// evaluations running (`busy_local > 0`), or on an unshared pool, it
    /// waits as [`Self::try_acquire`] does ([`SplittableAdmit::Wait`],
    /// failing closed with [`io::ErrorKind::TimedOut`] at `req.max_wait`
    /// when `busy_local == 0`). Callers must keep every live lease they hold
    /// counted in `busy_local` until that lease is dropped.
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
            let expected = if self.shared && req.busy_local == 0 {
                match shared_split_decision(
                    leases,
                    peaks,
                    &self.key,
                    room,
                    req.headroom,
                    what,
                    req.wait_elapsed,
                    req.max_wait,
                    RESERVE,
                ) {
                    SharedSplit::Admit(expected) => expected,
                    SharedSplit::Wait => return Ok(LocalSplittableOutcome::Wait),
                    SharedSplit::Refuse(msg) => return Ok(LocalSplittableOutcome::Refused(msg)),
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
                    Viewer::All,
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

    /// [`Self::try_acquire_splittable`] on a coordinator older than
    /// `try_acquire_splittable`, from its `try_acquire` and
    /// `try_acquire_guarded`. It can't say whether a peer holds this same
    /// unseen key, which its `try_acquire` waits for, so an unseen batch
    /// beside any lease waits (refused at `max_wait`); a learned one, or an
    /// unseen one alone, is checked against the room the leases leave.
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
        let at_max_wait = match server::send_request(sock, &try_req, LOCK_TIMEOUT)? {
            daemon::Response::Acquired { id } => {
                return Ok(SplittableAdmit::Acquired(LeaseGuard::new(self.clone(), id)));
            }
            daemon::Response::Refused { message } => {
                return Ok(SplittableAdmit::Refused(message));
            }
            daemon::Response::Wait => false,
            daemon::Response::Error { kind, message } => {
                let err_kind = daemon::parse_error_kind(&kind);
                if err_kind == io::ErrorKind::TimedOut && req.busy_local == 0 {
                    true
                } else {
                    return Err(io::Error::new(err_kind, message));
                }
            }
            other => return Err(daemon_reply_err(other)),
        };

        if req.busy_local > 0 {
            return Ok(SplittableAdmit::Wait);
        }

        let unseen = self.expected().is_none();
        if unseen && active_lease_count(sock)? > 0 {
            return Ok(if at_max_wait {
                SplittableAdmit::Refused(unseen_refusal(what, &self.key, req.max_wait))
            } else {
                SplittableAdmit::Wait
            });
        }

        let client_room = match (req.room)() {
            Ok(r) => r,
            Err(e) => {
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
                // A peer may have taken this same unseen key since it was
                // checked: ask as `try_acquire` does, which waits for it.
                if unseen && guard.has_other_active_leases() {
                    drop(guard);
                    return self.retry_try_acquire_after_race(sock, req, what, client_room);
                }
                Ok(SplittableAdmit::Acquired(guard))
            }
            daemon::Response::Refused { message } => Ok(SplittableAdmit::Refused(message)),
            other => Err(daemon_reply_err(other)),
        }
    }

    fn retry_try_acquire_after_race(
        &self,
        sock: &Path,
        req: &Admit<'_>,
        what: &str,
        client_room: i128,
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
            daemon::Response::Wait => Ok(SplittableAdmit::Wait),
            daemon::Response::Error { kind, .. }
                if daemon::parse_error_kind(&kind) == io::ErrorKind::TimedOut =>
            {
                Ok(SplittableAdmit::Refused(unseen_refusal(
                    what,
                    &self.key,
                    req.max_wait,
                )))
            }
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

fn daemon_reply_err(resp: daemon::Response) -> io::Error {
    match resp {
        daemon::Response::Error { kind, message } => {
            io::Error::new(daemon::parse_error_kind(&kind), message)
        }
        other => io::Error::other(format!("unexpected coordinator reply: {other:?}")),
    }
}

#[cfg(test)]
#[path = "splittable_peer_tests.rs"]
mod peer_tests;
#[cfg(test)]
#[path = "splittable_tests.rs"]
mod tests;
