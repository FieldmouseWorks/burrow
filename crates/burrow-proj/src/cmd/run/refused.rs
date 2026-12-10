//! What `proj run --if-admitted` takes back when admission is refused after
//! its precheck let the start through (the policy turned in between): the
//! job's folder, its host state, its key and its sandbox. A refused start
//! leaves none of it behind; one whose turn reached `launch` keeps it all.

use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::Fail;
use crate::config::Config;
use crate::held::Held;
use crate::job::Job;

use super::held_keys;

/// Takes back all `job` was given before its first turn was refused
/// (`why`), and fails saying so, with anything that couldn't be. `held` is
/// the job's lock, its starter's since it was made: let go before the key
/// is, since whoever judges the key takes the key's lock first, then the
/// job's ([`held_keys::find`]).
pub(super) fn take_back(
    cfg: &Config,
    job: &Job,
    held: Held,
    key: Option<&str>,
    sandbox: Option<&str>,
    agent: &str,
    why: String,
) -> Fail {
    let mut left = Vec::new();
    if let Some(vm) = sandbox
        && let Err(e) = crate::guest::bounded(
            Command::new(agent).args(["rm", vm]),
            Duration::from_secs(60),
        )
    {
        left.push(format!("its sandbox {vm} (agent rm: {e})"));
    }
    // Its folder before its host state, as a prune takes them: what reads
    // the folder never finds it without its host state.
    for dir in [job.dir.clone(), crate::ask::host_path(job, "")] {
        if let Err(e) = gone(&dir) {
            left.push(format!("{}: {e}", dir.display()));
        }
    }
    drop(held);
    if let Some(key) = key
        && let Err(e) = held_keys::release(cfg, key, job.id)
    {
        left.push(format!("its key {key}: {}", e.say.unwrap_or_default()));
    }
    if left.is_empty() {
        Fail::new(1, why)
    } else {
        Fail::new(
            1,
            format!(
                "{why}; {} is left of the refused job: {}",
                job.id,
                left.join("; ")
            ),
        )
    }
}

/// Removed, whether or not it was there.
fn gone(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
