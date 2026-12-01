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
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The runs with no verdict a head's build is given.
pub const LIMIT: u32 = 3;

/// How long a head's count is kept after its last run.
const KEEP: Duration = Duration::from_secs(30 * 24 * 3600);

/// One head's count, and what its last run said.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub runs: u32,
    pub last: Option<String>,
    /// Run ids already counted in `runs`, so crash recovery or repeated
    /// reconciliation of the same run folder never double-counts a strike.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<String>,
}

#[derive(Default)]
struct State {
    /// Each key's runs let in and not ended yet.
    running: HashMap<String, u32>,
    /// Keys whose latest strike update or clear could not be persisted; fail
    /// closed until every missed strike or clear is durably recorded, cleared,
    /// or reconciled.
    unrecorded: HashMap<String, String>,
    /// Run ids (or `""` for anonymous `add` calls) whose strike updates could
    /// not be durably persisted, so sibling strike writes never clear
    /// fail-closed state while missed runs remain uncounted.
    strike_pending: HashMap<String, HashSet<String>>,
    /// Keys with published runs whose clear/cleanup did not finish durably:
    /// block new admissions and defer concurrent strike writes (retaining
    /// their run folders) so startup reconciliation replays runs in order.
    clear_pending: HashMap<String, HashSet<String>>,
    /// Monotonic event clock in nanoseconds since `UNIX_EPOCH` for ordering
    /// reconciliation of retained run folders.
    last_event_ns: u128,
}

impl State {
    fn next_event_ns(&mut self) -> u128 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let next = now.max(self.last_event_ns.saturating_add(1));
        self.last_event_ns = next;
        next
    }

    fn mark_strike_failed(&mut self, key: &str, run_id: Option<&str>, err: String) {
        self.unrecorded.insert(key.into(), err);
        self.strike_pending
            .entry(key.into())
            .or_default()
            .insert(run_id.unwrap_or("").into());
    }

    fn resolve_recorded_strikes(&mut self, key: &str, persisted_ids: &[String]) {
        if let Some(pending) = self.strike_pending.get_mut(key) {
            pending.retain(|missed| {
                missed.is_empty() || !persisted_ids.iter().any(|seen| seen == missed)
            });
            if pending.is_empty() {
                self.strike_pending.remove(key);
            }
        }
        if !self.strike_pending.contains_key(key) && !self.clear_pending.contains_key(key) {
            self.unrecorded.remove(key);
        }
    }
}

/// Every head's count: a file a head, in the producer's state. Its
/// changes are one at a time, and so is letting a run in, counted with
/// the runs of its head still going: the producer serves requests side by
/// side.
pub struct Strikes {
    dir: PathBuf,
    state: Mutex<State>,
}

/// A run of a head's build, let in: its place in the count is held until
/// it's dropped, so runs side by side can't pass [`LIMIT`] between them.
pub struct Admitted<'a> {
    strikes: &'a Strikes,
    key: String,
}

impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        let mut state = self.strikes.lock();
        if let Some(n) = state.running.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                state.running.remove(&self.key);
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
            state: Mutex::new(State::default()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Allocates a monotonic event timestamp under the strike lock, runs
    /// `before` to persist it, and then runs `f` before releasing the lock so
    /// durable commit and strike timestamps share one serialized order.
    pub fn with_lock_and_stamp<T>(
        &self,
        before: impl FnOnce(u128) -> Result<(), String>,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let mut state = self.lock();
        let stamp = state.next_event_ns();
        before(stamp)?;
        f()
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

    /// Reads `key`'s saved strike count, distinguishing missing from unreadable
    /// or corrupt state so admissions fail closed when disk state cannot read.
    fn read_count(&self, key: &str) -> Result<Count, String> {
        let path = self.path(key);
        if stale(&path) {
            let _ = fs::remove_file(&path);
            return Ok(Count::default());
        }
        match fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Count::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// `key`'s count: none, for one never counted or that doesn't read.
    /// A count no run has touched in [`KEEP`] is gone, as it's read.
    pub fn count(&self, key: &str) -> Count {
        self.read_count(key).unwrap_or_default()
    }

    /// A run of `key`'s build let in, or why not: it has had its [`LIMIT`]
    /// of runs with no verdict, those still going counted as such, or its
    /// saved strike state failed to persist or read.
    pub fn admit(&self, key: &str, head: &str) -> Result<Admitted<'_>, String> {
        let mut state = self.lock();
        let short_head = head.get(..12).unwrap_or(head);
        if let Some(why) = state.unrecorded.get(key) {
            return Err(format!(
                "strike count on {short_head} wasn't saved ({why}), so it isn't run again until the machine is looked at"
            ));
        }
        let count = self.read_count(key).map_err(|why| {
            format!(
                "strike count on {short_head} doesn't read ({why}), so it isn't run again until the machine is looked at"
            )
        })?;
        let going = state.running.get(key).copied().unwrap_or(0);
        if count.runs.saturating_add(going) >= LIMIT {
            let mut why = format!("{} runs on {short_head} gave no verdict", count.runs);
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
        *state.running.entry(key.into()).or_default() += 1;
        Ok(Admitted {
            strikes: self,
            key: key.into(),
        })
    }

    /// One more run of `key` with no verdict, which `said` what it said.
    /// Returns an error if reading or persisting the strike file failed (the
    /// key remains fail-closed via `unrecorded` in-process, while callers retain
    /// run evidence on disk so `reconcile` can recount after a restart).
    pub fn add(&self, key: &str, said: Option<&str>) -> Result<(), String> {
        self.record(key, None, said, |_| {})
    }

    /// Idempotently records one run `run_id` of `key` with no verdict. If
    /// `run_id` was already persisted in `Count.ids`, succeeds without
    /// incrementing `runs` or overwriting `last`.
    pub fn record_run(&self, key: &str, run_id: &str, said: Option<&str>) -> Result<(), String> {
        self.record_run_or(key, run_id, said, |_| {})
    }

    /// Like [`Self::record_run`], invoking `on_defer` under the strike lock
    /// with a monotonic event timestamp whenever persistence is deferred or fails.
    pub fn record_run_or(
        &self,
        key: &str,
        run_id: &str,
        said: Option<&str>,
        on_defer: impl FnOnce(u128),
    ) -> Result<(), String> {
        self.record(key, (!run_id.is_empty()).then_some(run_id), said, on_defer)
    }

    fn record(
        &self,
        key: &str,
        run_id: Option<&str>,
        said: Option<&str>,
        on_defer: impl FnOnce(u128),
    ) -> Result<(), String> {
        let mut state = self.lock();
        if state.clear_pending.contains_key(key) {
            let why = state
                .unrecorded
                .get(key)
                .cloned()
                .unwrap_or_else(|| "a previous verdict clear did not complete".into());
            state
                .strike_pending
                .entry(key.into())
                .or_default()
                .insert(run_id.unwrap_or("").into());
            let stamp = state.next_event_ns();
            on_defer(stamp);
            eprintln!(
                "burrow-proof: {}: deferring strike update while a prior clear is pending: {why}",
                self.path(key).display()
            );
            return Err(why);
        }
        let prev = match self.read_count(key) {
            Ok(prev) => prev,
            Err(e) => {
                let stamp = state.next_event_ns();
                on_defer(stamp);
                eprintln!(
                    "burrow-proof: {}: a run with no verdict isn't counted: {e}",
                    self.path(key).display()
                );
                state.mark_strike_failed(key, run_id, e.clone());
                self.prune();
                return Err(e);
            }
        };
        if let Some(id) = run_id
            && prev.ids.iter().any(|seen| seen == id)
        {
            if state.strike_pending.contains_key(key) {
                if let Err(e) = sync_dir(&self.dir) {
                    let err = format!("{}: {e}", self.dir.display());
                    let stamp = state.next_event_ns();
                    on_defer(stamp);
                    eprintln!(
                        "burrow-proof: {}: failed to sync strike count: {e}",
                        self.dir.display()
                    );
                    state.mark_strike_failed(key, run_id, err.clone());
                    self.prune();
                    return Err(err);
                }
                state.resolve_recorded_strikes(key, &prev.ids);
            }
            self.prune();
            return Ok(());
        }
        let mut ids = prev.ids;
        if let Some(id) = run_id {
            ids.push(id.to_owned());
        }
        let count = Count {
            runs: prev.runs.saturating_add(1),
            last: said.map(str::to_owned),
            ids,
        };
        let path = self.path(key);
        let kept = serde_json::to_vec(&count)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                burrow_process::durable::write_private(&path, &text).map_err(|e| e.to_string())
            });
        let res = match kept {
            Ok(()) => {
                state.resolve_recorded_strikes(key, &count.ids);
                Ok(())
            }
            Err(e) => {
                // Uncounted, the head would be asked again for ever: said
                // where the machine's failures are looked for, and keep `key`
                // blocked from new admissions until every missed run is included
                // or cleared.
                let stamp = state.next_event_ns();
                on_defer(stamp);
                eprintln!(
                    "burrow-proof: {}: a run with no verdict isn't counted: {e}",
                    path.display()
                );
                state.mark_strike_failed(key, run_id, e.clone());
                Err(e)
            }
        };
        self.prune();
        res
    }

    /// `key`'s build gave a verdict: its count is gone.
    pub fn clear(&self, key: &str) -> Result<(), String> {
        self.clear_with(key, "", sync_dir, || Ok(()), |_| {})
    }

    /// Clears `key`'s strike count and runs `after_sync` (typically removing the
    /// published `runs/<run_id>` folder durably) while holding the strike lock.
    /// Any failure marks `key` fail-closed for `run_id` so neither new
    /// admissions nor concurrent strike writes can get ahead of the retained
    /// published run folder.
    pub fn clear_and(
        &self,
        key: &str,
        run_id: &str,
        after_sync: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.clear_and_or(key, run_id, after_sync, |_| {})
    }

    /// Like [`Self::clear_and`], invoking `on_clear` under the strike lock with
    /// a monotonic event timestamp before clearing or removing `run_id`.
    pub fn clear_and_or(
        &self,
        key: &str,
        run_id: &str,
        after_sync: impl FnOnce() -> Result<(), String>,
        on_clear: impl FnOnce(u128),
    ) -> Result<(), String> {
        self.clear_with(key, run_id, sync_dir, after_sync, on_clear)
    }

    fn clear_with(
        &self,
        key: &str,
        run_id: &str,
        sync: impl FnOnce(&Path) -> io::Result<()>,
        after_sync: impl FnOnce() -> Result<(), String>,
        on_clear: impl FnOnce(u128),
    ) -> Result<(), String> {
        let mut state = self.lock();
        let stamp = state.next_event_ns();
        on_clear(stamp);
        let path = self.path(key);
        let mark_failed = |state: &mut State, err: String| -> Result<(), String> {
            state.unrecorded.insert(key.into(), err.clone());
            state
                .clear_pending
                .entry(key.into())
                .or_default()
                .insert(run_id.into());
            Err(err)
        };
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!(
                    "burrow-proof: {}: failed to clear strike count: {e}",
                    path.display()
                );
                return mark_failed(&mut state, format!("{}: {e}", path.display()));
            }
        }
        if let Err(e) = sync(&self.dir) {
            eprintln!(
                "burrow-proof: {}: failed to sync cleared strike count: {e}",
                self.dir.display()
            );
            return mark_failed(&mut state, format!("{}: {e}", self.dir.display()));
        }
        if let Err(e) = after_sync() {
            eprintln!(
                "burrow-proof: {}: failed to clean up published run after clear: {e}",
                path.display()
            );
            return mark_failed(&mut state, e);
        }
        if let Some(pending) = state.clear_pending.get_mut(key) {
            pending.remove(run_id);
            if pending.is_empty() {
                state.clear_pending.remove(key);
            }
        }
        if !state.clear_pending.contains_key(key) {
            state.strike_pending.remove(key);
            state.unrecorded.remove(key);
        }
        Ok(())
    }

    /// Counts no run has touched in [`KEEP`], gone.
    fn prune(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(burrow_process::durable::STAGING_PREFIX))
            {
                continue;
            }
            if stale(&path) {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// Whether the count at `path` is one no run has touched in [`KEEP`].
fn stale(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| {
            SystemTime::now()
                .duration_since(t)
                .is_ok_and(|age| age > KEEP)
        })
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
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
                        strikes.add("k", Some("said")).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(strikes.count("k").runs, 16 * 8);
        assert!(strikes.admit("k", "abc").is_err());
        strikes.clear("k").unwrap();
        assert_eq!(strikes.count("k"), Count::default());
    }

    #[test]
    fn a_count_untouched_for_its_keep_is_gone_as_its_read() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();
        for _ in 0..LIMIT {
            strikes.add("k", None).unwrap();
        }
        assert!(strikes.admit("k", "abc").is_err());
        let old = SystemTime::now() - KEEP - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(dir.path().join("k"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        // Asked again after its keep, with nothing else counted since.
        assert!(strikes.admit("k", "abc").is_ok());
        assert!(!dir.path().join("k").exists());
    }

    #[test]
    fn runs_let_in_side_by_side_hold_their_places() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();
        strikes.add("k", None).unwrap();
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
        strikes.add("k", None).unwrap();
        drop(b);
        drop(c);
        // Two counted now, one place left.
        let _d = strikes.admit("k", "abc").unwrap();
        assert!(strikes.admit("k", "abc").is_err());
        // Another key is another count.
        assert!(strikes.admit("j", "abc").is_ok());
    }

    #[test]
    fn failed_strike_write_fails_closed_until_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let broke = dir.path().join("broke");
        let strikes = Strikes::open(&broke).unwrap();
        fs::remove_dir_all(&broke).unwrap();

        assert!(strikes.add("k", Some("oom")).is_err());
        let why = strikes.admit("k", "abcdef123456").err().unwrap();
        assert!(why.contains("wasn't saved"), "{why}");
        assert!(strikes.admit("other", "abcdef123456").is_ok());

        fs::create_dir_all(&broke).unwrap();
        strikes.clear("k").unwrap();
        assert!(strikes.admit("k", "abcdef123456").is_ok());
    }

    #[test]
    fn corrupt_strike_file_fails_closed_and_durable_write_leaves_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();
        strikes.add("ok", Some("said")).unwrap();
        let meta = fs::metadata(dir.path().join("ok")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["ok"]);

        fs::write(dir.path().join("bad"), b"{corrupt").unwrap();
        let why = strikes.admit("bad", "abcdef123456").err().unwrap();
        assert!(why.contains("doesn't read"), "{why}");
        assert!(strikes.add("bad", Some("again")).is_err());
        assert_eq!(fs::read(dir.path().join("bad")).unwrap(), b"{corrupt");
        let why = strikes.admit("bad", "abcdef123456").err().unwrap();
        assert!(why.contains("wasn't saved"), "{why}");
    }

    #[test]
    fn recording_the_same_run_id_twice_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();

        strikes.record_run("k", "run-1", Some("first")).unwrap();
        strikes.record_run("k", "run-1", Some("duplicate")).unwrap();
        assert_eq!(
            strikes.count("k"),
            Count {
                runs: 1,
                last: Some("first".into()),
                ids: vec!["run-1".into()],
            }
        );

        strikes.record_run("k", "run-2", Some("second")).unwrap();
        assert_eq!(
            strikes.count("k"),
            Count {
                runs: 2,
                last: Some("second".into()),
                ids: vec!["run-1".into(), "run-2".into()],
            }
        );

        // Legacy strike files without `ids` deserialize cleanly and still
        // deduplicate subsequent recorded run ids.
        fs::write(dir.path().join("legacy"), br#"{"runs":1,"last":"old"}"#).unwrap();
        strikes.record_run("legacy", "run-3", Some("new")).unwrap();
        strikes
            .record_run("legacy", "run-3", Some("duplicate"))
            .unwrap();
        assert_eq!(
            strikes.count("legacy"),
            Count {
                runs: 2,
                last: Some("new".into()),
                ids: vec!["run-3".into()],
            }
        );
    }

    #[test]
    fn clear_propagates_directory_open_and_sync_failures() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();
        strikes.add("k", Some("oom")).unwrap();

        // Directory is searchable and writable for unlink, but unreadable for File::open/sync_all.
        burrow_test::permissions(dir.path(), 0o300);
        let first = strikes.clear("k");
        let gone = !dir.path().join("k").exists();
        let retry_while_unreadable = strikes.clear("k");
        burrow_test::permissions(dir.path(), 0o700);

        assert!(first.is_err());
        assert!(gone);
        assert!(retry_while_unreadable.is_err());
        strikes.clear("k").unwrap();

        // Sync failures also preserve `unrecorded` fail-closed state until a synced clear succeeds.
        let broke = dir.path().join("broke");
        let unrecorded = Strikes::open(&broke).unwrap();
        fs::remove_dir_all(&broke).unwrap();
        assert!(unrecorded.add("m", Some("oom")).is_err());
        assert!(unrecorded.clear("m").is_err());

        fs::create_dir_all(&broke).unwrap();
        let err = unrecorded
            .clear_with(
                "m",
                "",
                |_| Err(io::Error::other("sync failed")),
                || Ok(()),
                |_| {},
            )
            .unwrap_err();
        assert!(err.contains("sync failed"), "{err}");
        let why = unrecorded.admit("m", "abcdef123456").err().unwrap();
        assert!(why.contains("wasn't saved"), "{why}");

        unrecorded.clear("m").unwrap();
        assert!(unrecorded.admit("m", "abcdef123456").is_ok());
    }

    #[test]
    fn failed_clear_blocks_admissions_and_concurrent_strike_writes_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();
        strikes.add("k", Some("oom")).unwrap();

        let mut clear_stamp = None;
        let mut strike_stamp = None;
        burrow_test::permissions(dir.path(), 0o300);
        let first = strikes.clear_and_or("k", "run-1", || Ok(()), |s| clear_stamp = Some(s));
        let admit_blocked = strikes.admit("k", "abcdef123456");
        let record_blocked =
            strikes.record_run_or("k", "run-2", Some("later oom"), |s| strike_stamp = Some(s));
        burrow_test::permissions(dir.path(), 0o700);

        assert!(first.is_err());
        assert!(clear_stamp.unwrap() < strike_stamp.unwrap());
        assert!(admit_blocked.err().unwrap().contains("wasn't saved"));
        assert!(record_blocked.is_err());
        assert!(!dir.path().join("k").exists());

        let mut next_clear = None;
        strikes
            .clear_and_or("k", "run-2", || Ok(()), |s| next_clear = Some(s))
            .unwrap();
        assert!(next_clear.unwrap() > strike_stamp.unwrap());
        assert!(strikes.admit("k", "abcdef123456").is_err());
        assert!(strikes.record_run("k", "run-3", Some("x")).is_err());

        strikes.clear_and("k", "run-1", || Ok(())).unwrap();
        assert!(strikes.admit("k", "abcdef123456").is_ok());

        let cleanup_err = strikes
            .clear_and("k", "run-4", || Err("remove failed".into()))
            .unwrap_err();
        assert!(cleanup_err.contains("remove failed"), "{cleanup_err}");
        assert!(strikes.admit("k", "abcdef123456").is_err());
        assert!(strikes.record_run("k", "run-5", Some("y")).is_err());
        strikes.clear_and("k", "run-4", || Ok(())).unwrap();
        assert!(strikes.admit("k", "abcdef123456").is_ok());
    }

    #[test]
    fn with_lock_and_stamp_serializes_concurrent_strike_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Arc::new(Strikes::open(dir.path()).unwrap());

        // Error in `before` aborts before invoking `f`.
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_f = ran.clone();
        let err = strikes
            .with_lock_and_stamp(
                |_| Err("stamp io err".into()),
                move || {
                    ran_f.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(err, "stamp io err");
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));

        // While `with_lock_and_stamp` holds the strike lock across `f`,
        // a concurrent `record_run_or` blocks and gets a strictly later stamp.
        burrow_test::permissions(dir.path(), 0o300);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let s1 = strikes.clone();
        let t1 = std::thread::spawn(move || {
            let mut commit_stamp = None;
            s1.with_lock_and_stamp(
                |s| {
                    commit_stamp = Some(s);
                    Ok(())
                },
                || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                },
            )
            .unwrap();
            commit_stamp.unwrap()
        });
        entered_rx.recv().unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let s2 = strikes.clone();
        let t2 = std::thread::spawn(move || {
            let mut strike_stamp = None;
            let res = s2.record_run_or("k", "run-2", Some("oom"), |s| strike_stamp = Some(s));
            done_tx.send((res.is_err(), strike_stamp.unwrap())).unwrap();
        });

        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).unwrap();
        let commit_stamp = t1.join().unwrap();
        t2.join().unwrap();
        burrow_test::permissions(dir.path(), 0o700);

        let (errored, strike_stamp) = done_rx.recv().unwrap();
        assert!(errored);
        assert!(commit_stamp < strike_stamp);
    }

    #[test]
    fn sibling_strike_write_does_not_clear_fail_closed_state_for_missed_run() {
        let dir = tempfile::tempdir().unwrap();
        let strikes = Strikes::open(dir.path()).unwrap();

        // 1. Admit LIMIT concurrent runs; one strike fails to persist while
        // the others succeed and record only their own run ids.
        let a1 = strikes.admit("k", "abcdef123456").unwrap();
        let a2 = strikes.admit("k", "abcdef123456").unwrap();
        let a3 = strikes.admit("k", "abcdef123456").unwrap();

        burrow_test::permissions(dir.path(), 0o500);
        assert!(strikes.record_run("k", "run-1", Some("oom")).is_err());
        burrow_test::permissions(dir.path(), 0o700);
        drop(a1);

        strikes.record_run("k", "run-2", Some("oom")).unwrap();
        drop(a2);
        strikes.record_run("k", "run-3", Some("oom")).unwrap();
        drop(a3);

        assert_eq!(strikes.count("k").runs, 2);
        assert!(
            strikes
                .admit("k", "abcdef123456")
                .err()
                .unwrap()
                .contains("wasn't saved")
        );

        // Idempotent duplicate of an already-recorded sibling still keeps `k` blocked.
        strikes.record_run("k", "run-2", Some("dup")).unwrap();
        assert!(
            strikes
                .admit("k", "abcdef123456")
                .err()
                .unwrap()
                .contains("wasn't saved")
        );

        // Recording the missed run clears `unrecorded` and restores normal LIMIT check.
        strikes.record_run("k", "run-1", Some("oom")).unwrap();
        assert_eq!(strikes.count("k").runs, 3);
        assert!(
            strikes
                .admit("k", "abcdef123456")
                .err()
                .unwrap()
                .contains("3 runs on abcdef123456 gave no verdict")
        );

        // 2. Anonymous `add()` failure cannot be cleared by a sibling `add()`, only by `clear()`.
        burrow_test::permissions(dir.path(), 0o500);
        assert!(strikes.add("anon", Some("oom")).is_err());
        burrow_test::permissions(dir.path(), 0o700);
        strikes.add("anon", Some("later")).unwrap();
        assert!(
            strikes
                .admit("anon", "abcdef123456")
                .err()
                .unwrap()
                .contains("wasn't saved")
        );
        strikes.clear("anon").unwrap();
        assert!(strikes.admit("anon", "abcdef123456").is_ok());

        // 3. `0o300` sync failure after persisting `r1` recovers once `r2` durably writes & syncs.
        burrow_test::permissions(dir.path(), 0o300);
        assert!(strikes.record_run("sync-key", "r1", Some("oom")).is_err());
        burrow_test::permissions(dir.path(), 0o700);
        strikes.record_run("sync-key", "r2", Some("oom")).unwrap();
        assert_eq!(strikes.count("sync-key").runs, 2);
        assert!(strikes.admit("sync-key", "abcdef123456").is_ok());
    }
}
