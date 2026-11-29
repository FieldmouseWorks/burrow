//! How many runs of a build on one head ended with no verdict, kept in the
//! producer's state across restarts. Conary's flow asks again for a proof
//! that broke, with a backoff that settles at once an hour, for as long as
//! the head stands; and a build that gives no verdict is the machine's
//! by the blame table's rule (blame.rs), which counts a failure it can't
//! name as the machine's, words the PR's own code may say included. So a
//! head whose run never gives a verdict would cost a whole-check
//! evaluation (8-10 GiB) every hour, for ever. After [`LIMIT`] such runs
//! the head's build isn't run again, and the answer says so: a new head
//! starts its count again, and a proof's verdict clears it (a prepare's
//! ready is none).
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// The runs with no verdict a head's build is given.
pub const LIMIT: u32 = 3;

/// How long a head's count is kept after its last run.
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);

/// One head's count, and what its last run said.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub runs: u32,
    pub last: Option<String>,
}

/// Every head's count: a file a head, in the producer's state. Its
/// changes are one at a time: the producer serves requests side by side.
pub struct Strikes {
    dir: PathBuf,
    changing: Mutex<()>,
}

impl Strikes {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Self {
            dir: dir.into(),
            changing: Mutex::new(()),
        })
    }

    /// The key of a check's build on a head: its repo, commit, check and
    /// recipe, any of which changed is another build.
    pub fn key(repo: &str, head: &str, check: &str, recipe: &impl Serialize) -> String {
        let recipe = serde_json::to_string(recipe).unwrap_or_default();
        let mut hash = Sha256::new();
        for part in [&repo.to_lowercase(), head, check, &recipe] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
        hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(key)
    }

    /// `key`'s count: none, for one never counted or that doesn't read.
    pub fn count(&self, key: &str) -> Count {
        fs::read(self.path(key))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Why `key`'s build isn't run again, once it has had its [`LIMIT`].
    pub fn spent(&self, key: &str, head: &str) -> Option<String> {
        let count = self.count(key);
        (count.runs >= LIMIT).then(|| {
            let head = head.get(..12).unwrap_or(head);
            let mut why = format!(
                "{} runs on {head} gave no verdict, so it isn't run again on this head: a new head, or the machine looked at",
                count.runs
            );
            if let Some(last) = count.last {
                why.push_str(&format!(" (the last said: {last})"));
            }
            why
        })
    }

    /// One more run of `key` with no verdict, which `said` what it said.
    pub fn add(&self, key: &str, said: Option<&str>) {
        let _one = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let count = Count {
            runs: self.count(key).runs.saturating_add(1),
            last: said.map(str::to_owned),
        };
        let path = self.path(key);
        let tmp = path.with_extension("tmp");
        if let Ok(text) = serde_json::to_vec(&count)
            && fs::write(&tmp, text).is_ok()
        {
            let _ = fs::rename(&tmp, &path);
        }
        self.prune();
    }

    /// `key`'s build gave a verdict: its count is gone.
    pub fn clear(&self, key: &str) {
        let _one = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let _ = fs::remove_file(self.path(key));
    }

    /// Counts no run has touched in [`KEEP`], gone.
    fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > KEEP));
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn runs_counted_side_by_side_are_each_counted() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Arc::new(Strikes::open(dir.path()).unwrap());
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let strikes = strikes.clone();
                std::thread::spawn(move || {
                    for _ in 0..8 {
                        strikes.add("k", Some("said"));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(strikes.count("k").runs, 16 * 8);
        assert!(strikes.spent("k", "abc").is_some());
        strikes.clear("k");
        assert_eq!(strikes.count("k"), Count::default());
    }
}
