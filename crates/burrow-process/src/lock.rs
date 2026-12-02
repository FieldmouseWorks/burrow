//! Bounded exclusive advisory file locks (`flock`).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

const POLL: Duration = Duration::from_millis(20);

/// Acquires an exclusive advisory lock on `file`, retrying on interruption and
/// polling up to `timeout` before failing with [`io::ErrorKind::TimedOut`].
pub fn lock_exclusive(file: &File, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match flock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(Errno::INTR) => continue,
            Err(Errno::WOULDBLOCK) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for exclusive file lock",
                    ));
                }
                thread::sleep(POLL.min(deadline.saturating_duration_since(now)));
            }
            Err(e) => return Err(io::Error::from_raw_os_error(e.raw_os_error())),
        }
    }
}

/// Opens (or creates) `path` for read/write and acquires an exclusive flock
/// within `timeout`.
pub fn open_exclusive(path: &Path, timeout: Duration) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lock_exclusive(&file, timeout)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncontended_lock_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".lock");
        let guard = open_exclusive(&path, Duration::from_millis(50)).unwrap();
        drop(guard);
    }

    #[test]
    fn contended_lock_times_out_promptly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".lock");
        let holder = open_exclusive(&path, Duration::from_millis(50)).unwrap();
        let started = Instant::now();
        let err = open_exclusive(&path, Duration::from_millis(60)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(holder);
    }

    #[test]
    fn contended_lock_succeeds_after_holder_releases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".lock");
        let holder = open_exclusive(&path, Duration::from_millis(50)).unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            drop(holder);
        });
        let waiter = open_exclusive(&path, Duration::from_secs(2)).unwrap();
        drop(waiter);
        release.join().unwrap();
    }
}
