//! Whether an evaluation fits beside the machine's live reservations: the
//! decisions every backend (local state or the coordinator) makes alike.

use std::{io, time::Duration};

use super::{LeaseFile, peaks::PeakFile};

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
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for machine-wide evaluation memory capacity",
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
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for machine-wide evaluation memory capacity",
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
