//! `HOST-backup status` and `HOST-backup check-age`: where the backups stand.

use std::fs;
use std::process::Stdio;

use crate::pass::{Last, stale};
use crate::{Config, Run, child, read, stamp};

/// Health check: verifies the newest successful backup recorded in
/// `state/last.json` is within `stale_after` hours of `now`. Reads state
/// directly without taking the backup lock so a hung pass cannot block it.
pub fn check_age(cfg: &Config, now: i64) -> Result<(), String> {
    let path = cfg.state.join("last.json");
    let bytes = fs::read(&path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{}: no successful backup recorded yet", path.display())
        } else {
            format!("{}: {e}", path.display())
        }
    })?;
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
    fn check_age_catches_missing_corrupt_and_stale_backups() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::for_tests(dir.path());
        let now = 1_700_000_000;

        // Missing last.json fails.
        let err = check_age(&cfg, now).unwrap_err();
        assert!(err.contains("no successful backup recorded yet"), "{err}");

        // Corrupt last.json fails closed.
        fs::write(dir.path().join("last.json"), "{broken").unwrap();
        assert!(check_age(&cfg, now).is_err());

        // Zero or negative epoch fails.
        write_last(dir.path(), 0);
        assert!(check_age(&cfg, now).is_err());

        // Fresh backup (1s before staleAfter = 6h) passes.
        write_last(dir.path(), now - 6 * 3600 + 1);
        assert_eq!(check_age(&cfg, now), Ok(()));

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
