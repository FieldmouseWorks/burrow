//! Runs `cn flow kick OWNER/REPO` for a `conaryd`-held repository when kicked
//! by `burrow-watchdog` (via `burrow-events`), then refreshes the watch and
//! owner-notice projections immediately.
//!
//! Enforces every safety gate before running `cn`:
//! - pipeline switch must admit `train` (fail-closed if unreadable);
//! - landing record must give the repository to `conaryd` (`h.lands(Owner::Conaryd)`);
//! - settings must allow the repository (not paused);
//! - `conary-flow` pause files (machine and repository) must be absent and readable.

use std::fs::{OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use burrow_settings::landing::{Owner, Record};
use burrow_settings::pipeline::{self, Layer};
use conary_core::op::Repo;
use conary_github::events::Runtime;
use serde::Deserialize;

use crate::landing::watch::{self, WatchConfig};

/// Configuration for `burrow-landing kick`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KickConfig {
    /// Watch projection config, refreshed after the kick.
    pub watch: WatchConfig,
    /// `cn` executable (`${cfg.package}/bin/cn`).
    pub cn: PathBuf,
    /// `conaryd-events.json` (used to resolve each repo's live flow config).
    pub events: PathBuf,
    /// Classification policy file (`CONARY_POLICY`).
    pub policy: PathBuf,
    /// Ledger anchor repository (`CONARY_ANCHOR_REPO`), when configured.
    #[serde(default)]
    pub anchor_repo: Option<String>,
    /// Pipeline switch file (`burrow.pipeline.file`).
    pub pipeline: PathBuf,
}

impl KickConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.watch.validate()
    }
}

/// Outcome of a repo kick attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Pipeline level is below `train`; no kick ran.
    BelowLayer,
    /// Repository is not held by `conaryd`, or is paused by settings or flow pause.
    Skipped(String),
    /// `cn flow kick` executed and exited 0.
    Kicked,
}

/// Outcome of a single `cn flow kick` invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CnOutcome {
    /// `cn flow kick` exited 0.
    Kicked,
    /// `cn flow kick` exited non-zero because another pass held the repo flow lock.
    LockBusy,
}

/// Kick `repo` via `cn flow kick`, then refresh watch projections on success.
pub fn run(cfg: &KickConfig, repo_str: &str) -> Result<Outcome, String> {
    run_with(cfg, repo_str, run_cn)
}

/// Kick every active, unpaused `conaryd`-held repository via `cn flow kick`
/// (used for stale-source recovery), refreshing watch projections only when
/// every invoked flow pass succeeds.
pub fn run_all(cfg: &KickConfig) -> Result<Outcome, String> {
    run_all_with(cfg, run_cn)
}

pub(crate) fn run_cn(program: &Path, args: &[std::ffi::OsString]) -> Result<CnOutcome, String> {
    let output = Command::new(program)
        .args(args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    if !output.stderr.is_empty() {
        let _ = std::io::stderr().write_all(&output.stderr);
    }
    if output.status.success() {
        return Ok(CnOutcome::Kicked);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code().is_some()
        && stderr.contains("lock acquisition failed because the operation would block")
    {
        return Ok(CnOutcome::LockBusy);
    }
    Err(format!(
        "cn flow kick exited with {}",
        output
            .status
            .code()
            .map_or_else(|| "signal".to_owned(), |c| c.to_string())
    ))
}

/// [`run`] with an injected command runner for deterministic tests.
pub fn run_with(
    cfg: &KickConfig,
    repo_str: &str,
    invoke: impl FnOnce(&Path, &[std::ffi::OsString]) -> Result<CnOutcome, String>,
) -> Result<Outcome, String> {
    cfg.validate()?;
    if pipeline::admit(&cfg.pipeline, Layer::Train).is_err() {
        return Ok(Outcome::BelowLayer);
    }

    let repo: Repo = repo_str
        .parse()
        .map_err(|e| format!("{repo_str}: not a repository: {e}"))?;
    let repo_canon = repo.canonical();

    let settings: burrow_settings::Config = crate::landing::read_json(&cfg.watch.settings)?;
    let record_path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let record = Record::read(&record_path)?;
    if !record.holding(&repo_canon).lands(Owner::Conaryd) {
        return Ok(Outcome::Skipped(format!(
            "{repo_canon} is not held by conaryd"
        )));
    }
    let admission = settings.snapshot()?;
    if let Some(pause) = conary_github::flow::pause::read_machine(&cfg.watch.data)
        .map_err(|e| format!("machine pause: {e}"))?
    {
        return Ok(Outcome::Skipped(format!(
            "conary-flow machine is paused ({})",
            pause.reason
        )));
    }
    if !admission.repo_allowed(&repo_canon) {
        return Ok(Outcome::Skipped(format!(
            "{repo_canon} is paused in settings"
        )));
    }
    if let Some(pause) = conary_github::flow::pause::read(&cfg.watch.data, &repo)
        .map_err(|e| format!("{repo_canon}: pause: {e}"))?
    {
        return Ok(Outcome::Skipped(format!(
            "{repo_canon} is paused in conary-flow ({})",
            pause.reason
        )));
    }

    if flow_lock_busy(&cfg.watch.data, &repo)? {
        return Ok(Outcome::Skipped(format!(
            "{repo_canon} already has a flow pass running"
        )));
    }

    let args = build_kick_args(cfg, &repo)?;
    match invoke(&cfg.cn, &args)? {
        CnOutcome::Kicked => {}
        CnOutcome::LockBusy => {
            return Ok(Outcome::Skipped(format!(
                "{repo_canon} already has a flow pass running"
            )));
        }
    }
    // Refresh watch projections only after `cn flow kick` succeeds so a failed
    // flow pass never advances `watch.at` and masks a stale source.
    watch::run(&cfg.watch).map_err(|e| e.to_string())?;
    Ok(Outcome::Kicked)
}

/// [`run_all`] with an injected command runner for deterministic tests.
pub fn run_all_with(
    cfg: &KickConfig,
    mut invoke: impl FnMut(&Path, &[std::ffi::OsString]) -> Result<CnOutcome, String>,
) -> Result<Outcome, String> {
    cfg.validate()?;
    if pipeline::admit(&cfg.pipeline, Layer::Train).is_err() {
        return Ok(Outcome::BelowLayer);
    }

    let settings: burrow_settings::Config = crate::landing::read_json(&cfg.watch.settings)?;
    let record_path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let record = Record::read(&record_path)?;
    let admission = settings.snapshot()?;
    if let Some(pause) = conary_github::flow::pause::read_machine(&cfg.watch.data)
        .map_err(|e| format!("machine pause: {e}"))?
    {
        watch::run(&cfg.watch).map_err(|e| e.to_string())?;
        return Ok(Outcome::Skipped(format!(
            "conary-flow machine is paused ({})",
            pause.reason
        )));
    }

    let mut kicked = 0usize;
    let mut running = 0usize;
    let mut errors = Vec::new();
    for (repo_key, holding) in &record.repos {
        if !holding.lands(Owner::Conaryd) {
            continue;
        }
        let repo: Repo = repo_key
            .parse()
            .map_err(|e| format!("{repo_key}: not a repository: {e}"))?;
        let repo_canon = repo.canonical();
        if !admission.repo_allowed(&repo_canon) {
            continue;
        }
        if conary_github::flow::pause::read(&cfg.watch.data, &repo)
            .map_err(|e| format!("{repo_canon}: pause: {e}"))?
            .is_some()
        {
            continue;
        }
        if flow_lock_busy(&cfg.watch.data, &repo)? {
            running += 1;
            continue;
        }
        let args = match build_kick_args(cfg, &repo) {
            Ok(args) => args,
            Err(e) => {
                errors.push(format!("{repo_canon}: {e}"));
                continue;
            }
        };
        match invoke(&cfg.cn, &args) {
            Ok(CnOutcome::Kicked) => kicked += 1,
            Ok(CnOutcome::LockBusy) => running += 1,
            Err(e) => errors.push(format!("{repo_canon}: {e}")),
        }
    }

    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    // Never advance `watch.at` when any active repo was skipped due to a held
    // flow lock: a wedged conaryd pass would otherwise mask stale-source checks.
    if running == 0 {
        watch::run(&cfg.watch).map_err(|e| e.to_string())?;
    }
    if kicked == 0 {
        if running > 0 {
            Ok(Outcome::Skipped(
                "every active conaryd-held repo already has a flow pass running".into(),
            ))
        } else {
            Ok(Outcome::Skipped(
                "no active unpaused conaryd-held repos to kick".into(),
            ))
        }
    } else {
        Ok(Outcome::Kicked)
    }
}

/// Returns `true` when `conaryd` (or another `cn flow` pass) currently holds
/// `repo`'s per-repo flow lock, so `cn flow kick` would only fail with `WouldBlock`.
fn flow_lock_busy(data: &Path, repo: &Repo) -> Result<bool, String> {
    let lock_path = data.join("flow").join(repo.canonical()).join("lock");
    let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(format!(
                "{}: lock {}: {e}",
                repo.canonical(),
                lock_path.display()
            ));
        }
    };
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(format!(
            "{}: lock {}: {e}",
            repo.canonical(),
            lock_path.display()
        )),
    }
}

fn build_kick_args(cfg: &KickConfig, repo: &Repo) -> Result<Vec<std::ffi::OsString>, String> {
    let flow_config = resolve_flow_config(cfg, repo)?;
    let mut args: Vec<std::ffi::OsString> = vec![
        "flow".into(),
        "kick".into(),
        repo.to_string().into(),
        "--data".into(),
        cfg.watch.data.as_os_str().to_owned(),
        "--config".into(),
        flow_config.into_os_string(),
        "--policy".into(),
        cfg.policy.as_os_str().to_owned(),
    ];
    if let Some(anchor) = &cfg.anchor_repo {
        args.push("--anchor-repo".into());
        args.push(anchor.into());
    }
    Ok(args)
}

fn resolve_flow_config(cfg: &KickConfig, repo: &Repo) -> Result<PathBuf, String> {
    if let Ok(bytes) = std::fs::read(&cfg.events)
        && let Ok((runtime, _)) = conary_github::flow::schema::load::<Runtime>(&bytes)
        && let Ok(path) = runtime.flow_config.of(repo)
    {
        return Ok(path.to_path_buf());
    }
    if let Some(dir) = &cfg.watch.flow_configs {
        let candidate = dir.join(format!("{}.json", repo.canonical()));
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "{}: no flow config found in {} or flowConfigs",
        repo.canonical(),
        Path::new(&cfg.events).display()
    ))
}
