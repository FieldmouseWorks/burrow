//! `HOST-backup status` and `HOST-backup check-age`: where the backups stand.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;

use crate::pass::{Last, stale};
use crate::{Config, Run, child, read, stamp};

/// State files created only after at least one backup pass completed and wrote
/// `last.json`. If any of these exist while `last.json` is missing, `last.json`
/// was lost rather than awaiting first bootstrap.
const PRIOR_BACKUP_MARKERS: [&str; 5] = ["last", "maintained", "check-next", "damaged", "problems"];

/// Health check: verifies the newest successful backup recorded in
/// `state/last.json` is within `stale_after` hours of `now`. Before the first
/// successful backup completes, returns `Ok(())` when `last.json` is absent
/// and neither `failed-since` nor any prior backup marker exists, so enabling
/// `burrow.backup` on a fresh host does not fail `HOST-update`'s compare while
/// awaiting the first pass. Reads state directly without taking the backup lock
/// so a hung pass cannot block it.
pub fn check_age(cfg: &Config, now: i64) -> Result<(), String> {
    let path = cfg.state.join("last.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return check_missing_last(cfg, &path),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let last: Last =
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if last.epoch <= 0 {
        return Err(format!(
            "{}: invalid backup timestamp ({})",
            path.display(),
            last.epoch
        ));
    }
    if stale(cfg, last.epoch, now) {
        let age_secs = now - last.epoch;
        return Err(format!(
            "newest backup {} ({}) is {}h {}m old (stale after {}h)",
            last.snapshot,
            last.time,
            age_secs / 3600,
            (age_secs % 3600) / 60,
            cfg.stale_after
        ));
    }
    Ok(())
}

fn check_missing_last(cfg: &Config, last_json: &Path) -> Result<(), String> {
    match fs::symlink_metadata(last_json) {
        Ok(_) => {
            return Err(format!(
                "{}: dangling symlink or unreadable",
                last_json.display()
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", last_json.display())),
    }
    if let Some(since) = read(&cfg.state.join("failed-since"))? {
        let trimmed = since.trim();
        let detail = if trimmed.is_empty() {
            "backup failing".to_owned()
        } else {
            let shown = trimmed.parse().map_or_else(|_| trimmed.to_owned(), stamp);
            format!("failing since {shown}")
        };
        return Err(format!(
            "{}: no successful backup recorded yet ({detail})",
            last_json.display()
        ));
    }
    for marker in PRIOR_BACKUP_MARKERS {
        let p = cfg.state.join(marker);
        match fs::symlink_metadata(&p) {
            Ok(_) => {
                return Err(format!(
                    "{}: missing although prior backup state ({marker}) exists",
                    last_json.display()
                ));
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", p.display())),
        }
    }
    Ok(())
}

/// What the state says: the last backup, a failure, the day's upkeep and
/// what it found.
pub fn local(run: &Run) -> Result<String, String> {
    let state = &run.cfg.state;
    let mut out = String::new();
    match fs::read(state.join("last.json")) {
        Ok(b) => match serde_json::from_slice::<Last>(&b) {
            Ok(last) => out.push_str(&format!("last backup {}: {}\n", last.time, last.line())),
            Err(e) => out.push_str(&format!(
                "last backup: {}/last.json doesn't read ({e})\n",
                state.display()
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => out.push_str("no backup yet\n"),
        Err(e) => return Err(format!("{}/last.json: {e}", state.display())),
    }
    if let Some(since) = read(&state.join("failed-since"))? {
        let shown = since.trim().parse().map_or(since.clone(), stamp);
        out.push_str(&format!("failing since {shown}\n"));
    }
    if let Ok(t) = fs::metadata(state.join("maintained")).and_then(|m| m.modified()) {
        let epoch = jiff::Timestamp::try_from(t).map_or(0, |t| t.as_second());
        out.push_str(&format!("pruned, checked and drilled {}\n", stamp(epoch)));
    }
    if let Some(found) = read(&state.join("problems"))?.filter(|p| !p.is_empty()) {
        out.push_str(&format!("and found:\n{found}\n"));
    }
    Ok(out)
}

/// What the repository says: the last three backups and its size.
pub fn repository(run: &Run) {
    let listed = child::status(
        run.restic()
            .args([
                "snapshots",
                "--compact",
                "--host",
                &run.cfg.host,
                "--latest",
                "3",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null()),
        run.cfg.command_timeout(),
    )
    .is_ok_and(|s| s.success());
    if !listed {
        println!("repository unreachable");
    }
    let _ = child::lines(
        run.restic()
            .args(["stats", "--mode", "raw-data"])
            .stdin(Stdio::null())
            .stderr(Stdio::null()),
        run.cfg.command_timeout(),
        |line| {
            if ["Total Size", "Total Uncompressed Size", "Compression Ratio"]
                .iter()
                .any(|w| line.contains(w))
            {
                println!("{line}");
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn write_last(state: &std::path::Path, epoch: i64) {
        let last = Last {
            time: stamp(epoch),
            epoch,
            snapshot: "snap-1".into(),
            id: Value::String("abc12345".into()),
            files: Value::from(10),
            bytes: Value::from(100),
            added: Value::from(50),
        };
        fs::write(
            state.join("last.json"),
            serde_json::to_string(&last).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn check_age_bootstraps_before_first_backup_and_fails_on_missing_state_errors() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::for_tests(dir.path());
        let now = 1_700_000_000;

        // Nonexistent state directory and empty state directory both bootstrap.
        let missing_cfg = crate::config::for_tests(&dir.path().join("not-created-yet"));
        assert_eq!(check_age(&missing_cfg, now), Ok(()));
        assert_eq!(check_age(&cfg, now), Ok(()));

        // Initial backup in flight (rclone setup + restic cache created, no failure/prior markers).
        fs::write(dir.path().join("rclone.conf"), "[offsite]\n").unwrap();
        fs::write(dir.path().join("rclone.seed"), "deadbeef  -\n").unwrap();
        fs::create_dir(dir.path().join("cache")).unwrap();
        assert_eq!(check_age(&cfg, now), Ok(()));

        // A failed initial pass records failed-since and fails check-age.
        fs::write(dir.path().join("failed-since"), format!("{now}\n")).unwrap();
        let err = check_age(&cfg, now).unwrap_err();
        assert!(err.contains("no successful backup recorded yet"), "{err}");
        assert!(err.contains("failing since"), "{err}");

        // Empty failed-since still fails.
        fs::write(dir.path().join("failed-since"), "").unwrap();
        let err = check_age(&cfg, now).unwrap_err();
        assert!(err.contains("backup failing"), "{err}");

        // Unreadable/directory failed-since fails closed.
        fs::remove_file(dir.path().join("failed-since")).unwrap();
        fs::create_dir(dir.path().join("failed-since")).unwrap();
        assert!(check_age(&cfg, now).is_err());
        fs::remove_dir(dir.path().join("failed-since")).unwrap();

        // Missing last.json alongside any prior backup marker fails closed.
        for marker in PRIOR_BACKUP_MARKERS {
            let p = dir.path().join(marker);
            fs::write(&p, "").unwrap();
            let err = check_age(&cfg, now).unwrap_err();
            assert!(err.contains("missing although prior backup state"), "{err}");
            fs::remove_file(&p).unwrap();
        }

        // Dangling symlink at last.json fails closed.
        let link = dir.path().join("last.json");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &link).unwrap();
        let err = check_age(&cfg, now).unwrap_err();
        assert!(err.contains("dangling symlink"), "{err}");
        fs::remove_file(&link).unwrap();

        // State path pointing to a regular file fails closed (ENOTDIR).
        let file_state = dir.path().join("not-a-dir");
        fs::write(&file_state, "").unwrap();
        let file_cfg = crate::config::for_tests(&file_state);
        assert!(check_age(&file_cfg, now).is_err());
    }

    #[test]
    fn check_age_catches_corrupt_and_stale_backups() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::for_tests(dir.path());
        let now = 1_700_000_000;

        // Corrupt last.json fails closed.
        fs::write(dir.path().join("last.json"), "{broken").unwrap();
        assert!(check_age(&cfg, now).is_err());

        // Zero or negative epoch fails.
        write_last(dir.path(), 0);
        assert!(check_age(&cfg, now).is_err());

        // Fresh backup (1s before staleAfter = 6h) passes, even if a later transient failure occurred.
        write_last(dir.path(), now - 6 * 3600 + 1);
        assert_eq!(check_age(&cfg, now), Ok(()));
        fs::write(dir.path().join("failed-since"), format!("{now}\n")).unwrap();
        assert_eq!(check_age(&cfg, now), Ok(()));
        fs::remove_file(dir.path().join("failed-since")).unwrap();

        // Clock slightly behind last backup still passes.
        write_last(dir.path(), now + 30);
        assert_eq!(check_age(&cfg, now), Ok(()));

        // Exact staleAfter boundary (6h) fails.
        write_last(dir.path(), now - 6 * 3600);
        let err = check_age(&cfg, now).unwrap_err();
        assert!(err.contains("6h 0m old (stale after 6h)"), "{err}");

        // Older than staleAfter fails.
        write_last(dir.path(), now - 7 * 3600 - 120);
        let err = check_age(&cfg, now).unwrap_err();
        assert!(err.contains("7h 2m old (stale after 6h)"), "{err}");
    }
}
