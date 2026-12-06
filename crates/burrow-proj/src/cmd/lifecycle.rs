//! `proj lifecycle ID`: how a job stands and what it holds open
//! ([`Job::lifecycle`]), the one word every door that hands work to a job
//! reads on whether that job is still at work. A job that's none exits
//! [`NONE`], told apart from one proj can't read (1): a door that takes
//! none for ended never takes a job it couldn't see for one.

use std::fs;
use std::io;

use burrow_process::lifecycle::NONE;

use crate::Fail;
use crate::config::Config;
use crate::host_jobs::View;
use crate::job::Job;

/// What job `id` says: its state, then a line for each hold.
pub(super) fn said(cfg: &Config, id: &str, view: View) -> Result<String, Fail> {
    let job = Job::new(cfg, id);
    if none(cfg, &job)? {
        return Err(Fail::new(NONE, format!("no job {id}")));
    }
    let (state, held) = job.lifecycle().map_err(|e| Fail::new(1, e))?;
    Ok(std::iter::once(state)
        .chain(held)
        .map(|l| format!("{}\n", view.plain(&l)))
        .collect())
}

/// Whether `job` is none, as far as proj can say: its folder isn't there
/// (not one it can't look for) and the pruned record, read, keeps no line
/// for it. An error when either can't be read.
fn none(cfg: &Config, job: &Job) -> Result<bool, Fail> {
    match fs::metadata(&job.dir) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Fail::new(1, format!("{}: {e}", job.dir.display()))),
    }
    crate::prune::latest(cfg, job.id)
        .map(|kept| kept.is_none())
        .map_err(|e| Fail::new(1, format!("{}'s pruned record: {e}", job.id)))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{NONE, said};
    use crate::config::Config;
    use crate::host_jobs::View;

    fn config_at(jobs: &Path) -> Config {
        let mut v = crate::config::tests::example();
        v["jobs"] = jobs.to_str().unwrap().into();
        serde_json::from_value(v).unwrap()
    }

    // proj says a job is none only when it can: its folder not there and
    // no line kept for it. One whose folder it can't look for, or whose
    // pruned record it can't read, is 1, as any job it can't read is; a
    // pruned one says how it ended.
    #[test]
    fn a_job_is_none_only_when_proj_can_say_so() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = config_at(tmp.path());
        let id = "api#2-20261118-151628-kcdb";
        let code = |cfg: &Config| said(cfg, id, View::Owner).map_err(|f| f.code);
        assert_eq!(code(&cfg), Err(NONE), "never made, nothing kept");
        let file = tmp.path().join("file");
        fs::write(&file, "").unwrap();
        assert_eq!(code(&config_at(&file)), Err(1), "no folder to look in");
        // Its folder one it can't look at (a link to itself), though the
        // pruned record reads: not none.
        let looped = "api#4-20261118-151628-kcdb";
        std::os::unix::fs::symlink(tmp.path().join(looped), tmp.path().join(looped)).unwrap();
        assert_eq!(
            said(&cfg, looped, View::Owner).map_err(|f| f.code),
            Err(1),
            "its folder can't be looked at"
        );
        let store = tmp.path().join(crate::prune::DIR);
        let month = store.join("pruned-2026-11.jsonl");
        fs::create_dir_all(&month).unwrap();
        assert_eq!(code(&cfg), Err(1), "its pruned record unreadable");
        fs::remove_dir(&month).unwrap();
        let line = serde_json::json!({
            "id": id, "project": "api", "role": null, "link": null, "turn": "1",
            "outcome": "done", "started": null, "ended": 1, "pruned": 2,
            "engine": null, "model": null, "effort": null, "session": null,
            "by": "proj _prune", "at": 2,
        });
        fs::write(&month, format!("{line}\n")).unwrap();
        assert_eq!(said(&cfg, id, View::Owner).unwrap(), "done\n", "pruned");
        // Its folder there, it's read, never none.
        let other = "api#3-20261118-151628-kcdb";
        fs::create_dir(tmp.path().join(other)).unwrap();
        assert_ne!(
            said(&cfg, other, View::Owner).map_err(|f| f.code),
            Err(NONE)
        );
    }
}
