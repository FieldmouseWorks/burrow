//! The base's check derivations, kept from one negative run to the next.
//! Every pull request on one commit of the default branch has that commit
//! for its base, and the base's checks' derivations are the same for each:
//! the negative evaluates them first, and in a flake of NixOS tests they're
//! most of what it evaluates. So a run that has every one of them, from the
//! machine's own store, keeps them, and the next run on that base takes
//! them rather than evaluating them again ([`whole::evaluations`]).
//!
//! An entry is for one base and how it was evaluated, all of it its key:
//! - the base's commit, not only its tree: a flake's `self.rev`,
//!   `self.lastModified` and `self.revCount` are the commit's, so two
//!   commits of one tree can give two derivations;
//! - its tree, the system, and nix's version (`nix --version`), whose
//!   evaluator gave them;
//! - every one of the base's checks, sorted, so no other set of checks can
//!   take an entry for some.
//!
//! Only what every one of the base's checks gave in the machine's store is
//! kept: nothing of an evaluation that failed, was stopped, ran short of
//! memory or gave some checks and not others, and never the second try in
//! a store apart (`failed_there`). An entry is taken only when it's that,
//! each derivation is a `.drv` under `/nix/store/`, and the store still
//! holds each one, since the negative roots and builds them; anything else
//! is evaluated as before, with nothing said.
//!
//! Entries are kept in `BURROW_NEGATIVE_BASE_CACHE_DIR`, or else in
//! `burrow-flake-check/negative-base` under `$XDG_CACHE_HOME` or
//! `~/.cache`, made for this user alone; set empty, none are. A directory
//! that can't be made, or that anyone but this user may write, keeps none
//! (an entry decides what the negative compares). At most [`KEPT`] are
//! kept, the least recently taken going first.
//!
//! Where it helps, and whom it trusts: the negative runs only in an Actions
//! job, so a hosted runner's fresh home, or an ephemeral runner's, never
//! has an entry to take; a self-hosted runner that keeps its home does.
//! There every job the runner takes runs as the same user and can write
//! that home, as it can the user's git and nix config, so an entry is as
//! trusted as the runner's jobs are: on a runner that takes jobs whose
//! steps aren't trusted, set `BURROW_NEGATIVE_BASE_CACHE_DIR` empty.
use super::*;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// The entries' format: a change to it is a new version, and no entry of
/// another is taken.
const SCHEMA: &str = "v1";
/// How many entries are kept at most: a few kilobytes each.
pub(super) const KEPT: usize = 32;

/// What an entry is for.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Key {
    schema: String,
    commit: String,
    tree: String,
    system: String,
    nix: String,
    checks: Vec<String>,
}

impl Key {
    /// The entry's file: its key's digest, so no key's text names a path.
    pub(super) fn file(&self) -> String {
        use sha2::{Digest, Sha256};
        let text = serde_json::to_vec(self).expect("a key is JSON");
        let hex: String = Sha256::digest(&text)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("{hex}.json")
    }
    pub(super) fn new(commit: &str, tree: &str, system: &str, nix: &str, checks: &[String]) -> Key {
        let mut checks = checks.to_vec();
        checks.sort();
        checks.dedup();
        Key {
            schema: SCHEMA.to_owned(),
            commit: commit.to_owned(),
            tree: tree.to_owned(),
            system: system.to_owned(),
            nix: nix.to_owned(),
            checks,
        }
    }
}

/// Where entries are kept, from `BURROW_NEGATIVE_BASE_CACHE_DIR`
/// (`explicit`), `XDG_CACHE_HOME` and `HOME`: none if the first is empty,
/// or any that would be is relative.
pub(super) fn dir_from(
    explicit: Option<&OsStr>,
    xdg_cache: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let absolute = |d: &&OsStr| Path::new(d).is_absolute();
    if let Some(dir) = explicit {
        return absolute(&dir).then(|| PathBuf::from(dir));
    }
    let cache = xdg_cache
        .filter(absolute)
        .map(PathBuf::from)
        .or_else(|| home.filter(absolute).map(|h| Path::new(h).join(".cache")))?;
    Some(cache.join("burrow-flake-check/negative-base"))
}

/// An entry as it's kept.
#[derive(serde::Deserialize)]
struct Entry {
    key: Key,
    drvs: BTreeMap<String, String>,
}

/// Whether `drvs` are a derivation for each of `key`'s checks, and no more.
fn whole_for(key: &Key, drvs: &BTreeMap<String, String>) -> bool {
    !key.checks.is_empty() && drvs.keys().eq(key.checks.iter()) && drvs.values().all(|d| is_drv(d))
}

/// Whether a file's name is one an entry, or an entry being written, has:
/// nothing else in the directory is ever dropped.
fn kept_file(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let digest = |d: &str| {
        d.len() == 64
            && d.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    if let Some(d) = name.strip_suffix(".json") {
        return digest(d);
    }
    let writing = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(".tmp"))
        .and_then(|n| n.split_once(".json."));
    writing.is_some_and(|(d, n)| {
        digest(d)
            && n.split_once('.').is_some_and(|(a, b)| {
                [a, b]
                    .iter()
                    .all(|x| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit()))
            })
    })
}

/// A directory of entries, this user's alone.
pub(super) struct Kept {
    dir: PathBuf,
}

impl Kept {
    /// `dir`, made for this user (`euid`) alone if it isn't there: none if
    /// it can't be, or isn't a directory only `euid` may write.
    pub(super) fn open(dir: PathBuf, euid: u32) -> Option<Kept> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .ok()?;
        let meta = fs::symlink_metadata(&dir).ok()?;
        (meta.is_dir() && meta.uid() == euid && meta.mode() & 0o022 == 0).then_some(Kept { dir })
    }

    /// The derivation of each of `key`'s checks, if an entry for it is kept
    /// and is whole.
    pub(super) fn get(&self, key: &Key) -> Option<BTreeMap<String, String>> {
        let path = self.dir.join(key.file());
        if !fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let entry: Entry = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
        if entry.key != *key || !whole_for(key, &entry.drvs) {
            return None;
        }
        // Taken now, so the last to go.
        let _ = fs::File::open(&path).and_then(|f| f.set_modified(SystemTime::now()));
        Some(entry.drvs)
    }

    /// Keeps `drvs` for `key`, if they're a derivation for each of its
    /// checks, then drops the least recently taken beyond [`KEPT`].
    pub(super) fn put(&self, key: &Key, drvs: &BTreeMap<String, String>) {
        static WRITES: AtomicU64 = AtomicU64::new(0);
        if !whole_for(key, drvs) {
            return;
        }
        let file = key.file();
        let n = WRITES.fetch_add(1, Ordering::Relaxed);
        let writing = self
            .dir
            .join(format!(".{file}.{}.{n}.tmp", std::process::id()));
        let entry = serde_json::json!({ "key": key, "drvs": drvs });
        let written = (|| -> io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&writing)?;
            f.write_all(entry.to_string().as_bytes())?;
            f.sync_all()?;
            fs::rename(&writing, self.dir.join(&file))
        })();
        if written.is_err() {
            let _ = fs::remove_file(&writing);
            return;
        }
        self.prune();
    }

    /// Drops the least recently taken entries beyond [`KEPT`].
    fn prune(&self) {
        let Ok(dir) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut entries: Vec<(SystemTime, PathBuf)> = dir
            .flatten()
            .filter(|e| kept_file(&e.file_name()))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                meta.is_file().then_some((meta.modified().ok()?, e.path()))
            })
            .collect();
        entries.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        for (_, path) in entries.into_iter().skip(KEPT) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Whether `drv` is a derivation's path in `/nix/store`.
fn is_drv(drv: &str) -> bool {
    const HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";
    let Some(name) = drv
        .strip_prefix("/nix/store/")
        .and_then(|n| n.strip_suffix(".drv"))
    else {
        return false;
    };
    let Some((hash, rest)) = name.split_at_checked(32) else {
        return false;
    };
    hash.chars().all(|c| HASH.contains(c))
        && rest.strip_prefix('-').is_some_and(|n| {
            !n.is_empty()
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-._?=".contains(c))
        })
}

/// Each of the base's `checks`' derivations, from the base's evaluations
/// (`base`, one for each of `names`): none unless every one of `checks`
/// evaluated to a derivation. One of `names` the base hasn't got is the
/// negative tree's own, and isn't the base's to keep.
fn complete(
    checks: &[String],
    names: &[String],
    base: &[Result<Output>],
) -> Option<BTreeMap<String, String>> {
    if checks.is_empty() || base.len() != names.len() {
        return None;
    }
    checks
        .iter()
        .map(|c| {
            let i = names.iter().position(|n| n == c)?;
            let drv = value(base[i].as_ref().ok()?);
            is_drv(&drv).then(|| (c.clone(), drv))
        })
        .collect()
}

/// The base's evaluations, then the negative tree's, as `evaluate` gives
/// them from the base's derivations where `kept` has them (`None` where
/// it hasn't, each of `names` in order); those of a base evaluated here
/// are kept for the next run, when they're whole.
fn through(
    kept: Option<(&Kept, &Key)>,
    names: &[String],
    held: impl Fn(&BTreeMap<String, String>) -> bool,
    evaluate: impl FnOnce(Option<Vec<Option<String>>>) -> Result<Vec<Result<Output>>>,
) -> Result<Vec<Result<Output>>> {
    let taken = kept
        .and_then(|(k, key)| k.get(key))
        .filter(|drvs| held(drvs));
    if let Some(drvs) = &taken {
        println!(
            "the base's {} checks' derivations are kept from an earlier run: they aren't evaluated again",
            drvs.len()
        );
    }
    let base = taken
        .as_ref()
        .map(|drvs| names.iter().map(|n| drvs.get(n).cloned()).collect());
    let evals = evaluate(base)?;
    if taken.is_none()
        && let Some((k, key)) = kept
        && let Some(drvs) = complete(
            &key.checks,
            names,
            evals.get(..names.len()).unwrap_or_default(),
        )
    {
        k.put(key, &drvs);
    }
    Ok(evals)
}

/// Every check's evaluation on the base, then on the negative tree, as
/// [`whole::evaluations`] gives them; the base's taken from an entry kept
/// for `fork` when there's one, and kept for the next run when not.
pub(super) fn evaluations(
    n: &Negative,
    fork: &str,
    base_checks: &[String],
    names: &[String],
    side: &memory::Side,
) -> Result<Vec<Result<Output>>> {
    let kept = kept_for(fork, &n.system, base_checks);
    through(
        kept.as_ref().map(|(k, key)| (k, key)),
        names,
        in_store,
        |base| whole::evaluations(n, names, side, base),
    )
}

/// The entries' directory and this base's key: none if nothing's kept, or
/// what the key needs can't be read.
fn kept_for(fork: &str, system: &str, checks: &[String]) -> Option<(Kept, Key)> {
    let dir = dir_from(
        env::var_os("BURROW_NEGATIVE_BASE_CACHE_DIR").as_deref(),
        env::var_os("XDG_CACHE_HOME").as_deref(),
        env::var_os("HOME").as_deref(),
    )?;
    let kept = Kept::open(dir, euid()?)?;
    let tree = string(git(&["rev-parse", "--verify", &format!("{fork}^{{tree}}")])).ok()?;
    let nix = string(cmd("nix", &["--version"])).ok()?;
    Some((kept, Key::new(fork, &tree, system, &nix, checks)))
}

/// Whether the store holds every one of `drvs`.
fn in_store(drvs: &BTreeMap<String, String>) -> bool {
    let mut c = cmd("nix-store", &["--check-validity", "--print-invalid"]);
    c.args(drvs.values());
    output(c).is_ok_and(|o| o.status.success() && o.stdout.is_empty())
}

/// This process's effective user, from `/proc/self/status`.
fn euid() -> Option<u32> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

#[cfg(test)]
#[path = "base_drvs_tests.rs"]
mod tests;
