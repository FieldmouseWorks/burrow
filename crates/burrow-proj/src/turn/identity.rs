//! Host-side turn execution identity in the sandbox-denied control directory.
use std::collections::BTreeMap;
use std::{fs, io};

use serde::{Deserialize, Serialize};

use crate::record::TurnFile;
use crate::{engine, job::Job, swap};

#[derive(Serialize, Deserialize)]
pub(crate) struct Identity {
    pub choice: engine::Choice,
    /// The job's request files as this record's turn began. The protected
    /// request ([`crate::job::Request`]) is the authority; this copy is kept
    /// in the earlier format so a rolled-back proj's transfer consumer can
    /// still restore a retained retry, and so migration can read captures an
    /// earlier proj wrote.
    #[serde(default)]
    files: BTreeMap<String, Option<String>>,
}

impl Identity {
    pub fn load(job: &Job, n: &str) -> Result<Option<Self>, String> {
        match crate::state_reads::bytes(&job.turn_file(n, TurnFile::Execution)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn capture(job: &Job, n: &str) -> Result<(), String> {
        if Self::load(job, n)?.is_some() {
            return Ok(());
        }
        Self::capture_choice(job, n, &engine::choice(job.cfg, job)?)
    }

    pub fn capture_choice(job: &Job, n: &str, choice: &engine::Choice) -> Result<(), String> {
        if let Some(saved) = Self::load(job, n)? {
            if saved.choice != *choice {
                return Err("execution identity disagrees with resolved startup choice".into());
            }
            return Ok(());
        }
        Self::save(job, n, choice.clone())
    }

    /// The turn moves to `choice`, an engine its role's route took it on to
    /// when a run was refused ([`engine::reroute`]): its later runs, and a
    /// retained retry, run on it (resuming in the same conversation or handing
    /// off across conversations).
    pub fn reroute(job: &Job, n: &str, choice: &engine::Choice) -> Result<(), String> {
        let _saved = Self::load(job, n)?.ok_or("the turn has no execution identity to move")?;
        engine::parse_engine(&choice.engine)?;
        Self::save(job, n, choice.clone())
    }

    fn save(job: &Job, n: &str, choice: engine::Choice) -> Result<(), String> {
        crate::ask::ensure(job)?;
        swap(
            &job.turn_file(n, TurnFile::Execution),
            &serde_json::to_string(&Self {
                choice,
                files: crate::job::Request::load(job)?.captured_files(),
            })
            .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())
    }

    /// What an earlier proj captured of the job's request files, across every
    /// execution record on the host, never just the one the (job-writable)
    /// turn selector names, so advancing or rewriting `turns` cannot hide a
    /// capture. Records are read under their actual filenames, padded turn
    /// numbers included. What the starter fixed (project, app, agent, owned)
    /// comes from the earliest capture; engine and role, which the host
    /// changes when the inbox enrolls a job, from the latest, so migration
    /// keeps a completed enrollment without waiting for an inbox pass.
    pub fn legacy_files(job: &Job) -> Result<Option<BTreeMap<String, Option<String>>>, String> {
        let dir = crate::ask::host_path(job, "request");
        let entries = match fs::read_dir(dir.parent().unwrap_or(&dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let mut names: Vec<(u64, String)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(".execution")?;
                let n: u64 = stem.parse().ok()?;
                (n > 0 && crate::job::valid_turn(stem)).then(|| (n, stem.to_owned()))
            })
            .collect();
        names.sort_unstable();
        let mut captures = Vec::new();
        for (_, stem) in names {
            if let Some(identity) = Self::load(job, &stem)?
                && !identity.files.is_empty()
            {
                captures.push(identity.files);
            }
        }
        let Some(latest) = captures.last().cloned() else {
            return Ok(None);
        };
        let mut files = captures.remove(0);
        for key in ["engine", "role"] {
            match latest.get(key) {
                Some(value) => files.insert(key.into(), value.clone()),
                None => files.remove(key),
            };
        }
        Ok(Some(files))
    }

    pub fn restore(job: &Job, n: &str) -> Result<(), String> {
        let Some(identity) = Self::load(job, n)? else {
            return Err("retained retry has no host execution identity".into());
        };
        crate::job::Request::load(job)?
            .publish(job)
            .map_err(|e| e.to_string())?;
        job.record_engine(n, &identity.choice.engine)
            .map_err(|e| e.to_string())
    }
}
