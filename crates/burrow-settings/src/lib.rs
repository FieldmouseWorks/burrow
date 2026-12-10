//! The tracked admission policy plus one live overlay. Every decision reloads
//! the overlay; an unreadable policy fails closed. No pipeline daemon is needed
//! to change it. Other settings can join this document without another store.
pub mod credit;
pub mod door;
pub mod engines_door;
pub mod example_plugin;
pub mod grants;
pub mod landing;
mod live;
pub mod meter;
pub mod pipeline;
mod set;
pub use live::{path_exists, publish, receipt_key};
pub mod plugins;
pub mod registry;
pub mod roles;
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
    /// Legacy role inputs. Role mutations wait for their migration; admission
    /// remains independent and available throughout the cutover.
    #[serde(default)]
    pub legacy_roles: Option<PathBuf>,
    /// The retained engines door's whole-pass lock, fenced at deployment.
    #[serde(default)]
    pub legacy_engines_lock: Option<PathBuf>,
    #[serde(default)]
    pub allowed: Vec<String>,
    #[serde(default)]
    pub pipeline_repos: Vec<String>,
    /// Who holds each repo's landing now (landing::Record), written by
    /// burrow-landing; null on a machine with no conaryd to hand one to,
    /// where every repo is the steward's.
    #[serde(default)]
    pub landing_record: Option<PathBuf>,
    /// The repos `landing OWNER/REPO conaryd` may give to conaryd: those it
    /// has a flow configuration for (burrow.landing.conaryd).
    #[serde(default)]
    pub conaryd: Vec<String>,
    /// Configured engine plugin names on this machine (from Nix engine plugin
    /// definitions). Empty falls back to the schema's declared defaults plus
    /// any engine registered via `offer` or `plugin install`.
    #[serde(default)]
    pub engines: Vec<String>,
    /// The roles this machine's flake starts on its own, beside the
    /// registry's ([`registry`]): its inbox labels' roles, the inbox's
    /// `ownerRole` and `burrow.settings.extraRoles`.
    #[serde(default)]
    pub host_roles: Vec<String>,
    /// Authorized owner identities (by immutable positive GitHub account ID,
    /// #660) allowed to install, update, or remove pinned engine plugins.
    /// Empty fails closed.
    #[serde(default)]
    pub owners: Vec<burrow_github::Author>,
    /// Host-owned directory for verified release plugin artifacts and staging.
    #[serde(default)]
    pub plugins_dir: Option<PathBuf>,
    /// Declared default fallback engine for roles affected when an installed
    /// plugin is removed (`burrow.settings.plugins.fallback`).
    #[serde(default)]
    pub plugin_fallback: Option<String>,
    /// Sandbox runner (`bwrap`) used to confine `cn plugin check` before
    /// activating an installed or updated plugin.
    #[serde(default)]
    pub plugin_sandbox: Option<PathBuf>,
    /// HTTP client (`curl`) used to fetch pinned HTTPS release artifacts.
    #[serde(default)]
    pub plugin_curl: Option<PathBuf>,
    /// Per-invocation timeout in seconds for sandboxed `cn plugin check`.
    #[serde(default)]
    pub plugin_check_timeout_seconds: Option<u64>,
    /// Nix store root directory (defaults to `/nix/store`).
    #[serde(default)]
    pub nix_store: Option<PathBuf>,
    /// Optional `gh` executable used to authenticate CLI owner identity via
    /// `GET /user` (defaults to `gh` on `PATH`).
    #[serde(default)]
    pub auth_gh: Option<PathBuf>,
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
    /// The repo's PRs handed to the steward while it was paused, before it
    /// went (burrow#1310): none is taken any more, and nothing spends these.
    pub handed: Vec<Handed>,
    /// Who holds the repo's landing now: conaryd lands nothing unless it's
    /// `owner` with no handover under way.
    pub landing: landing::Holding,
}

impl Decision {
    /// Whether automated work of LAYER may move in the repo: its layer runs
    /// at the level, and the repo's own setting lets it.
    pub fn admits(&self, layer: pipeline::Layer) -> bool {
        layer.runs_at(self.level) && self.permitted
    }
}

/// One PR a trusted request handed to the steward despite its repo's pause,
/// before the steward went (burrow#1310): `land` takes none any more, and an
/// older overlay's are read as they are. A pause of its repo revokes it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Handed {
    pub pr: u64,
    pub head: String,
    pub at: i64,
    pub actor: String,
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
    /// Keyed by `owner/repo#n`, lowercase. Left out when there are none, so
    /// a generation that predates handoffs still reads the overlay.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    handoffs: BTreeMap<String, Handed>,
    /// Each repo's configured landing owner where it isn't the steward,
    /// keyed lowercase (`landing OWNER/REPO conaryd`). Left out when empty,
    /// as handoffs are.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    landing: BTreeMap<String, landing::Owner>,
}

/// `OWNER/REPO#N` as its handoff key, lowercase, and its parts.
pub fn handoff(target: &str) -> Option<(String, String, u64)> {
    let (repo, n) = target.split_once('#')?;
    let n: u64 = n.parse().ok().filter(|n| *n > 0)?;
    if !burrow_github::repo_name(repo) || n.to_string() != target.split_once('#')?.1 {
        return None;
    }
    let repo = repo.to_ascii_lowercase();
    Some((format!("{repo}#{n}"), repo, n))
}

/// A full commit id, as GitHub names a PR's head.
fn commit(head: &str) -> bool {
    head.len() == 40 && head.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One immutable policy generation, including the time used for scope expiry.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    config: Config,
    state: Overlay,
    record: landing::Record,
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
            handed: handed(&self.state, repo),
            landing: self.record.holding(repo),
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

fn handed(state: &Overlay, repo: &str) -> Vec<Handed> {
    let prefix = format!("{}#", repo.to_ascii_lowercase());
    state
        .handoffs
        .iter()
        .filter(|(pr, _)| pr.starts_with(&prefix))
        .map(|(_, h)| h.clone())
        .collect()
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// What a well-formed request is refused with before anything is read: a
/// `set` or `unset` of an option the door doesn't write (with the reason
/// the schema declares) or of a value its kind doesn't take, and what the
/// steward served, now that it's gone (burrow#1310): handing a repo back to
/// it, and handing it one PR of a paused repo (a handoff, which nothing
/// else would spend). The door answers with it; a command refuses with it
/// before writing anything.
pub fn refused(args: &[String]) -> Option<String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(Err(why)) = set::ask(&words) {
        return Some(why);
    }
    match words.as_slice() {
        ["land", target, head] if commit(head) => handoff(target).map(|(_, repo, _)| {
            format!(
                "nothing is handed a PR any more: the steward is gone (burrow#1310). In a \
                 repo conaryd lands, a PR lands once the repo's automated work is allowed \
                 again (settings allow {repo}); a repo it doesn't land (settings show says \
                 which) is landed by nobody until it's given to conaryd."
            )
        }),
        ["landing", repo, "steward"] if burrow_github::repo_name(repo) => {
            Some(set::kept_by_conaryd(&repo.to_ascii_lowercase()))
        }
        _ => None,
    }
}

/// The door validates requests before attempting mutations; malformed issues
/// are answered rather than blocking later off requests.
pub fn valid_command(args: &[String]) -> bool {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["show" | "back"] => true,
        ["set" | "unset", ..] => set::ask(&words).is_some_and(|ask| ask.is_ok()),
        ["allow" | "pause", repo] => burrow_github::repo_name(repo),
        ["land", target, head] => handoff(target).is_some() && commit(head),
        ["landing", repo, owner] => {
            burrow_github::repo_name(repo) && landing::Owner::parse(owner).is_some()
        }
        ["pipeline", until] if until.parse::<i64>().is_ok() => {
            until.parse::<i64>().is_ok_and(|t| t > now())
        }
        ["pipeline", rest @ ..] => pipeline::ask(rest).is_some(),
        ["credit", rest @ ..] => credit::valid(rest),
        ["plugin", ..] => plugins::valid_command(&words),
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

    /// The configured landing owners as the overlay keeps them, for
    /// `proj settings show`.
    pub fn landing_set(&self) -> Result<BTreeMap<String, landing::Owner>, String> {
        Ok(self.read()?.landing)
    }

    fn read(&self) -> Result<Overlay, String> {
        live::read(&self.overlay)
    }

    /// Who holds landing now: every repo the steward's with no record kept.
    pub fn record(&self) -> Result<landing::Record, String> {
        self.landing_record
            .as_deref()
            .map_or(Ok(landing::Record::default()), landing::Record::read)
    }

    /// Each repo's configured landing owner other than the steward. One
    /// given to conaryd that's no longer among the repos it may have
    /// (`conaryd`) is the steward's again.
    pub fn landing_owners(&self) -> Result<BTreeMap<String, landing::Owner>, String> {
        let mut owners = self.read()?.landing;
        owners.retain(|repo, owner| *owner != landing::Owner::Conaryd || self.may_have(repo));
        Ok(owners)
    }

    fn may_have(&self, repo: &str) -> bool {
        self.conaryd.iter().any(|r| r.eq_ignore_ascii_case(repo))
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
            record: self.record()?,
            at: now(),
            level: self.level(),
        })
    }

    /// The pipeline's level in force now (`off` when it can't be read).
    pub fn level(&self) -> pipeline::Level {
        pipeline::level(&self.pipeline)
    }

    /// Every PR handed to the steward, as `owner/repo#n` and its handoff.
    pub fn handoffs(&self) -> Result<BTreeMap<String, Handed>, String> {
        Ok(self.read()?.handoffs)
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
        let handed: Vec<_> = state
            .handoffs
            .iter()
            .map(|(pr, h)| format!("{pr} at {}", &h.head[..7]))
            .collect();
        let record = self.record()?;
        let mut landing: BTreeMap<String, String> = record
            .repos
            .iter()
            .filter(|(_, h)| h.owner != landing::Owner::Steward || h.to.is_some())
            .map(|(repo, h)| {
                let to = h.to.map_or(String::new(), |to| {
                    format!(", handing over to {}", to.name())
                });
                (repo.clone(), format!("{repo} by {}{to}", h.owner.name()))
            })
            .collect();
        for (repo, owner) in self.landing_owners()? {
            let h = record.holding(&repo);
            if h.owner != owner && h.to != Some(owner) {
                landing.insert(
                    repo.clone(),
                    format!("{repo} by {}, set to {}", h.owner.name(), owner.name()),
                );
            }
        }
        Ok(format!(
            "{}\nAutomated work: {}; allowed: {}; paused: {}; all unlisted repos paused (including new repos){}{}\n",
            pipeline::describe(&pipeline::read(&self.pipeline)),
            scoped.map_or("allow list".into(), |t| format!("pipeline-only until {t}")),
            allowed.join(", "),
            paused.join(", "),
            if handed.is_empty() {
                String::new()
            } else {
                format!("; handed to the steward: {}", handed.join(", "))
            },
            // Said either way, so `land`'s refusal can point here: no repo
            // given to conaryd is every repo landed by nobody.
            if landing.is_empty() {
                "; no repo is landed by conaryd: every repo by nobody".to_string()
            } else {
                format!(
                    "; landed by conaryd or handing over: {}; every other repo by nobody",
                    landing.into_values().collect::<Vec<_>>().join(", ")
                )
            }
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
            ["show" | "engines" | "roles" | "check"] | ["engines", "list"] | ["why", ..] => true,
            ["plugin", "list" | "show" | "picker" | "verify", ..] => true,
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
        match words.as_slice() {
            ["show"] => return self.show(),
            ["engines"] | ["engines", "list"] => return self.engines(),
            ["roles"] => return self.role_list(),
            ["why", role] => return self.role_why(role, None),
            ["why", role, repo] => return self.role_why(role, Some(repo)),
            ["why", ..] => return Err(roles::USAGE.into()),
            ["check"] => return self.role_check(),
            ["plugin", "list" | "show" | "picker" | "verify", ..] => {
                return self.plugin_read_command(&words);
            }
            ["plugin", ..] => {
                return Err(
                    "plugin install, update, and remove require an authenticated owner identity"
                        .into(),
                );
            }
            _ => {}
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
        if let ["credit", ..] = words.as_slice() {
            let key = receipt
                .map(|r| receipt_key(std::path::Path::new(r)))
                .transpose()?;
            return self.change_credit(args, actor, key.as_deref());
        }
        if let ["role" | "model" | "offer" | "engines", ..] = words.as_slice() {
            let key = receipt
                .map(|r| receipt_key(std::path::Path::new(r)))
                .transpose()?;
            return self.change_roles(&words, args, actor, key.as_deref());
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
                if *verb == "pause" {
                    // Paused already or not (`put` revokes for a repo it
                    // newly pauses).
                    set::revoke(state, &repo);
                }
                let mut repos = state.repos.clone();
                repos.insert(repo, *verb == "allow");
                self.put(state, set::Put::Repos(repos))?;
            }
            // The steward's: the handoff is used up (its PR landed or
            // closed). Only the head it was given, so a newer request
            // for another head stays.
            ["spent", target, head] => {
                let (key, _, _) = handoff(target).ok_or("spent needs OWNER/REPO#N")?;
                if state
                    .handoffs
                    .get(&key)
                    .is_none_or(|h| !h.head.eq_ignore_ascii_case(head))
                {
                    return Ok(None);
                }
                state.handoffs.remove(&key);
            }
            // `steward` is refused before this (refused).
            ["landing", repo, "conaryd"] if burrow_github::repo_name(repo) => {
                let repo = repo.to_ascii_lowercase();
                if !self.may_have(&repo) {
                    return Err(set::no_flow(&repo));
                }
                let mut given = state.landing.clone();
                given.insert(repo.clone(), landing::Owner::Conaryd);
                self.put(state, set::Put::Landing(given))?;
                return Ok(Some(format!(
                    "{repo}'s landing goes to the conaryd flow once nothing is left at work there. \
                     settings show says where it stands."
                )));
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
                    "usage: settings show | allow OWNER/REPO | pause OWNER/REPO | landing OWNER/REPO conaryd | pipeline UNTIL | back
{}
{}
{}
{}
{}",
                    set::USAGE,
                    pipeline::USAGE,
                    roles::USAGE,
                    credit::USAGE,
                    plugins::USAGE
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
            ..Default::default()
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
        for read in [
            &["show"][..],
            &["pipeline", "status"],
            &["engines"],
            &["plugin", "list"],
            &["roles"],
            &["why", "fix"],
            &["why", "fix", "sam/box"],
            &["check"],
        ] {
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
