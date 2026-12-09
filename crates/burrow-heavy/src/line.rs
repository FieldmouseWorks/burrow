//! The line for the slots, so a slot freed goes to whoever has waited
//! longest: a run takes its place before it first looks for a slot, and
//! looks only while nobody is ahead of it. `--all` goes ahead of `--first`,
//! which goes ahead of `--gate`, which goes ahead of everyone else, and each
//! is in order among its own.
//!
//! A place is a read lock on one byte of the slots' directory (fcntl(2)'s
//! open file description locks, apart from flock's): further along for a
//! later class, and within one by when it came on the boot clock, which
//! setting the time doesn't move. Like a slot it needs no more than reading,
//! so runners with a read-only /run stand in the same line, and the kernel
//! gives it back however its holder ends. One that's stopped keeps it, as
//! it would keep a slot. (A blocking flock keeps no such order: a newcomer
//! takes the lock while the waiter it was handed to is still waking.)

use std::fs::File;
use std::path::Path;

use nix::fcntl::{FcntlArg, fcntl};
use nix::libc;
use rustix::time::{ClockId, clock_gettime};

use crate::{note, open};

/// Who a run is in the line, those served first first: the number is the
/// class's part of the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// `--all`: the machine to itself.
    All = 0,
    /// `--first`: what the machine's own deploy waits on.
    First = 1,
    /// `--gate`, or HEAVY_DEFAULT_CLASS=gate: CI, which someone waits on to
    /// merge.
    Gate = 2,
    /// Everyone else.
    Ordinary = 3,
}

/// The bytes a class's places take: nanoseconds for 73 years of one boot.
const CLASS_BITS: u32 = 61;

// Each class's part is 2^61 bytes, 73 years of a boot's nanoseconds, and
// the last one's ends at i64::MAX: a place is never past what fcntl takes.
const _: () = assert!((Class::Ordinary as i64) < 1 << (63 - CLASS_BITS));
const _: () = assert!((1_i64 << CLASS_BITS) / 1_000_000_000 / 86_400 / 365 >= 73);

/// A place in the line, held until it's dropped.
pub(crate) struct Place {
    file: File,
    at: i64,
}

impl Place {
    /// A place at the end of `class`'s part of the line in the slots'
    /// `dir`; an error is the exit status.
    pub(crate) fn take(dir: &Path, class: Class) -> Result<Place, u8> {
        let file = open(dir)?;
        let now = clock_gettime(ClockId::Boottime);
        let at = ((class as i64) << CLASS_BITS) + now.tv_sec * 1_000_000_000 + now.tv_nsec;
        let mine = bytes(libc::F_RDLCK, at, 1);
        fcntl(&file, FcntlArg::F_OFD_SETLK(&mine)).map_err(|e| {
            note!("heavy: cannot get in line in {}: {e}", dir.display());
            1
        })?;
        Ok(Place { file, at })
    }

    /// Whether nobody is ahead: no other lock on any byte before this one's.
    pub(crate) fn is_next(&self) -> Result<bool, u8> {
        let mut ahead = bytes(libc::F_WRLCK, 0, self.at);
        fcntl(&self.file, FcntlArg::F_OFD_GETLK(&mut ahead)).map_err(|e| {
            note!("heavy: cannot read the line: {e}");
            1
        })?;
        Ok(i32::from(ahead.l_type) == libc::F_UNLCK)
    }
}

/// `len` bytes from `start`, as fcntl takes a lock.
fn bytes(kind: libc::c_int, start: i64, len: i64) -> libc::flock {
    libc::flock {
        l_type: kind as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: start,
        l_len: len,
        l_pid: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Places in `dir` for `classes`, taken in that order.
    fn places(dir: &Path, classes: &[Class]) -> Vec<Place> {
        classes
            .iter()
            .map(|&c| Place::take(dir, c).unwrap_or_else(|code| panic!("{c:?}: {code}")))
            .collect()
    }

    /// Which of `places` is next, by index.
    fn next(places: &[Option<Place>]) -> Vec<usize> {
        (0..places.len())
            .filter(|&i| places[i].as_ref().is_some_and(|p| p.is_next().unwrap()))
            .collect()
    }

    #[test]
    fn the_classes_go_all_first_gate_then_everyone_else() {
        let dir = tempfile::tempdir().unwrap();
        // Taken in the reverse of the order they're served in, so only the
        // class can put each ahead.
        let order = [Class::Ordinary, Class::Gate, Class::First, Class::All];
        let mut line: Vec<Option<Place>> =
            places(dir.path(), &order).into_iter().map(Some).collect();
        for served in (0..order.len()).rev() {
            assert_eq!(next(&line), [served], "{:?} is next", order[served]);
            line[served] = None;
        }
    }

    #[test]
    fn within_a_class_who_came_first_goes_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut line: Vec<Option<Place>> = places(dir.path(), &[Class::Gate, Class::Gate])
            .into_iter()
            .map(Some)
            .collect();
        assert_eq!(next(&line), [0]);
        line[0] = None;
        assert_eq!(next(&line), [1]);
    }

    #[test]
    fn every_class_fits_in_a_positive_offset() {
        let now = clock_gettime(ClockId::Boottime);
        let last = ((Class::Ordinary as i64) << CLASS_BITS)
            .checked_add(now.tv_sec * 1_000_000_000 + now.tv_nsec)
            .unwrap();
        assert!(last > 0);
    }
}
