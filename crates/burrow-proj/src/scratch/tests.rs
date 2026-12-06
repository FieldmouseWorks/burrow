// When a job is over, so its scratch goes (said `proj done`, or stopped, or an
// --owned job's turn that awaits nothing; never one that awaits or asks, and
// only as its latest turn left it), and that clearing it sets it aside for
// burrow-scratch and takes its worktrees, however deep, off their repos on the
// rename alone, so their branches check out again, leaves every other job's
// alone, and lets two clears at once both succeed. What a build left
// read-only, or another user's files, are the root-side remover's:
// tests/proj-scratch.nix.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::slice::from_ref;
use std::thread;

use super::{GONE, STUCK, aside, clear, dir, over};
use crate::config::Config;
use crate::config::tests::example;
use crate::job::Job;

struct Box {
    root: tempfile::TempDir,
    cfg: Config,
}

impl Box {
    fn new() -> Box {
        let root = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_json::from_value(example()).unwrap();
        cfg.tools.git = "git".into();
        cfg.jobs = root.path().join("jobs");
        cfg.scratch = root.path().join("scratch");
        fs::create_dir_all(cfg.scratch.join("jobs")).unwrap();
        Box { root, cfg }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// A repo with a commit on main.
    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.path(name);
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        repo
    }

    /// A worktree of the repo at a path, on a new branch.
    fn worktree(&self, repo: &Path, branch: &str, at: &Path) {
        let at = at.to_str().unwrap();
        git(repo, &["worktree", "add", "-q", "-b", branch, at, "main"]);
    }

    /// Whether a job as these files leave it is over: "turns N", "N.end KIND",
    /// or the name of a file to make.
    fn over(&self, files: &[&str]) -> bool {
        let job = Job::new(&self.cfg, "j");
        let _ = fs::remove_dir_all(&job.dir);
        let _ = fs::remove_dir_all(crate::ask::host_path(&job, ""));
        fs::create_dir_all(&job.dir).unwrap();
        for f in files {
            match f.split_once(' ') {
                Some(("turns", n)) => fs::write(job.path("turns"), format!("{n}\n")).unwrap(),
                Some((end, kind)) => fs::write(job.path(end), format!("{kind}\n")).unwrap(),
                None if *f == "await" => fs::write(job.path(f), "o/r#1\t1000\t{}\n").unwrap(),
                None => fs::write(job.path(f), "").unwrap(),
            }
        }
        over(&job)
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// The worktrees git lists for a repo.
fn trees(repo: &Path) -> Vec<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("worktree ").map(PathBuf::from))
        .collect()
}

/// What's been set aside in the scratch's jobs dir.
fn left(cfg: &Config) -> Vec<PathBuf> {
    fs::read_dir(cfg.scratch.join("jobs"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(super::GONE))
        .map(|e| e.path())
        .collect()
}

/// What the root-side unit does once something is set aside.
fn sweep(cfg: &Config) {
    let done = super::sweep(&cfg.scratch.join("jobs")).unwrap();
    assert!(done.stuck.is_empty() && done.held.is_empty(), "{done:?}");
}

#[test]
fn when_a_job_is_over() {
    let b = Box::new();
    assert!(!b.over(&[]));
    // Said it's done: over. Waiting on GitHub or on a person, or ended any
    // other way: a reply or what it awaits resumes it, in its scratch.
    assert!(b.over(&["turns 1", "1.end done"]));
    assert!(!b.over(&["turns 1", "1.end await", "await"]));
    assert!(!b.over(&["turns 1", "1.end ask"]));
    assert!(!b.over(&["turns 1", "1.end undeclared"]));
    assert!(!b.over(&["turns 1"]));
    // The latest turn's word is what counts.
    assert!(!b.over(&["turns 2", "1.end done", "2.end ask"]));
    assert!(b.over(&["turns 2", "1.end ask", "2.end done"]));
    // --owned: its starter starts a new job for anything more, so a turn that
    // awaits nothing ends it, however it ended; one that awaits doesn't.
    assert!(b.over(&["turns 1", "owned"]));
    assert!(b.over(&["turns 3", "owned", "3.end ask"]));
    assert!(!b.over(&["turns 1", "owned", "1.end await", "await"]));
    // Stopped: over, whatever it was waiting on.
    assert!(b.over(&["turns 1", "1.end await", "await", "1.stopped"]));
    assert!(b.over(&["turns 2", "2.end ask", "2.stopped"]));
    // A stop marks the turn it stopped: an earlier one's mark is history.
    assert!(!b.over(&["turns 2", "1.stopped", "2.end ask"]));
}

#[test]
fn clearing_takes_its_worktrees_off_their_repos() {
    let b = Box::new();
    let cfg = &b.cfg;
    let (a, other) = (dir(cfg, "a"), dir(cfg, "b"));
    // A repo, and two jobs with worktrees of it, one with a clone as well.
    let web = b.repo("web");
    b.worktree(&web, "fix-a", &a.join("web"));
    b.worktree(&web, "fix-b", &other.join("web"));
    git(
        b.root.path(),
        &["clone", "-q", "web", a.join("clone").to_str().unwrap()],
    );
    // And, deep in a's scratch, the only worktree of a second repo.
    let api = b.repo("api");
    b.worktree(&api, "fix-deep", &a.join("x/y/z/w/api"));
    // What a build leaves.
    fs::create_dir_all(a.join("web/target/debug")).unwrap();
    fs::write(a.join("web/target/debug/lib.rlib"), vec![0; 1024]).unwrap();

    clear(cfg, "a");
    assert!(!a.exists(), "job a's scratch is still there");
    // Set aside, whole, for the remover: proj removes none of it.
    let aside = left(cfg);
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(aside[0].join("web/target/debug/lib.rlib").exists());
    // Its worktree is off the repo on the rename alone, so its branch checks
    // out again; b's is kept.
    assert_eq!(trees(&web), [web.clone(), other.join("web")]);
    git(
        &web,
        &[
            "worktree",
            "add",
            "-q",
            b.path("again").to_str().unwrap(),
            "fix-a",
        ],
    );
    assert!(
        other.join("web/.git").exists(),
        "b's worktree went with a's"
    );
    assert_eq!(trees(&api), from_ref(&api));
    sweep(cfg);
    assert_eq!(left(cfg), Vec::<PathBuf>::new());

    // A job with no scratch (a sandbox's, or one cleared already): nothing to do.
    clear(cfg, "a");
    clear(cfg, "never");
}

// A name that isn't one job's can't reach past the scratch's jobs dir.
#[test]
fn clearing_only_ever_takes_one_jobs() {
    let b = Box::new();
    let cfg = &b.cfg;
    let beside = cfg.scratch.join("beside");
    fs::create_dir_all(&beside).unwrap();
    fs::create_dir_all(dir(cfg, "a/b")).unwrap();
    for id in ["", ".", "..", "../beside", "a/b"] {
        clear(cfg, id);
    }
    assert!(beside.exists());
    assert!(cfg.scratch.join("jobs").exists());
    assert!(dir(cfg, "a/b").exists());
}

// The turn's end and proj stop clearing at once: both are fine, and it goes once.
#[test]
fn two_clears_at_once() {
    let b = Box::new();
    let cfg = &b.cfg;
    let web = b.repo("web");
    let c = dir(cfg, "c");
    for i in 0..5 {
        b.worktree(&web, &format!("race-{i}"), &c.join("web"));
        fs::create_dir_all(c.join("web/target")).unwrap();
        for f in 0..500 {
            fs::write(c.join(format!("web/target/f{f}")), "").unwrap();
        }
        thread::scope(|s| {
            s.spawn(|| clear(cfg, "c"));
            clear(cfg, "c");
        });
        assert!(!c.exists(), "c's scratch survived two clears");
        assert_eq!(left(cfg).len(), i + 1, "set aside more than once");
        assert_eq!(
            trees(&web),
            from_ref(&web),
            "a raced worktree is still listed"
        );
    }
    sweep(cfg);
    assert_eq!(left(cfg), Vec::<PathBuf>::new());
}

fn pack_files(repo: &Path) -> Vec<PathBuf> {
    let mut packs: Vec<_> = fs::read_dir(repo.join(".git/objects/pack"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "pack"))
        .collect();
    packs.sort();
    packs
}

/// Seed `n` separate valid packfiles in `repo`, simulating accumulated fetches.
fn make_packs(repo: &Path, n: usize) {
    for i in 0..n {
        fs::write(repo.join("f"), format!("v{i}\n")).unwrap();
        git(repo, &["add", "f"]);
        git(repo, &["commit", "-q", "-m", &format!("c{i}")]);
        git(repo, &["repack", "-q"]);
        git(repo, &["prune-packed", "-q"]);
    }
}

fn backdate(path: &Path, secs: u64) {
    let at = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(at))
        .unwrap();
}

#[test]
fn clearing_repacks_excess_packs_and_recovers_stale_midx_lock() {
    let b = Box::new();
    let cfg = &b.cfg;
    let web = b.repo("web");
    make_packs(&web, 36);
    assert!(
        pack_files(&web).len() >= 36,
        "got {} packs",
        pack_files(&web).len()
    );
    let pack_dir = web.join(".git/objects/pack");
    let midx_lock = pack_dir.join("multi-pack-index.lock");
    let stale_tmp = pack_dir.join("tmp_pack_stale");
    let fresh_tmp = pack_dir.join("tmp_pack_fresh");
    for p in [&midx_lock, &stale_tmp, &fresh_tmp] {
        fs::write(p, b"leftover").unwrap();
    }
    backdate(&midx_lock, 7200);
    backdate(&stale_tmp, 7200);

    let a = dir(cfg, "a");
    b.worktree(&web, "fix-a", &a.join("web"));
    clear(cfg, "a");

    assert!(!midx_lock.exists(), "stale multi-pack-index.lock stayed");
    assert!(!stale_tmp.exists(), "stale tmp_pack stayed");
    assert!(fresh_tmp.exists(), "fresh tmp_pack was removed too early");
    assert!(
        pack_files(&web).len() <= 8,
        "expected geometric repack to collapse packs, left {}",
        pack_files(&web).len()
    );
    assert!(
        pack_dir.join("multi-pack-index").exists(),
        "repack should write multi-pack-index"
    );
}

#[test]
fn clearing_skips_repack_when_locked_and_preserves_fresh_midx_lock() {
    let b = Box::new();
    let cfg = &b.cfg;
    let web = b.repo("web");
    make_packs(&web, 36);
    let pack_dir = web.join(".git/objects/pack");
    let midx_lock = pack_dir.join("multi-pack-index.lock");
    fs::write(&midx_lock, b"active").unwrap();

    // Holding the repo's maintenance lock skips repacking without blocking.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(web.join(".git/burrow-gc.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let a = dir(cfg, "a");
    b.worktree(&web, "fix-a", &a.join("web"));
    clear(cfg, "a");
    assert!(pack_files(&web).len() >= 36);
    assert!(midx_lock.exists());
    drop(lock);

    // Even unlocked, a fresh (<1h) multi-pack-index.lock is left alone.
    let c = dir(cfg, "b");
    b.worktree(&web, "fix-b", &c.join("web"));
    clear(cfg, "b");
    assert!(
        midx_lock.exists(),
        "fresh multi-pack-index.lock was deleted"
    );
}

fn loose_objects(repo: &Path) -> usize {
    let mut total = 0;
    for entry in fs::read_dir(repo.join(".git/objects")).unwrap().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            total += fs::read_dir(entry.path()).unwrap().count();
        }
    }
    total
}

#[test]
fn clearing_repacks_excess_loose_objects_without_excess_packs() {
    let b = Box::new();
    let cfg = &b.cfg;
    let web = b.repo("web");
    let many = web.join("many");
    fs::create_dir_all(&many).unwrap();
    for i in 0..2100 {
        fs::write(many.join(format!("f{i}")), format!("blob-{i}\n")).unwrap();
    }
    git(&web, &["add", "many"]);
    git(&web, &["commit", "-q", "-m", "many loose objects"]);
    assert!(loose_objects(&web) > 2048);
    assert_eq!(pack_files(&web).len(), 0);

    let a = dir(cfg, "a");
    b.worktree(&web, "fix-loose", &a.join("web"));
    clear(cfg, "a");

    assert_eq!(
        loose_objects(&web),
        0,
        "expected excess loose objects to be packed and pruned"
    );
    assert_eq!(pack_files(&web).len(), 1);
}

#[test]
fn set_aside_names_are_the_watched_ones() {
    let (a, b) = (aside("j1"), aside("j1"));
    assert!(a.starts_with(".gone-j1-") && a.starts_with(GONE), "{a}");
    assert_ne!(a, b);
    assert!(!STUCK.starts_with(GONE) && !GONE.starts_with(STUCK));
}

#[test]
fn long_ids_stay_within_name_max() {
    let long = "a".repeat(255);
    let (a, b) = (aside(&long), aside(&long));
    assert!(a.starts_with(GONE) && a.len() <= 255, "len={}", a.len());
    assert!(b.starts_with(GONE) && b.len() <= 255, "len={}", b.len());
    assert_ne!(a, b);

    let utf8 = "é".repeat(127);
    let u = aside(&utf8);
    assert!(u.starts_with(GONE) && u.len() <= 255, "len={}", u.len());

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join(&long);
    std::fs::create_dir(&src).unwrap();
    std::fs::rename(&src, dir.path().join(&a)).unwrap();
}
