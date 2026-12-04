//! Configuration and repository/flow-account helpers for `burrow-reviewer`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One modular Conary v5 engine surface a review look can dispatch to
/// (`modules/autoland/reviewer.nix`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    /// Conary v5 `job` plugin executable configured for restricted read-only looks.
    pub plugin: PathBuf,
    /// Per-engine systemd look template unit (`UNIT@ID.service`) that loads
    /// only this engine's login credential.
    pub unit: String,
    /// Systemd credential name carrying this engine's isolated login.
    pub credential: String,
    /// Environment variable name under which the plugin reads its login.
    pub credential_env: String,
    /// Egress host allowlist (exact hosts or leading `*.` wildcards) on port 443.
    pub hosts: Vec<String>,
}

/// What `modules/autoland/reviewer.nix` renders for the service, the look
/// workers, and the `review_ask` socket client.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Unix socket where `burrow-reviewer ask` delivers review asks from the
    /// flow's controller alone.
    pub socket: PathBuf,
    /// The flow's controller user, the only local user permitted on `socket`.
    pub controller: String,
    /// Pipeline level file (`modules/pipeline.nix`); requests below `review`
    /// are refused.
    pub pipeline: PathBuf,
    /// Live settings source: role routing, per-role tuning, offers, and
    /// per-repo allow/pause state.
    pub settings: burrow_settings::Config,
    /// Directory containing rendered flow configs (`OWNER/NAME.json`
    /// lowercased).
    pub flow: PathBuf,
    /// Role name resolved in `settings` for each review look (default `review`).
    pub role: String,
    /// GitHub owner display name passed into the review brief.
    pub owner: String,
    /// Numeric GitHub user ID of the reviewer App's bot (`SLUG[bot]`).
    pub account_id: u64,
    /// Repositories configured with `review = "machine"` (`OWNER/NAME`).
    pub repos: Vec<String>,
    /// Pipeline lead repositories (`OWNER/NAME`, highest scheduling priority).
    #[serde(default)]
    pub lead_repos: Vec<String>,
    /// Pipeline repositories (`OWNER/NAME`, prioritized over regular repos).
    #[serde(default)]
    pub pipeline_repos: Vec<String>,
    /// `gh` wrapper acting strictly as the reviewer App.
    pub gh: PathBuf,
    /// `git` binary path.
    pub git: PathBuf,
    /// GitHub base URL (or local origin root in tests) for mirror fetches.
    pub github: String,
    /// State root for mirrors, queue, posting records, and look folders.
    pub state: PathBuf,
    /// `systemctl` binary path used by `Systemd` look units.
    pub systemctl: PathBuf,
    /// Maximum wall-clock seconds for one look unit before timeout.
    pub timeout: u64,
    /// Maximum concurrent review looks across repositories.
    pub parallel: usize,
    /// Path regexes excluded from checked-out look trees and diffs.
    #[serde(default)]
    pub skip_paths: Vec<String>,
    /// Configured engine surfaces keyed by engine name (`antigravity`,
    /// `claude`, or custom engines).
    pub engines: BTreeMap<String, EngineConfig>,
    /// Optional directory of fresh per-engine meter snapshots (`<engine>.json`,
    /// written by `burrow-usage-reset`) used for `over PCT ENGINE` route selection.
    #[serde(default)]
    pub meters: Option<PathBuf>,
    /// Optional directory holding per-engine usage holds (`.usage-holds.json` /
    /// `.usage.json`, written by `burrow-proj`) read-only for route selection.
    #[serde(default)]
    pub usage_holds: Option<PathBuf>,
}

impl Config {
    /// Read and validate `Config` from JSON on disk.
    pub fn read(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let cfg: Self =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        if cfg.account_id == 0 {
            return Err(format!("{}: account_id must be positive", path.display()));
        }
        if cfg.parallel == 0 {
            return Err(format!("{}: parallel must be positive", path.display()));
        }
        if cfg.timeout == 0 {
            return Err(format!("{}: timeout must be positive", path.display()));
        }
        if cfg.role.trim().is_empty() {
            return Err(format!("{}: role must not be blank", path.display()));
        }
        Ok(cfg)
    }

    /// Folder for look `id`.
    pub fn look(&self, id: &str) -> PathBuf {
        self.state.join("looks").join(id)
    }

    /// Bare mirror path for `repo` (flat under `state/git`, case-folded).
    pub fn mirror(&self, repo: &str) -> PathBuf {
        self.state
            .join("git")
            .join(format!("{}.git", repo.to_lowercase().replace('/', "+")))
    }

    /// Per-repo flock path protecting mirror initialization and fetches.
    pub fn mirror_lock(&self, repo: &str) -> PathBuf {
        self.state
            .join("git")
            .join(format!("{}.lock", repo.to_lowercase().replace('/', "+")))
    }

    /// Whether `repo` is covered by this reviewer service (case-insensitive).
    pub fn covers(&self, repo: &str) -> bool {
        self.repos.iter().any(|r| r.eq_ignore_ascii_case(repo))
    }

    /// Scheduling priority band: `0` lead repo, `1` pipeline repo, `2` normal.
    pub fn priority(&self, repo: &str) -> u8 {
        if self.lead_repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
            0
        } else if self
            .pipeline_repos
            .iter()
            .any(|r| r.eq_ignore_ascii_case(repo))
        {
            1
        } else {
            2
        }
    }
}

/// Whether `s` is a full lowercase hex commit ID (SHA-1 or SHA-256).
pub fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Case-folded key identifying a single PR across maps and queues.
pub fn pr_key(repo: &str, pr: u64) -> String {
    format!("{}#{pr}", repo.to_ascii_lowercase())
}

/// A GitHub account from the rendered flow configuration, matched by numeric id.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FlowAccount {
    pub login: String,
    pub id: u64,
}

#[derive(Debug, Deserialize)]
struct RawFlowConfig {
    #[serde(default)]
    trusted_authors: Vec<FlowAccount>,
    settings: RawFlowSettings,
}

#[derive(Debug, Deserialize)]
struct RawFlowSettings {
    #[serde(default)]
    review_authors: Vec<FlowAccount>,
    #[serde(default)]
    flow_authors: Vec<FlowAccount>,
    #[serde(default)]
    review_adapter: serde_json::Value,
}

/// Accounts trusted when reading a PR's prior review threads from GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowAccounts {
    pub review_authors: Vec<FlowAccount>,
    pub trusted_replies: Vec<FlowAccount>,
}

impl FlowAccounts {
    /// Load and verify the flow accounts for `repo` from its rendered flow
    /// configuration: refuses repos not speaking the `conary` protocol or
    /// omitting `self_account_id` from `review_authors`.
    pub fn read(flow_dir: &Path, repo: &str, self_account_id: u64) -> Result<Self, String> {
        let path = flow_dir.join(format!("{}.json", repo.to_lowercase()));
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let parsed: RawFlowConfig =
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        if parsed.settings.review_adapter.as_str() != Some("conary") {
            return Err(format!(
                "{} does not use the conary review adapter",
                path.display()
            ));
        }
        if !parsed
            .settings
            .review_authors
            .iter()
            .any(|a| a.id == self_account_id)
        {
            return Err(format!(
                "the flow in {repo} does not include the configured reviewer account in review_authors"
            ));
        }
        let mut trusted_replies = parsed.settings.review_authors.clone();
        trusted_replies.extend(parsed.settings.flow_authors);
        trusted_replies.extend(parsed.trusted_authors);
        Ok(Self {
            review_authors: parsed.settings.review_authors,
            trusted_replies,
        })
    }

    pub fn is_reviewer(&self, account_id: u64) -> bool {
        self.review_authors.iter().any(|a| a.id == account_id)
    }

    pub fn is_trusted_reply(&self, account_id: u64) -> bool {
        self.trusted_replies.iter().any(|a| a.id == account_id)
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
