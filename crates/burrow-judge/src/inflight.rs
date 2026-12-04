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
