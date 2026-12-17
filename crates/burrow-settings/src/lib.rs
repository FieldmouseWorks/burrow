//! The tracked admission policy plus one live overlay. Every decision reloads
//! the overlay; an unreadable policy fails closed. No pipeline daemon is needed
//! to change it. Other settings can join this document without another store.
pub mod door;
mod live;
pub mod pipeline;
mod set;
pub use live::{path_exists, publish, receipt_key};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub overlay: PathBuf,
    /// The pipeline switch (pipeline.rs). Left out, or empty, it reads as
    /// `off`: a document that names no switch admits no automated work.
    #[serde(default)]
    pub pipeline: PathBuf,
    #[serde(default)]
    pub allowed: Vec<String>,
    #[serde(default)]
    pub pipeline_repos: Vec<String>,
}

/// A scheduling decision and its next change without another external event.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    /// The pipeline's level when it was decided. Below `jobs` no automated
    /// work is allowed, whatever the repo's own setting, and a reader's
    /// exceptions (local work, sorting) answer to it first.
    pub level: pipeline::Level,
    /// Whether the repo's jobs-layer automated work may move: the level is
    /// `jobs` and the repo's own setting lets it.
    pub allowed: bool,
    /// The repo's own setting, apart from the level: what work of a lower
    /// layer (a fix the broker started, in `proofs`) answers to beside it
    /// ([`Decision::admits`]).
    pub permitted: bool,
    pub retry_at: Option<i64>,
    pub vacate: bool,
}

impl Decision {
    /// Whether automated work of LAYER may move in the repo: its layer runs
    /// at the level, and the repo's own setting lets it.
    pub fn admits(&self, layer: pipeline::Layer) -> bool {
        layer.runs_at(self.level) && self.permitted
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Overlay {
    #[serde(default)]
    repos: BTreeMap<String, bool>,
    #[serde(default)]
    pipeline_until: Option<i64>,
    #[serde(default)]
    receipts: BTreeMap<String, String>,
}

/// One immutable policy generation, including the time used for scope expiry.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    config: Config,
    state: Overlay,
    at: i64,
    /// Read with the overlay. One kept from before the switch existed reads
    /// as `off`.
    #[serde(default)]
    level: pipeline::Level,
}

impl Snapshot {
    /// The pipeline's level this generation was taken at.
    pub fn level(&self) -> pipeline::Level {
        self.level
    }

    /// Whether the repo's own setting lets its automated work move, apart
    /// from the level: for a reader whose own layer the level already
    /// gates (the landing record's, which conaryd reads in `train`).
    pub fn repo_allowed(&self, repo: &str) -> bool {
        self.config.permits_at(&self.state, repo, self.at)
    }

    /// When a scoped pipeline hold on REPO expires, apart from the pipeline
    /// level: for a `train`-layer reader (`burrow-landing`) that removes held
    /// repos from conaryd's events file even when `jobs` is off.
    pub fn repo_retry_at(&self, repo: &str) -> Option<i64> {
        let permitted = self.repo_allowed(repo);
        self.state
            .pipeline_until
            .filter(|t| !permitted && *t > self.at)
    }

    pub fn decision(&self, repo: &str) -> Decision {
        // The level first: below `jobs` nothing automated is admitted, and
        // no per-repo allow or scope can say otherwise.
        let jobs = self.level.admits(pipeline::Level::Jobs);
        let permitted = self.repo_allowed(repo);
        let allowed = jobs && permitted;
        Decision {
            level: self.level,
            allowed,
            permitted,
            vacate: self.state.repos.get(&repo.to_ascii_lowercase()) == Some(&false)
                || (self.state.pipeline_until.is_some_and(|t| t > self.at)
                    && !self
                        .config
                        .pipeline_repos
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(repo))),
            retry_at: jobs.then(|| self.repo_retry_at(repo)).flatten(),
        }
    }
}

impl live::Document for Overlay {
    fn receipts(&mut self) -> &mut BTreeMap<String, String> {
        &mut self.receipts
    }

    fn answer(&mut self, receipt: &str) -> Result<Option<String>, String> {
        let path = std::path::Path::new(receipt);
        let mut answer = None;
        for (key, body) in &self.receipts {
            let old = std::path::Path::new(key);
            // Other cycles need no filesystem lookup; retired directories must
            // not prevent unrelated admission requests.
            if old.file_name() == path.file_name() && receipt_key(old)? == receipt_key(path)? {
                if answer.as_ref().is_some_and(|previous| previous != body) {
                    return Err("conflicting answers for the same admission receipt".into());
                }
                answer = Some(body.clone());
            }
        }
        Ok(answer)
    }
}

pub fn now() -> i64 {
    burrow_process::stamp().as_secs() as i64
}

/// What a well-formed request is refused with before anything is read: a
/// `set` or `unset` of an option the door doesn't write (with the reason
/// the schema declares) or of a value its kind doesn't take. The door
/// answers with it; a command refuses with it before writing anything.
pub fn refused(args: &[String]) -> Option<String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(Err(why)) = set::ask(&words) {
        return Some(why);
    }
    None
}

/// The door validates requests before attempting mutations; malformed issues
/// are answered rather than blocking later off requests.
pub fn valid_command(args: &[String]) -> bool {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["show" | "back"] => true,
        ["set" | "unset", ..] => set::ask(&words).is_some_and(|ask| ask.is_ok()),
        ["allow" | "pause", repo] => burrow_github::repo_name(repo),
        ["pipeline", until] if until.parse::<i64>().is_ok() => {
            until.parse::<i64>().is_ok_and(|t| t > now())
        }
        ["pipeline", rest @ ..] => pipeline::ask(rest).is_some(),
        _ => false,
    }
}

impl Config {
    /// The operational values consumed by the typed settings read door.
    pub fn readings(&self) -> Result<(BTreeMap<String, bool>, Option<i64>), String> {
        let overlay = self.read()?;
        Ok((
            overlay.repos,
            overlay.pipeline_until.filter(|until| *until > now()),
        ))
    }

    fn read(&self) -> Result<Overlay, String> {
        live::read(&self.overlay)
    }

    /// Read again on every admission, including a long-lived reader's next job.
    pub fn allows(&self, repo: &str) -> Result<bool, String> {
        Ok(self.decision(repo)?.allowed)
    }

    pub fn decision(&self, repo: &str) -> Result<Decision, String> {
        Ok(self.snapshot()?.decision(repo))
    }

    /// Freeze both the overlay and scope clock for a durable batch operation.
    /// Ordinary admission still reloads the live policy on every decision.
    pub fn snapshot(&self) -> Result<Snapshot, String> {
        Ok(Snapshot {
            config: self.clone(),
            state: self.read()?,
            at: now(),
            level: self.level(),
        })
    }

    /// The pipeline's level in force now (`off` when it can't be read).
    pub fn level(&self) -> pipeline::Level {
        pipeline::level(&self.pipeline)
    }

    pub fn scope_until(&self) -> Result<Option<i64>, String> {
        Ok(self.read()?.pipeline_until.filter(|t| *t > now()))
    }

    fn permits(&self, state: &Overlay, repo: &str) -> bool {
        self.permits_at(state, repo, now())
    }

    fn permits_at(&self, state: &Overlay, repo: &str, at: i64) -> bool {
        let allowed = state
            .repos
            .get(&repo.to_ascii_lowercase())
            .copied()
            .unwrap_or_else(|| self.allowed.iter().any(|r| r.eq_ignore_ascii_case(repo)));
        allowed
            && (!state.pipeline_until.is_some_and(|t| t > at)
                || self
                    .pipeline_repos
                    .iter()
                    .any(|r| r.eq_ignore_ascii_case(repo)))
    }

    /// The policy's summary, then each option the settings config holds
    /// with its value, layer and last logged change.
    pub fn show(&self) -> Result<String, String> {
        Ok(self.show_for(&[])? + &self.options()?)
    }

    /// Include discovered repositories when presenting the machine's queue.
    pub fn show_for(&self, known: &[String]) -> Result<String, String> {
        let state = self.read()?;
        let scoped = state.pipeline_until.filter(|t| *t > now());
        let mut repos: BTreeMap<String, bool> = self
            .allowed
            .iter()
            .map(|r| (r.to_ascii_lowercase(), true))
            .collect();
        for repo in known {
            repos.entry(repo.to_ascii_lowercase()).or_insert(false);
        }
        repos.extend(state.repos.clone());
        let allowed: Vec<_> = repos
            .keys()
            .filter(|r| self.permits(&state, r))
            .cloned()
            .collect();
        let paused: Vec<_> = repos
            .keys()
            .filter(|r| !self.permits(&state, r))
            .cloned()
            .collect();
        Ok(format!(
            "{}\nAutomated work: {}; allowed: {}; paused: {}; all unlisted repos paused (including new repos)\n",
            pipeline::describe(&pipeline::read(&self.pipeline)),
            scoped.map_or("allow list".into(), |t| format!("pipeline-only until {t}")),
            allowed.join(", "),
            paused.join(", "),
        ))
    }

    /// All mutations are absolute (safe to repeat), serialized and atomic.
    /// The audit is appended and synced before the new overlay is published.
    pub fn command(&self, args: &[String], actor: &str) -> Result<String, String> {
        self.change(args, actor, None)
    }

    pub fn request(
        &self,
        receipt: &std::path::Path,
        args: &[String],
        actor: &str,
    ) -> Result<String, String> {
        // Admission keys retain the supplied spelling for older generations.
        self.change(args, actor, Some(&receipt.to_string_lossy()))
    }

    /// Where a change to the policy is said to its reconciler (`proj
    /// _policy`): a file beside the overlay that each pass removes before it
    /// reads the policy, watched with `PathExists=` (modules/proj.nix). Left
    /// there by a change that lands as a pass ends, it starts the next one;
    /// a path change on a running unit would be dropped (burrow#1693).
    pub fn reconcile_wake(&self) -> PathBuf {
        self.overlay.with_file_name("reconcile.wake")
    }

    /// Raise [`Config::reconcile_wake`]. The change itself is committed:
    /// failing to say so leaves the overlay and level path watches to.
    fn wake_reconciler(&self) {
        let wake = self.reconcile_wake();
        if let Err(e) = std::fs::write(&wake, now().to_string()) {
            eprintln!(
                "settings: could not wake the reconciler at {}: {e}",
                wake.display()
            );
        }
    }

    fn change(
        &self,
        args: &[String],
        actor: &str,
        receipt: Option<&str>,
    ) -> Result<String, String> {
        let said = self.change_settings(args, actor, receipt)?;
        // What only reads leaves the reconciler be; anything else may have
        // moved what it reads (an allow or pause, the level, the scope).
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let reads = match words.as_slice() {
            ["show"] => true,
            ["pipeline", rest @ ..] => pipeline::ask(rest) == Some(pipeline::Ask::Status),
            _ => false,
        };
        if !reads {
            self.wake_reconciler();
        }
        Ok(said)
    }

    fn change_settings(
        &self,
        args: &[String],
        actor: &str,
        receipt: Option<&str>,
    ) -> Result<String, String> {
        if let Some(why) = refused(args) {
            return Err(why);
        }
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        if let ["show"] = words.as_slice() {
            return self.show();
        }
        if let ["pipeline", rest @ ..] = words.as_slice()
            && let Some(ask) = pipeline::ask(rest)
        {
            let key = receipt
                .map(|r| receipt_key(std::path::Path::new(r)))
                .transpose()?;
            return self.change_pipeline(ask, args, actor, key.as_deref());
        }
        if let Some(ask) = set::ask(&words) {
            return self.change_set(ask?, args, actor, receipt);
        }
        let answer = live::write(
            &self.overlay,
            &self.overlay.with_extension("lock"),
            &self.overlay.with_extension("log"),
            actor,
            receipt,
            args,
            |state: &mut Overlay| self.apply_overlay_command(state, &words),
        )?;
        match answer {
            Some(said) if !said.is_empty() => Ok(said),
            _ if receipt.is_some() => {
                Ok("Settings changed; use settings show for the current policy.".into())
            }
            _ => self.show(),
        }
    }

    fn apply_overlay_command(
        &self,
        state: &mut Overlay,
        words: &[&str],
    ) -> Result<Option<String>, String> {
        match words {
            [verb @ ("allow" | "pause"), repo] if burrow_github::repo_name(repo) => {
                let repo = repo.to_ascii_lowercase();
                let mut repos = state.repos.clone();
                repos.insert(repo, *verb == "allow");
                self.put(state, set::Put::Repos(repos))?;
            }
            ["pipeline", until] => {
                let t: i64 = until
                    .parse()
                    .map_err(|_| "pipeline needs a Unix timestamp")?;
                self.put(state, set::Put::Until(Some(t)))?;
            }
            ["back"] => self.put(state, set::Put::Until(None))?,
            _ => {
                return Err(format!(
                    "usage: settings show | allow OWNER/REPO | pause OWNER/REPO | pipeline UNTIL | back
{}
{}",
                    set::USAGE,
                    pipeline::USAGE,
                ));
            }
        }
        Ok(Some(String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn one_policy_is_opt_in_live_and_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            overlay: dir.path().join("overlay.json"),
            pipeline: dir.path().join("pipeline.json"),
            allowed: vec!["sam/box".into(), "sam/game".into()],
            pipeline_repos: vec!["sam/box".into()],
        };
        pipeline::seed(&cfg.pipeline, pipeline::Level::Jobs).unwrap();
        assert!(!cfg.allows("sam/new").unwrap());
        assert!(cfg.allows("SAM/GAME").unwrap());
        cfg.command(&["pipeline".into(), (now() + 60).to_string()], "test")
            .unwrap();
        assert!(!cfg.allows("sam/game").unwrap());
        assert!(cfg.allows("sam/box").unwrap());
        assert!(cfg.show().unwrap().contains("pipeline-only"));
        assert!(cfg.show().unwrap().contains("paused: sam/game"));
        cfg.command(&["back".into()], "test").unwrap();
        assert!(cfg.allows("sam/game").unwrap());
        cfg.command(&["pause".into(), "SAM/BOX".into()], "test")
            .unwrap();
        assert!(!cfg.allows("sam/box").unwrap());
        cfg.command(&["allow".into(), "sam/box".into()], "test")
            .unwrap();
        assert!(cfg.allows("sam/box").unwrap());
        fs::write(&cfg.overlay, r#"{"pipelineUntil":1}"#).unwrap();
        assert!(
            cfg.allows("sam/game").unwrap(),
            "scope expires without a daemon"
        );
        fs::write(&cfg.overlay, "bad JSON").unwrap();
        assert!(
            cfg.allows("sam/box").is_err(),
            "read errors cannot enable work"
        );
    }

    /// Every change wakes the reconciler through a file that outlives a
    /// pass already under way (burrow#1693); a read doesn't.
    #[test]
    fn a_change_leaves_the_reconciler_a_wake_and_a_read_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            overlay: dir.path().join("overlay.json"),
            pipeline: dir.path().join("pipeline.json"),
            ..Default::default()
        };
        pipeline::seed(&cfg.pipeline, pipeline::Level::Jobs).unwrap();
        let wake = cfg.reconcile_wake();
        assert_eq!(wake, dir.path().join("reconcile.wake"));
        for read in [&["show"][..], &["pipeline", "status"]] {
            let args: Vec<String> = read.iter().map(|w| (*w).to_owned()).collect();
            let _ = cfg.command(&args, "test");
            assert!(!wake.exists(), "{read:?} only reads");
        }
        for change in [
            &["pause", "sam/box"][..],
            &["allow", "sam/box"],
            &["pipeline", "train"],
            &["back"],
        ] {
            let args: Vec<String> = change.iter().map(|w| (*w).to_owned()).collect();
            cfg.command(&args, "test").unwrap();
            assert!(wake.exists(), "{change:?} changes what the policy reads");
            fs::remove_file(&wake).unwrap();
        }
        // One refused changes nothing, and wakes nothing.
        assert!(
            cfg.command(&["pause".into(), "not a repo".into()], "test")
                .is_err()
        );
        assert!(!wake.exists());
    }

    #[test]
    fn a_retried_issue_cannot_undo_a_newer_pause() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            overlay: dir.path().join("overlay.json"),
            ..Default::default()
        };
        let receipt = dir.path().join("issue-open-cycle");
        cfg.request(&receipt, &["allow".into(), "sam/box".into()], "github")
            .unwrap();
        cfg.command(&["pause".into(), "sam/box".into()], "host")
            .unwrap();
        cfg.request(&receipt, &["allow".into(), "sam/box".into()], "github")
            .unwrap();
        assert!(!cfg.allows("sam/box").unwrap());
    }
    #[test]
    #[cfg(unix)]
    fn the_overlay_is_readable_by_isolated_consumers() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            overlay: dir.path().join("overlay.json"),
            ..Default::default()
        };
        let pending = cfg.overlay.with_extension("pending");
        fs::write(&pending, "interrupted").unwrap();
        burrow_test::permissions(&pending, 0o600);
        cfg.command(&["pause".into(), "sam/box".into()], "test")
            .unwrap();
        assert_eq!(
            fs::metadata(&cfg.overlay).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
}

pub mod reference;
pub mod schema;
pub mod show;

#[cfg(test)]
#[path = "admission_receipts_tests.rs"]
mod admission_receipts;
