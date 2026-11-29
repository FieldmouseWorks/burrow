//! The engines' usage meters, as proj and the probe read them: one file an
//! engine in the meters dir (`claude.json`), its last fresh reading whole,
//! and `log`, one line a reading (`{"engine": ..., ...}`), for the history.
//! Every limit window an engine has counts (a five-hour session and a week),
//! and so does paid usage that carries on past them: an engine with credits
//! is never short, whatever its windows say.

use crate::pass::{Account, Reading, Reset};
use crate::store::write;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// How long a pass may book its next for at most, so the meters stay
/// fresh: a five-hour window can go from half used to used up in less than
/// the hour a week's burn would otherwise wait.
pub const METERED: f64 = 900.0;
/// How old a reading may be and still move a turn: the passes read at least
/// every [`METERED`], so an older one says they've stopped.
pub const FRESH: f64 = 3600.0;

/// One engine's meter: the meters dir's ENGINE.json, and the log's lines.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    /// Each limit window by the engine's name for it.
    pub windows: BTreeMap<String, Window>,
    /// Paid usage that carries on once a window is used up.
    pub credits: bool,
    /// When the reading completed, in seconds since the epoch.
    pub read_at: f64,
    /// Before the fresh reading was requested. Older producers did not keep
    /// this: their readings can route work but cannot prove recovery after
    /// a refusal while a request was in flight.
    #[serde(default)]
    pub requested_at: Option<f64>,
}

/// Why an engine's reading can't move a turn: there's none, it can't be
/// read or parsed, a window's percent makes no sense, or it's from the
/// future or older than [`FRESH`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "unfit", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Unfit {
    Missing,
    Unreadable { error: String },
    Malformed { error: String },
    OutOfRange { window: String, used: f64 },
    Future { read_at: f64 },
    Stale { read_at: f64 },
}

/// One limit window: percent used, 0 to 100, and when it resets by itself,
/// in seconds since the epoch.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub used: f64,
    pub resets_at: f64,
}

/// How long a limit window runs, whatever an engine calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Span {
    FiveHour,
    Week,
}

impl Span {
    /// The span of a window by its engine's name for it: Claude's
    /// (`five_hour`, `seven_day`, as [`claude`] keeps them); None for one
    /// of another length.
    pub fn of(name: &str) -> Option<Span> {
        match name {
            "five_hour" => Some(Span::FiveHour),
            "seven_day" => Some(Span::Week),
            _ => None,
        }
    }
}

impl Snapshot {
    /// ENGINE's reading in DIR, if there's one fresh at NOW that makes
    /// sense. A missing, malformed, future or stale one is none: it moves
    /// nothing.
    pub fn read(dir: &Path, engine: &str, now: f64) -> Option<Self> {
        Self::check(dir, engine, now).ok()
    }

    /// ENGINE's reading in DIR if it's fresh at NOW and makes sense, or
    /// why it isn't: the evidence a usage selection keeps for each engine.
    pub fn check(dir: &Path, engine: &str, now: f64) -> Result<Self, Unfit> {
        let path = dir.join(format!("{engine}.json"));
        let bytes = fs::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Unfit::Missing,
            _ => Unfit::Unreadable {
                error: format!("{}: {e}", path.display()),
            },
        })?;
        let s: Self = serde_json::from_slice(&bytes).map_err(|e| Unfit::Malformed {
            error: e.to_string(),
        })?;
        if !s.read_at.is_finite() {
            return Err(Unfit::Malformed {
                error: "read_at isn't a time".into(),
            });
        }
        if let Some((name, w)) = s
            .windows
            .iter()
            .find(|(_, w)| !(0.0..=100.0).contains(&w.used))
        {
            return Err(Unfit::OutOfRange {
                window: name.clone(),
                used: w.used,
            });
        }
        if s.read_at > now {
            return Err(Unfit::Future { read_at: s.read_at });
        }
        if now - s.read_at >= FRESH {
            return Err(Unfit::Stale { read_at: s.read_at });
        }
        Ok(s)
    }

    /// ENGINE's reading in DIR as it was written, however old: for showing
    /// it (proj's live snapshot), never for moving a turn ([`Self::read`]).
    pub fn load(dir: &Path, engine: &str) -> Option<Self> {
        let bytes = fs::read(dir.join(format!("{engine}.json"))).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Short of usage at PCT: a window at or past it, and no credits to
    /// carry on with.
    pub fn short(&self, pct: f64) -> bool {
        !self.credits && self.windows.values().any(|w| w.used >= pct)
    }

    /// Room for a turn: credits, or no window used up.
    pub fn room(&self) -> bool {
        self.credits || self.windows.values().all(|w| w.used < 100.0)
    }

    /// As a weekly reading for the usage watcher, when `seven_day` is there
    /// and its reset time formats as a UTC timestamp.
    pub fn reading(&self) -> Option<Reading> {
        let week_window = self.windows.get("seven_day")?;
        let ends = week_window.resets_at;
        let ts = jiff::Timestamp::from_second(ends.round() as i64).ok()?;
        Some(Reading {
            used: week_window.used,
            week: ts.to_string().chars().take(16).collect(),
            ends,
            session: self.windows.get("five_hour").cloned(),
        })
    }

    /// When this reading was taken, for ordering and age: before the request
    /// started when known, never after completion.
    fn observed_at(&self) -> f64 {
        match self.requested_at {
            Some(req) if req.is_finite() => req.min(self.read_at),
            _ => self.read_at,
        }
    }

    /// Whether every window percent is within 0..=100 and `read_at` is finite.
    fn valid_for_ordering(&self) -> bool {
        self.read_at.is_finite()
            && self
                .windows
                .values()
                .all(|w| (0.0..=100.0).contains(&w.used))
    }

    /// Whether `self` is an older reading than `other` (requested earlier, or
    /// requested at the same instant and completed earlier).
    fn is_older_than(&self, other: &Self) -> bool {
        if !other.valid_for_ordering() {
            return false;
        }
        if !self.read_at.is_finite() {
            return true;
        }
        let (a, b) = (self.observed_at(), other.observed_at());
        a < b || (a == b && self.read_at < other.read_at)
    }

    /// Keep it as ENGINE's reading in DIR when it is not older than the
    /// snapshot already there, and add it to the log.
    pub fn record(&self, dir: &Path, engine: &str) -> Result<(), String> {
        let recorded = self.record_if_newer(dir, engine)?;
        match recorded.log_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Record this reading, returning whether `{engine}.json` was updated or
    /// superseded by an already-recorded snapshot requested later. Any error
    /// appending to `log` is reported separately so callers never lose track
    /// of whether `{engine}.json` was superseded.
    fn record_if_newer(&self, dir: &Path, engine: &str) -> Result<RecordResult, String> {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let lock_path = dir.join(format!(".{engine}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        lock.lock()
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let path = dir.join(format!("{engine}.json"));
        let existing = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let json = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let outcome = match existing {
            Some(old) if self.is_older_than(&old) => RecordOutcome::Superseded(old),
            _ => {
                write(&path, format!("{json}\n").as_bytes())?;
                RecordOutcome::Replaced
            }
        };
        let mut line = serde_json::json!({ "engine": engine });
        if let (Some(line), serde_json::Value::Object(fields)) = (line.as_object_mut(), json) {
            line.extend(fields);
        }
        let log = dir.join("log");
        let log_error = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .and_then(|mut file| {
                file.write_all(format!("{line}\n").as_bytes())?;
                file.sync_all()
            })
            .err()
            .map(|e| format!("{}: {e}", log.display()));
        Ok(RecordResult { outcome, log_error })
    }

    /// As a reading to stand in for a slower live read that started at STARTED
    /// when this already-recorded snapshot superseded it at NOW. Requires a
    /// finite `requested_at` in `STARTED..=read_at` so a legacy reading without
    /// request time or a clock-skewed snapshot can't pretend to postdate a
    /// reset or an intervening read, and requires the snapshot to be fresh,
    /// not from the future, and carry a valid weekly reading.
    fn superseding_reading(&self, started: f64, now: f64) -> Option<(f64, Reading)> {
        let req = self.requested_at?;
        if !req.is_finite()
            || req < started
            || req > self.read_at
            || !self.valid_for_ordering()
            || self.read_at > now
            || now - self.read_at >= FRESH
        {
            return None;
        }
        Some((self.observed_at(), self.reading()?))
    }
}

enum RecordOutcome {
    Replaced,
    Superseded(Snapshot),
}

struct RecordResult {
    outcome: RecordOutcome,
    log_error: Option<String>,
}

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

/// An account whose every fresh reading is kept as Claude's meter in DIR; when
/// a later-requested snapshot already superseded a slower live read, `read()`
/// adopts that newer snapshot if eligible and fails rather than returning the
/// superseded reading otherwise.
pub struct Meter<A> {
    pub inner: A,
    pub dir: PathBuf,
    /// Timestamp of the `claude.json` reading `read()` last recorded or
    /// adopted in this pass.
    pub recorded_at: Option<f64>,
}
impl<A: Account> Account for Meter<A> {
    fn read(&mut self) -> Result<Reading, String> {
        let started = crate::now();
        let reading = self.inner.read()?;
        let at = crate::now();
        let mut snapshot = claude(&reading, at);
        snapshot.requested_at = Some(started);
        match snapshot.record_if_newer(&self.dir, "claude") {
            Err(e) => {
                eprintln!("couldn't record Claude's meter: {e}");
                Ok(reading)
            }
            Ok(recorded) => {
                if let Some(e) = recorded.log_error {
                    eprintln!("couldn't record Claude's meter: {e}");
                }
                match recorded.outcome {
                    RecordOutcome::Replaced => {
                        self.recorded_at = Some(at);
                        Ok(reading)
                    }
                    RecordOutcome::Superseded(newer) => {
                        if let Some((observed_at, newer_reading)) =
                            newer.superseding_reading(started, crate::now())
                        {
                            self.recorded_at = Some(observed_at);
                            Ok(newer_reading)
                        } else {
                            Err("meter reading was superseded by an unusable newer snapshot"
                                .to_owned())
                        }
                    }
                }
            }
        }
    }
    fn recorded(&mut self) -> Option<(f64, Reading)> {
        let snapshot = Snapshot::read(&self.dir, "claude", crate::now())?;
        Some((snapshot.observed_at(), snapshot.reading()?))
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
    fn only_a_fresh_sensible_reading_counts() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s: Snapshot| {
            let _ = fs::remove_file(dir.path().join("claude.json"));
            s.record(dir.path(), "claude").unwrap();
            Snapshot::read(dir.path(), "claude", 10000.0)
        };
        assert!(Snapshot::read(dir.path(), "claude", 10000.0).is_none());
        assert!(at(snapshot(&[("seven_day", 50.0)], false, 9000.0)).is_some());
        // An hour old, from the future, or past 100%.
        assert!(at(snapshot(&[("seven_day", 50.0)], false, 10000.0 - FRESH)).is_none());
        assert!(at(snapshot(&[("seven_day", 50.0)], false, 10001.0)).is_none());
        assert!(at(snapshot(&[("seven_day", 101.0)], false, 9000.0)).is_none());
        // Another program's file, or half of one.
        fs::write(dir.path().join("claude.json"), r#"{"utilization": 50.0}"#).unwrap();
        assert!(Snapshot::read(dir.path(), "claude", 10000.0).is_none());
    }

    #[test]
    fn short_at_any_window_unless_it_has_credits_and_room_until_one_is_used_up() {
        let both = snapshot(&[("five_hour", 96.0), ("seven_day", 40.0)], false, 0.0);
        assert!(both.short(95.0));
        assert!(!both.short(97.0));
        assert!(both.room());
        let out = snapshot(&[("five_hour", 100.0), ("seven_day", 60.0)], false, 0.0);
        assert!(out.short(95.0) && !out.room());
        // Credits carry it past every window.
        let paid = Snapshot {
            credits: true,
            ..out
        };
        assert!(!paid.short(95.0) && paid.room());
    }

    #[test]
    fn meter_timestamp_precedes_the_request_even_when_the_response_is_delayed() {
        struct Delayed {
            observed: f64,
        }
        impl Account for Delayed {
            fn read(&mut self) -> Result<Reading, String> {
                self.observed = crate::now();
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
            recorded_at: None,
        };
        metered.read().unwrap();
        let snapshot = Snapshot::read(dir.path(), "claude", crate::now()).unwrap();
        assert_eq!(metered.recorded_at, Some(snapshot.read_at));
        assert!(
            snapshot.requested_at.unwrap() <= metered.inner.observed,
            "a delayed response must not postdate an intervening refusal"
        );
    }

    #[test]
    fn recorded_reads_back_a_fresh_shared_meter() {
        struct Uncalled;
        impl Account for Uncalled {
            fn read(&mut self) -> Result<Reading, String> {
                panic!("should not read live")
            }
            fn copy(&mut self) -> Option<(f64, Reading)> {
                None
            }
            fn reset(&mut self, _: &mut dyn FnMut() -> Result<(), String>) -> Reset {
                unreachable!()
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let reading = Reading {
            used: 12.5,
            week: "2026-11-04T19:00".into(),
            ends: 1_793_818_800.0,
            session: Some(window(25.0)),
        };
        let at = crate::now() - 10.0;
        claude(&reading, at).record(dir.path(), "claude").unwrap();
        let mut metered = Meter {
            inner: Uncalled,
            dir: dir.path().into(),
            recorded_at: None,
        };
        assert_eq!(metered.recorded(), Some((at, reading)));
    }

    #[test]
    fn snapshot_timestamps_round_trip_without_ulp_drift() {
        let dir = tempfile::tempdir().unwrap();
        // Exact epoch timestamp that drifted by 1 ULP without serde_json's
        // float_roundtrip feature (1795712392.5840235 -> 1795712392.5840237).
        let at = 1_795_712_392.584_023_5_f64;
        let expected = snapshot(&[("seven_day", 12.5)], false, at);
        expected.record(dir.path(), "claude").unwrap();
        let read_back = Snapshot::read(dir.path(), "claude", at + 10.0).unwrap();
        assert_eq!(read_back, expected);
    }

    #[test]
    fn slower_earlier_request_cannot_overwrite_newer_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let now = crate::now();
        // Request B started later (now - 7s) and completed first (now - 6s)
        // with higher utilization (95%).
        let newer = Snapshot {
            requested_at: Some(now - 7.0),
            ..snapshot(&[("seven_day", 95.0)], false, now - 6.0)
        };
        newer.record(dir.path(), "claude").unwrap();
        // Request A started earlier (now - 10s) and finished later (now - 0.5s,
        // e.g. waiting on EXIT_GRACE) with stale utilization (80%).
        let slower_older = Snapshot {
            requested_at: Some(now - 10.0),
            ..snapshot(&[("seven_day", 80.0)], false, now - 0.5)
        };
        slower_older.record(dir.path(), "claude").unwrap();

        // claude.json keeps the newer request, while log keeps both for history.
        let kept = Snapshot::read(dir.path(), "claude", now).unwrap();
        assert_eq!(kept, newer);
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        assert_eq!(log.lines().count(), 2);

        // Concurrent writers across threads always leave the newest request.
        let conc = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for i in 0..16 {
                let dir = conc.path();
                scope.spawn(move || {
                    let s = Snapshot {
                        requested_at: Some(1000.0 + i as f64),
                        // Deliberately invert completion time relative to request time.
                        ..snapshot(&[("seven_day", i as f64)], false, 2000.0 - i as f64)
                    };
                    s.record(dir, "claude").unwrap();
                });
            }
        });
        let latest = Snapshot::read(conc.path(), "claude", 2100.0).unwrap();
        assert_eq!(latest.requested_at, Some(1015.0));
        assert_eq!(latest.windows["seven_day"].used, 15.0);
    }

    #[test]
    fn recorded_uses_request_time_and_read_preserves_newer_shared_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let now = crate::now();
        // A reading requested 20s ago that finished 1s ago reports its request
        // time, not its delayed completion time, so pass() cannot treat it as
        // newer than an intervening reading.
        let delayed = Snapshot {
            requested_at: Some(now - 20.0),
            ..snapshot(&[("seven_day", 40.0)], false, now - 1.0)
        };
        delayed.record(dir.path(), "claude").unwrap();

        struct Interleaved {
            dir: PathBuf,
            newer_at: f64,
        }
        impl Account for Interleaved {
            fn read(&mut self) -> Result<Reading, String> {
                // While this read is in flight, another process starts later
                // and records a newer snapshot first.
                std::thread::sleep(std::time::Duration::from_millis(10));
                let later = crate::now();
                self.newer_at = later;
                let newer = Snapshot {
                    requested_at: Some(later),
                    ..snapshot(&[("seven_day", 90.0)], false, later)
                };
                newer.record(&self.dir, "claude").unwrap();
                std::thread::sleep(std::time::Duration::from_millis(10));
                Ok(Reading {
                    used: 50.0,
                    week: "2026-11-04T19:00".into(),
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

        let mut metered = Meter {
            inner: Interleaved {
                dir: dir.path().into(),
                newer_at: 0.0,
            },
            dir: dir.path().into(),
            recorded_at: None,
        };
        let (recorded_at, reading) = metered.recorded().unwrap();
        assert_eq!(recorded_at, now - 20.0);
        assert_eq!(reading.used, 40.0);

        let got = metered.read().unwrap();
        assert_eq!(
            got.used, 90.0,
            "must adopt the newer eligible snapshot instead of returning the superseded reading"
        );
        assert_eq!(
            metered.recorded_at,
            Some(metered.inner.newer_at),
            "recorded_at must track the newer snapshot's request time, not the slower read's completion"
        );
        let kept = Snapshot::read(dir.path(), "claude", crate::now()).unwrap();
        assert_eq!(kept.windows["seven_day"].used, 90.0);
    }

    #[test]
    fn superseded_read_uses_newer_eligible_snapshot_for_pass_decisions() {
        use crate::pass::{State, pass};

        // Case 1: slow read sees 99% in old week, but a later-requested
        // snapshot records 0% after rollover or manual reset -> must not press.
        struct SlowOverLine {
            dir: PathBuf,
            newer_used: f64,
            newer_ends: f64,
            newer_at: f64,
            break_log: bool,
            asked: usize,
        }
        impl Account for SlowOverLine {
            fn read(&mut self) -> Result<Reading, String> {
                std::thread::sleep(std::time::Duration::from_millis(10));
                let later = crate::now();
                self.newer_at = later;
                let newer = Snapshot {
                    windows: BTreeMap::from([(
                        "seven_day".to_owned(),
                        Window {
                            used: self.newer_used,
                            resets_at: self.newer_ends,
                        },
                    )]),
                    credits: false,
                    read_at: later,
                    requested_at: Some(later),
                };
                newer.record(&self.dir, "claude").unwrap();
                if self.break_log {
                    fs::remove_file(self.dir.join("log")).unwrap();
                    fs::create_dir(self.dir.join("log")).unwrap();
                }
                // Simulate waiting for EXIT_GRACE after the newer snapshot landed.
                std::thread::sleep(std::time::Duration::from_millis(10));
                Ok(Reading {
                    used: 99.0,
                    week: "2026-11-04T19:00".into(),
                    ends: 1_793_818_800.0,
                    session: None,
                })
            }
            fn copy(&mut self) -> Option<(f64, Reading)> {
                None
            }
            fn reset(&mut self, _: &mut dyn FnMut() -> Result<(), String>) -> Reset {
                self.asked += 1;
                Reset::Pressed("should not press".into())
            }
        }

        // Rollover to next week at 0% used.
        let dir = tempfile::tempdir().unwrap();
        let next_week_ends = 1_794_423_600.0; // 2026-11-11T19:00
        let mut metered = Meter {
            inner: SlowOverLine {
                dir: dir.path().into(),
                newer_used: 0.0,
                newer_ends: next_week_ends,
                newer_at: 0.0,
                break_log: false,
                asked: 0,
            },
            dir: dir.path().into(),
            recorded_at: None,
        };
        let now = crate::now();
        let outcome = pass(
            &mut metered,
            &mut |_| Ok(()),
            State::default(),
            2.0,
            now,
            "now",
        );
        assert_eq!(
            metered.inner.asked, 0,
            "rollover snapshot must prevent reset"
        );
        assert!(!outcome.state.pressed);
        assert_eq!(outcome.state.week.as_deref(), Some("2026-11-11T19:00"));
        assert_eq!(outcome.state.last, Some((now, 0.0)));
        assert_eq!(metered.recorded_at, Some(metered.inner.newer_at));

        // Same week after manual reset to 5% used, even if appending to log fails.
        let dir = tempfile::tempdir().unwrap();
        let mut metered = Meter {
            inner: SlowOverLine {
                dir: dir.path().into(),
                newer_used: 5.0,
                newer_ends: 1_793_818_800.0,
                newer_at: 0.0,
                break_log: true,
                asked: 0,
            },
            dir: dir.path().into(),
            recorded_at: None,
        };
        let now = crate::now();
        let outcome = pass(
            &mut metered,
            &mut |_| Ok(()),
            State::default(),
            2.0,
            now,
            "now",
        );
        assert_eq!(
            metered.inner.asked, 0,
            "manual reset snapshot must prevent reset"
        );
        assert_eq!(outcome.state.last, Some((now, 5.0)));
        assert_eq!(metered.recorded_at, Some(metered.inner.newer_at));

        // Case 2: slow read sees 80% (under the line), but a later-requested
        // snapshot records 99% (over the line) -> must press the banked reset.
        struct SlowUnderLine {
            dir: PathBuf,
            reads: usize,
            asked: usize,
        }
        impl Account for SlowUnderLine {
            fn read(&mut self) -> Result<Reading, String> {
                self.reads += 1;
                if self.reads == 1 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    let later = crate::now();
                    let newer = Snapshot {
                        windows: BTreeMap::from([(
                            "seven_day".to_owned(),
                            Window {
                                used: 99.0,
                                resets_at: 1_793_818_800.0,
                            },
                        )]),
                        credits: false,
                        read_at: later,
                        requested_at: Some(later),
                    };
                    newer.record(&self.dir, "claude").unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    Ok(Reading {
                        used: 80.0,
                        week: "2026-11-04T19:00".into(),
                        ends: 1_793_818_800.0,
                        session: None,
                    })
                } else {
                    Ok(Reading {
                        used: 0.0,
                        week: "2026-11-04T19:00".into(),
                        ends: 1_793_818_800.0,
                        session: None,
                    })
                }
            }
            fn copy(&mut self) -> Option<(f64, Reading)> {
                None
            }
            fn reset(&mut self, keep: &mut dyn FnMut() -> Result<(), String>) -> Reset {
                self.asked += 1;
                keep().unwrap();
                Reset::Pressed("Weekly reset used".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut metered = Meter {
            inner: SlowUnderLine {
                dir: dir.path().into(),
                reads: 0,
                asked: 0,
            },
            dir: dir.path().into(),
            recorded_at: None,
        };
        let now = crate::now();
        let outcome = pass(
            &mut metered,
            &mut |_| Ok(()),
            State::default(),
            2.0,
            now,
            "now",
        );
        assert_eq!(
            metered.inner.asked, 1,
            "newer over-line snapshot must trigger reset"
        );
        assert!(outcome.state.pressed);
        assert_eq!(outcome.state.last, Some((now, 0.0)));
    }

    #[test]
    fn superseded_read_rejects_ineligible_newer_snapshot_and_blocks_reset() {
        use crate::pass::{RETRY, State, pass};

        struct IneligibleSuperseder {
            dir: PathBuf,
            make_existing: fn(f64) -> Snapshot,
            asked: usize,
        }
        impl Account for IneligibleSuperseder {
            fn read(&mut self) -> Result<Reading, String> {
                std::thread::sleep(std::time::Duration::from_millis(10));
                let existing = (self.make_existing)(crate::now());
                existing.record(&self.dir, "claude").unwrap();
                Ok(Reading {
                    used: 99.0,
                    week: "2026-11-04T19:00".into(),
                    ends: 1_793_818_800.0,
                    session: None,
                })
            }
            fn copy(&mut self) -> Option<(f64, Reading)> {
                None
            }
            fn reset(&mut self, _: &mut dyn FnMut() -> Result<(), String>) -> Reset {
                self.asked += 1;
                Reset::Pressed("should not press".into())
            }
        }

        type MakeSnapshot = fn(f64) -> Snapshot;
        let cases: [(&str, MakeSnapshot); 4] = [
            ("missing requested_at", |t| Snapshot {
                requested_at: None,
                ..snapshot(&[("seven_day", 5.0)], false, t)
            }),
            ("future read_at", |t| Snapshot {
                requested_at: Some(t + 60.0),
                ..snapshot(&[("seven_day", 5.0)], false, t + 60.0)
            }),
            ("requested_at after read_at", |t| Snapshot {
                requested_at: Some(t + 10.0),
                ..snapshot(&[("seven_day", 5.0)], false, t)
            }),
            ("missing seven_day window", |t| Snapshot {
                requested_at: Some(t),
                ..snapshot(&[("five_hour", 5.0)], false, t)
            }),
        ];

        for (label, make_existing) in cases {
            let dir = tempfile::tempdir().unwrap();
            let mut metered = Meter {
                inner: IneligibleSuperseder {
                    dir: dir.path().into(),
                    make_existing,
                    asked: 0,
                },
                dir: dir.path().into(),
                recorded_at: None,
            };
            let now = crate::now();
            let outcome = pass(
                &mut metered,
                &mut |_| Ok(()),
                State::default(),
                2.0,
                now,
                "now",
            );
            assert_eq!(
                metered.inner.asked, 0,
                "{label}: superseded reading must not press reset"
            );
            assert_eq!(
                metered.recorded_at, None,
                "{label}: must not advance recorded_at"
            );
            assert_eq!(outcome.state.failed_reads, 1, "{label}: should retry");
            assert_eq!(outcome.wake, now + RETRY, "{label}: should book RETRY");
            let kept = Snapshot::load(dir.path(), "claude").unwrap();
            assert_ne!(
                kept.windows.get("seven_day").map(|w| w.used),
                Some(99.0),
                "{label}: must not overwrite claude.json with superseded reading"
            );
        }
    }
}
