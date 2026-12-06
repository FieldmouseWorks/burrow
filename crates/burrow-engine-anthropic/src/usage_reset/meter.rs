//! Claude's usage meter writer on top of the shared meter schema
//! (`burrow_settings::meter`).

use super::pass::{Account, Reading, Reset};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub use burrow_settings::meter::{FRESH, METERED, Snapshot, Span, Unfit, Window};

/// Claude's meter in a reading: its week, and its session while one runs.
pub fn claude(reading: &Reading, at: f64) -> Snapshot {
    let mut windows = BTreeMap::from([(
        "seven_day".to_owned(),
        Window {
            used: reading.used,
            resets_at: reading.ends,
        },
    )]);
    if let Some(session) = &reading.session {
        windows.insert("five_hour".to_owned(), session.clone());
    }
    Snapshot {
        windows,
        credits: false,
        read_at: at,
        requested_at: Some(at),
    }
}

/// An account whose every fresh reading is kept as Claude's meter in DIR;
/// keeping it never changes what the pass decides.
pub struct Meter<A> {
    pub inner: A,
    pub dir: PathBuf,
}
impl<A: Account> Account for Meter<A> {
    fn read(&mut self) -> Result<Reading, String> {
        let started = crate::usage_reset::now();
        let reading = self.inner.read()?;
        let mut snapshot = claude(&reading, crate::usage_reset::now());
        snapshot.requested_at = Some(started);
        if let Err(e) = snapshot.record(&self.dir, "claude") {
            eprintln!("couldn't record Claude's meter: {e}");
        }
        Ok(reading)
    }
    /// A copy isn't kept: nothing says when it was asked for, so it can't
    /// show proj a refusal over, and it would take the place of a reading
    /// that can.
    fn copy(&mut self) -> Option<(f64, Reading)> {
        self.inner.copy()
    }
    fn reset(&mut self, keep: &mut dyn FnMut() -> Result<(), String>) -> Reset {
        self.inner.reset(keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn window(used: f64) -> Window {
        Window {
            used,
            resets_at: 20000.0,
        }
    }

    fn snapshot(windows: &[(&str, f64)], credits: bool, read_at: f64) -> Snapshot {
        Snapshot {
            windows: windows
                .iter()
                .map(|(n, u)| ((*n).to_owned(), window(*u)))
                .collect(),
            credits,
            read_at,
            requested_at: Some(read_at),
        }
    }

    #[test]
    fn each_engine_keeps_its_last_reading_and_the_log_keeps_every_one() {
        let dir = tempfile::tempdir().unwrap();
        let reading = Reading {
            used: 81.0,
            week: "2026-11-07T12:00".into(),
            ends: 20000.0,
            session: Some(window(97.0)),
        };
        claude(&reading, 10000.0)
            .record(dir.path(), "claude")
            .unwrap();
        claude(
            &Reading {
                used: 82.0,
                session: None,
                ..reading
            },
            10002.0,
        )
        .record(dir.path(), "claude")
        .unwrap();
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["engine"], "claude");
        assert_eq!(lines[0]["windows"]["five_hour"]["used"], 97.0);
        assert_eq!(lines[0]["windows"]["seven_day"]["used"], 81.0);
        assert_eq!(lines[1]["engine"], "claude");
        // The last reading stands alone: a session that ended is gone.
        let last = Snapshot::read(dir.path(), "claude", 10003.0).unwrap();
        assert_eq!(last, snapshot(&[("seven_day", 82.0)], false, 10002.0));
        assert!(!dir.path().join("claude.tmp").exists());
    }

    #[test]
    fn meter_timestamp_precedes_the_request_even_when_the_response_is_delayed() {
        struct Delayed {
            observed: f64,
        }
        impl Account for Delayed {
            fn read(&mut self) -> Result<Reading, String> {
                self.observed = crate::usage_reset::now();
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(Reading {
                    used: 1.0,
                    week: "week".into(),
                    ends: 20000.0,
                    session: None,
                })
            }
            fn copy(&mut self) -> Option<(f64, Reading)> {
                None
            }
            fn reset(&mut self, _: &mut dyn FnMut() -> Result<(), String>) -> Reset {
                unreachable!()
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut metered = Meter {
            inner: Delayed { observed: 0.0 },
            dir: dir.path().into(),
        };
        metered.read().unwrap();
        let snapshot = Snapshot::read(dir.path(), "claude", crate::usage_reset::now()).unwrap();
        assert!(
            snapshot.requested_at.unwrap() <= metered.inner.observed,
            "a delayed response must not postdate an intervening refusal"
        );
    }
}
