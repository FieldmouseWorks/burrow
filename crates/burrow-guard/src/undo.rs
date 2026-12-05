//! R1: what deletes or rewrites working files gets a ZFS snapshot of the
//! undo datasets first (burrow.undo.datasets). Snapshots are O(1) and
//! pruned after a few days (modules/undo.nix), so this turns `rm -rf`,
//! `git clean`, `git reset --hard` and the like into instant undo instead
//! of a question.

use std::collections::hash_map::RandomState;
use std::fs::{File, TryLockError};
use std::hash::BuildHasher;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;

use crate::config::Config;
use crate::{any_line, pattern};

/// What deletes or rewrites files, wherever it starts: bare, after a path
/// (`/bin/rm`), or inside quotes, a subshell or a substitution:
/// - rm and friends, and every git command that can drop uncommitted work
///   (checkout, switch, restore and reset all can, in their path and forced
///   forms);
/// - a redirect, which truncates its target, whichever descriptor it's
///   for (`>`, `2>`, `&>`), unless it's into /dev (`2>/dev/null` and
///   friends) or onto another descriptor (`2>&1`, `>&2`);
/// - rsync --delete and find -delete;
/// - mv, cp, tee and in-place sed and perl, which overwrite.
static DESTROYS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r#"(^|[;&|[:space:](/'"`])(rm|rmdir|shred|truncate|unlink|git([[:space:]]+-[Cc][[:space:]]+[^[:space:]]+)*[[:space:]]+(clean|reset|checkout|switch|restore|stash|branch[[:space:]]+-D|worktree[[:space:]]+remove|filter-branch|filter-repo))([[:space:]]|$)"#,
        r"|(^|[^>])>>?[[:space:]]*([^&>/[:space:]]|/[^d]|/d[^e])",
        r"|rsync[[:space:]].*--delete",
        r"|find[[:space:]].*-delete",
        r#"|(^|[;&|[:space:](/'"`])(mv|cp|tee|sed[[:space:]]+-i|perl[[:space:]]+-p?i)[[:space:]]"#,
    ))
});

/// Seconds that one round of snapshots covers.
const BURST: u64 = 5;
/// Poll interval while waiting for a sibling guard's snapshot lock.
const LOCK_POLL: Duration = Duration::from_millis(25);
/// Monotonic counter so two rounds in the same process never share a snapshot
/// name even at the same timestamp.
static ROUND_SEQ: AtomicU64 = AtomicU64::new(0);

fn lock_wait(ask_after_seconds: u64) -> Duration {
    match ask_after_seconds {
        0 => Duration::ZERO,
        1 => Duration::from_millis(500),
        n => Duration::from_secs(n - 1),
    }
}

/// Formats a unique, ZFS-valid snapshot name for one undo round:
/// `pre-YYYYMMDD-HHMMSS-PID-SEQ-NONCE`.
///
/// The `pre-` prefix and second-precision timestamp preserve `@pre-` pruning
/// and readability; the PID, per-process sequence, and 64-bit OS-seeded hex
/// nonce prevent same-second collisions across concurrent jobs (including
/// separate burst marks in one process, PID reuse, and separate PID
/// namespaces).
fn snapshot_name(now: SystemTime) -> String {
    let stamp = jiff::ZonedDateTime::try_from(now)
        .unwrap_or_else(|_| jiff::ZonedDateTime::now())
        .strftime("%Y%m%d-%H%M%S")
        .to_string();
    let pid = std::process::id();
    let seq = ROUND_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let nonce = RandomState::new().hash_one((pid, seq));
    format!("pre-{stamp}-{pid}-{seq}-{nonce:016x}")
}

pub fn destroys(cmd: &str) -> bool {
    any_line(&DESTROYS, cmd)
}

/// Takes the undo snapshot, one round per burst:
/// `datasets@pre-STAMP-PID-SEQ-NONCE`, all at once. `None` once it's taken
/// (or one was, this burst); the question when it couldn't be, since then
/// there'd be no undo.
///
/// Concurrent tool calls sharing a mark take the lock beside it first (bounded
/// within `ask_after_seconds` so a wedged snapshot asks rather than hangs), so
/// the check of the mark and the round it vouches for are one step: a second
/// call in the burst waits for the first's round and then finds it taken,
/// rather than ask zfs for another round. If waiting on the lock times out or
/// errors, this fails closed and asks. Guards that don't share a mark (another
/// runtime directory or concurrent job) never share a snapshot name either:
/// each round carries the process id, a monotonic round sequence, and an
/// OS-seeded hex nonce. When the lock file itself cannot be opened (its folder
/// unwritable, say), no lock is held and the snapshot is still attempted.
pub fn snapshot(config: &Config, mark: &Path, now: SystemTime) -> Option<String> {
    let _held = match lock(mark, lock_wait(config.ask_after_seconds)) {
        Ok(held) => held,
        Err(why) => {
            return Some(format!(
                "Couldn't take the undo snapshot first ({why}), so this would have no undo."
            ));
        }
    };
    let (zfs, datasets) = (&config.zfs, &config.snapshot_datasets);
    if !due(mark, now) {
        return None;
    }
    let snap = snapshot_name(now);
    let names = datasets.iter().map(|d| format!("{d}@{snap}"));
    let failed = match Command::new(zfs)
        .arg("snapshot")
        .args(names)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => None,
        Ok(out) => {
            let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat())
                .trim()
                .to_owned();
            Some(if said.is_empty() {
                "zfs snapshot failed".to_owned()
            } else {
                said
            })
        }
        Err(e) => Some(format!("{}: {e}", zfs.display())),
    };
    if let Some(why) = failed {
        return Some(format!(
            "Couldn't take the undo snapshot first ({why}), so this would have no undo."
        ));
    }
    // Only a taken snapshot holds off the next: a failed one asks again.
    let _ = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(mark)
        .and_then(|f| f.set_modified(now));
    None
}

/// The lock beside MARK, held until it's dropped. Waits up to `wait` when
/// contended and errors (failing closed in `snapshot`) on timeout or locking
/// failure. Returns `Ok(None)` if the lock file cannot be opened at all.
fn lock(mark: &Path, wait: Duration) -> Result<Option<File>, String> {
    let path = mark.with_extension("lock");
    let Ok(file) = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
    else {
        return Ok(None);
    };
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {
                let elapsed = start.elapsed();
                if elapsed >= wait {
                    return Err("timed out waiting for another undo snapshot to finish".to_owned());
                }
                std::thread::sleep(LOCK_POLL.min(wait.saturating_sub(elapsed)));
            }
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => continue,
            Err(TryLockError::Error(e)) => return Err(format!("snapshot lock: {e}")),
        }
    }
}

/// Whether this burst has had no snapshot yet: none was ever marked, or the
/// mark is a burst old, in whole seconds. A mark from the future (the clock
/// went back) can't vouch for anything, so it's due then too.
fn due(mark: &Path, now: SystemTime) -> bool {
    let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    match std::fs::metadata(mark).and_then(|m| m.modified()) {
        Err(_) => true,
        Ok(at) => secs(at) > secs(now) || secs(now) - secs(at) >= BURST,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::{Duration, UNIX_EPOCH};

    use super::snapshot_name;

    #[test]
    fn snapshot_names_for_same_timestamp_are_unique_and_zfs_valid() {
        let now = UNIX_EPOCH + Duration::from_secs(1_775_000_000);
        let mut names = HashSet::new();
        let mut nonces = HashSet::new();
        for _ in 0..32 {
            let name = snapshot_name(now);
            let rest = name.strip_prefix("pre-").expect("must keep pre- prefix");
            assert!(
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')),
                "invalid ZFS snapshot name: {name}"
            );
            let parts: Vec<&str> = rest.split('-').collect();
            assert_eq!(parts.len(), 5, "unexpected shape: {name}");
            assert_eq!(parts[0].len(), 8, "date part: {name}");
            assert_eq!(parts[1].len(), 6, "time part: {name}");
            assert_eq!(parts[2], std::process::id().to_string(), "pid: {name}");
            assert!(parts[3].parse::<u64>().is_ok(), "seq: {name}");
            assert!(
                parts[4].len() == 16 && parts[4].bytes().all(|b| b.is_ascii_hexdigit()),
                "nonce: {name}"
            );
            nonces.insert(parts[4].to_owned());
            assert!(names.insert(name), "duplicate snapshot name");
        }
        assert_eq!(names.len(), 32);
        assert!(nonces.len() > 1, "expected varying nonces");
    }
}
