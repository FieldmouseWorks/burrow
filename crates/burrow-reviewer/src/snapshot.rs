//! Prepare an isolated read-only look tree from a shared bare mirror:
//! bare mirror init & bounded fetch with temp-ref cleanup, secret redaction
//! via a temporary git index, symlink & LFS-smudge safety on checkout,
//! optional `fix.diff` for pass-2 reviews, and base-commit `AGENTS.md`
//! extraction (never reading the PR head's own copy).

use regex::Regex;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use burrow_process::lock::open_exclusive;
use burrow_process::output_unless;

use crate::brief::{BASE, DIFF, FIX_DIFF, HEAD};
use crate::config::is_sha;

const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_MAX: usize = 64 * 1024 * 1024;

/// Inputs needed to materialize one look's snapshot.
pub struct Request<'a> {
    pub git: &'a Path,
    pub github: &'a str,
    pub repo: &'a str,
    pub pr: u64,
    pub base_ref: &'a str,
    pub base_sha: &'a str,
    pub head_sha: &'a str,
    pub since_sha: Option<&'a str>,
    pub look_id: &'a str,
    pub mirror: &'a Path,
    pub mirror_lock: &'a Path,
    pub skip_paths: &'a [Regex],
    pub tree: &'a Path,
}

/// Prepared look snapshot and metadata passed to the brief.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Merge-base commit checked out at `tree/base`.
    pub base: String,
    /// PR Code Review Rules read strictly from the current `base_sha`
    /// `AGENTS.md` files (never the PR head or a stale merge-base).
    pub rules: String,
    /// House rules read strictly from the current `base_sha` root `AGENTS.md`.
    pub house: String,
    /// Secret paths touched by the PR and omitted from both trees and diffs.
    pub secret: Vec<String>,
    /// True when `since_sha != head_sha`, `since_sha` is an ancestor of
    /// `head_sha`, and `tree/fix.diff` was written.
    pub has_fix_diff: bool,
}

/// Compile `Config.skip_paths` regexes once at startup or per look.
pub fn compile_skip_paths(patterns: &[String]) -> Result<Vec<Regex>, String> {
    patterns
        .iter()
        .map(|p| Regex::new(p).map_err(|e| format!("skip_paths regex {p:?}: {e}")))
        .collect()
}

/// Fetch `base_sha`, `head_sha`, and optional `since_sha` into the bare mirror
/// and write the filtered checkouts, diffs, and base-branch rules under `tree`.
pub fn prepare(req: &Request, stop: &dyn Fn() -> bool) -> Result<Snapshot, String> {
    if !is_sha(req.base_sha) {
        return Err(format!("invalid base sha {:?}", req.base_sha));
    }
    if !is_sha(req.head_sha) {
        return Err(format!("invalid head sha {:?}", req.head_sha));
    }
    let remote = remote_url(req.github, req.repo);
    let _guards = ensure_mirror_fetched(req, &remote, stop)?;

    let merge_base = resolve_merge_base(req.git, req.mirror, req.base_sha, req.head_sha, stop)?;
    let secret = hidden_changed_paths(
        req.git,
        req.mirror,
        &merge_base,
        req.head_sha,
        req.skip_paths,
        stop,
    )?;

    let base_tree = write_filtered_tree(req.git, req.mirror, &merge_base, req.skip_paths, stop)?;
    let head_tree = write_filtered_tree(req.git, req.mirror, req.head_sha, req.skip_paths, stop)?;

    fs::create_dir_all(req.tree).map_err(|e| format!("create tree {}: {e}", req.tree.display()))?;
    fs::set_permissions(req.tree, fs::Permissions::from_mode(0o750))
        .map_err(|e| format!("chmod tree {}: {e}", req.tree.display()))?;

    let has_fix_diff = match req.since_sha {
        Some(since)
            if since != req.head_sha
                && is_sha(since)
                && commit_exists(req.git, req.mirror, since, stop)
                && is_ancestor(req.git, req.mirror, since, req.head_sha, stop) =>
        {
            let since_tree = write_filtered_tree(req.git, req.mirror, since, req.skip_paths, stop)?;
            let fix_diff = run_diff(req.git, req.mirror, &since_tree, &head_tree, stop)?;
            write_file_bytes(&req.tree.join(FIX_DIFF), &fix_diff)?;
            true
        }
        _ => false,
    };

    checkout_tree(req.git, req.mirror, &base_tree, &req.tree.join(BASE), stop)?;
    checkout_tree(req.git, req.mirror, &head_tree, &req.tree.join(HEAD), stop)?;

    let changes_diff = run_diff(req.git, req.mirror, &base_tree, &head_tree, stop)?;
    write_file_bytes(&req.tree.join(DIFF), &changes_diff)?;

    let visible_changed = changed_paths(req.git, req.mirror, &base_tree, &head_tree, stop)?;
    let rules_tree = if req.base_sha == merge_base {
        base_tree.clone()
    } else {
        write_filtered_tree(req.git, req.mirror, req.base_sha, req.skip_paths, stop)?
    };
    let (rules, house) = read_base_rules(req.git, req.mirror, &rules_tree, &visible_changed, stop)?;

    Ok(Snapshot {
        base: merge_base,
        rules,
        house,
        secret,
        has_fix_diff,
    })
}

fn remote_url(github: &str, repo: &str) -> String {
    format!("{}/{repo}.git", github.trim_end_matches('/'))
}

struct TempRefs {
    git: PathBuf,
    mirror: PathBuf,
    mirror_lock: PathBuf,
    refs: Vec<String>,
}

impl Drop for TempRefs {
    fn drop(&mut self) {
        if self.refs.is_empty() {
            return;
        }
        let _lock = open_exclusive(&self.mirror_lock, Duration::from_secs(10));
        for r in &self.refs {
            let _ = Command::new(&self.git)
                .args([
                    "--git-dir",
                    &self.mirror.to_string_lossy(),
                    "update-ref",
                    "-d",
                    r,
                ])
                .output();
        }
    }
}

struct CleanDir(Option<PathBuf>);

impl CleanDir {
    fn create(parent: &Path, prefix: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        let path = parent.join(format!("{prefix}{pid}-{nanos}"));
        fs::create_dir_all(&path)
            .map_err(|e| format!("create temp mirror {}: {e}", path.display()))?;
        Ok(Self(Some(path)))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or_else(|| Path::new(""))
    }

    fn disarm(&mut self) -> PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for CleanDir {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn ensure_mirror_fetched(
    req: &Request,
    remote: &str,
    stop: &dyn Fn() -> bool,
) -> Result<TempRefs, String> {
    if let Some(parent) = req.mirror_lock.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create lock dir {}: {e}", parent.display()))?;
    }
    if let Some(parent) = req.mirror.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create mirror dir {}: {e}", parent.display()))?;
    }
    let _lock = open_exclusive(req.mirror_lock, LOCK_TIMEOUT)
        .map_err(|e| format!("lock mirror {}: {e}", req.mirror_lock.display()))?;

    if !req.mirror.join("HEAD").is_file() {
        if req.mirror.exists() {
            fs::remove_dir_all(req.mirror)
                .map_err(|e| format!("clean broken mirror {}: {e}", req.mirror.display()))?;
        }
        let parent = req.mirror.parent().unwrap_or_else(|| Path::new("."));
        let mut init_dir = CleanDir::create(parent, ".init-")?;
        git_run(
            req.git,
            None,
            &["init", "--bare", &init_dir.path().to_string_lossy()],
            &[],
            None,
            GIT_TIMEOUT,
            stop,
        )?;
        let ready = init_dir.disarm();
        fs::rename(&ready, req.mirror)
            .map_err(|e| format!("install mirror {}: {e}", req.mirror.display()))?;
    }

    let mut guards = TempRefs {
        git: req.git.to_path_buf(),
        mirror: req.mirror.to_path_buf(),
        mirror_lock: req.mirror_lock.to_path_buf(),
        refs: Vec::new(),
    };

    if is_safe_branch_ref(req.base_ref) {
        let base_ref = format!("refs/reviewer/{}-baseref", req.look_id);
        guards.refs.push(base_ref.clone());
        let base_spec = format!("+refs/heads/{}:{base_ref}", req.base_ref);
        let _ = fetch_refspecs(req.git, req.mirror, remote, &[&base_spec], stop);
    }

    // Fetch PR head ref if present (GitHub exposes pulls under refs/pull/N/head).
    let pr_ref = format!("refs/reviewer/{}-pr", req.look_id);
    guards.refs.push(pr_ref.clone());
    let pr_spec = format!("+refs/pull/{}/head:{pr_ref}", req.pr);
    let _ = fetch_refspecs(req.git, req.mirror, remote, &[&pr_spec], stop);

    ensure_commit(
        req.git,
        req.mirror,
        remote,
        req.base_sha,
        &format!("refs/reviewer/{}-base", req.look_id),
        &mut guards,
        stop,
    )?;
    ensure_commit(
        req.git,
        req.mirror,
        remote,
        req.head_sha,
        &format!("refs/reviewer/{}-head", req.look_id),
        &mut guards,
        stop,
    )?;

    if let Some(since) = req.since_sha
        && since != req.head_sha
        && is_sha(since)
        && !commit_exists(req.git, req.mirror, since, stop)
    {
        let since_ref = format!("refs/reviewer/{}-since", req.look_id);
        guards.refs.push(since_ref.clone());
        let spec = format!("+{since}:{since_ref}");
        let _ = fetch_refspecs(req.git, req.mirror, remote, &[&spec], stop);
    }

    Ok(guards)
}

fn is_safe_branch_ref(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.contains('\0')
        && !branch.chars().any(char::is_whitespace)
}

fn ensure_commit(
    git: &Path,
    mirror: &Path,
    remote: &str,
    sha: &str,
    temp_ref: &str,
    guards: &mut TempRefs,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    if commit_exists(git, mirror, sha, stop) {
        return Ok(());
    }
    guards.refs.push(temp_ref.to_string());
    let spec = format!("+{sha}:{temp_ref}");
    fetch_refspecs(git, mirror, remote, &[&spec], stop)?;
    if !commit_exists(git, mirror, sha, stop) {
        return Err(format!("commit {sha} missing after fetch from {remote}"));
    }
    Ok(())
}

fn fetch_refspecs(
    git: &Path,
    mirror: &Path,
    remote: &str,
    specs: &[&str],
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    let mut args = vec!["fetch", "--no-tags", remote];
    args.extend_from_slice(specs);
    git_run(git, Some(mirror), &args, &[], None, FETCH_TIMEOUT, stop).map(|_| ())
}

fn commit_exists(git: &Path, mirror: &Path, sha: &str, stop: &dyn Fn() -> bool) -> bool {
    let spec = format!("{sha}^{{commit}}");
    git_run(
        git,
        Some(mirror),
        &["cat-file", "-t", &spec],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )
    .is_ok_and(|out| String::from_utf8_lossy(&out).trim() == "commit")
}

fn is_ancestor(git: &Path, mirror: &Path, anc: &str, desc: &str, stop: &dyn Fn() -> bool) -> bool {
    git_run(
        git,
        Some(mirror),
        &["merge-base", "--is-ancestor", anc, desc],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )
    .is_ok()
}

fn resolve_merge_base(
    git: &Path,
    mirror: &Path,
    base_sha: &str,
    head_sha: &str,
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    let out = git_run(
        git,
        Some(mirror),
        &["merge-base", base_sha, head_sha],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    let first = String::from_utf8_lossy(&out)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !is_sha(&first) {
        return Err(format!("unexpected merge-base output {first:?}"));
    }
    Ok(first)
}

fn hidden_changed_paths(
    git: &Path,
    mirror: &Path,
    base_sha: &str,
    head_sha: &str,
    skip_paths: &[Regex],
    stop: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    if skip_paths.is_empty() {
        return Ok(Vec::new());
    }
    let paths = changed_paths(git, mirror, base_sha, head_sha, stop)?;
    let mut hidden: BTreeSet<String> = BTreeSet::new();
    for path in paths {
        if skip_paths.iter().any(|re| re.is_match(&path)) {
            hidden.insert(path);
        }
    }
    Ok(hidden.into_iter().collect())
}

fn changed_paths(
    git: &Path,
    mirror: &Path,
    from: &str,
    to: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    let out = git_run(
        git,
        Some(mirror),
        &["diff", "--name-only", "-z", "--no-renames", from, to],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    Ok(split_nul(&out))
}

fn write_filtered_tree(
    git: &Path,
    mirror: &Path,
    commit_sha: &str,
    skip_paths: &[Regex],
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    if skip_paths.is_empty() {
        let out = git_run(
            git,
            Some(mirror),
            &["rev-parse", &format!("{commit_sha}^{{tree}}")],
            &[],
            None,
            GIT_TIMEOUT,
            stop,
        )?;
        let tree = String::from_utf8_lossy(&out).trim().to_string();
        if !is_sha(&tree) {
            return Err(format!("invalid tree sha {tree:?}"));
        }
        return Ok(tree);
    }

    let tmp = tempfile::tempdir().map_err(|e| format!("temp index dir: {e}"))?;
    let empty_wt = tmp.path().join("empty");
    fs::create_dir_all(&empty_wt).map_err(|e| format!("temp worktree: {e}"))?;
    let idx = tmp.path().join("index");
    let env = [
        ("GIT_INDEX_FILE", idx.as_os_str()),
        ("GIT_WORK_TREE", empty_wt.as_os_str()),
    ];

    git_run(
        git,
        Some(mirror),
        &["read-tree", commit_sha],
        &env,
        None,
        GIT_TIMEOUT,
        stop,
    )?;

    let ls = git_run(
        git,
        Some(mirror),
        &["ls-files", "-z"],
        &env,
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    let hidden: Vec<String> = split_nul(&ls)
        .into_iter()
        .filter(|p| skip_paths.iter().any(|re| re.is_match(p)))
        .collect();

    if !hidden.is_empty() {
        let mut stdin_bytes = Vec::new();
        for p in hidden {
            stdin_bytes.extend_from_slice(p.as_bytes());
            stdin_bytes.push(0);
        }
        git_run(
            git,
            Some(mirror),
            &["update-index", "-z", "--force-remove", "--stdin"],
            &env,
            Some(&stdin_bytes),
            GIT_TIMEOUT,
            stop,
        )?;
    }

    let out = git_run(
        git,
        Some(mirror),
        &["write-tree"],
        &env,
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    let tree = String::from_utf8_lossy(&out).trim().to_string();
    if !is_sha(&tree) {
        return Err(format!("write-tree returned {tree:?}"));
    }
    Ok(tree)
}

fn checkout_tree(
    git: &Path,
    mirror: &Path,
    tree_sha: &str,
    dest: &Path,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| format!("clean {}: {e}", dest.display()))?;
    }
    fs::create_dir_all(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;

    let tmp = tempfile::tempdir().map_err(|e| format!("temp checkout dir: {e}"))?;
    let idx = tmp.path().join("index");
    let env = [
        ("GIT_INDEX_FILE", idx.as_os_str()),
        ("GIT_WORK_TREE", dest.as_os_str()),
        ("GIT_LFS_SKIP_SMUDGE", std::ffi::OsStr::new("1")),
    ];

    git_run(
        git,
        Some(mirror),
        &["read-tree", tree_sha],
        &env,
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    git_run(
        git,
        Some(mirror),
        &["-c", "core.symlinks=false", "checkout-index", "-a", "-f"],
        &env,
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    ensure_group_readable(dest)?;
    Ok(())
}

fn ensure_group_readable(dir: &Path) -> Result<(), String> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o750))
        .map_err(|e| format!("chmod {}: {e}", dir.display()))?;
    for entry in fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            ensure_group_readable(&path)?;
        } else if meta.is_file() {
            let mode = meta.permissions().mode();
            let target = if mode & 0o100 != 0 {
                (mode & 0o777) | 0o750
            } else {
                (mode & 0o777) | 0o640
            };
            fs::set_permissions(&path, fs::Permissions::from_mode(target))
                .map_err(|e| format!("chmod {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

fn run_diff(
    git: &Path,
    mirror: &Path,
    from_tree: &str,
    to_tree: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    git_run(
        git,
        Some(mirror),
        &["diff", "--no-color", "--no-ext-diff", from_tree, to_tree],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )
}

fn read_base_rules(
    git: &Path,
    mirror: &Path,
    base_tree: &str,
    visible_changed: &[String],
    stop: &dyn Fn() -> bool,
) -> Result<(String, String), String> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    dirs.insert(String::new());
    for file in visible_changed {
        let mut cur = Path::new(file).parent();
        while let Some(dir) = cur {
            let s = dir.to_string_lossy();
            if !s.is_empty() {
                dirs.insert(s.into_owned());
            }
            cur = dir.parent();
        }
    }

    let mut rule_parts = Vec::new();
    let mut house = String::new();
    for dir in dirs {
        let path = if dir.is_empty() {
            "AGENTS.md".to_string()
        } else {
            format!("{dir}/AGENTS.md")
        };
        let Some(text) = read_regular_blob(git, mirror, base_tree, &path, stop)? else {
            continue;
        };
        let code_review = extract_section(&text, "Code Review Rules");
        if !code_review.is_empty() {
            rule_parts.push(format!("### {path}\n{code_review}"));
        }
        if dir.is_empty() {
            house = extract_section(&text, "House rules");
        }
    }

    Ok((rule_parts.join("\n\n"), house))
}

fn read_regular_blob(
    git: &Path,
    mirror: &Path,
    tree_sha: &str,
    path: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Option<String>, String> {
    let ls = git_run(
        git,
        Some(mirror),
        &["--literal-pathspecs", "ls-tree", "-z", tree_sha, "--", path],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    let entry = String::from_utf8_lossy(&ls);
    let Some(first) = entry.split('\0').next().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some((meta, entry_path)) = first.split_once('\t') else {
        return Ok(None);
    };
    let mut parts = meta.split(' ');
    let mode = parts.next().unwrap_or("");
    let kind = parts.next().unwrap_or("");
    let oid = parts.next().unwrap_or("");
    // Reject symlinks (120000), subtrees (040000), and gitlinks (160000).
    if (mode != "100644" && mode != "100755")
        || kind != "blob"
        || !is_sha(oid)
        || entry_path != path
    {
        return Ok(None);
    }
    let bytes = git_run(
        git,
        Some(mirror),
        &["cat-file", "blob", oid],
        &[],
        None,
        GIT_TIMEOUT,
        stop,
    )?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn extract_section(markdown: &str, heading: &str) -> String {
    let mut fence: Option<char> = None;
    let mut collecting = false;
    let mut stop_level = 0usize;
    let mut out = Vec::new();

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some(ch) = fence {
            if trimmed.starts_with(ch) && trimmed.chars().take_while(|c| *c == ch).count() >= 3 {
                fence = None;
            }
            if collecting {
                out.push(line);
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some('`');
            if collecting {
                out.push(line);
            }
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some('~');
            if collecting {
                out.push(line);
            }
            continue;
        }
        if let Some((level, title)) = parse_heading(trimmed) {
            if collecting && level <= stop_level {
                break;
            }
            if !collecting && title.eq_ignore_ascii_case(heading) {
                collecting = true;
                stop_level = level;
                continue;
            }
        }
        if collecting {
            out.push(line);
        }
    }

    out.join("\n").trim().to_string()
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(char::is_whitespace)?;
    Some((hashes, rest.trim()))
}

fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

fn write_file_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create parent {}: {e}", parent.display()))?;
    }
    fs::write(path, bytes)
        .and_then(|()| fs::set_permissions(path, fs::Permissions::from_mode(0o640)))
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn git_run(
    git: &Path,
    mirror: Option<&Path>,
    args: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
    input: Option<&[u8]>,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(git);
    if let Some(m) = mirror {
        cmd.arg("--git-dir").arg(m);
    }
    cmd.args(["-c", "core.hooksPath=/dev/null"]);
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let until = Instant::now() + timeout;
    let out: Output = output_unless(&mut cmd, input, until, OUTPUT_MAX, stop)
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "git {} exited {}: {}",
            args.join(" "),
            out.status,
            err.trim()
        ));
    }
    Ok(out.stdout)
}

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;
