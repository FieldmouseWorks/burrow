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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, OnceLock};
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
/// OpenZFS's `ZFS_MAX_DATASET_NAME_LEN`: maximum byte length of `<dataset>@<snap>`.
pub(crate) const ZFS_MAX_DATASET_NAME_LEN: usize = 255;
/// Lowercase base36 alphabet for the compact per-round uniqueness tag.
const BASE36: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
/// Width of the base36 uniqueness tag (`36^7 = 78,364,164,096` distinct values),
/// keeping the full snapshot name to 27 bytes (matching a 7-digit Linux PID).
const TAG_LEN: usize = 7;
const TAG_MOD: u64 = 36u64.pow(TAG_LEN as u32);
/// Step coprime to 6 (hence coprime to `36^TAG_LEN`) so consecutive rounds in
/// one process step through every value in `0..TAG_MOD` without repeating.
const ROUND_STEP: u64 = 2_654_435_761;
/// Exact byte length of a generated undo snapshot name (`pre-YYYYMMDD-HHMMSS-XXXXXXX`).
pub(crate) const SNAPSHOT_NAME_LEN: usize =
    "pre-".len() + "YYYYMMDD-HHMMSS".len() + "-".len() + TAG_LEN;
/// Maximum byte length of an undo dataset name that fits `<dataset>@<snap>`
/// within [`ZFS_MAX_DATASET_NAME_LEN`].
pub(crate) const MAX_UNDO_DATASET_LEN: usize = ZFS_MAX_DATASET_NAME_LEN - 1 - SNAPSHOT_NAME_LEN;
/// Per-process OS-seeded starting offset in `0..TAG_MOD`.
static PROCESS_OFFSET: OnceLock<u64> = OnceLock::new();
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

fn process_offset() -> u64 {
    *PROCESS_OFFSET.get_or_init(|| RandomState::new().hash_one(std::process::id()) % TAG_MOD)
}

fn encode_base36(mut value: u64) -> String {
    let mut buf = [b'0'; TAG_LEN];
    for slot in buf.iter_mut().rev() {
        *slot = BASE36[(value % 36) as usize];
        value /= 36;
    }
    buf.into_iter().map(char::from).collect()
}

/// Validates that `dataset` leaves room for `@<snap>` within OpenZFS's
/// [`ZFS_MAX_DATASET_NAME_LEN`].
pub(crate) fn validate_dataset_len(dataset: &str) -> Result<(), String> {
    let full_len = dataset.len().saturating_add(1 + SNAPSHOT_NAME_LEN);
    if full_len > ZFS_MAX_DATASET_NAME_LEN {
        return Err(format!(
            "undo dataset {dataset:?} ({} bytes) plus @{SNAPSHOT_NAME_LEN}-byte snapshot exceeds ZFS's {ZFS_MAX_DATASET_NAME_LEN}-byte limit (max dataset length {MAX_UNDO_DATASET_LEN})",
            dataset.len()
        ));
    }
    Ok(())
}

/// Formats a compact, unique, ZFS-valid snapshot name for one undo round:
/// `pre-YYYYMMDD-HHMMSS-XXXXXXX` (27 bytes).
///
/// The `pre-` prefix and second-precision timestamp preserve `@pre-` pruning
/// and readability. The 7-character lowercase base36 tag combines an OS-seeded
/// per-process offset (mixing in the PID) with a monotonic per-process counter
/// stepped by a constant coprime to `36^7`, guaranteeing deterministic
/// uniqueness within a process and independent offsets across concurrent jobs
/// (including separate burst marks, PID reuse, and separate PID namespaces)
/// without growing past the old 7-digit PID upper bound.
fn snapshot_name(now: SystemTime) -> String {
    let stamp = jiff::ZonedDateTime::try_from(now)
        .unwrap_or_else(|_| jiff::ZonedDateTime::now())
        .strftime("%Y%m%d-%H%M%S")
        .to_string();
    let seq = ROUND_SEQ.fetch_add(1, Ordering::Relaxed) % TAG_MOD;
    let token = ((u128::from(process_offset()) + u128::from(seq) * u128::from(ROUND_STEP))
        % u128::from(TAG_MOD)) as u64;
    let tag = encode_base36(token);
    format!("pre-{stamp}-{tag}")
}

pub fn destroys(cmd: &str) -> bool {
    any_line(&DESTROYS, cmd)
}

/// Takes the undo snapshot, one round per burst:
/// `datasets@pre-STAMP-XXXXXXX`, all at once. `None` once it's taken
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
/// each round carries a compact 7-char base36 uniqueness tag bounded to keep
/// the snapshot name at 27 bytes. When the lock file itself cannot be opened
/// (its folder unwritable, say), no lock is held and the snapshot is still
/// attempted.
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
    let mut names = Vec::with_capacity(datasets.len());
    for d in datasets {
        let full = format!("{d}@{snap}");
        if full.len() > ZFS_MAX_DATASET_NAME_LEN {
            return Some(format!(
                "Couldn't take the undo snapshot first (snapshot name {full:?} is {} bytes, exceeding ZFS's {ZFS_MAX_DATASET_NAME_LEN}-byte limit), so this would have no undo.",
                full.len()
            ));
        }
        names.push(full);
    }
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

    use super::{
        MAX_UNDO_DATASET_LEN, SNAPSHOT_NAME_LEN, TAG_LEN, ZFS_MAX_DATASET_NAME_LEN, snapshot_name,
        validate_dataset_len,
    };

    #[test]
    fn snapshot_names_for_same_timestamp_are_unique_and_zfs_valid() {
        let now = UNIX_EPOCH + Duration::from_secs(1_775_000_000);
        let mut names = HashSet::new();
        for _ in 0..64 {
            let name = snapshot_name(now);
            assert_eq!(name.len(), SNAPSHOT_NAME_LEN, "unexpected length: {name}");
            assert_eq!(SNAPSHOT_NAME_LEN, 27);
            let rest = name.strip_prefix("pre-").expect("must keep pre- prefix");
            assert!(
                name.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':')),
                "invalid ZFS snapshot name: {name}"
            );
            let parts: Vec<&str> = rest.split('-').collect();
            assert_eq!(parts.len(), 3, "unexpected shape: {name}");
            assert_eq!(parts[0].len(), 8, "date part: {name}");
            assert!(parts[0].bytes().all(|b| b.is_ascii_digit()), "{name}");
            assert_eq!(parts[1].len(), 6, "time part: {name}");
            assert!(parts[1].bytes().all(|b| b.is_ascii_digit()), "{name}");
            assert_eq!(parts[2].len(), TAG_LEN, "tag len: {name}");
            assert!(
                parts[2]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase()),
                "tag must be lowercase base36: {name}"
            );
            assert!(names.insert(name), "duplicate snapshot name");
        }
        assert_eq!(names.len(), 64);
    }

    #[test]
    fn snapshot_name_fits_long_datasets_up_to_zfs_limit() {
        let now = UNIX_EPOCH + Duration::from_secs(1_775_000_000);
        let snap = snapshot_name(now);

        let ds_215 = format!("pool/{}", "a".repeat(210));
        assert_eq!(ds_215.len(), 215);
        validate_dataset_len(&ds_215).expect("215-byte dataset must fit");
        assert!(format!("{ds_215}@{snap}").len() <= ZFS_MAX_DATASET_NAME_LEN);

        let ds_max = format!("pool/{}", "b".repeat(MAX_UNDO_DATASET_LEN - 5));
        assert_eq!(ds_max.len(), MAX_UNDO_DATASET_LEN);
        validate_dataset_len(&ds_max).expect("exact max dataset must fit");
        assert_eq!(format!("{ds_max}@{snap}").len(), ZFS_MAX_DATASET_NAME_LEN);

        let ds_over = format!("pool/{}", "c".repeat(MAX_UNDO_DATASET_LEN - 4));
        assert_eq!(ds_over.len(), MAX_UNDO_DATASET_LEN + 1);
        let err = validate_dataset_len(&ds_over).expect_err("overlong dataset must fail");
        assert!(err.contains("255-byte limit"), "{err}");
    }
}
