//! What a pass does on the machine: the upstream's two trees compared, and
//! the bump made in a checkout of the follower, with cargo writing the lock.
//!
//! The clones it keeps between passes (`upstream/OWNER/NAME`, bare, and
//! `follower/OWNER/NAME`, a checkout) are reached through [`Work::held`]
//! alone:
//!
//! - **One lock a clone, across processes.** Every git in a clone runs under
//!   an `flock` on `locks/KIND/OWNER/NAME`, outside the clone (whose checkout
//!   `git clean` would take it with it) and never unlinked, so it holds across
//!   processes and a process that dies lets go of it. The wait for it gives
//!   up at [`Bounds::lock`].
//! - **Made whole or not at all.** A clone is made in `aside/KIND/OWNER/NAME`
//!   and renamed into place, so a killed `init` leaves nothing at its name.
//!   One git itself says isn't a repository is moved there and made again.
//!   Whatever is there is cleared each time the lock is taken.
//! - **A bounded git.** Every git (and the cargo that writes the lock file,
//!   with the git it fetches through) has no terminal to ask for a password
//!   on, gives a fetch up once its remote has sent nothing for
//!   [`Bounds::stall`], and is killed, process group and all, at its bound:
//!   [`Bounds::fetch`] for a fetch, [`Bounds::local`] for the rest. The
//!   maintenance git runs after a fetch (its own, or one cargo starts) runs
//!   in its foreground, inside that bound and the lock, never detached past
//!   them.
//! - **What a killed git left, cleared.** Under the lock no git runs in the
//!   clone, so the `.lock` files and half-written packs in its git dir are a
//!   killed one's: they're deleted before any git runs, so one killed
//!   checkout or fetch never stops every pass after it.

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::cargo_follow::changes;
use crate::cargo_follow::manifest::{self, Follow};

/// How much of what git or cargo prints is read.
const OUTPUT_MAX: usize = 64 * 1024 * 1024;

/// How long each of a pass's steps on a clone may take. Each is well inside
/// the pass's own deadline (its unit's), so a hung step fails its follow
/// and lets go of the clone rather than wait to be killed with the pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// How long a fetch may hear nothing from its remote before git gives
    /// it up. Under a byte a second is nothing: the keepalives GitHub sends
    /// while it packs keep a slow fetch going.
    pub stall: Duration,
    /// How long a fetch may take, whatever it hears: git's into a clone, and
    /// cargo's for the lock file.
    pub fetch: Duration,
    /// How long a pass waits its turn at a clone's lock.
    pub lock: Duration,
    /// How long a git that reads or writes only the machine's disk may take.
    pub local: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(120),
            fetch: Duration::from_secs(300),
            lock: Duration::from_secs(300),
            local: Duration::from_secs(300),
        }
    }
}

/// The config every git a bounded program starts reads, from its
/// environment: the maintenance a fetch runs after it (git's own `gc
/// --auto` or `maintenance run --auto`, its or cargo's) in its foreground,
/// inside the fetch's bound and the clone's lock, never detached past them.
const GIT_CONFIG: [(&str, &str); 2] = [
    ("maintenance.autoDetach", "false"),
    ("gc.autoDetach", "false"),
];

/// `cmd`, with no terminal to ask on, its fetches' stall bound (the
/// environment's `http.lowSpeedLimit` and `http.lowSpeedTime`) and
/// [`GIT_CONFIG`], so a git cargo starts has them too, its process group
/// killed at `within`: how it ended, whatever that was.
fn bounded(cmd: &mut Command, bounds: &Bounds, within: Duration) -> Result<Output, String> {
    git_config(cmd, &GIT_CONFIG)?;
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_HTTP_LOW_SPEED_LIMIT", "1")
        .env(
            "GIT_HTTP_LOW_SPEED_TIME",
            bounds.stall.as_secs().max(1).to_string(),
        );
    burrow_process::output(cmd, None, Instant::now() + within, OUTPUT_MAX)
}

/// `pairs` added to the config `cmd` gives every git it starts in its
/// environment (`GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_N`, `GIT_CONFIG_VALUE_N`),
/// after what it gives already, its own or this process's: the machine's
/// App gives its credential helper so, and keeps it.
fn git_config(cmd: &mut Command, pairs: &[(&str, &str)]) -> Result<(), String> {
    let given = match cmd.get_envs().find(|(k, _)| *k == "GIT_CONFIG_COUNT") {
        Some((_, v)) => v.map(OsStr::to_os_string),
        None => std::env::var_os("GIT_CONFIG_COUNT"),
    };
    let count = match given.as_deref().map(OsStr::to_str) {
        None | Some(Some("")) => 0,
        Some(Some(n)) => n
            .parse::<usize>()
            .map_err(|_| format!("GIT_CONFIG_COUNT={n:?} isn't a count"))?,
        Some(None) => return Err("GIT_CONFIG_COUNT isn't a count".into()),
    };
    for (i, (key, value)) in pairs.iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{}", count + i), key)
            .env(format!("GIT_CONFIG_VALUE_{}", count + i), value);
    }
    cmd.env("GIT_CONFIG_COUNT", (count + pairs.len()).to_string());
    Ok(())
}

/// git in one repo.
pub struct Git {
    dir: PathBuf,
    bounds: Bounds,
}

impl Git {
    pub fn new(dir: PathBuf) -> Self {
        Self::bounded_by(dir, Bounds::default())
    }

    fn bounded_by(dir: PathBuf, bounds: Bounds) -> Self {
        Git { dir, bounds }
    }

    /// git in the repo, killed at `within`: how it ended.
    fn output(&self, args: &[&str], within: Duration) -> Result<Output, String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&self.dir).args(args);
        bounded(&mut cmd, &self.bounds, within)
            .map_err(|why| format!("git {} in {}: {why}", args.join(" "), self.dir.display()))
    }

    /// What git printed, killed at `within`, or why it failed.
    fn checked(&self, args: &[&str], within: Duration) -> Result<Vec<u8>, String> {
        let out = self.output(args, within)?;
        if !out.status.success() {
            return Err(format!(
                "git {} in {}: {}",
                args.join(" "),
                self.dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(out.stdout)
    }

    /// git in the repo, on its disk alone: killed at [`Bounds::local`].
    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        self.checked(args, self.bounds.local)
    }

    /// `revs` fetched from `url`, given up once it hears nothing for
    /// [`Bounds::stall`] and killed at [`Bounds::fetch`], the maintenance
    /// after it ([`GIT_CONFIG`]) included.
    fn fetch(&self, url: &str, revs: &[&str]) -> Result<(), String> {
        let mut args = vec!["fetch", "-q", "--no-tags", url];
        args.extend_from_slice(revs);
        self.checked(&args, self.bounds.fetch).map(drop)
    }

    /// A file at a commit, or None when it has none there.
    pub fn show(&self, rev: &str, path: &str) -> Result<Option<Vec<u8>>, String> {
        let spec = format!("{rev}:{path}");
        let has = self.output(&["cat-file", "-e", &spec], self.bounds.local)?;
        if !has.status.success() {
            return Ok(None);
        }
        self.run(&["cat-file", "blob", &spec]).map(Some)
    }
}

/// What a pass asks of the machine, apart so its tests can answer.
pub trait Local {
    /// The upstream's changes from `from` (the follow's pin, or the rev an
    /// open PR moves it to) to `head` that count, by the follow's rules
    /// (changes.rs).
    fn changes(&mut self, follow: &Follow, from: &str, head: &str) -> Result<Vec<String>, String>;
    /// The follower at `base`, with every dependency on the follow's URL
    /// moved to `head` and its lock file to match: each file that changed,
    /// and its new bytes.
    fn bump(
        &mut self,
        repo: &str,
        base: &str,
        manifest: &str,
        follow: &Follow,
        head: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, String>;
}

/// The machine's: clones under `root`, kept between passes so each fetch
/// brings only what's new.
pub struct Work {
    pub root: PathBuf,
    /// Where repos are fetched from: `GITHUB/OWNER/NAME`.
    pub github: String,
    pub bounds: Bounds,
}

/// Which of a repo's clones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The upstream's, bare: its trees compared.
    Upstream,
    /// The follower's, a checkout: the bump made in it.
    Follower,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Upstream => "upstream",
            Kind::Follower => "follower",
        }
    }

    fn bare(self) -> bool {
        self == Kind::Upstream
    }

    /// The git dir of its clone at `dir`.
    fn git_dir(self, dir: &Path) -> PathBuf {
        if self.bare() {
            dir.to_path_buf()
        } else {
            dir.join(".git")
        }
    }
}

/// Where a clone is, its lock, and where it's made or moved aside to.
struct Place {
    clone: PathBuf,
    lock: PathBuf,
    aside: PathBuf,
}

/// Whether `repo` is OWNER/NAME as GitHub spells one: two parts, neither
/// `.` nor `..`, of letters, digits, `.`, `_` and `-`. What keeps a clone's
/// paths, which it deletes under, inside the root.
fn plain_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let part = |p: Option<&str>| {
        p.is_some_and(|p| {
            !p.is_empty()
                && p != "."
                && p != ".."
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    };
    part(parts.next()) && part(parts.next()) && parts.next().is_none()
}

impl Work {
    /// Clones under `root`, of repos on GitHub, in the default bounds.
    pub fn new(root: PathBuf) -> Self {
        Work {
            root,
            github: "https://github.com".into(),
            bounds: Bounds::default(),
        }
    }

    fn url(&self, repo: &str) -> String {
        format!("{}/{repo}", self.github.trim_end_matches('/'))
    }

    fn place(&self, kind: Kind, repo: &str) -> Result<Place, String> {
        if !plain_repo(repo) {
            return Err(format!("{repo:?} isn't a repo's OWNER/NAME"));
        }
        let name = repo.to_ascii_lowercase();
        let under = |top: &str| self.root.join(top).join(kind.name()).join(&name);
        Ok(Place {
            clone: self.root.join(kind.name()).join(&name),
            lock: under("locks"),
            aside: under("aside"),
        })
    }

    /// `work` on `kind`'s clone of `repo`, with the clone's lock held, the
    /// clone made (or made again) and what a killed git left in it cleared
    /// first. The lock is a file's: never call this again inside `work`.
    fn held<T>(
        &self,
        kind: Kind,
        repo: &str,
        work: impl FnOnce(&Git) -> Result<T, String>,
    ) -> Result<T, String> {
        let place = self.place(kind, repo)?;
        for dir in [&place.clone, &place.lock, &place.aside] {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
        }
        // Close-on-exec, as Rust opens every file: no git started under it
        // holds it past this hold.
        let _held = burrow_process::lock::open_exclusive(&place.lock, self.bounds.lock)
            .map_err(|e| format!("{}: {e}", place.lock.display()))?;
        let git = Git::bounded_by(place.clone.clone(), self.bounds);
        ready(kind, &git, &place.aside)?;
        work(&git)
    }
}

/// What a look at a clone found.
enum Found {
    Missing,
    Whole,
    Broken(String),
}

/// The clone, made if it isn't there and made again if git says it isn't
/// one of its kind, with what a killed `init`, repair or git left cleared.
/// Under its lock.
fn ready(kind: Kind, git: &Git, aside: &Path) -> Result<(), String> {
    clear(aside)?;
    match found(kind, git)? {
        Found::Whole => {}
        Found::Missing => make(kind, git, aside)?,
        Found::Broken(why) => {
            // Out of the clone's name first, so a removal cut short leaves
            // something aside, never half a clone there.
            fs::rename(&git.dir, aside).map_err(|e| {
                format!("{} ({why}) couldn't be moved aside: {e}", git.dir.display())
            })?;
            clear(aside)?;
            make(kind, git, aside)?;
        }
    }
    clear_killed(&kind.git_dir(&git.dir)).map(drop)
}

/// Whether the clone is there and of its kind, by git's own reading of its
/// git dir, never of a repo above it.
fn found(kind: Kind, git: &Git) -> Result<Found, String> {
    match fs::symlink_metadata(&git.dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Found::Missing),
        Err(e) => return Err(format!("{}: {e}", git.dir.display())),
        Ok(_) => {}
    }
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(kind.git_dir(&git.dir))
        .args(["rev-parse", "--is-bare-repository"]);
    let out = bounded(&mut cmd, &git.bounds, git.bounds.local)
        .map_err(|why| format!("{} couldn't be read: {why}", git.dir.display()))?;
    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let want = if kind.bare() { "true" } else { "false" };
    match (out.status.code(), said.trim()) {
        (Some(0), s) if s == want => Ok(Found::Whole),
        (Some(0), other) => Ok(Found::Broken(format!("a bare repository? {other}"))),
        (Some(128), _) if err.contains("not a git repository") => {
            Ok(Found::Broken(err.trim().to_owned()))
        }
        _ => Err(format!(
            "{} couldn't be read: {}",
            git.dir.display(),
            err.trim()
        )),
    }
}

/// The clone made in `aside` and renamed into place.
fn make(kind: Kind, git: &Git, aside: &Path) -> Result<(), String> {
    let made = fs::create_dir_all(aside)
        .map_err(|e| format!("{}: {e}", aside.display()))
        .and_then(|()| {
            Git::bounded_by(aside.to_path_buf(), git.bounds).run(if kind.bare() {
                &["init", "-q", "--bare"]
            } else {
                &["init", "-q"]
            })
        })
        .and_then(|_| {
            fs::rename(aside, &git.dir).map_err(|e| format!("{}: {e}", git.dir.display()))
        });
    if let Err(why) = made {
        let _ = fs::remove_dir_all(aside);
        return Err(format!("{} couldn't be made: {why}", git.dir.display()));
    }
    let parent = git.dir.parent().unwrap_or(&git.dir);
    fs::File::open(parent)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("{}: {e}", parent.display()))
}

/// Whatever is at `path`, gone.
fn clear(path: &Path) -> Result<(), String> {
    let gone = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    };
    gone.map_err(|e| format!("{}: {e}", path.display()))
}

/// What a killed git left in a clone's git dir that would stop or burden
/// the next: every `NAME.lock` it held (the index's, HEAD's, a ref's, the
/// config's), and the `tmp_*` objects and packs it was writing. Only under
/// the clone's lock, which every git in it runs under in the foreground, so
/// no git holds any of them: how many went.
fn clear_killed(git_dir: &Path) -> Result<usize, String> {
    fn walk(dir: &Path, in_objects: bool, gone: &mut usize) -> Result<(), String> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let kind = entry
                .file_type()
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if kind.is_dir() {
                walk(&path, in_objects || name == "objects", gone)?;
            } else if name.ends_with(".lock") || (in_objects && name.starts_with("tmp_")) {
                match fs::remove_file(&path) {
                    Ok(()) => *gone += 1,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("{}: {e}", path.display())),
                }
            }
        }
        Ok(())
    }
    let mut gone = 0;
    walk(git_dir, false, &mut gone)?;
    Ok(gone)
}

impl Local for Work {
    fn changes(&mut self, follow: &Follow, from: &str, head: &str) -> Result<Vec<String>, String> {
        let url = self.url(&follow.upstream);
        self.held(Kind::Upstream, &follow.upstream, |git| {
            git.fetch(&url, &[from, head])?;
            changes::changes(git, &follow.rules, from, head)
        })
    }

    fn bump(
        &mut self,
        repo: &str,
        base: &str,
        manifest: &str,
        follow: &Follow,
        head: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, String> {
        let url = self.url(repo);
        let cargo_home = self.root.join("cargo-home");
        self.held(Kind::Follower, repo, |git| {
            git.fetch(&url, &[base])?;
            git.run(&["checkout", "-q", "-f", "--detach", base])?;
            git.run(&["clean", "-q", "-f", "-d", "-x"])?;
            let path = git.dir.join(manifest);
            let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let text =
                manifest::moved(&text, follow, head).map_err(|e| format!("{manifest}: {e}"))?;
            fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
            cargo_update(&mut update_lock(&git.dir, &path, &cargo_home), &git.bounds)?;
            let status = git.run(&["status", "--porcelain", "-z", "--untracked-files=no"])?;
            let mut changed = Vec::new();
            for entry in status.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                let entry = String::from_utf8_lossy(entry);
                let (state, file) = entry.split_at(3.min(entry.len()));
                if state.trim() != "M" {
                    return Err(format!(
                        "{repo}: the bump left {file} {state}, not just changed"
                    ));
                }
                let bytes = fs::read(git.dir.join(file)).map_err(|e| format!("{file}: {e}"))?;
                changed.push((file.to_string(), bytes));
            }
            Ok(changed)
        })
    }
}

/// The cargo that brings the lock file to the manifest as Renovate's cargo
/// manager does after it edits one: the workspace's own dependencies
/// re-resolved, nothing else updated.
fn update_lock(dir: &Path, manifest: &Path, cargo_home: &Path) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "update",
        "--config",
        "net.git-fetch-with-cli=true",
        "--workspace",
        "--manifest-path",
    ])
    .arg(manifest)
    .current_dir(dir)
    .env("CARGO_HOME", cargo_home);
    cmd
}

/// [`update_lock`]'s cargo run. It fetches (through git), so it's bounded
/// as a fetch is, and the git it fetches through as [`bounded`] bounds any.
fn cargo_update(cmd: &mut Command, bounds: &Bounds) -> Result<(), String> {
    let at = cmd
        .get_current_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_default();
    let out =
        bounded(cmd, bounds, bounds.fetch).map_err(|why| format!("cargo update in {at}: {why}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo update in {at}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "local_tests.rs"]
mod tests;
