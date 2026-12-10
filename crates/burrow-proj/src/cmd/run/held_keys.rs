//! Keys (`proj run --key KEY`): what a starter knows its job by before it
//! has the id, held in the jobs dir's `.keys`, each under its own lock,
//! with the start that took it.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::job::Job;
use crate::record::JobFile;
use crate::systemd;
use crate::{Fail, io_fail};

/// Where a key is held: a link, in the jobs dir's `.keys`, to the job
/// holding it, made at once or not at all, so two starters can't both
/// take it. Its name is the key's, `/` as `+`, which no key has.
fn key_path(cfg: &Config, key: &str) -> PathBuf {
    cfg.jobs.join(".keys").join(key.replace('/', "+"))
}

/// A key's own lock, in `.keys/.locks` (no key's link starts with a dot),
/// held while its link is read and judged, let go or taken: so a link a
/// starter has just taken over is never let go on a judgment of the job it
/// pointed at before.
pub(super) fn key_lock(cfg: &Config, key: &str) -> Result<crate::held::Held, Fail> {
    let dir = cfg.jobs.join(".keys").join(".locks");
    fs::create_dir_all(&dir).map_err(|e| io_fail(&dir, e))?;
    let path = dir.join(key.replace('/', "+"));
    let f = File::options()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|e| io_fail(&path, e))?;
    crate::held::Held::lock(f).map_err(|e| io_fail(&path, e))
}

/// The job holding the key, once it has started a turn. One that never
/// did (its first turn or its sandbox failed to start) lets the key go,
/// so it can be asked for again. That's judged under the key's lock and
/// the job's, which its starter holds until it has started, or failed to:
/// a start under way is waited for, never taken for one that failed. What
/// can't be read fails: absence is only ever what was read.
pub fn find(cfg: &Config, key: &str) -> Result<Option<String>, Fail> {
    let path = key_path(cfg, key);
    // No link, nothing to judge: a key no job has.
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_fail(&path, e)),
    }
    let _key = key_lock(cfg, key)?;
    find_held(cfg, key)
}

/// Every key held, by name.
pub(crate) fn keys(cfg: &Config) -> Result<Vec<String>, Fail> {
    let dir = cfg.jobs.join(".keys");
    let names = match fs::read_dir(&dir) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_fail(&dir, e)),
    };
    let mut keys = Vec::new();
    for entry in names {
        let name = entry.map_err(|e| io_fail(&dir, e))?.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with('.') {
            keys.push(name.replace('+', "/"));
        }
    }
    Ok(keys)
}

/// Let go of `key`, under its lock, whatever holds it, once `first` has
/// seen the job holding it (none when it never started) and has not
/// failed: for a starter that has decided its key's job isn't the one it
/// would join any more (the inbox, forgetting a repo, or handing an issue
/// on as it now stands), so its next start under it is a fresh job.
pub(crate) fn let_go(
    cfg: &Config,
    key: &str,
    first: impl FnOnce(&Job) -> Result<(), Fail>,
) -> Result<(), Fail> {
    let _key = key_lock(cfg, key)?;
    if let Some(id) = find_held(cfg, key)? {
        first(&Job::new(cfg, &id))?;
    }
    remove(&key_path(cfg, key))?;
    remove(&start_path(cfg, key))
}

/// `find`, with the key's lock held.
fn find_held(cfg: &Config, key: &str) -> Result<Option<String>, Fail> {
    let path = key_path(cfg, key);
    let id = match fs::read_link(&path) {
        Ok(id) => id.to_string_lossy().into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_fail(&path, e)),
    };
    let job = Job::new(cfg, &id);
    // A pruned job is the ended job it was: its key stays its own.
    if crate::prune::gone(cfg, &id).is_some() {
        return Ok(Some(id));
    }
    // Pruned while this waited for its lock: still the ended job it was.
    // One whose dir went otherwise (removed by hand) has no turns left to
    // hold its key by: it holds it only while its unit is loaded.
    let _held = match job.lock() {
        Ok(held) => Some(held),
        Err(_) if crate::prune::gone(cfg, &id).is_some() => return Ok(Some(id)),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !job.dir.exists() => None,
        Err(e) => return Err(io_fail(&job.file(JobFile::Lock), e)),
    };
    if job.turns().is_some() {
        return Ok(Some(id));
    }
    // A turn whose start read as failed may have started all the same.
    match systemd::show(cfg, &job.unit(), "LoadState").as_str() {
        "not-found" => {}
        "loaded" => return Ok(Some(id)),
        other => {
            return Err(Fail::new(
                1,
                format!(
                    "proj find: can't tell whether {id} started (its unit's LoadState: {other:?})"
                ),
            ));
        }
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_fail(&path, e)),
    }
}

/// Judge whether `had` (currently holding `key`) is still at work and matches
/// `start`: `Ok(Some(had))` to join, `Ok(None)` if it has ended, or `Err` if
/// its state can't be read or it was started otherwise.
fn check_join(cfg: &Config, key: &str, had: &str, start: &str) -> Result<Option<String>, Fail> {
    let at_work = Job::new(cfg, had).at_work().map_err(|e| {
        Fail::new(
            1,
            format!(
                "proj run: can't tell whether {had}, which has the key {key}, is still at work: {e}"
            ),
        )
    })?;
    if !at_work {
        return Ok(None);
    }
    // A key taken before proj kept its start is no start's.
    if started(cfg, key)?.as_deref() != Some(start) {
        return Err(Fail::new(
            1,
            format!(
                "proj run: {had} has the key {key} and is still at work, started otherwise: a start joins only the job a start the same as it made"
            ),
        ));
    }
    Ok(Some(had.to_owned()))
}

/// Fast path for `proj run --key KEY --join`: check whether an existing job
/// holding `key` is still at work before creating a new job directory.
/// Returns `Ok(Some(id))` to join, `Ok(None)` when no job holds the key or
/// the holder has ended (leaving `take_key` to claim it atomically), or `Err`
/// if the existing job was started otherwise or can't be judged.
pub(super) fn join_existing(cfg: &Config, key: &str, start: &str) -> Result<Option<String>, Fail> {
    let path = key_path(cfg, key);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_fail(&path, e)),
    }
    let _key = key_lock(cfg, key)?;
    let Some(had) = find_held(cfg, key)? else {
        return Ok(None);
    };
    check_join(cfg, key, &had, start)
}

/// The key taken for the new job `id`, started as `start` (its
/// [`super::New::fingerprint`]), or the job that has it: refused, or, with
/// `join`, joined while it's still at work (`Some`, its id), and let go
/// once it has ended. Joined only by a start the same as the one that took
/// it: one that differs in any setting, its project or its task is
/// refused while that job is at work, never handed a job routed, scheduled
/// or told otherwise. All of it under the key's lock, so two starters
/// joining at once get one job.
pub(super) fn take_key(
    cfg: &Config,
    key: &str,
    id: &str,
    join: bool,
    start: &str,
) -> Result<Option<String>, Fail> {
    let path = key_path(cfg, key);
    let _key = key_lock(cfg, key)?;
    // One that never started lets it go, and, under the key's lock, it's
    // this job's before anything else can judge or take it.
    if let Some(had) = find_held(cfg, key)? {
        if !join {
            return Err(Fail::new(1, format!("proj run: {had} has the key {key}")));
        }
        if let Some(joined) = check_join(cfg, key, &had, start)? {
            return Ok(Some(joined));
        }
        remove(&path)?;
    }
    // The start before the link, so no link is ever without its start.
    let kept = start_path(cfg, key);
    if let Some(dir) = kept.parent() {
        fs::create_dir_all(dir).map_err(|e| io_fail(dir, e))?;
    }
    crate::swap(&kept, &format!("{start}\n")).map_err(|e| io_fail(&kept, e))?;
    std::os::unix::fs::symlink(id, &path).map_err(|e| io_fail(&path, e))?;
    Ok(None)
}

/// Let go of `key`, under its lock, if job `id` still holds it, with the
/// start that took it: for a start refused after it took the key, which
/// leaves none behind. A key a waiter has since let go, or taken for a job
/// of its own, is left as it stands, its start with it.
pub(super) fn release(cfg: &Config, key: &str, id: &str) -> Result<(), Fail> {
    let path = key_path(cfg, key);
    let _key = key_lock(cfg, key)?;
    match fs::read_link(&path) {
        Ok(held) if held == Path::new(id) => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(io_fail(&path, e)),
    }
    // The link before its start: no link is ever without its start.
    remove(&path)?;
    remove(&start_path(cfg, key))
}

/// Where the start that took a key is kept ([`take_key`]): `.keys/.starts`,
/// beside its locks, by its name.
fn start_path(cfg: &Config, key: &str) -> PathBuf {
    cfg.jobs
        .join(".keys")
        .join(".starts")
        .join(key.replace('/', "+"))
}

/// The start that took `key`, if proj kept one.
fn started(cfg: &Config, key: &str) -> Result<Option<String>, Fail> {
    let path = start_path(cfg, key);
    match fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s.trim_end().to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_fail(&path, e)),
    }
}

/// Gone, whether or not it was there.
fn remove(path: &Path) -> Result<(), Fail> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_fail(path, e)),
    }
}
