//! Runs `cn flow kick OWNER/REPO` for a `conaryd`-held repository when kicked
//! by `burrow-watchdog` (via `burrow-events`), then refreshes the watch and
//! owner-notice projections immediately.
//!
//! Enforces every safety gate before running `cn`:
//! - pipeline switch must admit `train` (fail-closed if unreadable);
//! - landing record must give the repository to `conaryd` (`h.lands(Owner::Conaryd)`);
//! - settings must allow the repository (not paused);
//! - `conary-flow` pause files (machine and repository) must be absent and readable.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use burrow_settings::landing::{Owner, Record};
use burrow_settings::pipeline::{self, Layer};
use conary_core::op::Repo;
use conary_github::events::Runtime;
use serde::Deserialize;

use crate::landing::watch::{self, WatchConfig};

const DEFAULT_LOCK_WAIT: Duration = Duration::from_secs(300);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(200);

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

/// Kick `repo` via `cn flow kick`, then refresh watch projections on success.
pub fn run(cfg: &KickConfig, repo_str: &str) -> Result<Outcome, String> {
    let deadline = Instant::now() + DEFAULT_LOCK_WAIT;
    run_with_wait(cfg, repo_str, DEFAULT_LOCK_WAIT, |program, args| {
        run_cn_retrying(cfg, repo_str, program, args, deadline)
    })
}

/// Kick every active, unpaused `conaryd`-held repository via `cn flow kick`
/// (used for stale-source recovery), refreshing watch projections only when
/// every invoked flow pass succeeds.
pub fn run_all(cfg: &KickConfig) -> Result<Outcome, String> {
    let deadline = Instant::now() + DEFAULT_LOCK_WAIT;
    run_all_with_wait(cfg, DEFAULT_LOCK_WAIT, |program, args| {
        let repo_str = args.get(2).and_then(|s| s.to_str()).unwrap_or_default();
        run_cn_retrying(cfg, repo_str, program, args, deadline)
    })
}

enum CnError {
    LockBusy,
    Other(String),
}

fn run_cn(program: &Path, args: &[std::ffi::OsString]) -> Result<(), CnError> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CnError::Other(format!("{}: {e}", program.display())))?;
    let mut stderr_buf = String::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_string(&mut stderr_buf);
    }
    if !stderr_buf.is_empty() {
        eprint!("{stderr_buf}");
    }
    let status = child
        .wait()
        .map_err(|e| CnError::Other(format!("{}: {e}", program.display())))?;
    if status.success() {
        Ok(())
    } else if stderr_buf.contains("lock acquisition failed")
        || stderr_buf.contains("operation would block")
    {
        Err(CnError::LockBusy)
    } else {
        Err(CnError::Other(format!(
            "cn flow kick exited with {}",
            status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string())
        )))
    }
}

fn run_cn_retrying(
    cfg: &KickConfig,
    repo_str: &str,
    program: &Path,
    args: &[std::ffi::OsString],
    deadline: Instant,
) -> Result<(), String> {
    let repo: Repo = repo_str
        .parse()
        .map_err(|e| format!("{repo_str}: not a repository: {e}"))?;
    loop {
        match run_cn(program, args) {
            Ok(()) => return Ok(()),
            Err(CnError::LockBusy) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(format!(
                        "{}: cn flow kick blocked on flow lock",
                        repo.canonical()
                    ));
                }
                std::thread::sleep(LOCK_POLL_INTERVAL.min(deadline - now));
                wait_for_repo_lock(&cfg.watch.data, &repo, deadline)?;
            }
            Err(CnError::Other(e)) => return Err(e),
        }
    }
}

fn wait_for_repo_lock(data: &Path, repo: &Repo, deadline: Instant) -> Result<(), String> {
    let lock_path = data.join("flow").join(repo.canonical()).join("lock");
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        {
            Ok(file) => match file.try_lock() {
                Ok(()) => {
                    let _ = file.unlock();
                    return Ok(());
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(format!(
                            "{}: flow lock {} is still held",
                            repo.canonical(),
                            lock_path.display()
                        ));
                    }
                    std::thread::sleep(LOCK_POLL_INTERVAL.min(deadline - now));
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(format!("{}: {e}", lock_path.display()));
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", lock_path.display())),
        }
    }
}

/// [`run`] with an injected command runner for deterministic tests.
pub fn run_with(
    cfg: &KickConfig,
    repo_str: &str,
    invoke: impl FnOnce(&Path, &[std::ffi::OsString]) -> Result<(), String>,
) -> Result<Outcome, String> {
    run_with_wait(cfg, repo_str, DEFAULT_LOCK_WAIT, invoke)
}

/// [`run_with`] with an explicit bound on waiting for a held repository lock.
pub fn run_with_wait(
    cfg: &KickConfig,
    repo_str: &str,
    lock_wait: Duration,
    invoke: impl FnOnce(&Path, &[std::ffi::OsString]) -> Result<(), String>,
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

    let deadline = Instant::now() + lock_wait;
    wait_for_repo_lock(&cfg.watch.data, &repo, deadline)?;
    let args = build_kick_args(cfg, &repo)?;
    invoke(&cfg.cn, &args)?;
    // Refresh watch projections only after `cn flow kick` succeeds so a failed
    // flow pass never advances `watch.at` and masks a stale source.
    watch::run(&cfg.watch).map_err(|e| e.to_string())?;
    Ok(Outcome::Kicked)
}

/// [`run_all`] with an injected command runner for deterministic tests.
pub fn run_all_with(
    cfg: &KickConfig,
    invoke: impl FnMut(&Path, &[std::ffi::OsString]) -> Result<(), String>,
) -> Result<Outcome, String> {
    run_all_with_wait(cfg, DEFAULT_LOCK_WAIT, invoke)
}

/// [`run_all_with`] with an explicit bound on waiting for held repository locks.
pub fn run_all_with_wait(
    cfg: &KickConfig,
    lock_wait: Duration,
    mut invoke: impl FnMut(&Path, &[std::ffi::OsString]) -> Result<(), String>,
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

    let deadline = Instant::now() + lock_wait;
    let mut kicked = 0usize;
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
        match wait_for_repo_lock(&cfg.watch.data, &repo, deadline)
            .and_then(|()| build_kick_args(cfg, &repo))
            .and_then(|args| invoke(&cfg.cn, &args))
        {
            Ok(()) => kicked += 1,
            Err(e) => errors.push(format!("{repo_canon}: {e}")),
        }
    }

    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    watch::run(&cfg.watch).map_err(|e| e.to_string())?;
    if kicked == 0 {
        Ok(Outcome::Skipped(
            "no active unpaused conaryd-held repos to kick".into(),
        ))
    } else {
        Ok(Outcome::Kicked)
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
