//! burrow-probe: read-only questions about the machine, asked on a private
//! repo's issues and answered there in seconds, with no Claude. An open issue
//! labelled `probe` (the config's `label`) in the config's repo, opened by
//! one of its authors, is a list of questions, one a line, in a fixed
//! vocabulary (query.rs); burrow-events runs a pass on the repo's issue
//! events, which answers each with one comment and closes it. Reopening it
//! asks again.
//!
//! What keeps it read-only and keeps secrets in: no shell, and nothing of the
//! issue's text reaches a command but a unit name, executable path or time
//! query.rs made; unit journals only of the units on its allowlist, and crash
//! reports only of an exact executable with selected diagnostic fields; a repo that isn't private
//! gets no answer at all; and every answer goes through the scrubber
//! (scrub.rs) before it leaves. `burrow-probe CONFIG ask QUESTION` answers
//! one here, on the terminal, as it is: whoever runs it can read the same
//! things anyway.

pub mod answer;
pub mod credit;
pub mod pass;
pub mod query;
pub mod scrub;
pub mod usage_record;

use std::path::PathBuf;

use serde::Deserialize;

/// The probe's config, as modules/probe.nix writes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// OWNER/NAME: the private repo whose issues it answers.
    pub repo: String,
    /// OWNER/NAME of the machine's own flake, when it is on GitHub: the repo
    /// whose commits `contains` checks against the configuration revision.
    /// Independent of `repo`, which is only where the issues live.
    #[serde(default)]
    pub system_repo: Option<String>,
    /// The label that makes an issue a probe.
    pub label: String,
    /// Who may ask (GitHub logins, any case).
    pub authors: Vec<burrow_github::Author>,
    /// The configured machinery App, using the same read-only door.
    #[serde(default)]
    pub machinery: Option<burrow_github::Author>,
    /// The machine's name, for the answer's first line.
    pub host: String,
    /// The user it runs as, whose user manager `units` and `queue` read.
    pub user: String,
    /// The units whose journals it may read: globs (`*`, `?`, `[...]`).
    pub journal: Journal,
    /// Where HOST-update keeps live.json (burrow.stateDir).
    pub state_dir: PathBuf,
    /// proj, for `queue`; None where proj isn't on.
    pub proj: Option<PathBuf>,
    #[serde(default)]
    pub projects: Option<PathBuf>,
    #[serde(default)]
    pub jobs: Option<PathBuf>,
    /// burrow-settings and the flake's tracked settings document, for
    /// `settings`; None where the settings module isn't on.
    #[serde(default)]
    pub settings: Option<SettingsTool>,
    pub tools: Tools,
}

/// What `settings` runs: `COMMAND CONFIG show`, which only reads.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsTool {
    pub command: PathBuf,
    pub config: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Journal {
    /// System units.
    pub units: Vec<String>,
    /// The user's own units (`journalctl --user-unit`).
    pub user_units: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Tools {
    #[serde(default = "git")]
    pub git: PathBuf,
    pub journalctl: PathBuf,
    pub systemctl: PathBuf,
}

/// The mark on the probe's own comments.
pub const MARK: &str = "<!-- burrow-probe -->";

fn git() -> PathBuf {
    "git".into()
}
