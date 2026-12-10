//! Whether an evaluation fits beside the machine's live reservations: the
//! decisions every backend (local state or the coordinator) makes alike.

use std::{fmt::Write as _, io, time::Duration};

use super::{LeaseFile, LeaseRecord, peaks::PeakFile};

/// Whose leases a caller may see by name, key and owner: every lease
/// (`All`: a local state directory's caller, which reads them all itself, or
/// the coordinator's root and its own user) or only its own uid's (any other
/// caller of the coordinator, to whom another user's lease is that user's
/// business, as `/proc` with `hidepid` would have it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Viewer {
    All,
    Uid(u32),
}

impl Viewer {
    pub(super) fn sees(self, lease: &LeaseRecord) -> bool {
        match self {
            Self::All => true,
            Self::Uid(uid) => lease.owner_uid == Some(uid),
        }
    }
}

/// Most holders a timeout names before it counts the rest.
const NAMED_HOLDERS: usize = 8;

/// Bytes as GiB with a tenth, as a capacity timeout says them.
pub(super) fn gib(bytes: i128) -> String {
    format!("{:.1}G", bytes as f64 / (1u64 << 30) as f64)
}

/// The capacity timeout for `key`: why it still didn't fit at `max_wait`,
/// with what it expects, the room, the live leases' unspent reservations
/// and who holds them (named as `viewer` may see them), and the headroom.
#[allow(clippy::too_many_arguments)]
fn capacity_timeout(
    leases: &LeaseFile,
    key: &str,
    learned: Option<i128>,
    expected: i128,
    room: &Result<i128, String>,
    unspent: i128,
    headroom: i128,
    viewer: Viewer,
) -> io::Error {
    let mut msg = format!(
        "timed out waiting for machine-wide evaluation memory capacity: {key} expects {}",
        gib(expected)
    );
    match learned {
        Some(_) => msg.push_str(" (learned)"),
        None => msg.push_str(" (unseen: the reserve floor)"),
    }
    match room {
        Ok(r) => {
            let _ = write!(msg, ", room {}", gib(*r));
        }
        Err(why) => {
            let _ = write!(msg, ", room unknown ({why})");
        }
    }
    let n = leases.leases.len();
    let _ = write!(
        msg,
        ", {} unspent by {n} active lease{}",
        gib(unspent),
        if n == 1 { "" } else { "s" }
    );
    let (seen, hidden): (Vec<&LeaseRecord>, Vec<&LeaseRecord>) =
        leases.leases.iter().partition(|l| viewer.sees(l));
    if n > 0 {
        let mut holders: Vec<String> = seen
            .iter()
            .take(NAMED_HOLDERS)
            .map(|l| {
                format!(
                    "{} {} reserved, {} used",
                    l.key,
                    gib(l.expected),
                    gib(l.actual)
                )
            })
            .collect();
        if seen.len() > NAMED_HOLDERS {
            holders.push(format!("{} more", seen.len() - NAMED_HOLDERS));
        }
        if !hidden.is_empty() {
            holders.push(format!("{} of other users", hidden.len()));
        }
        let _ = write!(msg, " ({})", holders.join("; "));
    }
    let _ = write!(msg, ", headroom {}", gib(headroom));
    if learned.is_none() && leases.leases.iter().any(|l| l.key == key) {
        msg.push_str("; another evaluation of this unseen key is still learning its peak");
    }
    io::Error::new(io::ErrorKind::TimedOut, msg)
}

pub(super) fn other_unspent(leases: &LeaseFile) -> i128 {
    leases
        .leases
        .iter()
        .map(|l| (l.expected - l.actual).max(0))
        .sum()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn admit_decision(
    leases: &LeaseFile,
    peaks: &PeakFile,
    key: &str,
    room: &Result<i128, String>,
    headroom: i128,
    busy_local: usize,
    wait_elapsed: Duration,
    max_wait: Duration,
    require_room_when_empty: bool,
    min_reserve: i128,
    viewer: Viewer,
) -> io::Result<Option<i128>> {
    let learned = peaks.expected(key, min_reserve);
    let is_unseen = learned.is_none();
    let expected = learned.unwrap_or(min_reserve);
    let machine_active = leases.leases.len();
    let same_key_active = leases.leases.iter().any(|l| l.key == key);
    let unspent = other_unspent(leases);
    let can_admit = if is_unseen && (busy_local > 0 || same_key_active) {
        false
    } else if !require_room_when_empty && busy_local == 0 && machine_active == 0 {
        true
    } else if let Ok(r) = room {
        *r - unspent - expected >= headroom
    } else {
        false
    };
    if !can_admit {
        if busy_local == 0 && wait_elapsed >= max_wait {
            return Err(capacity_timeout(
                leases, key, learned, expected, room, unspent, headroom, viewer,
            ));
        }
        return Ok(None);
    }
    Ok(Some(expected))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn retry_admit_decision(
    leases: &LeaseFile,
    peaks: &PeakFile,
    key: &str,
    room: &Result<i128, String>,
    headroom: i128,
    wait_elapsed: Duration,
    max_wait: Duration,
    require_room_when_empty: bool,
    min_reserve: i128,
    viewer: Viewer,
) -> io::Result<Option<i128>> {
    let learned = peaks.expected(key, min_reserve);
    let is_unseen = learned.is_none();
    let expected = learned.unwrap_or(min_reserve);
    let machine_active = leases.leases.len();
    let same_key_active = leases.leases.iter().any(|l| l.key == key);
    let unspent = other_unspent(leases);
    let can_admit = if is_unseen && same_key_active {
        false
    } else if !require_room_when_empty && machine_active == 0 {
        true
    } else if let Ok(r) = room {
        *r - unspent - expected >= headroom
    } else {
        false
    };
    if !can_admit {
        if wait_elapsed >= max_wait {
            return Err(capacity_timeout(
                leases, key, learned, expected, room, unspent, headroom, viewer,
            ));
        }
        return Ok(None);
    }
    Ok(Some(expected))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn guarded_admit_decision(
    leases: &LeaseFile,
    peaks: &PeakFile,
    key: &str,
    room: Result<i128, String>,
    headroom: i128,
    what: &str,
    require_room_when_empty: bool,
    min_reserve: i128,
) -> Result<i128, String> {
    let free = room.map_err(|e| format!("{what}: memory limit is unknown ({e})"))?;
    let expected = peaks.expected(key, min_reserve).unwrap_or(min_reserve);
    let unspent = other_unspent(leases);
    let available = free - unspent;
    if available < expected {
        return Err(format!(
            "{what}: {}G free, under {}G reserve",
            available >> 30,
            expected >> 30
        ));
    }
    if (require_room_when_empty || !leases.leases.is_empty()) && available - expected < headroom {
        return Err(format!(
            "{what}: {}G free after reservations, under {}G reserve",
            (available - expected) >> 30,
            expected >> 30
        ));
    }
    Ok(expected)
}

#[cfg(test)]
#[path = "admit_tests.rs"]
mod tests;
