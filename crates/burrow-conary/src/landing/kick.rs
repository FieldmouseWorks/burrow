//! Runs `cn flow kick OWNER/REPO` for a `conaryd`-held repository when kicked
//! by `burrow-watchdog` (via `burrow-events`), then refreshes the watch and
//! owner-notice projections immediately.
//!
//! Enforces every safety gate before running `cn` (and re-checks them after
//! any lock wait or retry):
//! - pipeline switch must admit `train` (fail-closed if unreadable);
//! - landing record must give the repository to `conaryd` (`h.lands(Owner::Conaryd)`);
//! - settings must allow the repository (not paused);
//! - `conary-flow` pause files (machine and repository) must be absent and readable.

use std::io::{Read, Write};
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
const LOCK_RACE_BACKOFF_BASE: Duration = Duration::from_millis(200);
const MAX_LOCK_RACE_RETRIES: usize = 5;
const MAX_STDERR_CAPTURE: usize = 16 * 1024;
const SPECIFIC_LOCK_BUSY_MSG: &str = "lock acquisition failed because the operation would block";
/// `cn`'s exit for "GitHub couldn't be asked just now" (its rate limit, its own
/// errors, the network): run it again later.
const CN_UNAVAILABLE_EXIT: i32 = 75;
/// How long one kick keeps asking `cn` again while GitHub is unavailable, shared
/// by every repository it kicks, and the wait between two asks. Past it the kick
/// fails, and burrow-events books it again with its backoff.
const UNAVAILABLE_RETRY_WAIT: Duration = Duration::from_secs(6 * 60);
const UNAVAILABLE_RETRY_STEP: Duration = Duration::from_secs(60);

/// How a kick waits: for a held repository's flow lock, and while GitHub is
/// unavailable (`unavailable_wait` in all, asked again every `unavailable_step`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Retry {
    pub(crate) lock_wait: Duration,
    pub(crate) unavailable_wait: Duration,
    pub(crate) unavailable_step: Duration,
}

impl Retry {
    fn standard(lock_wait: Duration) -> Self {
        Self {
            lock_wait,
            unavailable_wait: UNAVAILABLE_RETRY_WAIT,
            unavailable_step: UNAVAILABLE_RETRY_STEP,
        }
    }
}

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

enum Gate {
    Open,
    BelowLayer,
    MachinePaused(String),
    RepoSkipped(String),
}

enum CnError {
    LockBusy(Option<i32>),
    Unavailable,
    Other(String),
}

/// Kick `repo` via `cn flow kick`, then refresh watch projections on success.
pub fn run(cfg: &KickConfig, repo_str: &str) -> Result<Outcome, String> {
    run_repo_inner(cfg, repo_str, Retry::standard(DEFAULT_LOCK_WAIT), run_cn)
}

/// [`run`] with explicit waits, for tests.
pub(crate) fn run_with_retry(
    cfg: &KickConfig,
    repo_str: &str,
    retry: Retry,
) -> Result<Outcome, String> {
    run_repo_inner(cfg, repo_str, retry, run_cn)
}

/// [`run_all`] with explicit waits, for tests.
pub(crate) fn run_all_with_retry(cfg: &KickConfig, retry: Retry) -> Result<Outcome, String> {
    run_all_inner(cfg, retry, run_cn)
}

/// Kick every active, unpaused `conaryd`-held repository via `cn flow kick`
/// (used for stale-source recovery), refreshing watch projections only when
/// every invoked flow pass succeeds.
pub fn run_all(cfg: &KickConfig) -> Result<Outcome, String> {
    run_all_inner(cfg, Retry::standard(DEFAULT_LOCK_WAIT), run_cn)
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
    let mut once = Some(invoke);
    run_repo_inner(
        cfg,
        repo_str,
        Retry::standard(lock_wait),
        move |program, args| {
            let f = once
                .take()
                .ok_or_else(|| CnError::Other("invoke called more than once".into()))?;
            f(program, args).map_err(CnError::Other)
        },
    )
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
    run_all_inner(cfg, Retry::standard(lock_wait), move |program, args| {
        invoke(program, args).map_err(CnError::Other)
    })
}

fn check_global_gates(cfg: &KickConfig) -> Result<Option<Gate>, String> {
    if pipeline::admit(&cfg.pipeline, Layer::Train).is_err() {
        return Ok(Some(Gate::BelowLayer));
    }
    if let Some(pause) = conary_github::flow::pause::read_machine(&cfg.watch.data)
        .map_err(|e| format!("machine pause: {e}"))?
    {
        return Ok(Some(Gate::MachinePaused(pause.reason)));
    }
    Ok(None)
}

fn check_repo_gates(cfg: &KickConfig, repo: &Repo) -> Result<Gate, String> {
    if let Some(closed) = check_global_gates(cfg)? {
        return Ok(closed);
    }
    let repo_canon = repo.canonical();
    let settings: burrow_settings::Config = crate::landing::read_json(&cfg.watch.settings)?;
    let record_path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let record = Record::read(&record_path)?;
    if !record.holding(&repo_canon).lands(Owner::Conaryd) {
        return Ok(Gate::RepoSkipped(format!(
            "{repo_canon} is not held by conaryd"
        )));
    }
    let admission = settings.snapshot()?;
    if !admission.repo_allowed(&repo_canon) {
        return Ok(Gate::RepoSkipped(format!(
            "{repo_canon} is paused in settings"
        )));
    }
    if let Some(pause) = conary_github::flow::pause::read(&cfg.watch.data, repo)
        .map_err(|e| format!("{repo_canon}: pause: {e}"))?
    {
        return Ok(Gate::RepoSkipped(format!(
            "{repo_canon} is paused in conary-flow ({})",
            pause.reason
        )));
    }
    Ok(Gate::Open)
}

fn run_repo_inner(
    cfg: &KickConfig,
    repo_str: &str,
    retry: Retry,
    mut runner: impl FnMut(&Path, &[std::ffi::OsString]) -> Result<(), CnError>,
) -> Result<Outcome, String> {
    cfg.validate()?;
    let repo: Repo = repo_str
        .parse()
        .map_err(|e| format!("{repo_str}: not a repository: {e}"))?;
    match check_repo_gates(cfg, &repo)? {
        Gate::Open => {}
        Gate::BelowLayer => return Ok(Outcome::BelowLayer),
        Gate::MachinePaused(reason) => {
            return Ok(Outcome::Skipped(format!(
                "conary-flow machine is paused ({reason})"
            )));
        }
        Gate::RepoSkipped(reason) => return Ok(Outcome::Skipped(reason)),
    }

    let mut remaining_wait = retry.lock_wait;
    let mut unavailable_wait = retry.unavailable_wait;
    match kick_repo_with_retry(
        cfg,
        &repo,
        &mut remaining_wait,
        &mut unavailable_wait,
        retry.unavailable_step,
        &mut runner,
    )? {
        Gate::Open => {}
        Gate::BelowLayer => return Ok(Outcome::BelowLayer),
        Gate::MachinePaused(reason) => {
            return Ok(Outcome::Skipped(format!(
                "conary-flow machine is paused ({reason})"
            )));
        }
        Gate::RepoSkipped(reason) => return Ok(Outcome::Skipped(reason)),
    }

    // Refresh watch projections only after `cn flow kick` succeeds so a failed
    // flow pass never advances `watch.at` and masks a stale source.
    watch::run(&cfg.watch).map_err(|e| e.to_string())?;
    Ok(Outcome::Kicked)
}

fn run_all_inner(
    cfg: &KickConfig,
    retry: Retry,
    mut runner: impl FnMut(&Path, &[std::ffi::OsString]) -> Result<(), CnError>,
) -> Result<Outcome, String> {
    cfg.validate()?;
    match check_global_gates(cfg)? {
        Some(Gate::BelowLayer) => return Ok(Outcome::BelowLayer),
        Some(Gate::MachinePaused(reason)) => {
            watch::run(&cfg.watch).map_err(|e| e.to_string())?;
            return Ok(Outcome::Skipped(format!(
                "conary-flow machine is paused ({reason})"
            )));
        }
        Some(Gate::Open | Gate::RepoSkipped(_)) | None => {}
    }

    let settings: burrow_settings::Config = crate::landing::read_json(&cfg.watch.settings)?;
    let record_path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let record = Record::read(&record_path)?;

    let mut remaining_wait = retry.lock_wait;
    let mut unavailable_wait = retry.unavailable_wait;
    let mut kicked = 0usize;
    let mut errors = Vec::new();
    let mut global_stop = None;
    for (repo_key, holding) in &record.repos {
        if !holding.lands(Owner::Conaryd) {
            continue;
        }
        let repo: Repo = match repo_key.parse() {
            Ok(repo) => repo,
            Err(e) => {
                errors.push(format!("{repo_key}: not a repository: {e}"));
                return Err(errors.join("; "));
            }
        };
        let repo_canon = repo.canonical();
        match check_repo_gates(cfg, &repo) {
            Ok(Gate::Open) => {}
            Ok(gate @ (Gate::BelowLayer | Gate::MachinePaused(_))) => {
                global_stop = Some(gate);
                break;
            }
            Ok(Gate::RepoSkipped(_)) => continue,
            Err(e) => {
                errors.push(e);
                return Err(errors.join("; "));
            }
        }

        match kick_repo_with_retry(
            cfg,
            &repo,
            &mut remaining_wait,
            &mut unavailable_wait,
            retry.unavailable_step,
            &mut runner,
        ) {
            Ok(Gate::Open) => kicked += 1,
            Ok(gate @ (Gate::BelowLayer | Gate::MachinePaused(_))) => {
                global_stop = Some(gate);
                break;
            }
            Ok(Gate::RepoSkipped(_)) => continue,
            Err(e) => errors.push(format!("{repo_canon}: {e}")),
        }
    }

    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    match global_stop {
        Some(Gate::BelowLayer) => return Ok(Outcome::BelowLayer),
        Some(Gate::MachinePaused(reason)) => {
            watch::run(&cfg.watch).map_err(|e| e.to_string())?;
            return Ok(Outcome::Skipped(format!(
                "conary-flow machine is paused ({reason})"
            )));
        }
        Some(Gate::Open | Gate::RepoSkipped(_)) | None => {}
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

fn kick_repo_with_retry(
    cfg: &KickConfig,
    repo: &Repo,
    remaining_wait: &mut Duration,
    unavailable_wait: &mut Duration,
    unavailable_step: Duration,
    runner: &mut impl FnMut(&Path, &[std::ffi::OsString]) -> Result<(), CnError>,
) -> Result<Gate, String> {
    let mut retries = 0usize;
    loop {
        wait_for_repo_lock(&cfg.watch.data, repo, remaining_wait)?;
        match check_repo_gates(cfg, repo)? {
            Gate::Open => {}
            closed => return Ok(closed),
        }
        let args = build_kick_args(cfg, repo)?;
        match runner(&cfg.cn, &args) {
            Ok(()) => return Ok(Gate::Open),
            Err(CnError::Other(e)) => return Err(e),
            Err(CnError::Unavailable) => {
                if unavailable_wait.is_zero() {
                    return Err(format!(
                        "{}: GitHub couldn't be asked (cn flow kick exited with {CN_UNAVAILABLE_EXIT})",
                        repo.canonical()
                    ));
                }
                let step = unavailable_step.min(*unavailable_wait);
                *unavailable_wait = unavailable_wait.saturating_sub(step);
                std::thread::sleep(step);
            }
            Err(CnError::LockBusy(code)) => {
                if retries >= MAX_LOCK_RACE_RETRIES || remaining_wait.is_zero() {
                    return Err(format!(
                        "{}: cn flow kick exited with {} ({SPECIFIC_LOCK_BUSY_MSG})",
                        repo.canonical(),
                        code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                    ));
                }
                let backoff = LOCK_RACE_BACKOFF_BASE
                    .saturating_mul(1u32 << retries)
                    .min(*remaining_wait);
                retries += 1;
                let sleep_started = Instant::now();
                std::thread::sleep(backoff);
                *remaining_wait = remaining_wait.saturating_sub(sleep_started.elapsed());
            }
        }
    }
}

fn wait_for_repo_lock(
    data: &Path,
    repo: &Repo,
    remaining_wait: &mut Duration,
) -> Result<(), String> {
    let lock_path = data.join("flow").join(repo.canonical()).join("lock");
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", lock_path.display())),
    };

    let wait_started = Instant::now();
    let res = burrow_process::lock::lock_exclusive(&file, *remaining_wait);
    *remaining_wait = remaining_wait.saturating_sub(wait_started.elapsed());
    match res {
        Ok(()) => {
            let _ = file.unlock();
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Err(format!(
            "{}: flow lock {} is still held",
            repo.canonical(),
            lock_path.display()
        )),
        Err(e) => Err(format!("{}: {e}", lock_path.display())),
    }
}

fn run_cn(program: &Path, args: &[std::ffi::OsString]) -> Result<(), CnError> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CnError::Other(format!("{}: {e}", program.display())))?;

    let mut captured = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let mut buf = [0u8; 4096];
        let mut sink = std::io::stderr();
        loop {
            match stderr.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    let _ = sink.write_all(chunk);
                    let _ = sink.flush();
                    append_tail(&mut captured, chunk, MAX_STDERR_CAPTURE);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| CnError::Other(format!("{}: {e}", program.display())))?;
    if status.success() {
        Ok(())
    } else if status.code() == Some(CN_UNAVAILABLE_EXIT) {
        Err(CnError::Unavailable)
    } else if status.code().is_some_and(|c| c != 0)
        && String::from_utf8_lossy(&captured).contains(SPECIFIC_LOCK_BUSY_MSG)
    {
        Err(CnError::LockBusy(status.code()))
    } else {
        Err(CnError::Other(format!(
            "cn flow kick exited with {}",
            status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string())
        )))
    }
}

fn append_tail(buf: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    if chunk.len() >= cap {
        buf.clear();
        buf.extend_from_slice(&chunk[chunk.len() - cap..]);
        return;
    }
    let overflow = (buf.len() + chunk.len()).saturating_sub(cap);
    if overflow > 0 {
        buf.drain(..overflow);
    }
    buf.extend_from_slice(chunk);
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
