//! Durable tracking of in-flight judge runs (`state/inflight/<id>.json`) so a
//! producer restarted mid-build or mid-look re-adopts the surviving systemd
//! unit and joins a re-delivered flow request without starting a duplicate run
//! or burning a second generation.

use crate::build::{Built, Came, Outcome};
use crate::look::Spec;
use conary_core::plugin::{Model, Request, Task};
use conary_github::flow::Revision;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// Serializable copy of [`Built`] persisted across producer restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltRecord {
    pub check: String,
    pub ran: Option<BuiltRan>,
    pub not_run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuiltRan {
    pub argv: Vec<String>,
    pub outcome: OutcomeRecord,
    pub tail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeRecord {
    Passed,
    Failed,
    Broke,
}

impl BuiltRecord {
    pub fn from_built(b: &Built) -> Self {
        match &b.came {
            Came::Ran {
                argv,
                outcome,
                tail,
            } => Self {
                check: b.check.clone(),
                ran: Some(BuiltRan {
                    argv: argv.clone(),
                    outcome: match outcome {
                        Outcome::Passed => OutcomeRecord::Passed,
                        Outcome::Failed => OutcomeRecord::Failed,
                        Outcome::Broke => OutcomeRecord::Broke,
                    },
                    tail: tail.clone(),
                }),
                not_run: None,
            },
            Came::NotRun(why) => Self {
                check: b.check.clone(),
                ran: None,
                not_run: Some((*why).to_owned()),
            },
        }
    }

    pub fn into_built(self) -> Built {
        let came = match (self.ran, self.not_run) {
            (Some(r), _) => Came::Ran {
                argv: r.argv,
                outcome: match r.outcome {
                    OutcomeRecord::Passed => Outcome::Passed,
                    OutcomeRecord::Failed => Outcome::Failed,
                    OutcomeRecord::Broke => Outcome::Broke,
                },
                tail: r.tail,
            },
            (None, Some(why)) => Came::NotRun(Box::leak(why.into_boxed_str())),
            (None, None) => Came::NotRun("not run"),
        };
        Built {
            check: self.check,
            came,
        }
    }
}

/// Which worker unit an in-flight judgment is currently running.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum InflightPhase {
    Building {
        build_id: String,
        spec: burrow_proof::work::Spec,
        built: Vec<BuiltRecord>,
    },
    Looking {
        look_id: String,
        engine: String,
        spec: Spec,
        built: Vec<BuiltRecord>,
    },
}

/// Durable metadata for one in-flight judgment, kept private to the producer
/// in `state/inflight/<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Inflight {
    /// File stem (same as `record_id`).
    pub id: String,
    /// Canonical request key matching re-delivered requests.
    pub key: String,
    pub record_id: String,
    pub repo: String,
    pub pr: u64,
    pub revision: Revision,
    pub tree: String,
    pub generation: u64,
    pub offer_engine: String,
    pub offer_models: Vec<Model>,
    pub phase: InflightPhase,
}

/// Canonical request key for matching a re-delivered `Task::Judge` request to
/// an in-flight or re-adopted judgment.
pub fn request_key(request: &Request) -> Result<String, String> {
    let Task::Judge {
        repo,
        pr,
        head,
        against,
        why,
        context,
        ..
    } = &request.task
    else {
        return Err("the judge judges alone".into());
    };
    let choice = request.execution.as_ref().and_then(|e| e.choice.as_ref());
    serde_json::to_string(&(
        &request.contract,
        repo.to_ascii_lowercase(),
        pr,
        head,
        against,
        why,
        context,
        choice,
    ))
    .map_err(|e| format!("encode judge request key: {e}"))
}

/// Private directory storing durable `Inflight` JSON files.
#[derive(Clone)]
pub struct InflightStore {
    dir: PathBuf,
}

impl InflightStore {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Self {
            dir: dir.to_owned(),
        })
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    pub fn write(&self, entry: &Inflight) -> Result<(), String> {
        let bytes = serde_json::to_vec(entry).map_err(|e| format!("encode inflight: {e}"))?;
        let path = self.path(&entry.id);
        burrow_process::durable::write_private(&path, bytes)
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn remove(&self, id: &str) {
        let _ = fs::remove_file(self.path(id));
    }

    pub fn read_all(&self) -> Result<Vec<Inflight>, String> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let parsed: Inflight =
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            out.push(parsed);
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }
}

/// Ownership of a `(repo, head)` claim file under `state/heads/`.
pub(crate) enum HeadClaim {
    /// Permanent claim (`"<pr>"`) backed by a committed judgment.
    Committed(u64),
    /// Provisional claim (`"<pr> <record_id>"`) written before `Records::commit`
    /// and promoted once committed; removed at startup if the record was never
    /// committed.
    Provisional { pr: u64, record_id: String },
}

impl HeadClaim {
    pub(crate) fn pr(&self) -> u64 {
        match *self {
            Self::Committed(pr) | Self::Provisional { pr, .. } => pr,
        }
    }
}

pub(crate) fn read_claim(path: &Path) -> Result<Option<HeadClaim>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut parts = text.split_whitespace();
    let Some(pr_str) = parts.next() else {
        return Err(format!("{} isn't a PR", path.display()));
    };
    let pr = pr_str
        .parse::<u64>()
        .map_err(|_| format!("{} isn't a PR", path.display()))?;
    match (parts.next(), parts.next()) {
        (None, None) => Ok(Some(HeadClaim::Committed(pr))),
        (Some(rec_id), None) => Ok(Some(HeadClaim::Provisional {
            pr,
            record_id: rec_id.to_owned(),
        })),
        _ => Err(format!("{} isn't a valid head claim", path.display())),
    }
}

pub(crate) fn write_claim(path: &Path, content: &str) -> Result<(), String> {
    let dir = path.parent().ok_or("a head file has a directory")?;
    let write = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(content.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|e| e.error)?;
        fs::File::open(dir)?.sync_all()
    };
    write().map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn remove_claim_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    if let Some(dir) = path.parent()
        && let Ok(d) = fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}
