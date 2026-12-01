//! What modules/backup.nix builds in.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

/// Default timeout (10 min) for restic metadata commands (`unlock`,
/// `cat config`, `init`, `snapshots`, `ls`, `stats`, probe `forget`).
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 600;
/// Default timeout (60 min) for restic data commands (`backup`,
/// `forget --prune`, `check --read-data-subset`, `restore`, `__compare`).
const DEFAULT_TRANSFER_TIMEOUT_SECS: u64 = 3600;

fn default_command_timeout() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_SECS
}

fn default_transfer_timeout() -> u64 {
    DEFAULT_TRANSFER_TIMEOUT_SECS
}

/// Persisted pipeline level (canon §2): `off < train < proofs < review < jobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PipelineLevel {
    Off,
    Train,
    Proofs,
    Review,
    Jobs,
}

impl PipelineLevel {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "train" => Some(Self::Train),
            "proofs" => Some(Self::Proofs),
            "review" => Some(Self::Review),
            "jobs" => Some(Self::Jobs),
            _ => None,
        }
    }

    /// Reads the persisted level from `pipeline.json` (`{"layer": "..."}` or
    /// `{"level": "..."}`). Missing, unreadable, malformed or unknown values
    /// fail closed to `Off`.
    pub fn read_file(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::Off;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            return Self::Off;
        };
        value
            .get("layer")
            .or_else(|| value.get("level"))
            .and_then(Value::as_str)
            .and_then(Self::parse)
            .unwrap_or(Self::Off)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// HOST-backup, the unit's name and the command's.
    pub name: String,
    pub host: String,
    /// Where it keeps its state: restic's cache, rclone's copy, what it did.
    pub state: PathBuf,
    pub repository: String,
    pub password_file: PathBuf,
    pub rclone_config_file: Option<PathBuf>,
    /// Which snapshots it backs up: a glob on their names.
    pub snapshots: String,
    pub datasets: Vec<String>,
    /// restic's exclude patterns, one a line.
    pub exclude_file: PathBuf,
    /// What the drill restores.
    pub drill: Vec<String>,
    /// restic's `--keep-NAME N`, by NAME.
    pub keep: BTreeMap<String, u32>,
    pub verify_days: u32,
    /// restic's pack size, in MiB.
    pub pack_size: u32,
    /// Hours the newest copy off the box may age before the owner hears.
    pub stale_after: u64,
    /// Where the drill restores to.
    pub scratch: PathBuf,
    /// proj, when the machine has it: a failure goes to a Claude job.
    pub proj: Option<PathBuf>,
    /// The machine's own project, the job's.
    pub project: String,
    pub owner: String,
    pub notify: PathBuf,
    /// Who runs the job.
    pub user: String,
    pub sudo: PathBuf,
    /// Where the programs it runs by name are (restic, zfs, util-linux's
    /// mount, unshare and runuser), and what they run (rclone, mount.zfs):
    /// ahead of the PATH it was given.
    pub path: String,
    /// Optional path to the persisted pipeline level file (`pipeline.json`,
    /// canon §2). When set, failures spawn a `proj` Claude job only when this
    /// file reads as `jobs` (missing, unreadable, malformed, or lower levels
    /// fall back to notify-only); when unset, failures follow `proj` directly.
    #[serde(default)]
    pub pipeline_file: Option<PathBuf>,
    /// Timeout in seconds for restic metadata commands.
    #[serde(default = "default_command_timeout")]
    pub command_timeout_secs: u64,
    /// Timeout in seconds for restic data transfer/maintenance commands.
    #[serde(default = "default_transfer_timeout")]
    pub transfer_timeout_secs: u64,
}

impl Config {
    pub fn read(path: &Path) -> Result<Config, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// restic's `--keep-NAME N` arguments.
    pub fn keep_args(&self) -> Vec<String> {
        self.keep
            .iter()
            .flat_map(|(k, n)| [format!("--keep-{k}"), n.to_string()])
            .collect()
    }

    /// Whether failures may spawn a `proj` Claude job: when `pipeline_file` is
    /// configured, only if it reads as `jobs` (fail-closed to notify-only on
    /// missing, unreadable, malformed, or lower levels); when unset, failures
    /// follow `proj` directly until the pipeline switch configures it.
    pub fn jobs_allowed(&self) -> bool {
        self.pipeline_file
            .as_deref()
            .is_none_or(|path| PipelineLevel::read_file(path) >= PipelineLevel::Jobs)
    }

    pub fn command_timeout(&self) -> Duration {
        Duration::from_secs(self.command_timeout_secs.max(1))
    }

    pub fn transfer_timeout(&self) -> Duration {
        Duration::from_secs(self.transfer_timeout_secs.max(1))
    }
}

#[cfg(test)]
pub(crate) fn for_tests(state: &Path) -> Config {
    serde_json::from_value(serde_json::json!({
        "name": "box-backup",
        "host": "box",
        "state": state,
        "repository": "rclone:offsite:backups/box",
        "passwordFile": "/run/secrets/backup-password",
        "rcloneConfigFile": state.join("secret.conf"),
        "snapshots": "autosnap_*_hourly",
        "datasets": ["rpool/safe/data"],
        "excludeFile": "/nix/store/x-exclude",
        "drill": ["/data/dev/src/box"],
        "keep": {"hourly": 48, "daily": 30},
        "verifyDays": 30,
        "packSize": 64,
        "staleAfter": 6,
        "scratch": "/data/scratch",
        "proj": "/nix/store/x-proj/bin/proj",
        "project": "box",
        "owner": "Sam",
        "notify": "/nix/store/x-notify/bin/box-notify",
        "user": "dev",
        "sudo": "/run/wrappers/bin/sudo",
        "path": "/nix/store/x-restic/bin"
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_is_restics_flags_by_name() {
        let cfg = super::for_tests(std::path::Path::new("/s"));
        assert_eq!(
            cfg.keep_args(),
            ["--keep-daily", "30", "--keep-hourly", "48"]
        );
    }

    #[test]
    fn pipeline_level_fails_closed_unless_explicitly_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pipeline.json");
        let mut cfg = super::for_tests(dir.path());
        // Unset follows `proj` directly until the pipeline switch configures it.
        assert!(cfg.jobs_allowed());

        // Configured but missing -> fail-closed (Off -> notify-only).
        cfg.pipeline_file = Some(file.clone());
        assert_eq!(PipelineLevel::read_file(&file), PipelineLevel::Off);
        assert!(!cfg.jobs_allowed());

        // Malformed JSON or unknown level -> fail-closed.
        for bad in [
            "",
            "{not json",
            "{}",
            r#"{"level":123}"#,
            r#"{"layer":123}"#,
            r#"{"level":"unknown"}"#,
            r#"{"layer":"unknown"}"#,
            r#"{"level":"JOBS"}"#,
            r#"{"layer":"bad","level":"jobs"}"#,
        ] {
            fs::write(&file, bad).unwrap();
            assert_eq!(PipelineLevel::read_file(&file), PipelineLevel::Off, "{bad}");
            assert!(!cfg.jobs_allowed(), "{bad}");
        }

        // Layers below `jobs` -> notify-only.
        for (raw, expected) in [
            ("off", PipelineLevel::Off),
            ("train", PipelineLevel::Train),
            ("proofs", PipelineLevel::Proofs),
            ("review", PipelineLevel::Review),
        ] {
            fs::write(&file, format!(r#"{{"level":"{raw}","actor":"sam"}}"#)).unwrap();
            assert_eq!(PipelineLevel::read_file(&file), expected, "{raw}");
            assert!(!cfg.jobs_allowed(), "{raw}");
            fs::write(&file, format!(r#"{{"layer":"{raw}","actor":"sam"}}"#)).unwrap();
            assert_eq!(PipelineLevel::read_file(&file), expected, "{raw}");
            assert!(!cfg.jobs_allowed(), "{raw}");
        }

        // Layer `jobs` -> allows spawning a proj Claude job (both `"layer"` and `"level"`).
        for doc in [
            r#"{"layer":"jobs","actor":"sam","reason":"ready"}"#,
            r#"{"level":"jobs","actor":"sam","reason":"ready"}"#,
        ] {
            fs::write(&file, doc).unwrap();
            assert_eq!(
                PipelineLevel::read_file(&file),
                PipelineLevel::Jobs,
                "{doc}"
            );
            assert!(cfg.jobs_allowed(), "{doc}");
        }
    }

    #[test]
    fn timeout_overrides_deserialize_from_module_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cfg.json");

        // Defaults when Nix option defaults (or omitted fields) are used.
        let cfg = super::for_tests(dir.path());
        assert_eq!(cfg.command_timeout(), Duration::from_secs(600));
        assert_eq!(cfg.transfer_timeout(), Duration::from_secs(3600));
        assert_eq!(cfg.pipeline_file, None);

        let text = serde_json::json!({
            "name": "box-backup",
            "host": "box",
            "state": dir.path(),
            "repository": "rclone:offsite:backups/box",
            "passwordFile": "/run/secrets/backup-password",
            "rcloneConfigFile": dir.path().join("secret.conf"),
            "snapshots": "autosnap_*_hourly",
            "datasets": ["rpool/safe/data"],
            "excludeFile": "/nix/store/x-exclude",
            "drill": ["/data/dev/src/box"],
            "keep": {"hourly": 48, "daily": 30},
            "verifyDays": 30,
            "packSize": 64,
            "staleAfter": 6,
            "scratch": "/data/scratch",
            "proj": "/nix/store/x-proj/bin/proj",
            "project": "box",
            "owner": "Sam",
            "notify": "/nix/store/x-notify/bin/box-notify",
            "user": "dev",
            "sudo": "/run/wrappers/bin/sudo",
            "path": "/nix/store/x-restic/bin",
            "commandTimeoutSecs": 900,
            "transferTimeoutSecs": 14400,
            "pipelineFile": "/var/lib/burrow/settings/pipeline.json"
        })
        .to_string();
        fs::write(&path, text).unwrap();
        let overridden = Config::read(&path).unwrap();
        assert_eq!(overridden.command_timeout(), Duration::from_secs(900));
        assert_eq!(overridden.transfer_timeout(), Duration::from_secs(14400));
        assert_eq!(
            overridden.pipeline_file,
            Some(PathBuf::from("/var/lib/burrow/settings/pipeline.json"))
        );
    }
}
