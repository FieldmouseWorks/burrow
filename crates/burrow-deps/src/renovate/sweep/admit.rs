//! Whether a repo's own setting lets the sweep's work there move: its
//! allow and pause in burrow-settings, apart from the pipeline's level,
//! which [`Config::run`] has checked already.
//!
//! Where it doesn't, only security fixes go to a job (sweep.rs). That job
//! answers to the same setting in proj, which parks it till the repo is
//! allowed; a parked job is at work (job.rs), so its PRs aren't handed
//! over again meanwhile, the daily hand-over of a red one included.

use std::fs;

use super::{Broke, Config};

impl Config {
    /// Whether `repo`'s own setting lets its automated work move, as the
    /// settings read now: always, with none given. Settings it can't read
    /// are a stop, never an allow.
    pub(super) fn allowed(&self, repo: &str) -> Result<bool, Broke> {
        let Some(path) = &self.settings else {
            return Ok(true);
        };
        let broke = |why: String| Broke(format!("{repo}: settings: {why}"));
        let text = fs::read(path).map_err(|e| broke(format!("{}: {e}", path.display())))?;
        let settings: burrow_settings::Config =
            serde_json::from_slice(&text).map_err(|e| broke(format!("{}: {e}", path.display())))?;
        Ok(settings.snapshot().map_err(broke)?.repo_allowed(repo))
    }
}
