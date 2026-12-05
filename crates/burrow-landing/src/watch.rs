//! Projects `conary-flow`'s per-repo state (`conary_github::flow::status` and
//! per-PR records) into a `burrow-watchdog` watch file (`watch.json`) and a
//! deduplicated owner-notice projection (`owner-notices.json`).
//!
//! Runs as the flow's user so it can read private `CONARY_DATA` (`0700`) and
//! writes both projection files durably with mode `0644` for `burrow-watchdog`
//! (which runs as `burrow.user`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use burrow_settings::landing::{Owner, Record};
use conary_core::op::Repo;
use conary_github::flow::{
    Config as FlowConfig, Data, Degraded, Door, OwnerNotice, Pause, Record as FlowRecord, Scope,
    Stage, WaitOn,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn default_kick_handler() -> String {
    "conary-flow".to_owned()
}

/// Configuration for `burrow-landing watch`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WatchConfig {
    /// `burrow-settings`'s tracked config file (overlay, landingRecord, allowed/paused).
    pub settings: PathBuf,
    /// `conary-flow`'s mutable data directory (`CONARY_DATA`).
    pub data: PathBuf,
    /// Output watch file for `burrow-watchdog`.
    pub watch: PathBuf,
    /// Output owner-notices file for `burrow-watchdog`.
    pub owner_notices: PathBuf,
    /// `burrow-events` handler name used for per-repo kicks (`HANDLER/OWNER/REPO`).
    #[serde(default = "default_kick_handler")]
    pub kick_handler: String,
    /// Optional loopback URL (`http://127.0.0.1:PORT/kick/watchdog`) nudged when
    /// projected watch items or owner notices change.
    #[serde(default)]
    pub watchdog_kick: Option<String>,
    /// Optional directory containing rendered per-repo flow configs (`owner/repo.json`).
    #[serde(default)]
    pub flow_configs: Option<PathBuf>,
}

impl WatchConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.kick_handler.is_empty() || self.kick_handler.contains('/') {
            return Err(format!(
                "kickHandler must be a non-empty handler name without '/': {:?}",
                self.kick_handler
            ));
        }
        Ok(())
    }
}

/// One watch entry written to `watch.json`, matching `burrow-watchdog`'s
/// `Entry` (`Item` + `Waiting`) schema for the single stall rule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WatchEntry {
    pub repo: String,
    pub what: String,
    pub phase: String,
    pub since: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<f64>,
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub kick: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claude: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
}

/// Watch file written for `burrow-watchdog`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WatchFile {
    pub at: f64,
    pub items: BTreeMap<String, WatchEntry>,
}

/// FP10 subject key for one-way-door owner requests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectKey {
    pub door: String,
    pub repo: String,
    pub pr: u64,
    pub scope: String,
}

/// One owner notice written to `owner-notices.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectedNotice {
    pub key: String,
    pub repo: String,
    pub pr: u64,
    pub kind: String,
    pub since: f64,
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<SubjectKey>,
}

/// Owner-notices projection file written for `burrow-watchdog`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OwnerNoticesFile {
    pub at: f64,
    pub notices: BTreeMap<String, ProjectedNotice>,
}

/// Result of one projection run.
#[derive(Clone, Debug, PartialEq)]
pub struct Projection {
    pub watch: WatchFile,
    pub notices: OwnerNoticesFile,
    pub watch_changed: bool,
    pub notices_changed: bool,
}

/// Exit code (`EX_TEMPFAIL`) returned by `burrow-landing watch` only when
/// watched inputs keep mutating across all [`MAX_PASSES`] passes and systemd
/// should schedule a follow-up run via `RestartForceExitStatus`. Permanent
/// errors (malformed JSON, unreadable files, I/O errors) exit with `1`.
pub const UNSTABILIZED_EXIT_CODE: u8 = 75;

/// Error returned by [`run`] / [`run_at`], separating retryable input churn
/// from permanent configuration, decode, or I/O failures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchError {
    /// Watched inputs kept changing through all [`MAX_PASSES`] passes.
    Unstabilized(String),
    /// Static error that will not resolve on an immediate restart.
    Permanent(String),
}

impl WatchError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Unstabilized(_) => UNSTABILIZED_EXIT_CODE,
            Self::Permanent(_) => 1,
        }
    }
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unstabilized(msg) | Self::Permanent(msg) => f.write_str(msg),
        }
    }
}

/// Project all `conaryd`-held repos, write both projection files durably, and
/// kick `burrow-watchdog` when items, notices, or `watch.at` advance.
pub fn run(cfg: &WatchConfig) -> Result<Projection, WatchError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    run_at(cfg, now)
}

/// Maximum consecutive projection passes when watched inputs mutate while
/// `burrow-landing watch` is active (`Type=oneshot` services do not queue a
/// second `PathChanged` activation mid-run).
const MAX_PASSES: usize = 8;

/// Deterministic variant of [`run`] for tests.
pub fn run_at(cfg: &WatchConfig, now: u64) -> Result<Projection, WatchError> {
    run_at_with_hook(cfg, now, |_| {})
}

/// Core watch loop with a post-write hook for tests to simulate concurrent
/// input changes during an active projection pass.
pub(crate) fn run_at_with_hook<F>(
    cfg: &WatchConfig,
    now: u64,
    mut after_write: F,
) -> Result<Projection, WatchError>
where
    F: FnMut(usize),
{
    cfg.validate().map_err(WatchError::Permanent)?;
    let pre_watch_at = read_optional::<WatchFile>(&cfg.watch).map(|old| old.at);
    let mut any_watch_changed = false;
    let mut any_notices_changed = false;
    let mut last: Option<(WatchFile, OwnerNoticesFile)> = None;
    let mut stabilized = false;

    for pass in 0..MAX_PASSES {
        let before = input_fingerprint(cfg);
        let (watch, notices) = match project(cfg, now) {
            Ok(projected) => projected,
            Err(e) => {
                // Retry if inputs mutated mid-read; fail closed immediately on
                // static corrupt/unreadable inputs.
                if input_fingerprint(cfg) != before {
                    if pass + 1 < MAX_PASSES {
                        continue;
                    }
                    return Err(WatchError::Unstabilized(format!(
                        "watched inputs kept changing while reading across {MAX_PASSES} passes: {e}"
                    )));
                }
                return Err(WatchError::Permanent(e));
            }
        };
        let prev_watch = read_optional::<WatchFile>(&cfg.watch);
        let prev_notices = read_optional::<OwnerNoticesFile>(&cfg.owner_notices);
        let watch_changed = prev_watch
            .as_ref()
            .is_none_or(|old| old.items != watch.items);
        let notices_changed = prev_notices
            .as_ref()
            .is_none_or(|old| old.notices != notices.notices);
        any_watch_changed |= watch_changed;
        any_notices_changed |= notices_changed;

        // Always refresh `watch.json` so its `at` timestamp stays current for
        // `staleMinutes` monitoring.
        write_public_json(&cfg.watch, &watch).map_err(WatchError::Permanent)?;
        if notices_changed || !cfg.owner_notices.exists() {
            write_public_json(&cfg.owner_notices, &notices).map_err(WatchError::Permanent)?;
        }
        last = Some((watch, notices));

        after_write(pass);

        if input_fingerprint(cfg) == before {
            stabilized = true;
            break;
        }
    }

    let (watch, notices) = last.expect("at least one watch pass completes");
    let watch_at_advanced = pre_watch_at.is_none_or(|old_at| watch.at > old_at);
    if (any_watch_changed || any_notices_changed || watch_at_advanced)
        && let Some(url) = &cfg.watchdog_kick
        && let Err(e) = burrow_events::kick::kick(url, Duration::from_secs(5))
    {
        eprintln!("burrow-landing watch: couldn't kick {url}: {e}");
    }
    if !stabilized {
        return Err(WatchError::Unstabilized(format!(
            "watched inputs kept changing across {MAX_PASSES} projection passes; rerun required"
        )));
    }
    Ok(Projection {
        watch,
        notices,
        watch_changed: any_watch_changed,
        notices_changed: any_notices_changed,
    })
}

/// Minimal view of `flow/<owner>/<repo>/open` for O(live) fingerprinting.
#[derive(Deserialize)]
struct OpenPrs {
    #[serde(default)]
    prs: Vec<u64>,
}

/// Fingerprint of the O(live) inputs `burrow-landing watch` reads or triggers on
/// (`events.json`, `machine.pause`, settings, overlay, landing record, and each
/// `conaryd`-held repo's `open`, `pause`, flow config, open PR records listed
/// in `open`, and live job files referenced by those open PR records). Retained
/// closed-PR and historical job files outside `open` are never scanned or read.
pub(crate) fn input_fingerprint(cfg: &WatchConfig) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hash_file(&mut hasher, "settings", &cfg.settings);
    hash_file(&mut hasher, "events", &cfg.data.join("events.json"));
    hash_file(
        &mut hasher,
        "machine.pause",
        &cfg.data.join("flow").join("machine.pause"),
    );

    if let Ok(settings) = crate::read_json::<burrow_settings::Config>(&cfg.settings) {
        hash_file(&mut hasher, "overlay", &settings.overlay);
        if let Some(record_path) = &settings.landing_record {
            hash_file(&mut hasher, "landing_record", record_path);
            if let Ok(record) = Record::read(record_path) {
                for (repo_key, holding) in &record.repos {
                    if !holding.lands(Owner::Conaryd) {
                        continue;
                    }
                    if let Ok(repo) = repo_key.parse::<Repo>() {
                        hash_repo_inputs(&mut hasher, cfg, &repo);
                    }
                }
            }
        }
    }

    hasher.finalize().into()
}

fn hash_repo_inputs(hasher: &mut Sha256, cfg: &WatchConfig, repo: &Repo) {
    let canon = repo.canonical();
    let dir = cfg.data.join("flow").join(&canon);
    let open_path = dir.join("open");
    hash_file(hasher, &format!("repo:{canon}:open"), &open_path);
    hash_file(hasher, &format!("repo:{canon}:pause"), &dir.join("pause"));
    if let Some(flow_dir) = &cfg.flow_configs {
        hash_file(
            hasher,
            &format!("repo:{canon}:config"),
            &flow_dir.join(format!("{canon}.json")),
        );
    }
    let Ok(open_bytes) = fs::read(&open_path) else {
        return;
    };
    let Ok(open) = serde_json::from_slice::<OpenPrs>(&open_bytes) else {
        return;
    };
    let mut prs = open.prs;
    prs.sort_unstable();
    prs.dedup();
    for pr in prs {
        hash_file(
            hasher,
            &format!("repo:{canon}:pr:{pr}"),
            &dir.join(format!("{pr}.json")),
        );
        if let Ok(rec) = Data::read(&cfg.data, repo, pr) {
            for (idx, work) in rec.jobs.iter().enumerate() {
                hash_file(
                    hasher,
                    &format!("repo:{canon}:pr:{pr}:job:{idx}"),
                    &work.path,
                );
                hash_file(
                    hasher,
                    &format!("repo:{canon}:pr:{pr}:wait:{idx}"),
                    &work.path.with_extension("wait"),
                );
            }
        }
    }
}

fn hash_file(hasher: &mut Sha256, label: &str, path: &Path) {
    hasher.update((label.len() as u64).to_le_bytes());
    hasher.update(label.as_bytes());
    match fs::metadata(path) {
        Ok(meta) => {
            hasher.update([1u8]);
            hasher.update(meta.len().to_le_bytes());
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
            {
                hasher.update(dur.as_secs().to_le_bytes());
                hasher.update(dur.subsec_nanos().to_le_bytes());
            }
            match fs::read(path) {
                Ok(bytes) => {
                    hasher.update([1u8]);
                    hasher.update((bytes.len() as u64).to_le_bytes());
                    hasher.update(&bytes);
                }
                Err(e) => {
                    hasher.update([2u8]);
                    hasher.update(format!("{:?}", e.kind()).as_bytes());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            hasher.update([0u8]);
        }
        Err(e) => {
            hasher.update([3u8]);
            hasher.update(format!("{:?}", e.kind()).as_bytes());
        }
    }
}

/// Pure projection from `conary-flow` state on disk into watchdog items and
/// owner notices, failing closed if settings, the landing record, or any pause
/// file cannot be read.
pub fn project(cfg: &WatchConfig, now: u64) -> Result<(WatchFile, OwnerNoticesFile), String> {
    let settings: burrow_settings::Config = crate::read_json(&cfg.settings)?;
    let record_path = settings
        .landing_record
        .clone()
        .ok_or("burrow-settings keeps no landing record (landingRecord)")?;
    let record = Record::read(&record_path)?;
    let admission = settings.snapshot()?;
    // Fail closed if the machine pause file is corrupt/unreadable.
    let _machine_pause = conary_github::flow::pause::read_machine(&cfg.data)
        .map_err(|e| format!("machine pause: {e}"))?;

    let mut items = BTreeMap::new();
    let mut notices = BTreeMap::new();

    for (repo_key, holding) in &record.repos {
        if !holding.lands(Owner::Conaryd) {
            continue;
        }
        let repo: Repo = repo_key
            .parse()
            .map_err(|e| format!("{repo_key}: not a repository: {e}"))?;
        project_repo(
            cfg,
            &repo,
            admission.repo_allowed(repo_key),
            now,
            &mut items,
            &mut notices,
        )?;
    }

    Ok((
        WatchFile {
            at: now as f64,
            items,
        },
        OwnerNoticesFile {
            at: now as f64,
            notices,
        },
    ))
}

fn project_repo(
    cfg: &WatchConfig,
    repo: &Repo,
    allowed_by_settings: bool,
    now: u64,
    items: &mut BTreeMap<String, WatchEntry>,
    notices: &mut BTreeMap<String, ProjectedNotice>,
) -> Result<(), String> {
    let repo_canon = repo.canonical();
    let flow_pause = conary_github::flow::pause::read(&cfg.data, repo)
        .map_err(|e| format!("{repo_canon}: pause: {e}"))?;
    let paused_why = pause_reason(&repo_canon, flow_pause.as_ref(), allowed_by_settings);
    let flow_cfg = load_flow_config(cfg.flow_configs.as_deref(), repo)?;
    let status = conary_github::flow::status(&cfg.data, repo, &flow_cfg, now)
        .map_err(|e| format!("{repo_canon}: flow status: {e}"))?;

    for watched in &status.prs {
        let rec = Data::read(&cfg.data, repo, watched.pr).ok();
        let key = format!("{repo_canon}#{}", watched.pr);
        let what = format!("PR #{} in {repo_canon}", watched.pr);
        let link = format!("https://github.com/{repo_canon}/pull/{}", watched.pr);

        if let Some(why) = &paused_why {
            if let Some(entry) = paused_entry(
                &repo_canon,
                &what,
                &link,
                watched.wait.as_ref().map(|w| (w.stage, w.wait_on, w.since)),
                rec.as_ref(),
                flow_pause.as_ref(),
                status.read_at,
                why,
                now,
            ) {
                items.insert(key, entry);
            }
            continue;
        }

        if let Some(stall) = &watched.wait {
            items.insert(
                key,
                active_watch_entry(
                    cfg,
                    &repo_canon,
                    watched.pr,
                    &what,
                    &link,
                    (stall.stage, stall.wait_on, stall.since, stall.due),
                    rec.as_ref(),
                ),
            );
        }
        collect_owner_request(
            &repo_canon,
            watched.pr,
            &what,
            &link,
            watched
                .owner
                .as_ref()
                .map(|l| (&l.key, l.since, l.reason.as_deref())),
            rec.as_ref(),
            notices,
        );
        collect_owner_notice(
            &repo_canon,
            watched.pr,
            &what,
            &link,
            watched.notice,
            rec.as_ref(),
            status.read_at,
            now,
            notices,
        );
    }

    collect_degraded(
        cfg,
        &repo_canon,
        &status.degraded,
        status.read_at,
        paused_why.as_deref(),
        now,
        items,
    );
    Ok(())
}

fn active_watch_entry(
    cfg: &WatchConfig,
    repo_canon: &str,
    pr: u64,
    what: &str,
    link: &str,
    (stage, wait_on, since, due): (Stage, Option<WaitOn>, u64, u64),
    rec: Option<&FlowRecord>,
) -> WatchEntry {
    let decision = rec.and_then(|r| r.decision.as_ref());
    let head = rec.map(|r| r.memory.head.as_str()).unwrap_or_default();
    let phase = decision
        .map(|d| d.description.trim())
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| stage_fallback(stage, wait_on));
    WatchEntry {
        repo: repo_canon.to_owned(),
        what: what.to_owned(),
        phase,
        since: since as f64,
        due: Some(due as f64),
        link: Some(link.to_owned()),
        kick: Some(format!("{}/{repo_canon}", cfg.kick_handler)),
        claude: decision.is_some_and(|d| d.on_usage),
        wait: Some(wait_word(stage, wait_on).to_owned()),
        wait_on: wait_targets(repo_canon, pr, head, stage, wait_on, rec),
        paused: None,
    }
}

fn collect_owner_request(
    repo_canon: &str,
    pr: u64,
    what: &str,
    link: &str,
    listed: Option<(&conary_github::flow::Subject, u64, Option<&str>)>,
    rec: Option<&FlowRecord>,
    notices: &mut BTreeMap<String, ProjectedNotice>,
) {
    let Some((subject, since, reason)) = listed else {
        return;
    };
    let door = door_slug(subject.door);
    let scope_hash = short_hash(&subject.scope);
    let nkey = format!("door:{door}:{}#{}:{scope_hash}", subject.repo, subject.pr);
    let marker = rec
        .and_then(|r| r.decision.as_ref())
        .and_then(|d| d.owner.as_ref())
        .filter(|o| o.key == *subject)
        .and_then(|o| o.marker.clone());
    notices.insert(
        nkey.clone(),
        ProjectedNotice {
            key: nkey,
            repo: repo_canon.to_owned(),
            pr,
            kind: door.to_owned(),
            since: since as f64,
            what: what.to_owned(),
            link: Some(link.to_owned()),
            why: subject.door.to_string(),
            detail: reason.map(str::to_owned),
            marker,
            subject: Some(SubjectKey {
                door: door.to_owned(),
                repo: subject.repo.clone(),
                pr: subject.pr,
                scope: subject.scope.clone(),
            }),
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn collect_owner_notice(
    repo_canon: &str,
    pr: u64,
    what: &str,
    link: &str,
    notice: Option<OwnerNotice>,
    rec: Option<&FlowRecord>,
    read_at: Option<u64>,
    now: u64,
    notices: &mut BTreeMap<String, ProjectedNotice>,
) {
    let Some(notice) = notice else {
        return;
    };
    let (kind, why) = match notice {
        OwnerNotice::NoReviewer => (
            "no_reviewer",
            "No review of the PR head arrived after its push",
        ),
        OwnerNotice::OpenOverDay => ("open_over_day", "PR has been open over a day"),
    };
    let nkey = format!("notice:{kind}:{repo_canon}#{pr}");
    let since = rec
        .and_then(|r| (r.memory.seen > 0).then_some(r.memory.seen))
        .or(read_at)
        .unwrap_or(now);
    let detail = rec
        .and_then(|r| r.decision.as_ref())
        .map(|d| d.description.trim())
        .filter(|d| !d.is_empty())
        .map(str::to_owned);
    notices.insert(
        nkey.clone(),
        ProjectedNotice {
            key: nkey,
            repo: repo_canon.to_owned(),
            pr,
            kind: kind.to_owned(),
            since: since as f64,
            what: what.to_owned(),
            link: Some(link.to_owned()),
            why: why.to_owned(),
            detail,
            marker: None,
            subject: None,
        },
    );
}

fn collect_degraded(
    cfg: &WatchConfig,
    repo_canon: &str,
    degraded: &[conary_github::flow::DegradedPr],
    read_at: Option<u64>,
    paused_why: Option<&str>,
    now: u64,
    items: &mut BTreeMap<String, WatchEntry>,
) {
    for deg in degraded {
        if deg.degradation.what != Degraded::Record {
            continue;
        }
        let key = format!("{repo_canon}#{}", deg.pr);
        if items.contains_key(&key) {
            continue;
        }
        let at = read_at.unwrap_or(now) as f64;
        let phase = format!("flow record unreadable: {}", deg.degradation.why);
        items.insert(
            key,
            WatchEntry {
                repo: repo_canon.to_owned(),
                what: format!("PR #{} in {repo_canon}", deg.pr),
                phase,
                since: at,
                due: paused_why.is_none().then_some(at),
                link: Some(format!("https://github.com/{repo_canon}/pull/{}", deg.pr)),
                kick: paused_why
                    .is_none()
                    .then(|| format!("{}/{repo_canon}", cfg.kick_handler)),
                claude: false,
                wait: Some("degraded record".to_owned()),
                wait_on: Vec::new(),
                paused: paused_why.map(str::to_owned),
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paused_entry(
    repo_canon: &str,
    what: &str,
    link: &str,
    stall: Option<(Stage, Option<WaitOn>, u64)>,
    rec: Option<&FlowRecord>,
    flow_pause: Option<&Pause>,
    read_at: Option<u64>,
    paused_why: &str,
    now: u64,
) -> Option<WatchEntry> {
    let decision = rec.and_then(|r| r.decision.as_ref());
    let mem_wait = rec.and_then(|r| r.memory.wait.as_ref());
    if stall.is_none() && mem_wait.is_none() && decision.is_none() {
        return None;
    }
    let stage = stall
        .map(|(s, _, _)| s)
        .or_else(|| mem_wait.map(|w| w.stage))
        .or_else(|| decision.map(|d| d.stage))
        .unwrap_or(Stage::None);
    let wait_on = stall
        .and_then(|(_, w, _)| w)
        .or_else(|| decision.and_then(|d| d.wait_on));
    let since = stall
        .map(|(_, _, s)| s)
        .or_else(|| mem_wait.map(|w| w.since))
        .or_else(|| flow_pause.map(|p| p.at))
        .or(read_at)
        .unwrap_or(now);
    let phase = decision
        .map(|d| d.description.trim())
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "paused".to_owned());
    Some(WatchEntry {
        repo: repo_canon.to_owned(),
        what: what.to_owned(),
        phase,
        since: since as f64,
        due: None,
        link: Some(link.to_owned()),
        kick: None,
        claude: false,
        wait: Some(wait_word(stage, wait_on).to_owned()),
        wait_on: Vec::new(),
        paused: Some(paused_why.to_owned()),
    })
}

fn pause_reason(repo: &str, flow_pause: Option<&Pause>, allowed: bool) -> Option<String> {
    if let Some(pause) = flow_pause {
        let scope = match pause.scope {
            Scope::Machine => "machine",
            Scope::Repository => "repository",
        };
        let why = pause.reason.trim();
        return Some(if why.is_empty() {
            format!("conary-flow's {scope} pause to lift")
        } else {
            format!("conary-flow's {scope} pause to lift ({why})")
        });
    }
    if !allowed {
        return Some(format!("the settings to let {repo}'s work move"));
    }
    None
}

fn load_flow_config(dir: Option<&Path>, repo: &Repo) -> Result<FlowConfig, String> {
    let Some(dir) = dir else {
        return Ok(FlowConfig::default());
    };
    let path = dir.join(format!("{}.json", repo.canonical()));
    match fs::read(&path) {
        Ok(bytes) => conary_github::flow::schema::load::<FlowConfig>(&bytes)
            .map(|(cfg, _)| cfg)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FlowConfig::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn door_slug(door: Door) -> &'static str {
    match door {
        Door::R2 => "r2",
        Door::Outside => "outside",
        Door::Judge => "judge",
        Door::Label => "label",
    }
}

fn wait_word(stage: Stage, wait_on: Option<WaitOn>) -> &'static str {
    match (stage, wait_on) {
        (Stage::Ci, _) => "checks",
        (Stage::Review, _) => "review",
        (Stage::Fix, _) => "fix",
        (Stage::Proof, _) => "proof",
        (Stage::ProofSlot, _) => "proof slot",
        (Stage::ReleaseAge, _) => "release age",
        (Stage::Train, _) => "train",
        (Stage::Merge, _) => "merge",
        (Stage::Owner, _) => "owner",
        (Stage::Base, _) => "base",
        (Stage::None, Some(WaitOn::Hold)) => "hold",
        (Stage::None, Some(WaitOn::Sweep)) => "renovate sweep",
        (Stage::None, Some(WaitOn::Train)) => "train",
        (Stage::None, _) => "flow",
    }
}

fn stage_fallback(stage: Stage, wait_on: Option<WaitOn>) -> String {
    format!("waiting on {}", wait_word(stage, wait_on))
}

/// Targets for `#1737`'s cycle detector (`rule::cycles`). Never names the PR's
/// own `owner/repo#N` identity, which would be misread as a self-cycle.
fn wait_targets(
    repo: &str,
    pr: u64,
    head: &str,
    stage: Stage,
    wait_on: Option<WaitOn>,
    rec: Option<&FlowRecord>,
) -> Vec<String> {
    let at = if head.is_empty() {
        format!("{repo}#{pr}")
    } else {
        format!("{repo}@{head}")
    };
    match (stage, wait_on) {
        (Stage::Ci, _) => vec![format!("checks:{at}")],
        (Stage::Review, _) => vec![format!("review:{at}")],
        (Stage::Proof | Stage::ProofSlot, _) => vec![format!("proof:{at}")],
        (Stage::Train, _) | (Stage::None, Some(WaitOn::Train)) => vec![format!("train:{repo}")],
        (Stage::Merge, _) => vec![format!("merge:{repo}#{pr}")],
        (Stage::Fix, _) => {
            let live: Vec<String> = rec
                .into_iter()
                .flat_map(|r| {
                    r.jobs
                        .iter()
                        .filter(|w| {
                            !r.memory.retired_jobs.contains(&w.job.id) && w.job.state.live()
                        })
                        .map(|w| format!("flow-job:{repo}#{pr}:{}", w.job.id))
                })
                .collect();
            if live.is_empty() {
                vec![format!("fix:{repo}#{pr}")]
            } else {
                live
            }
        }
        (Stage::None, Some(WaitOn::Hold)) => vec![format!("hold:{repo}#{pr}")],
        (Stage::None, Some(WaitOn::Sweep)) => vec![format!("sweep:{repo}#{pr}")],
        (Stage::ReleaseAge, _) => vec![format!("release-age:{repo}#{pr}")],
        (Stage::Base, _) => vec![format!("base:{repo}#{pr}")],
        _ => Vec::new(),
    }
}

fn short_hash(s: &str) -> String {
    let hex: String = Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    hex[..16].to_owned()
}

fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Durable atomic write with public `0644` permissions so `burrow-watchdog`
/// (running as `burrow.user`) can read files written by `flowUser`.
pub(crate) fn write_public_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{}: path has no parent", path.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let mut body = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    body.push(b'\n');
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let staging = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        fs::write(&staging, &body)?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o644))?;
        fs::File::open(&staging)?.sync_all()?;
        fs::rename(&staging, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&staging);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(())
}
