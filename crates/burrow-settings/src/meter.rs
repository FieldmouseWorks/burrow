//! The engines' usage meters, as proj, the reviewer and the probe read them:
//! one file an engine in the meters dir (`claude.json`), its last fresh
//! reading whole, and `log`, one line a reading (`{"engine": ..., ...}`), for
//! the history. Every limit window an engine has counts (a five-hour session
//! and a week), and so does paid usage that carries on past them: an engine
//! with credits is never short, whatever its windows say.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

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
    /// (`five_hour`, `seven_day`); None for one of another length.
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

    /// Keep it as ENGINE's reading in DIR, and add it to the log.
    pub fn record(&self, dir: &Path, engine: &str) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let json = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let path = dir.join(format!("{engine}.json"));
        burrow_process::durable::write_public(&path, format!("{json}\n").as_bytes())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let mut line = serde_json::json!({ "engine": engine });
        if let (Some(line), serde_json::Value::Object(fields)) = (line.as_object_mut(), json) {
            line.extend(fields);
        }
        let log = dir.join("log");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| format!("{}: {e}", log.display()))?;
        file.write_all(format!("{line}\n").as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("{}: {e}", log.display()))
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
    fn only_a_fresh_sensible_reading_counts() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s: Snapshot| {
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
}
