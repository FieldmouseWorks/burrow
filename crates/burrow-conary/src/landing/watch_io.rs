//! O(live) input fingerprinting and durable `0644` JSON I/O for
//! [`crate::landing::watch`].

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use burrow_settings::landing::{Owner, Record};
use conary_core::op::Repo;
use conary_github::flow::{Data, Record as FlowRecord, jobs::Work};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::landing::watch::{OwnerNoticesFile, ProjectedNotice, WatchConfig};

/// Live (active, non-retired) flow jobs on an open PR record. Shared by
/// [`crate::landing::watch`] (`wait_targets`) and O(live) input fingerprinting so
/// completed or retired jobs are neither hashed nor emitted as active targets.
pub(crate) fn live_jobs(rec: &FlowRecord) -> impl Iterator<Item = &Work> {
    rec.jobs
        .iter()
        .filter(|w| !rec.memory.retired_jobs.contains(&w.job.id) && w.job.state.live())
}

/// Minimal view of `flow/<owner>/<repo>/open` for O(live) fingerprinting.
#[derive(Deserialize)]
struct OpenPrs {
    #[serde(default)]
    prs: Vec<u64>,
}

/// Prior persisted owner notices on disk, used to fail closed or preserve
/// active owner notices when an open PR's flow record becomes unreadable.
pub(crate) enum PriorNotices {
    Missing,
    Ok(BTreeMap<String, ProjectedNotice>),
    Unreadable(String),
}

pub(crate) fn read_prior_notices(path: &Path) -> PriorNotices {
    match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<OwnerNoticesFile>(&bytes) {
            Ok(file) => PriorNotices::Ok(file.notices),
            Err(e) => PriorNotices::Unreadable(format!("{}: {e}", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PriorNotices::Missing,
        Err(e) => PriorNotices::Unreadable(format!("{}: {e}", path.display())),
    }
}

/// Fingerprint of the O(live) inputs `burrow-landing watch` reads or triggers on
/// (`flow.db`, `flow.db-wal`, `events.json`, `machine.pause`, settings, overlay,
/// landing record, and each `conaryd`-held repo's `open`, `pause`, flow config,
/// open PR records listed in `open`, and live job files referenced by those open
/// PR records). Retained closed-PR and historical job files outside `open` are
/// never scanned or read.
pub(crate) fn input_fingerprint(cfg: &WatchConfig) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hash_file(&mut hasher, "settings", &cfg.settings);
    hash_file(&mut hasher, "flow.db", &cfg.data.join("flow.db"));
    hash_file(&mut hasher, "flow.db-wal", &cfg.data.join("flow.db-wal"));
    hash_file(&mut hasher, "events", &cfg.data.join("events.json"));
    hash_file(
        &mut hasher,
        "machine.pause",
        &cfg.data.join("flow").join("machine.pause"),
    );

    if let Ok(settings) = crate::landing::read_json::<burrow_settings::Config>(&cfg.settings) {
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
            for work in live_jobs(&rec) {
                hash_file(
                    hasher,
                    &format!("repo:{canon}:pr:{pr}:job:{}", work.job.id),
                    &work.path,
                );
                hash_file(
                    hasher,
                    &format!("repo:{canon}:pr:{pr}:wait:{}", work.job.id),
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

pub(crate) fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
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
