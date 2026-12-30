//! Separate from burrow-stats. No producer connects to a remote service.
mod actions;
mod delivery;
mod host;
mod logs;
mod pressure;

use std::path::{Path, PathBuf};

use burrow_stats::{DAY, Result, now, open};
use rusqlite::{Connection, params};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Config {
    db: PathBuf,
    days: i64,
    users: Vec<String>,
    cache_slots: usize,
    socket: PathBuf,
    sa: Option<PathBuf>,
    sadf: PathBuf,
    sccache: Option<PathBuf>,
    conary: Option<PathBuf>,
    owners: Vec<String>,
    gh: Option<PathBuf>,
    labels: Vec<String>,
}

fn main() -> std::process::ExitCode {
    // Third-party output, RPC errors and parsing diagnostics can contain
    // credentials, URLs, prompts or names. Only report fixed stage names.
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("burrow-stats-collect failed; check burrow-stats status");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [mode, config] = &args[..] else {
        return Err("expected mode and config".into());
    };
    let cfg: Config = serde_json::from_slice(&std::fs::read(config)?)?;
    if !(1..=90).contains(&cfg.days) {
        return Err("invalid retention".into());
    }
    if mode == "cache" {
        return host::cache(&cfg);
    }
    let mut db = open(&cfg.db, true)?;
    let cutoff = now() - cfg.days * DAY;
    match mode.to_str() {
        Some("listen") => host::listen(&db, &cfg),
        Some("sample") => {
            prune(&mut db, cutoff)?;
            if let Some(dir) = &cfg.sa {
                let result = pressure::sample(&mut db, &cfg.sadf, dir, cutoff);
                // A stale or missing source is visible in status. It mustn't
                // make an otherwise healthy switch fail its host checks.
                status(&db, "pressure", "", result.is_ok())?;
            }
            Ok(())
        }
        Some("sync") => actions::sync(&mut db, &cfg, cutoff),
        _ => Err("unknown mode".into()),
    }
}

fn status(db: &Connection, source: &str, scope: &str, ok: bool) -> Result<()> {
    db.execute(
        "INSERT INTO sources(source,scope,at,last_ok,ok)
         VALUES (?1,?2,?3,iif(?4,?3,NULL),?4)
         ON CONFLICT(source,scope) DO UPDATE SET at=excluded.at,ok=excluded.ok,
         last_ok=coalesce(excluded.last_ok,sources.last_ok)",
        params![source, scope, now(), ok],
    )?;
    Ok(())
}

fn prune(db: &mut Connection, cutoff: i64) -> Result<()> {
    let tx = db.transaction()?;
    for table in ["events", "pressure", "cache", "runs", "pulls", "sources"] {
        tx.execute(&format!("DELETE FROM {table} WHERE at < ?"), [cutoff])?;
    }
    // Keep room for the other sources even if a producer spends every
    // per-minute token for the entire retention period.
    tx.execute(
        "DELETE FROM events WHERE rowid <=
                (SELECT rowid FROM events ORDER BY rowid DESC LIMIT 1 OFFSET 100000)",
        [],
    )?;
    tx.commit()?;
    status(db, "retention", "", true)
}

fn bounded(cmd: &mut std::process::Command, seconds: u64, max: usize) -> Result<Vec<u8>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let output = burrow_process::output(cmd, None, deadline, max)?;
    if !output.status.success() {
        return Err("collector command failed".into());
    }
    Ok(output.stdout)
}

fn program(path: &Option<PathBuf>) -> Result<&Path> {
    path.as_deref().ok_or_else(|| "collector disabled".into())
}

#[cfg(test)]
mod tests;
