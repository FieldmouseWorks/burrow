//! How many runs of a check on one head ended with no verdict, kept in the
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
use std::collections::HashMap;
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
/// changes are one at a time, and so is letting a run in, counted with
/// the runs of its head still going: the producer serves requests side by
/// side.
pub struct Strikes {
    dir: PathBuf,
    /// Each key's runs let in and not ended yet.
    running: Mutex<HashMap<String, u32>>,
}

/// A run of a head's build, let in: its place in the count is held until
/// it's dropped, so runs side by side can't pass [`LIMIT`] between them.
pub struct Admitted<'a> {
    strikes: &'a Strikes,
    key: String,
}

impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        let mut running = self.strikes.lock();
        if let Some(n) = running.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                running.remove(&self.key);
            }
        }
    }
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
            running: Mutex::new(HashMap::new()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, u32>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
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
    /// A run of `key`'s build let in, or why not: it has had its [`LIMIT`]
    /// of runs with no verdict, those still going counted as such.
    pub fn admit(&self, key: &str, head: &str) -> Result<Admitted<'_>, String> {
        let mut running = self.lock();
        let count = self.count(key);
        let going = running.get(key).copied().unwrap_or(0);
        if count.runs.saturating_add(going) >= LIMIT {
            let head = head.get(..12).unwrap_or(head);
            let mut why = format!("{} runs on {head} gave no verdict", count.runs);
            if going > 0 {
                why.push_str(&format!(" and {going} more are running"));
            }
            why.push_str(
                ", so it isn't run again on this head: a new head, or the machine looked at",
            );
            if let Some(last) = count.last {
                why.push_str(&format!(" (the last said: {last})"));
            }
            return Err(why);
        }
        *running.entry(key.into()).or_default() += 1;
        Ok(Admitted {
            strikes: self,
            key: key.into(),
        })
    }

    /// One more run of `key` with no verdict, which `said` what it said.
    pub fn add(&self, key: &str, said: Option<&str>) {
        let _one = self.lock();
        let count = Count {
            runs: self.count(key).runs.saturating_add(1),
            last: said.map(str::to_owned),
        };
        let path = self.path(key);
        let tmp = path.with_extension("tmp");
        let kept = serde_json::to_vec(&count)
            .map_err(|e| e.to_string())
            .and_then(|text| fs::write(&tmp, text).map_err(|e| e.to_string()))
            .and_then(|()| fs::rename(&tmp, &path).map_err(|e| e.to_string()));
        if let Err(e) = kept {
            // Uncounted, the head would be asked again for ever: said
            // where the machine's failures are looked for.
            eprintln!(
                "burrow-proof: {}: a run with no verdict isn't counted: {e}",
                path.display()
            );
        }
        self.prune();
    }

    /// `key`'s build gave a verdict: its count is gone.
    pub fn clear(&self, key: &str) {
        let _one = self.lock();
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
        assert!(strikes.admit("k", "abc").is_err());
        strikes.clear("k");
        assert_eq!(strikes.count("k"), Count::default());
    }

    #[test]
    fn runs_let_in_side_by_side_hold_their_places() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();
        strikes.add("k", None);
        // One run with no verdict, and two let in: none more, until one ends.
        let a = strikes.admit("k", "abc").unwrap();
        let b = strikes.admit("k", "abc").unwrap();
        let why = strikes.admit("k", "abc").err().unwrap();
        assert!(
            why.contains("1 runs on abc gave no verdict and 2 more are running"),
            "{why}"
        );
        drop(a);
        // The one that ended without being counted (a verdict, or the
        // request gone) gives its place back.
        let c = strikes.admit("k", "abc").unwrap();
        strikes.add("k", None);
        drop(b);
        drop(c);
        // Two counted now, one place left.
        let _d = strikes.admit("k", "abc").unwrap();
        assert!(strikes.admit("k", "abc").is_err());
        // Another key is another count.
        assert!(strikes.admit("j", "abc").is_ok());
    }
}
