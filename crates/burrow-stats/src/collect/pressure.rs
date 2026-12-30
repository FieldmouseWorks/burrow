//! Consume existing sadc files. sadf -U supplies epoch seconds regardless of
//! the timezone used to rotate the daily files. Use the interval PSI columns,
//! not the trailing 10/60/300 second moving averages.
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use burrow_stats::{Result, now};
use rusqlite::{Connection, params};

use super::bounded;

// Allow ordinary ten-minute sysstat schedules and delayed timer ticks.
const MAX_INTERVAL_SECS: i64 = 3600;

#[derive(Default)]
struct Minute {
    seconds: i64,
    sum: [f64; 3],
    peak: [f64; 3],
}

pub fn sample(db: &mut Connection, sadf: &Path, dir: &Path, cutoff: i64) -> Result<()> {
    // Re-read the last (possibly incomplete) minute, including at rotation.
    let start = db
        .query_row("SELECT max(at) FROM pressure", [], |r| {
            r.get::<_, Option<i64>>(0)
        })?
        .unwrap_or(cutoff)
        .max(cutoff);
    let mut minutes = BTreeMap::new();
    let mut healthy = true;
    for file in std::fs::read_dir(dir)? {
        let file = file?;
        let name = file.file_name();
        let name = name.as_encoded_bytes();
        if !matches!(name, [b's', b'a', b'0'..=b'3', b'0'..=b'9']) || !file.file_type()?.is_file() {
            continue;
        }
        let modified = file
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?;
        if modified.as_millis() < start as u128 {
            continue;
        }
        // sadf consumes the first sample after -s as its counter baseline.
        // Allow one full interval of lookback, then filter in parse. Otherwise
        // each replay silently drops the first interval of the last minute.
        let mut cmd = Command::new(sadf);
        cmd.env("LC_ALL", "C")
            .args(["-d", "-U", "-h", "-s"])
            .arg((start / 1000 - MAX_INTERVAL_SECS).to_string())
            .arg(file.path())
            .args(["--", "-q", "PSI"]);
        let Ok(raw) = bounded(&mut cmd, 10, 4 * 1024 * 1024) else {
            healthy = false;
            continue;
        };
        parse(&mut minutes, std::str::from_utf8(&raw)?, start, now())?;
    }
    let tx = db.transaction()?;
    {
        let mut save = tx.prepare("INSERT OR REPLACE INTO pressure VALUES (?,?,?,?,?,?,?,?)")?;
        for (at, m) in minutes {
            let avg = m.sum.map(|s| s / m.seconds as f64);
            save.execute(params![
                at, m.seconds, avg[0], avg[1], avg[2], m.peak[0], m.peak[1], m.peak[2]
            ])?;
        }
    }
    tx.commit()?;
    let latest: Option<i64> = db.query_row("SELECT max(at) FROM pressure", [], |row| row.get(0))?;
    if !healthy || latest.is_none_or(|t| t < now() - 15 * 60_000) {
        return Err("unavailable or stale sadc data".into());
    }
    Ok(())
}

fn parse(minutes: &mut BTreeMap<i64, Minute>, raw: &str, start: i64, end: i64) -> Result<()> {
    let mut columns = None;
    for line in raw.lines() {
        let fields: Vec<_> = line.split(';').collect();
        if line.starts_with('#') {
            let column = |key| {
                fields
                    .iter()
                    .position(|v| *v == key)
                    .ok_or("missing PSI column")
            };
            columns = Some([column("%scpu")?, column("%sio")?, column("%smem")?]);
            continue;
        }
        // The initial sa1 --boot record precedes the header and can include
        // a tab-separated CPU count after LINUX-RESTART.
        if fields.len() < 4 || fields[1] == "-1" {
            continue;
        }
        let Some(cols) = columns else {
            return Err("missing sadf header".into());
        };
        let Some(seconds) = fields[1]
            .parse::<i64>()
            .ok()
            .filter(|s| (1..=MAX_INTERVAL_SECS).contains(s))
        else {
            continue;
        };
        let stamp = fields[2]
            .parse::<i64>()?
            .checked_mul(1000)
            .ok_or("bad time")?;
        let at = stamp / 60_000 * 60_000;
        if at < start || stamp > end {
            continue;
        }
        let mut values = [0.0; 3];
        for (i, col) in cols.into_iter().enumerate() {
            values[i] = fields.get(col).ok_or("short PSI row")?.parse::<f64>()?;
            if !values[i].is_finite() || values[i] < 0.0 {
                return Err("bad pressure".into());
            }
        }
        let m = minutes.entry(at).or_default();
        m.seconds += seconds;
        for (i, v) in values.into_iter().enumerate() {
            m.sum[i] += v * seconds as f64;
            m.peak[i] = m.peak[i].max(v);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_ten_minute_sysstat_intervals_and_late_minute_ticks() {
        let raw = "# hostname;interval;timestamp;%scpu;%sio;%smem
node;600;1200;10;20;30
node;61;1261;40;50;60";
        let mut minutes = BTreeMap::new();
        parse(&mut minutes, raw, 0, 1_300_000).unwrap();
        assert_eq!(minutes[&1_200_000].seconds, 600);
        assert_eq!(minutes[&1_260_000].sum, [2440., 3050., 3660.]);
    }

    #[test]
    fn first_file_after_boot_can_begin_with_a_restart_before_the_header() {
        let raw = "node;-1;122;LINUX-RESTART\t(12 CPU)
# hostname;interval;timestamp;%scpu;%sio;%smem
node;10;133;4;5;6";
        let mut minutes = BTreeMap::new();
        parse(&mut minutes, raw, 120_000, 160_000).unwrap();
        assert_eq!(minutes[&120_000].peak, [4., 5., 6.]);
    }

    #[test]
    fn uses_actual_interval_columns_and_weights_irregular_samples() {
        let raw = "# hostname;interval;timestamp;%scpu-10;%scpu;%smem;%sio;%fio
node;10;119;99;40;2;3;0
node;10;130;99;10;2;3;0
node;-1;131;LINUX-RESTART
node;20;150;99;40;8;12;0
node;10;190;99;88;1;1;0";
        let mut minutes = BTreeMap::new();
        parse(&mut minutes, raw, 120_000, 160_000).unwrap();
        assert_eq!(minutes.len(), 1);
        let m = &minutes[&120_000];
        assert_eq!(m.seconds, 30);
        assert_eq!(m.sum.map(|s| s / 30.), [30., 9., 6.]);
        assert_eq!(m.peak, [40., 12., 8.]);
        assert!(parse(&mut minutes, "# bad;columns", 0, 160_000).is_err());
    }
}
