//! A producer's bare mirror of a repo: the one place a producer makes one
//! (`git init --bare`) or fetches into one (`git fetch`). The proof producer,
//! the judge producer and the reviewer each keep their own mirrors, in their
//! own state, and reach them through this module alone
//! (crates/burrow-producer/tests/mirror_owner.rs holds every other crate to
//! that).
//!
//! - **One lock a repo, across processes.** Every git that makes, fetches
//!   into, prunes or copies a mirror runs inside [`Mirror::locked`], under an
//!   `flock` on a file beside the mirror (`NAME.lock`, never inside it and
//!   never unlinked), so it holds across processes and restarts, and a
//!   process that dies lets go of it. It's a repo's own: a slow fetch queues
//!   only that repo's work, and a wait for it gives up with its request.
//! - **Made whole or not at all.** A mirror is made in a directory of its
//!   own beside it and renamed into place, so a killed `init` leaves nothing
//!   at the mirror's name, and what it left is cleared the next time the lock
//!   is taken. A mirror git itself says isn't a bare repository (as a killed
//!   `init` in place left one) is moved aside and made again; a check that
//!   couldn't run deletes nothing.
//! - **A bounded fetch.** git gives a fetch up once GitHub has sent nothing
//!   for [`Bounds::stall`] (`http.lowSpeedLimit`, `http.lowSpeedTime`), and
//!   the fetch, process group and all, is killed at [`Bounds::fetch`]
//!   whatever it hears, so a hung fetch fails its request and lets go of the
//!   lock. The maintenance git runs after a fetch runs in its foreground,
//!   inside those bounds and the lock, never detached past them.
//! - **Refs held by leases, the rest expired.** Every ref this module writes
//!   is `refs/NS/LEAF`, NS the producer's own namespace, and is held by a
//!   [`Lease`] (a shared `flock` on `NAME.leases/NS/LEAF`) for as long as the
//!   request that wanted it reads it, across processes. Each time the lock is
//!   let go of, every ref in the namespace that no lease holds is deleted, so
//!   a mirror's refs, and each run's `clone --mirror --local` of it, are
//!   bounded by the requests in flight and the last one's. Not before the
//!   work: those last refs are what the next fetch negotiates from, as git
//!   offers only refs as what it has.
use burrow_process::lock::open_exclusive_unless;
use burrow_process::output_unless;
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How much of what git prints is read.
const OUTPUT_MAX: usize = 16 * 1024 * 1024;

/// How long each of a mirror's steps may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// How long a fetch may hear nothing from GitHub before git gives it
    /// up. Under a byte a second is nothing: the keepalives GitHub sends
    /// while it packs keep a slow fetch going.
    pub stall: Duration,
    /// How long a fetch may take, whatever it hears.
    pub fetch: Duration,
    /// How long a request waits its turn at the repo's lock.
    pub lock: Duration,
    /// How long a step that reads or writes only the machine's disk may
    /// take: making the mirror, its refs, a run's copy of it.
    pub local: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            stall: Duration::from_secs(120),
            fetch: Duration::from_secs(600),
            lock: Duration::from_secs(1800),
            local: Duration::from_secs(300),
        }
    }
}

/// Where a repo is fetched from: `GITHUB/OWNER/NAME.git`.
pub fn url(github: &str, repo: &str) -> String {
    format!("{}/{repo}.git", github.trim_end_matches('/'))
}

/// One repo's mirror, as one producer keeps it: where it is, the git that
/// reaches it, where it's fetched from and the namespace its refs are in.
#[derive(Debug, Clone)]
pub struct Mirror {
    dir: PathBuf,
    git: PathBuf,
    url: String,
    ns: String,
    bounds: Bounds,
}

/// What a fetch is to leave in the mirror, under `refs/NS/LEAF`.
#[derive(Debug, Clone, Copy)]
pub enum Want<'a> {
    /// A commit, by its full id: kept from the mirror when it has it,
    /// fetched otherwise.
    Commit { sha: &'a str, leaf: &'a str },
    /// A ref's tip on GitHub (`refs/...`), always fetched.
    Ref { name: &'a str, leaf: &'a str },
}

impl Want<'_> {
    fn leaf(&self) -> &str {
        match self {
            Want::Commit { leaf, .. } | Want::Ref { leaf, .. } => leaf,
        }
    }
}

/// The refs a request holds in mirrors, each until it's dropped: while
/// one holds a ref, no expiry deletes it, in this process or another.
#[derive(Debug, Default)]
pub struct Lease {
    held: Vec<File>,
}

impl Lease {
    pub fn new() -> Self {
        Self::default()
    }
}

/// A mirror under its repo's lock, made: what [`Mirror::locked`] hands
/// its work.
pub struct Locked<'a> {
    mirror: &'a Mirror,
    stop: &'a dyn Fn() -> bool,
}

impl Mirror {
    /// `dir` the mirror (`NAME.git`), with its lock and leases beside it;
    /// `ns` the namespace its refs are in (`refs/NS/`).
    pub fn new(
        dir: impl Into<PathBuf>,
        git: impl Into<PathBuf>,
        url: impl Into<String>,
        ns: &str,
    ) -> Self {
        Self {
            dir: dir.into(),
            git: git.into(),
            url: url.into(),
            ns: ns.to_owned(),
            bounds: Bounds::default(),
        }
    }

    pub fn with_bounds(mut self, bounds: Bounds) -> Self {
        self.bounds = bounds;
        self
    }

    /// The bare repo, which only a request holding a lease on what it
    /// reads there should read, and only [`Mirror::locked`] write.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The repo's lock: beside the mirror, so it's there before the mirror
    /// is and while it's being made again.
    pub fn lock_path(&self) -> PathBuf {
        self.dir.with_extension("lock")
    }

    /// The namespace's lease files.
    pub fn leases(&self) -> PathBuf {
        self.dir.with_extension("leases").join(&self.ns)
    }

    /// `work` with the repo's lock held and its mirror made (or made
    /// again) first, and every ref of the namespace no lease holds deleted
    /// after it, whether it did what it was for or not. The
    /// wait for the lock gives up at [`Bounds::lock`] or once `stop` says
    /// so, and every git `work` runs through what it's handed is bounded
    /// and stopped by `stop` too. Never call it again inside `work`: the
    /// lock is a file's, and would wait for itself.
    pub fn locked<T>(
        &self,
        stop: &dyn Fn() -> bool,
        work: impl FnOnce(&Locked<'_>) -> Result<T, String>,
    ) -> Result<T, String> {
        if !plain(&self.ns) {
            return Err(format!(
                "{:?} isn't a namespace for a mirror's refs",
                self.ns
            ));
        }
        let parent = self.parent()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o750)
            .create(parent)
            .map_err(|e| format!("{}: {e}", parent.display()))?;
        let lock = self.lock_path();
        // Its descriptor is close-on-exec, as Rust opens every file: no git
        // started under it holds it past this process's hold.
        let _held = open_exclusive_unless(&lock, self.bounds.lock, stop)
            .map_err(|e| format!("{}: {e}", lock.display()))?;
        let locked = Locked { mirror: self, stop };
        locked.ready()?;
        let done = work(&locked);
        // After the work, never before it: git offers GitHub only refs as
        // what it has, so what the last request left are the tips this
        // one's fetch brings only what's new against.
        let expired = locked.expire();
        let done = done?;
        expired?;
        Ok(done)
    }

    fn parent(&self) -> Result<&Path, String> {
        self.dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| format!("{} has no folder to be made in", self.dir.display()))
    }

    /// The mirror's name, which its leftovers are named after.
    fn name(&self) -> Result<String, String> {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| format!("{} has no name", self.dir.display()))
    }
}

/// What a check of the mirror found.
enum Found {
    Missing,
    Whole,
    Broken(String),
}

impl Locked<'_> {
    /// The mirror, made if it isn't there and made again if git says it
    /// isn't a bare repository, with what a killed `init` or repair left
    /// beside it cleared.
    fn ready(&self) -> Result<(), String> {
        let m = self.mirror;
        self.clear_leftovers()?;
        match self.found()? {
            Found::Whole => return Ok(()),
            Found::Missing => {}
            Found::Broken(why) => {
                // Out of the mirror's name first, so a removal cut short
                // leaves a leftover, never a half mirror there.
                let aside = self.leftover("broken")?;
                fs::rename(&m.dir, &aside).map_err(|e| {
                    format!("{} ({why}) couldn't be moved aside: {e}", m.dir.display())
                })?;
                self.clear_leftovers()?;
            }
        }
        let making = self.leftover("init")?;
        let made = self
            .run(
                Command::new(&m.git)
                    .args(["init", "-q", "--bare"])
                    .arg(&making),
                m.bounds.local,
            )
            .and_then(|out| ok(out, "init --bare"))
            .and_then(|_| {
                fs::rename(&making, &m.dir).map_err(|e| format!("{}: {e}", m.dir.display()))
            });
        if let Err(why) = made {
            let _ = fs::remove_dir_all(&making);
            return Err(format!("{} couldn't be made: {why}", m.dir.display()));
        }
        let parent = m.parent()?;
        File::open(parent)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("{}: {e}", parent.display()))
    }

    /// Whether the mirror is there and whole, by git's own reading of it.
    fn found(&self) -> Result<Found, String> {
        let m = self.mirror;
        match fs::symlink_metadata(&m.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Found::Missing),
            Err(e) => return Err(format!("{}: {e}", m.dir.display())),
            Ok(_) => {}
        }
        let out = self.git(&["rev-parse", "--is-bare-repository"], m.bounds.local)?;
        let said = String::from_utf8_lossy(&out.stdout);
        let err = String::from_utf8_lossy(&out.stderr);
        match (out.status.code(), said.trim()) {
            (Some(0), "true") => Ok(Found::Whole),
            (Some(0), other) => Ok(Found::Broken(format!("a bare repository? {other}"))),
            (Some(128), _) if err.contains("not a git repository") => {
                Ok(Found::Broken(err.trim().to_owned()))
            }
            _ => Err(format!(
                "{} couldn't be read: {}",
                m.dir.display(),
                err.trim()
            )),
        }
    }

    /// A name beside the mirror for something of it that isn't it yet,
    /// or isn't any more, which [`Self::clear_leftovers`] clears.
    fn leftover(&self, what: &str) -> Result<PathBuf, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!(
            ".{}.{what}-{}-{nanos}",
            self.mirror.name()?,
            std::process::id()
        );
        Ok(self.mirror.parent()?.join(name))
    }

    /// What a killed `init` or repair left beside the mirror. Under the
    /// lock, so nothing is still making it.
    fn clear_leftovers(&self) -> Result<(), String> {
        let m = self.mirror;
        let parent = m.parent()?;
        let name = m.name()?;
        let ours = |n: &str| {
            ["init", "broken"]
                .iter()
                .any(|w| n.starts_with(&format!(".{name}.{w}-")))
        };
        for entry in fs::read_dir(parent).map_err(|e| format!("{}: {e}", parent.display()))? {
            let entry = entry.map_err(|e| format!("{}: {e}", parent.display()))?;
            if !ours(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let path = entry.path();
            let gone = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            match gone {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(format!("{}: {e}", path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Every ref of the namespace no lease holds, deleted, and every lease
    /// file no one holds: how many refs went.
    fn expire(&self) -> Result<usize, String> {
        let m = self.mirror;
        let prefix = format!("refs/{}/", m.ns);
        let out = self.git(
            &["for-each-ref", "--format=%(refname)", &prefix],
            m.bounds.local,
        )?;
        let listed = ok(out, "for-each-ref")?;
        let leases = m.leases();
        let mut stale = Vec::new();
        for name in String::from_utf8_lossy(&listed).lines() {
            let held = name
                .strip_prefix(&prefix)
                .filter(|leaf| plain(leaf))
                .is_some_and(|leaf| held(&leases.join(leaf)));
            if !held {
                stale.push(name.to_owned());
            }
        }
        if !stale.is_empty() {
            let input: String = stale.iter().map(|r| format!("delete {r}\n")).collect();
            let out = self.git_with(&["update-ref", "--stdin"], Some(input.as_bytes()))?;
            ok(out, "update-ref --stdin")?;
        }
        let files = match fs::read_dir(&leases) {
            Ok(files) => files,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(stale.len()),
            Err(e) => return Err(format!("{}: {e}", leases.display())),
        };
        for file in files {
            let path = file
                .map_err(|e| format!("{}: {e}", leases.display()))?
                .path();
            if !held(&path) {
                fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
        Ok(stale.len())
    }

    /// `refs/NS/LEAF`, held by `lease` from now on.
    fn lease(&self, lease: &mut Lease, leaf: &str) -> Result<String, String> {
        let m = self.mirror;
        if !plain(leaf) {
            return Err(format!("{leaf:?} isn't a name for a mirror's ref"));
        }
        let dir = m.leases();
        DirBuilder::new()
            .recursive(true)
            .mode(0o750)
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(leaf);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o640)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // Only an expiry, under the lock this holds too, takes it
        // exclusively, so it's never in the way.
        flock(&file, FlockOperation::NonBlockingLockShared)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        lease.held.push(file);
        Ok(format!("refs/{}/{leaf}", m.ns))
    }

    /// `wants` in the mirror, each under its `refs/NS/LEAF`, which `lease`
    /// holds from now on: a commit the mirror has kept from it, the rest in
    /// one fetch from GitHub, bounded by [`Bounds::stall`] and
    /// [`Bounds::fetch`]. Fails unless every commit wanted is there after.
    pub fn fetch(&self, lease: &mut Lease, wants: &[Want<'_>]) -> Result<(), String> {
        let m = self.mirror;
        let mut kept = String::new();
        let mut specs = Vec::new();
        let mut commits = Vec::new();
        for want in wants {
            let into = self.lease(lease, want.leaf())?;
            match *want {
                Want::Commit { sha, .. } => {
                    if !id(sha) {
                        return Err(format!("{sha:?} isn't a commit's full id"));
                    }
                    commits.push(sha);
                    if self.has(sha)? {
                        kept.push_str(&format!("update {into} {sha}\n"));
                    } else {
                        specs.push(format!("+{sha}:{into}"));
                    }
                }
                Want::Ref { name, .. } => {
                    if !remote_ref(name) {
                        return Err(format!("{name:?} isn't a ref to fetch"));
                    }
                    specs.push(format!("+{name}:{into}"));
                }
            }
        }
        if !kept.is_empty() {
            let out = self.git_with(&["update-ref", "--stdin"], Some(kept.as_bytes()))?;
            ok(out, "update-ref --stdin")?;
        }
        if !specs.is_empty() {
            let stall = format!("http.lowSpeedTime={}", m.bounds.stall.as_secs().max(1));
            let mut args = vec![
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                stall.as_str(),
                // Maintenance after it in the foreground, inside the fetch's
                // bound and the lock: detached, it would outlive both.
                "-c",
                "maintenance.autoDetach=false",
                "-c",
                "gc.autoDetach=false",
                "fetch",
                "-q",
                "--no-tags",
                "--no-write-fetch-head",
                m.url.as_str(),
            ];
            args.extend(specs.iter().map(String::as_str));
            let out = self
                .git(&args, m.bounds.fetch)
                .map_err(|why| format!("fetch from {}: {why}", m.url))?;
            ok(out, &format!("fetch from {}", m.url))?;
        }
        for sha in commits {
            if !self.has(sha)? {
                return Err(format!(
                    "{sha} isn't in the mirror after a fetch from {}",
                    m.url
                ));
            }
        }
        Ok(())
    }

    /// `commit`'s tree, as the mirror has it.
    pub fn tree(&self, commit: &str) -> Result<String, String> {
        let spec = format!("{commit}^{{tree}}");
        let out = self.git(
            &["rev-parse", "--verify", "-q", &spec],
            self.mirror.bounds.local,
        )?;
        let tree =
            ok(out, "rev-parse").map_err(|_| format!("{commit} has no tree in the mirror"))?;
        Ok(String::from_utf8_lossy(&tree).trim().to_owned())
    }

    /// A copy of the mirror at `dest` (`clone --mirror --local`: hard links
    /// of its objects, and its refs, which expiry keeps to those in use).
    pub fn copy(&self, dest: &Path) -> Result<(), String> {
        let m = self.mirror;
        let out = self.run(
            Command::new(&m.git)
                .args(["clone", "-q", "--mirror", "--local"])
                .arg(&m.dir)
                .arg(dest),
            m.bounds.local,
        )?;
        ok(out, "clone --mirror --local").map(drop)
    }

    /// Whether the mirror has `sha` as a commit.
    fn has(&self, sha: &str) -> Result<bool, String> {
        let spec = format!("{sha}^{{commit}}");
        let out = self.git(&["cat-file", "-e", &spec], self.mirror.bounds.local)?;
        Ok(out.status.success())
    }

    /// git on the mirror, bounded by `within`: how it ended, whatever that was.
    fn git(&self, args: &[&str], within: Duration) -> Result<Output, String> {
        let mut cmd = self.on_mirror();
        cmd.args(args);
        self.run(&mut cmd, within)
    }

    /// git on the mirror with `input` on its stdin.
    fn git_with(&self, args: &[&str], input: Option<&[u8]>) -> Result<Output, String> {
        let mut cmd = self.on_mirror();
        cmd.args(args);
        let until = Instant::now() + self.mirror.bounds.local;
        output_unless(&mut cmd, input, until, OUTPUT_MAX, self.stop)
            .map_err(|why| format!("git {}: {why}", args.join(" ")))
    }

    fn on_mirror(&self) -> Command {
        let mut cmd = Command::new(&self.mirror.git);
        cmd.arg("--git-dir")
            .arg(&self.mirror.dir)
            .args(["-c", "core.hooksPath=/dev/null"]);
        cmd
    }

    /// `cmd`, its process group killed at `within` or once `stop` says so.
    fn run(&self, cmd: &mut Command, within: Duration) -> Result<Output, String> {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        output_unless(cmd, None, Instant::now() + within, OUTPUT_MAX, self.stop)
    }
}

/// What git printed, or why it failed.
fn ok(out: Output, what: &str) -> Result<Vec<u8>, String> {
    if out.status.success() {
        return Ok(out.stdout);
    }
    Err(format!(
        "git {what} exited {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// Whether some process holds the lease file at `path`: one whose holder
/// is gone, or that isn't there, isn't held.
fn held(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => false,
        Err(Errno::WOULDBLOCK) => true,
        // Anything else can't say it's free: keep the ref.
        Err(_) => true,
    }
}

/// A name for a namespace or a ref's leaf: letters, digits, `.`, `_`, `-`,
/// never starting with `.` or `-`, nor naming a lock.
fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && !s.starts_with(['.', '-'])
        && !s.ends_with(".lock")
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A ref on GitHub, as a fetch names its source: `refs/` and plain parts.
fn remote_ref(s: &str) -> bool {
    s.strip_prefix("refs/").is_some_and(|rest| {
        rest.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with(".lock")
                && !part.contains("..")
                && !part.contains("@{")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_graphic() && !b"~^:?*[\\".contains(&b))
        })
    })
}

/// A commit's full id, as git writes it.
fn id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
