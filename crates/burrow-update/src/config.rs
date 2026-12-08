//! What HOST-update's steps are told: modules/updates.nix writes it for the
//! machine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// HOST-update, as the machine names it.
    pub update: String,
    /// The machine's host name.
    pub host: String,
    /// What HOST-update keeps between runs.
    pub state: PathBuf,
    /// Its own clone of the flake, where it bumps and builds.
    pub work: PathBuf,
    /// Who git and gh run as, with that user's home and uid.
    pub user: String,
    pub home: String,
    pub uid: u32,
    /// runuser, which runs them as `user`, and the PATH they run with:
    /// git's, gh's, nix's, proj's and the system's, for Claude Code. Its
    /// own, so a run started through sudo runs them as the service does.
    pub runuser: PathBuf,
    pub path: String,
    /// The flake's NixOS configuration for the machine, and the machine's
    /// system (x86_64-linux), which its VM tests are under.
    pub configuration: String,
    pub system: String,
    /// What takes one of the machine's heavy slots for a VM test (burrow.cpu's
    /// heavy), when it has them.
    pub heavy: Option<PathBuf>,
    /// What a run has to work in, its waits for a slot aside (limit.rs):
    /// its unit's to say (`WORK_LIMIT`), not the file's, and none by hand.
    #[serde(skip)]
    pub work_limit: Option<Duration>,
    /// burrow-update itself, unwrapped: what a VM test runs in its heavy
    /// slot, as the user, to look at origin's main once more and evaluate
    /// the test's derivation before it's built (`vm-test`, check.rs).
    pub program: PathBuf,
    /// The machine's own project, where its fix jobs go (proj run), and the
    /// App they act as on GitHub, when it has one.
    pub project: String,
    pub app: Option<String>,
    /// Its PR's settings, when the flake's PRs land through its merge
    /// train; null otherwise.
    pub train: Option<Train>,
    /// Opt-in gate-reuse covers check (`cn gate-reuse covers`), so a tree the
    /// merge train already gated can skip covered VM checks (burrow#1686).
    /// `None` disables the check and runs every VM test locally.
    #[serde(default)]
    pub covers: Option<Covers>,
    /// Where its clone comes from: the flake's repo.
    pub origin: String,
    /// The operator's checkout of the flake, which a run brings along to
    /// main when it isn't mid-work.
    pub flake: PathBuf,
    /// The user's group, which owns what it writes into the clone.
    pub group: String,
    /// Who hears about what it can't fix, by name.
    pub owner: String,
    /// Claude Code's release manifest in the flake, when it pins Claude
    /// Code, and where Claude Code's releases are.
    pub manifest: Option<String>,
    pub releases: String,
    /// The VM tests an update passes before it goes live.
    pub checks: Vec<String>,
    /// Pin files (`rel_path -> flake output attribute`) regenerated onto a
    /// bump commit before VM tests run (pins.rs).
    #[serde(default)]
    pub pins: BTreeMap<String, String>,
    /// The dead man's switch window for an update.
    pub within: String,
    /// Where the switch keeps its state: a switch is pending while it has a
    /// `pending` file.
    pub switch_state: PathBuf,
    /// The system that runs (/run/current-system).
    pub current_system: PathBuf,
    /// What keeps it to one run at a time.
    pub lock: PathBuf,
    /// Its burrow-events handler's wake file: a run GitHub's rate limit
    /// held off books itself there for when it lifts (train.rs's `look`).
    pub wake: PathBuf,
    /// The timers `status` lists.
    pub timers: Vec<String>,
    pub tools: Tools,
}

/// What a run runs as root, by path.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Tools {
    /// What a run that isn't root starts again through.
    pub sudo: PathBuf,
    /// HOST-switch, HOST-confirm and HOST-boot (the trial boot, when the
    /// machine has one): the dead man's switch.
    pub switch: PathBuf,
    pub confirm: PathBuf,
    pub boot: Option<PathBuf>,
    /// HOST-health and HOST-notify.
    pub health: PathBuf,
    pub notify: PathBuf,
    pub vulnix: PathBuf,
    /// What fetches Claude Code's releases, and puts its manifest in the
    /// clone as the user's.
    pub curl: PathBuf,
    pub install: PathBuf,
    /// systemd-cat, for a warning in the journal, and systemctl.
    pub logger: PathBuf,
    pub systemctl: PathBuf,
}

/// HOST-update's PR in a train repo (train.rs).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Train {
    /// The flake's repo on GitHub, OWNER/NAME.
    pub repo: String,
    /// The branch its PR comes from.
    pub branch: String,
    /// The steward's own status, which isn't CI.
    pub settled: String,
    /// The train's status, which counts as CI only as a failure from the
    /// steward's App: the head red merged alone.
    pub context: String,
    /// The steward's App, as GraphQL names its bot.
    pub steward: String,
    /// The steward's label that takes a PR first in the landing line
    /// (burrow.autoland.labels.first): its PR carries it, being the one way
    /// a fix to the pipeline or the machine reaches it.
    #[serde(default)]
    pub first: Option<String>,
}

/// Asking `cn gate-reuse covers` whether the merge train already attested
/// a passing gate covering the run's VM tests on the exact tree (burrow#1686).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Covers {
    /// Conary's `cn` binary.
    pub cn: PathBuf,
    /// The gate-reuse configuration (`--config`), shared with conaryd's lookup.
    pub config: PathBuf,
    /// The ledger directory (`--ledger`), read-only.
    pub ledger: PathBuf,
    /// The flake's repository on GitHub (`OWNER/NAME`), as `--repo`.
    pub repo: String,
}

impl Config {
    pub fn read(path: &Path) -> Result<Config, String> {
        let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let cfg: Config =
            serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        crate::pins::validate_config(&cfg).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_what_it_knows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = serde_json::json!({
            "update": "box-update", "host": "box", "state": "/s", "work": "/w",
            "user": "sam", "home": "/home/sam", "uid": 1000, "runuser": "/b/runuser", "path": "/b",
            "configuration": "box", "system": "x86_64-linux", "heavy": "/b/heavy",
            "program": "/b/burrow-update", "project": "homelab", "app": "workers",
            "train": {"repo": "sam/homelab", "branch": "box-update", "settled": "review-settled",
                      "context": "conary/train", "steward": "sams-steward"},
            "covers": {"cn": "/b/cn", "config": "/etc/gate-reuse.json",
                       "ledger": "/var/lib/conary", "repo": "sam/homelab"},
            "origin": "https://github.com/sam/homelab", "flake": "/home/sam/homelab",
            "group": "users", "owner": "Sam", "manifest": "claude-code.json",
            "releases": "https://downloads.example/claude", "checks": ["agents"],
            "within": "15min", "switchState": "/run/box-switch", "currentSystem": "/run/current-system",
            "lock": "/run/box-update.lock", "timers": ["burrow-events-catch-up.timer"],
            "tools": {"sudo": "/b/sudo", "switch": "/b/box-switch", "confirm": "/b/box-confirm",
                      "boot": "/b/box-boot", "health": "/b/box-health", "notify": "/b/box-notify",
                      "vulnix": "/b/vulnix", "curl": "/b/curl", "install": "/b/install",
                      "logger": "/b/systemd-cat", "systemctl": "/b/systemctl"},
        });
        // Past what one json! takes.
        config["wake"] = "/s/update-wake.json".into();
        std::fs::write(&path, config.to_string()).unwrap();
        let cfg = Config::read(&path).unwrap();
        assert_eq!(cfg.train.unwrap().steward, "sams-steward");
        let covers = cfg.covers.unwrap();
        assert_eq!(covers.cn.to_str(), Some("/b/cn"));
        assert_eq!(covers.config.to_str(), Some("/etc/gate-reuse.json"));
        assert_eq!(covers.ledger.to_str(), Some("/var/lib/conary"));
        assert_eq!(covers.repo, "sam/homelab");
        assert_eq!(cfg.program.to_str(), Some("/b/burrow-update"));
        assert_eq!(cfg.wake.to_str(), Some("/s/update-wake.json"));
        assert_eq!(
            (cfg.heavy.unwrap().to_str(), cfg.app.as_deref()),
            (Some("/b/heavy"), Some("workers"))
        );
        assert_eq!(
            (cfg.manifest.as_deref(), cfg.tools.boot.unwrap().to_str()),
            (Some("claude-code.json"), Some("/b/box-boot"))
        );
        // Outside a train, on a machine without heavy slots, an App, Claude
        // Code pinned, covers, or a trial boot.
        for k in ["train", "covers", "heavy", "app", "manifest"] {
            config[k] = serde_json::Value::Null;
        }
        config["tools"]["boot"] = serde_json::Value::Null;
        std::fs::write(&path, config.to_string()).unwrap();
        let cfg = Config::read(&path).unwrap();
        assert!(
            cfg.train.is_none() && cfg.covers.is_none() && cfg.heavy.is_none() && cfg.app.is_none()
        );
        assert!(cfg.manifest.is_none() && cfg.tools.boot.is_none());
        // Omitting `covers` altogether defaults to None.
        config.as_object_mut().unwrap().remove("covers");
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(Config::read(&path).unwrap().covers.is_none());
        config["covers"] = serde_json::json!({
            "cn": "/b/cn", "config": "/c", "ledger": "/l", "repo": "sam/homelab", "extra": true
        });
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(
            Config::read(&path)
                .unwrap_err()
                .contains("unknown field `extra`")
        );
        config["covers"] = serde_json::Value::Null;
        config["tools"]["git"] = "/b/git".into();
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(
            Config::read(&path)
                .unwrap_err()
                .contains("unknown field `git`")
        );
        config["tools"].as_object_mut().unwrap().remove("git");
        config["train"] = serde_json::json!({"repo": "sam/homelab", "branch": "b", "settled": "s",
            "context": "c", "steward": "x", "base": "main"});
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(
            Config::read(&path)
                .unwrap_err()
                .contains("unknown field `base`")
        );
        config["train"] = serde_json::Value::Null;
        config["checks"] = serde_json::json!([]);
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(Config::read(&path).unwrap().checks.is_empty());
        assert!(Config::read(&path).unwrap().pins.is_empty());
        config["tools"].as_object_mut().unwrap().remove("vulnix");
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(
            Config::read(&path)
                .unwrap_err()
                .contains("missing field `vulnix`")
        );
        assert!(Config::read(&dir.path().join("none.json")).is_err());
    }

    #[test]
    fn reads_and_validates_pins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config = serde_json::json!({
            "update": "box-update", "host": "box", "state": "/s", "work": "/w",
            "user": "sam", "home": "/home/sam", "uid": 1000, "runuser": "/b/runuser", "path": "/b",
            "configuration": "box", "system": "x86_64-linux", "heavy": null,
            "program": "/b/burrow-update", "project": "homelab", "app": null,
            "train": null, "origin": "https://github.com/sam/homelab", "flake": "/home/sam/homelab",
            "group": "users", "owner": "Sam", "manifest": "claude-code.json",
            "releases": "https://downloads.example/claude", "checks": [],
            "within": "15min", "switchState": "/run/box-switch", "currentSystem": "/run/current-system",
            "lock": "/run/box-update.lock", "timers": ["burrow-events-catch-up.timer"],
            "tools": {"sudo": "/b/sudo", "switch": "/b/box-switch", "confirm": "/b/box-confirm",
                      "boot": null, "health": "/b/box-health", "notify": "/b/box-notify",
                      "vulnix": "/b/vulnix", "curl": "/b/curl", "install": "/b/install",
                      "logger": "/b/systemd-cat", "systemctl": "/b/systemctl"},
        });
        config["wake"] = "/s/update-wake.json".into();
        config["pins"] =
            serde_json::json!({"tests/secrets.json": "legacyPackages.x86_64-linux.pins.secrets"});
        std::fs::write(&path, config.to_string()).unwrap();
        assert_eq!(
            Config::read(&path)
                .unwrap()
                .pins
                .get("tests/secrets.json")
                .map(String::as_str),
            Some("legacyPackages.x86_64-linux.pins.secrets")
        );
        for (bad_pins, err) in [
            (serde_json::json!({"../bad": "pins.a"}), "invalid pin path"),
            (
                serde_json::json!({"claude-code.json": "pins.a"}),
                "invalid pin path",
            ),
            (
                serde_json::json!({"tests/a.json": "pins.a#b"}),
                "invalid pin output",
            ),
            (
                serde_json::json!({"tests/a.json": "-flag"}),
                "invalid pin output",
            ),
        ] {
            config["pins"] = bad_pins;
            std::fs::write(&path, config.to_string()).unwrap();
            assert!(Config::read(&path).unwrap_err().contains(err));
        }
    }
}
