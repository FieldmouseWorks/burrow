//! What the watchdog keeps between passes, in its state directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::hold::Hold;
use crate::rule::Kind;
use crate::watch::Item;

/// state.json: the stalls it's taking a step at a time, the sources with no
/// watch file to read (since when), the stalls that have cleared whose
/// owner's notice is still to close, those that cleared while a job held
/// them on a condition whose deadline is still to come (`resting`: one back
/// before then is the same stall, its hold and job kept), and its own jobs
/// to withdraw once no
/// stall needs them, kept until proj has settled each (None in a state from
/// before it kept them). And `limit`, until when a usage limit held its jobs
/// in a state #428's watchdog wrote: handed to proj's own hold (`proj usage
/// hold`) on the next pass, and kept only until proj has taken it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct State {
    pub stalls: BTreeMap<String, Stall>,
    pub missing: BTreeMap<String, f64>,
    pub closing: BTreeMap<String, Stall>,
    pub resting: BTreeMap<String, Stall>,
    pub withdraw: Option<BTreeSet<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    /// Active owner notices projected from sources, keyed by `SOURCE\tKEY`,
    /// for durable deduplication across passes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owner_notices: BTreeMap<String, crate::owner::Tracked>,
    /// Cleared owner notices whose `notify close` has not yet been confirmed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closing_owner_notices: BTreeMap<String, crate::owner::Tracked>,
}

/// One stall: the item as its source last had it, and how far it has gone.
/// A step's time is when it was taken.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Stall {
    /// When it was first seen stalled.
    pub first: f64,
    pub source: String,
    /// The item's key in its source; "" for the source itself.
    pub key: String,
    #[serde(flatten)]
    pub item: Item,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kicked: Option<f64>,
    /// Which of the one rule's three it is, as of the last pass, and why in
    /// words, and its wait in a word or two (None in a state from before).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
    /// When its source last wrote its file, as of the last pass.
    #[serde(default)]
    pub seen: f64,
    /// When a job couldn't start for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tried: Option<f64>,
    /// The job it was handed to, and when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed: Option<f64>,
    /// When it was first seen with its job over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<f64>,
    /// What its job found it legitimately waits on, until when, and why:
    /// no job launches while that holds ([`crate::hold`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<Hold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalated: Option<f64>,
    /// Its line on the stuck issue: why, what, and since when.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<[String; 3]>,
    /// When the owner's notice was last sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<f64>,
}

/// A file of the state directory: `T::default()` only when the directory
/// exists and the file itself is absent. A missing, unreadable, or non-dir
/// state directory, or a file that's there (including a dangling symlink) and
/// can't be read or parsed, is an error, never a fresh start: that would
/// forget every stall's progress, hold and job, and take each step again
/// from the bottom.
pub fn load<T: DeserializeOwned + Default>(dir: &Path, name: &str) -> Result<T, String> {
    let path = dir.join(name);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => match fs::symlink_metadata(&path) {
            Ok(_) => Err(format!("{}: {e}", path.display())),
            Err(meta_err) if meta_err.kind() == ErrorKind::NotFound => match fs::metadata(dir) {
                Ok(meta) if meta.is_dir() => Ok(T::default()),
                Ok(_) => Err(format!("{}: not a directory", dir.display())),
                Err(dir_err) => Err(format!("{}: {dir_err}", dir.display())),
            },
            Err(meta_err) => Err(format!("{}: {meta_err}", path.display())),
        },
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Write a file of the state directory whole and durably: a reader sees
/// the old one or the new one, and a crash after it returns keeps the new
/// one. Other users read these (`status` from any shell, burrow-events'
/// wake), so they're public.
pub fn save<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<(), String> {
    let path = dir.join(name);
    let text = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    burrow_process::durable::write_public(&path, text)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The state directory's own lock, held until it's dropped: a pass and a
/// job's hold each read the state and write it back, so one at a time.
pub fn lock(dir: &Path) -> Result<fs::File, String> {
    let path = dir.join("pass.lock");
    fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .and_then(|f| f.lock().map(|()| f))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// What the stuck issue carries: every stall escalated to it, the ones the
/// owner has heard of since too (the issue's job keeps at it).
pub fn published(stalls: &BTreeMap<String, Stall>) -> Vec<[String; 3]> {
    let mut out: Vec<_> = stalls.values().filter_map(|s| s.entry.clone()).collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::{State, load, lock, save};
    use std::fs;

    // A state the Python watchdog wrote reads the same: its stalls carry on
    // from where they'd got to.
    #[test]
    fn reads_what_python_wrote() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("state.json"),
            r#"{"stalls": {"autoland\tsam/r#7\t1799989200": {"first": 1800000000.0, "source": "autoland",
                "key": "sam/r#7", "since": 1799989200, "due": 1799999940.0, "what": "PR #7", "phase": "CI",
                "link": null, "kick": "autoland/sam/r", "kicked": 1800000000.0, "job": "job-1",
                "handed": 1800000300.0, "escalated": 1800007500.0, "entry": ["a", "b", "c"]}},
              "missing": {"proj": 1799990000}, "closing": {}}"#,
        )
        .unwrap();
        let st: State = load(dir.path(), "state.json").unwrap();
        let s = &st.stalls["autoland\tsam/r#7\t1799989200"];
        assert_eq!(
            (
                s.job.as_deref(),
                s.escalated,
                s.told,
                s.item.kick.as_deref()
            ),
            (
                Some("job-1"),
                Some(1800007500.0),
                None,
                Some("autoland/sam/r")
            )
        );
        assert_eq!(st.missing["proj"], 1799990000.0);
        save(dir.path(), "state.json", &st).unwrap();
        let again: State = load(dir.path(), "state.json").unwrap();
        assert_eq!(again.stalls, st.stalls);
    }

    // Only a missing file is a fresh start. Half a file (an old crash's) or
    // one that can't be read is an error, and the pass stops on it rather
    // than forget every stall and start each from the bottom again.
    #[test]
    fn load_fails_closed_on_a_state_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let fresh: State = load(dir.path(), "state.json").unwrap();
        assert!(fresh.stalls.is_empty());
        fs::write(dir.path().join("state.json"), "{half").unwrap();
        let e = load::<State>(dir.path(), "state.json").unwrap_err();
        assert!(e.contains("state.json"), "{e}");
        fs::remove_file(dir.path().join("state.json")).unwrap();
        fs::create_dir(dir.path().join("state.json")).unwrap();
        assert!(load::<State>(dir.path(), "state.json").is_err());
    }

    #[test]
    fn load_distinguishes_missing_state_dir_from_fresh_record() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("missing");
        let err = load::<State>(&missing, "state.json").unwrap_err();
        assert!(err.contains("missing"), "{err}");

        let not_dir = dir.path().join("not-dir");
        fs::write(&not_dir, "x").unwrap();
        let err = load::<State>(&not_dir, "state.json").unwrap_err();
        assert!(err.contains("not-dir"), "{err}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let dangling_dir = dir.path().join("dangling-dir");
            symlink(dir.path().join("nowhere"), &dangling_dir).unwrap();
            assert!(load::<State>(&dangling_dir, "state.json").is_err());

            let empty_dir = dir.path().join("empty-dir");
            fs::create_dir(&empty_dir).unwrap();
            symlink(
                dir.path().join("nowhere-file"),
                empty_dir.join("state.json"),
            )
            .unwrap();
            assert!(load::<State>(&empty_dir, "state.json").is_err());

            let real_dir = dir.path().join("real-dir");
            fs::create_dir(&real_dir).unwrap();
            let linked_dir = dir.path().join("linked-dir");
            symlink(&real_dir, &linked_dir).unwrap();
            let fresh: State = load(&linked_dir, "state.json").unwrap();
            assert!(fresh.stalls.is_empty());
        }
    }

    // A save lands whole and synced, under a staging name of its own: no
    // fixed `.tmp` is left behind or shared, and what's saved is readable by
    // the other users that read it.
    #[test]
    fn save_is_durable_and_public() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("wake.json.tmp"), "stale").unwrap();
        save(dir.path(), "wake.json", &serde_json::json!({"": 5.0})).unwrap();
        let back: serde_json::Value = load(dir.path(), "wake.json").unwrap();
        assert_eq!(back[""], 5.0);
        let mode = fs::metadata(dir.path().join("wake.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["wake.json", "wake.json.tmp"]);
    }

    // Two holders of the state's lock never overlap.
    #[test]
    fn the_lock_is_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path()).unwrap();
        let other = fs::File::open(dir.path().join("pass.lock")).unwrap();
        assert!(other.try_lock().is_err());
        drop(held);
        assert!(other.try_lock().is_ok());
    }
}
