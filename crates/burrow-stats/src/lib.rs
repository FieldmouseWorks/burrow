//! The collector owns schema changes. Reports open an existing database read-only.
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub const DAY: i64 = 86_400_000;
pub const DEFAULT_DB: &str = "/var/lib/burrow/telemetry/stats.sqlite";

pub fn now() -> i64 {
    burrow_process::stamp().as_millis() as i64
}

pub fn timestamp(s: &str) -> Option<i64> {
    Some(s.parse::<jiff::Timestamp>().ok()?.as_millisecond())
}

pub fn open(path: &Path, write: bool) -> Result<Connection> {
    // On activation the listener and timers can race to change an empty
    // database to WAL mode. SQLite may reject concurrent lock upgrades
    // immediately, even with a busy timeout. Serialize only writer setup.
    let timeout = Duration::from_secs(3);
    let _setup = (write && path != Path::new(":memory:"))
        .then(|| {
            burrow_process::lock::open_exclusive(&path.with_added_extension("init.lock"), timeout)
        })
        .transpose()?;
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(timeout)?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON;",
    )?;
    let version = db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
    if version != 1 && !(write && version == 0) {
        return Err("unsupported telemetry schema".into());
    }
    if write {
        // 256 MiB at the default page size, plus an auto-checkpointed WAL.
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
                          PRAGMA max_page_count=65536; PRAGMA journal_size_limit=4194304;",
        )?;
        if version == 0 {
            db.execute_batch(SCHEMA)?;
        }
    } else {
        db.execute_batch("PRAGMA query_only=ON;")?;
    }
    Ok(db)
}

// All wall times and durations are Unix milliseconds and elapsed milliseconds.
// Only completed attempts. NULL durations mean unobserved, never zero-filled.
const SCHEMA: &str = "
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS sources(
  source TEXT, scope TEXT, at INTEGER, last_ok INTEGER, ok INTEGER, page INTEGER DEFAULT 1,
  etag TEXT, swept INTEGER DEFAULT 0,
  PRIMARY KEY(source, scope)
) STRICT;
CREATE TABLE IF NOT EXISTS runs(
  repo TEXT, run INTEGER, attempt INTEGER, workflow INTEGER, label TEXT, sha TEXT,
  at INTEGER, wait_ms INTEGER, run_ms INTEGER, result TEXT,
  jobs_at INTEGER DEFAULT 0, failures INTEGER DEFAULT 0,
  PRIMARY KEY(repo,run,attempt)
) STRICT;
CREATE INDEX IF NOT EXISTS runs_time ON runs(at);
CREATE INDEX IF NOT EXISTS runs_sha ON runs(repo,sha);
CREATE TABLE IF NOT EXISTS jobs(
  repo TEXT, run INTEGER, attempt INTEGER, job INTEGER, name TEXT, series TEXT,
  wait_ms INTEGER, run_ms INTEGER, result TEXT, log_at INTEGER, failures INTEGER DEFAULT 0,
  PRIMARY KEY(repo,job),
  FOREIGN KEY(repo,run,attempt) REFERENCES runs ON DELETE CASCADE
) STRICT;
CREATE INDEX IF NOT EXISTS jobs_run ON jobs(repo,run,attempt);
CREATE TABLE IF NOT EXISTS phases(
  repo TEXT, job INTEGER, seq INTEGER, phase TEXT, ms INTEGER, verdict TEXT,
  pr INTEGER, risk TEXT, requests INTEGER,
  PRIMARY KEY(repo,job,seq),
  FOREIGN KEY(repo,job) REFERENCES jobs ON DELETE CASCADE
) STRICT;
CREATE INDEX IF NOT EXISTS phases_pr ON phases(repo,pr);
CREATE TABLE IF NOT EXISTS pulls(
  repo TEXT, pr INTEGER, sha TEXT, at INTEGER, lead_ms INTEGER, reviews INTEGER,
  rounds INTEGER, first_ms INTEGER, after_ms INTEGER, undo_green INTEGER,
  checked INTEGER, risk TEXT, reverted INTEGER, revisions INTEGER, negative TEXT,
  PRIMARY KEY(repo,pr)
) STRICT;
CREATE INDEX IF NOT EXISTS pulls_time ON pulls(at);
CREATE TABLE IF NOT EXISTS events(
  at INTEGER, kind TEXT, wait_ms INTEGER, run_ms INTEGER, exit INTEGER
) STRICT;
CREATE INDEX IF NOT EXISTS events_time ON events(at);
CREATE TABLE IF NOT EXISTS cache(
  slot INTEGER, at INTEGER, epoch INTEGER, hits INTEGER, misses INTEGER,
  evictions INTEGER, bytes INTEGER, capacity INTEGER, PRIMARY KEY(slot,at)
) STRICT;
CREATE TABLE IF NOT EXISTS pressure(
  at INTEGER PRIMARY KEY, seconds INTEGER, cpu REAL, io REAL, memory REAL,
  cpu_peak REAL, io_peak REAL, memory_peak REAL
) STRICT;
PRAGMA user_version=1;
COMMIT;
";
