//! The guard's config, as modules/engines/anthropic/guard.nix writes it: the hook passes its
//! path as the one argument.

use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    /// git, to see what a push with no refspec would push.
    pub git: PathBuf,
    /// zfs, which takes the undo snapshots.
    pub zfs: PathBuf,
    /// What gets an undo snapshot before a command that deletes or rewrites
    /// files (burrow.undo.datasets); none, and nothing is snapshotted.
    pub snapshot_datasets: Vec<String>,
    /// How long the guard takes before it asks instead: past the hook's
    /// timeout, Claude Code runs the command unchecked.
    pub ask_after_seconds: u64,
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        for dataset in &self.snapshot_datasets {
            super::undo::validate_dataset_len(dataset)?;
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let config: Config =
            serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        config
            .validate()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::super::undo::MAX_UNDO_DATASET_LEN;
    use super::Config;

    fn write_config(dir: &std::path::Path, dataset: &str) -> std::path::PathBuf {
        let path = dir.join("guard.json");
        let body = serde_json::json!({
            "git": "git",
            "zfs": "zfs",
            "snapshotDatasets": [dataset],
            "askAfterSeconds": 8,
        });
        std::fs::write(&path, body.to_string()).unwrap();
        path
    }

    #[test]
    fn load_accepts_max_length_dataset_and_rejects_overlong() {
        let dir = tempfile::tempdir().unwrap();

        let ds_215 = format!("pool/{}", "a".repeat(210));
        assert_eq!(ds_215.len(), 215);
        Config::load(&write_config(dir.path(), &ds_215)).expect("215-byte dataset should load");

        let ds_max = format!("pool/{}", "b".repeat(MAX_UNDO_DATASET_LEN - 5));
        assert_eq!(ds_max.len(), MAX_UNDO_DATASET_LEN);
        Config::load(&write_config(dir.path(), &ds_max)).expect("exact max dataset should load");

        let ds_over = format!("pool/{}", "c".repeat(MAX_UNDO_DATASET_LEN - 4));
        assert_eq!(ds_over.len(), MAX_UNDO_DATASET_LEN + 1);
        let err = Config::load(&write_config(dir.path(), &ds_over))
            .expect_err("overlong dataset must be rejected");
        assert!(err.contains("255-byte limit"), "{err}");
    }
}
