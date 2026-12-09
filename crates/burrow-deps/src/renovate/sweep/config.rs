//! What modules/updates.nix tells renovate-sweep.

use std::path::PathBuf;

use serde::Deserialize;

/// What modules/updates.nix tells renovate-sweep.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// renovate-sweep, as the machine names it: how it says itself.
    pub name: String,
    /// Its own: what each PR was last handed over for (OWNER_REPO-N), its
    /// refresh requests taken back (OWNER_REPO-N.released), and the key
    /// it seals verdicts on majors with (verdict.key, seal.rs).
    pub state: PathBuf,
    /// Where the machine's projects are: each clone of a GitHub repo, a
    /// project its job runs in.
    pub projects: PathBuf,
    /// Who decides a major that's held, as the task names them.
    pub owner: String,
    /// The GitHub users and orgs the sweep covers (`burrow.updates.renovate.owners`),
    /// when non-empty: clones in `projects` whose owner isn't in this list are
    /// skipped (for example, upstream checkouts whose owner doesn't have the
    /// machine's App installed).
    #[serde(default)]
    pub owners: Vec<String>,
    /// The autoland steward's own commit status, which isn't CI.
    pub settled: String,
    /// The autoland steward's list of its repos (its repos.json): who
    /// lands each, and its proofs, for repos the steward holds. None
    /// without a steward.
    pub steward: Option<PathBuf>,
    /// burrow-landing's record (burrow.landing.record), read at each pass:
    /// a repo it gives conaryd (or is handing over to it) counts as covered
    /// directly from the record, takes its proofs from `flow`, and gets its
    /// majors' verdicts sealed as conaryd reads them (v2); the rest read
    /// `steward` and seal v1. None where nothing hands landing over (no
    /// autoland): every repo the steward's.
    pub landing: Option<PathBuf>,
    /// The pipeline switch (modules/pipeline.nix): below `jobs` no pass
    /// (its seal key, `--key`, is the flow's and made at any level).
    pub pipeline: PathBuf,
    /// burrow-settings' tracked file (burrow.settings.file), read again at
    /// each repo's pass (admit.rs): a repo whose own setting doesn't let
    /// its work move (paused, or not on the allow list) gets nothing but
    /// its security fixes handed over. None: no repo is held back.
    #[serde(default)]
    pub settings: Option<PathBuf>,
    /// The flow's configurations (burrow.autoland.flowConfigs), one a repo
    /// (`OWNER/NAME.json`, lowercased): where a repo the landing record
    /// gives conaryd takes its proofs from. None where there's no flow
    /// (no autoland).
    pub flow: Option<PathBuf>,
    /// The machine's own App, when the jobs act as it.
    pub app: Option<App>,
    /// Who Renovate comments as, as REST spells it: its own App's bot
    /// (burrow.updates.renovate.app), which needn't be the jobs'. None:
    /// Renovate runs as the user, whose gh login the sweep's is too.
    pub renovate: Option<String>,
    /// The longest a Renovate run goes on, in seconds: a refresh request
    /// taken back waits that long before a job may push.
    pub renovate_run: u64,
    /// Timing bounds of the sweep while refreshing a lock-file PR.
    pub lock_wait: LockWait,
    /// The labels that keep the steward off a PR (burrow.autoland.labels'
    /// hold and owner): a PR with one is left alone, handed to no job and
    /// asked of no Renovate run, until it comes off.
    pub held: Vec<String>,
    pub tools: Tools,
}

/// Timing bounds of the sweep while refreshing a lock-file PR, matching
/// Conary's `RenovateLockWait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LockWait {
    pub event_gap: u64,
    pub pass: u64,
    pub asks: u64,
    pub standing: u64,
    pub releases: u64,
    pub release_gap: u64,
}

/// The App the jobs act on GitHub as.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct App {
    /// As proj run --app names it.
    pub name: String,
    /// Its bot's login as GraphQL spells it: who the jobs post as.
    pub bot: String,
}

/// What it runs, by path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Tools {
    /// gh, as the App when there's one.
    pub gh: PathBuf,
    pub git: PathBuf,
    pub proj: PathBuf,
    /// HOST-notify, which tells the owner.
    pub notify: PathBuf,
}
