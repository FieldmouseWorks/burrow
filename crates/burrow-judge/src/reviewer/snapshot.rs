//! Prepare an isolated read-only look tree from the repo's bare mirror
//! (burrow-producer's [`Mirror`], which makes and fetches it and holds the
//! look's refs in it by a lease): secret redaction via a temporary git
//! index, symlink & LFS-smudge safety on checkout, optional `fix.diff` for
//! pass-2 reviews, and base-commit `AGENTS.md` extraction (never reading the
//! PR head's own copy).

use regex::Regex;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use burrow_process::output_unless;
use burrow_producer::mirror::{Lease, Mirror, Want};

use crate::reviewer::brief::{BASE, DIFF, FIX_DIFF, HEAD};
use crate::reviewer::config::is_sha;

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_MAX: usize = 64 * 1024 * 1024;

/// Inputs needed to materialize one look's snapshot.
pub struct Request<'a> {
    pub git: &'a Path,
    pub pr: u64,
    pub base_ref: &'a str,
    pub base_sha: &'a str,
    pub head_sha: &'a str,
    pub since_sha: Option<&'a str>,
    pub look_id: &'a str,
    pub mirror: &'a Mirror,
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
    // Held while the snapshot reads the mirror, outside its lock.
    let _lease = fetch(req, stop)?;
    let mirror = req.mirror.dir();

    let merge_base = resolve_merge_base(req.git, mirror, req.base_sha, req.head_sha, stop)?;
    let secret = hidden_changed_paths(
        req.git,
        mirror,
        &merge_base,
        req.head_sha,
        req.skip_paths,
        stop,
    )?;

    let base_tree = write_filtered_tree(req.git, mirror, &merge_base, req.skip_paths, stop)?;
    let head_tree = write_filtered_tree(req.git, mirror, req.head_sha, req.skip_paths, stop)?;

    fs::create_dir_all(req.tree).map_err(|e| format!("create tree {}: {e}", req.tree.display()))?;
    fs::set_permissions(req.tree, fs::Permissions::from_mode(0o750))
        .map_err(|e| format!("chmod tree {}: {e}", req.tree.display()))?;

    let has_fix_diff = match req.since_sha {
        Some(since)
            if since != req.head_sha
                && is_sha(since)
                && commit_exists(req.git, mirror, since, stop)
                && is_ancestor(req.git, mirror, since, req.head_sha, stop) =>
        {
            let since_tree = write_filtered_tree(req.git, mirror, since, req.skip_paths, stop)?;
            let fix_diff = run_diff(req.git, mirror, &since_tree, &head_tree, stop)?;
            write_file_bytes(&req.tree.join(FIX_DIFF), &fix_diff)?;
            true
        }
        _ => false,
    };

    checkout_tree(req.git, mirror, &base_tree, &req.tree.join(BASE), stop)?;
    checkout_tree(req.git, mirror, &head_tree, &req.tree.join(HEAD), stop)?;

    let changes_diff = run_diff(req.git, mirror, &base_tree, &head_tree, stop)?;
    write_file_bytes(&req.tree.join(DIFF), &changes_diff)?;

    let visible_changed = changed_paths(req.git, mirror, &base_tree, &head_tree, stop)?;
    let rules_tree = if req.base_sha == merge_base {
        base_tree.clone()
    } else {
        write_filtered_tree(req.git, mirror, req.base_sha, req.skip_paths, stop)?
    };
    let (rules, house) = read_base_rules(req.git, mirror, &rules_tree, &visible_changed, stop)?;

    Ok(Snapshot {
        base: merge_base,
        rules,
        house,
        secret,
        has_fix_diff,
    })
}

/// The look's commits in the repo's mirror, each under a ref of the look's
/// own that the returned lease holds: the base and the head, which the look
/// can't go without, and the base branch, the PR's ref and `since_sha` as
/// well as GitHub still has them, which a look goes on without.
fn fetch(req: &Request, stop: &dyn Fn() -> bool) -> Result<Lease, String> {
    let id = req.look_id;
    req.mirror.locked(stop, |m| {
        let mut lease = Lease::new();
        if is_safe_branch_ref(req.base_ref) {
            let name = format!("refs/heads/{}", req.base_ref);
            let leaf = format!("{id}-baseref");
            let _ = m.fetch(
                &mut lease,
                &[Want::Ref {
                    name: &name,
                    leaf: &leaf,
                }],
            );
        }
        // GitHub keeps a PR's head as refs/pull/N/head, and can lose it.
        let name = format!("refs/pull/{}/head", req.pr);
        let leaf = format!("{id}-pr");
        let _ = m.fetch(
            &mut lease,
            &[Want::Ref {
                name: &name,
                leaf: &leaf,
            }],
        );
        let (base, head) = (format!("{id}-base"), format!("{id}-head"));
        m.fetch(
            &mut lease,
            &[
                Want::Commit {
                    sha: req.base_sha,
                    leaf: &base,
                },
                Want::Commit {
                    sha: req.head_sha,
                    leaf: &head,
                },
            ],
        )?;
        if let Some(since) = req.since_sha
            && since != req.head_sha
            && is_sha(since)
        {
            // A since commit GitHub no longer has gives no fix diff.
            let leaf = format!("{id}-since");
            let _ = m.fetch(
                &mut lease,
                &[Want::Commit {
                    sha: since,
                    leaf: &leaf,
                }],
            );
        }
        Ok(lease)
    })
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
