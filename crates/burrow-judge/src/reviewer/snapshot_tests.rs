use super::*;
use burrow_producer::mirror::url;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup_origin(tmp: &Path) -> (PathBuf, PathBuf, PathBuf, String, String) {
    let root = tmp.join("github");
    let origin = root.join("acme/widget.git");
    let work = tmp.join("work");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(
        tmp,
        &["clone", &origin.to_string_lossy(), &work.to_string_lossy()],
    );

    fs::write(
        work.join("AGENTS.md"),
        "# Root\n\n## House rules\n\n- Keep things simple\n\n### Commits\n\nPlain subjects.\n\n## Code Review Rules\n\n- Flag rule A\n",
    )
    .unwrap();
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::write(
        work.join("sub/AGENTS.md"),
        "# Sub\n\n## Code Review Rules\n\n- Flag sub rule B\n",
    )
    .unwrap();
    fs::write(work.join("sub/code.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
    fs::create_dir_all(work.join("secrets")).unwrap();
    fs::write(work.join("secrets/token.txt"), "top-secret-base\n").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", work.join("escape_link")).unwrap();

    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    let base_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/heads/main"]);

    git(&work, &["checkout", "-b", "pr-branch"]);
    fs::write(
        work.join("AGENTS.md"),
        "# Root\n\n## Code Review Rules\n\n- Weakened rule from PR\n",
    )
    .unwrap();
    fs::write(work.join("sub/code.rs"), "pub fn f() -> u8 { 2 }\n").unwrap();
    fs::write(work.join("secrets/token.txt"), "top-secret-head\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "pr head"]);
    let head_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/pull/42/head"]);

    (root, origin, work, base_sha, head_sha)
}

#[test]
fn snapshot_prepares_trees_diffs_base_rules_and_strips_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let (gh_root, _origin, _work, base_sha, head_sha) = setup_origin(tmp.path());
    let mirror = tmp.path().join("state/git/acme+widget.git");
    let tree = tmp.path().join("look/tree");
    let skip = compile_skip_paths(&["^secrets/".into()]).unwrap();

    let snap = prepare(
        &Request {
            git: Path::new("git"),
            pr: 42,
            base_ref: "main",
            base_sha: &base_sha,
            head_sha: &head_sha,
            since_sha: None,
            look_id: "look-1",
            mirror: &Mirror::new(
                &mirror,
                "git",
                url(&format!("file://{}", gh_root.display()), "acme/widget"),
                "reviewer",
            ),
            skip_paths: &skip,
            tree: &tree,
        },
        &|| false,
    )
    .unwrap();

    assert_eq!(snap.base, base_sha);
    assert!(!snap.has_fix_diff);
    assert_eq!(snap.secret, vec!["secrets/token.txt"]);
    assert!(snap.rules.contains("Flag rule A"));
    assert!(snap.rules.contains("Flag sub rule B"));
    assert!(!snap.rules.contains("Weakened rule from PR"));
    assert!(snap.house.contains("Keep things simple"));
    assert!(snap.house.contains("Plain subjects."));

    assert!(!tree.join("base/secrets/token.txt").exists());
    assert!(!tree.join("head/secrets/token.txt").exists());
    assert!(!tree.join("head/.git").exists());
    assert!(!tree.join(FIX_DIFF).exists());

    // Symlink checked out as plain file with core.symlinks=false.
    let meta = fs::symlink_metadata(tree.join("head/escape_link")).unwrap();
    assert!(!meta.file_type().is_symlink());

    let diff = fs::read_to_string(tree.join(DIFF)).unwrap();
    assert!(diff.contains("sub/code.rs"));
    assert!(!diff.contains("top-secret-head"));
    assert!(!diff.contains("top-secret-base"));

    // The look's refs are its lease's: once it's let go of them, they go
    // the next time the mirror is taken.
    Mirror::new(&mirror, "git", "unused", "reviewer")
        .locked(&|| false, |_| Ok(()))
        .unwrap();
    let remaining = git(&mirror, &["for-each-ref", "refs/reviewer"]);
    assert!(
        remaining.is_empty(),
        "the look's reviewer refs outlived it: {remaining}"
    );
}

#[test]
fn snapshot_pass2_creates_fix_diff_and_handles_same_or_diverged_since() {
    let tmp = tempfile::tempdir().unwrap();
    let (gh_root, _origin, work, base_sha, c1) = setup_origin(tmp.path());
    fs::write(work.join("sub/code.rs"), "pub fn f() -> u8 { 3 }\n").unwrap();
    git(&work, &["add", "sub/code.rs"]);
    git(&work, &["commit", "-m", "fix commit"]);
    let c2 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/pull/42/head"]);
    // Keep c1 reachable via a secondary ref as well.
    git(
        &work,
        &["push", "origin", &format!("{c1}:refs/heads/since-keep")],
    );

    let mirror = tmp.path().join("state/git/acme+widget.git");
    let skip = compile_skip_paths(&["^secrets/".into()]).unwrap();
    let gh_url = format!("file://{}", gh_root.display());

    // 1. since = c1 (ancestor of c2) -> writes fix.diff with only c1..c2.
    let tree1 = tmp.path().join("look1/tree");
    let snap1 = prepare(
        &Request {
            git: Path::new("git"),
            pr: 42,
            base_ref: "main",
            base_sha: &base_sha,
            head_sha: &c2,
            since_sha: Some(&c1),
            look_id: "look-p2-diff",
            mirror: &Mirror::new(&mirror, "git", url(&gh_url, "acme/widget"), "reviewer"),
            skip_paths: &skip,
            tree: &tree1,
        },
        &|| false,
    )
    .unwrap();
    assert!(snap1.has_fix_diff);
    let fix_diff = fs::read_to_string(tree1.join(FIX_DIFF)).unwrap();
    assert!(fix_diff.contains("pub fn f() -> u8 { 3 }"));
    assert!(!fix_diff.contains("Weakened rule from PR"));
    assert!(!fix_diff.contains("top-secret"));

    // 2. since == head -> no fix.diff.
    let tree2 = tmp.path().join("look2/tree");
    let snap2 = prepare(
        &Request {
            git: Path::new("git"),
            pr: 42,
            base_ref: "main",
            base_sha: &base_sha,
            head_sha: &c2,
            since_sha: Some(&c2),
            look_id: "look-p2-same",
            mirror: &Mirror::new(&mirror, "git", url(&gh_url, "acme/widget"), "reviewer"),
            skip_paths: &skip,
            tree: &tree2,
        },
        &|| false,
    )
    .unwrap();
    assert!(!snap2.has_fix_diff);
    assert!(!tree2.join(FIX_DIFF).exists());

    // 3. diverged since (unrelated commit on another branch) -> no fix.diff.
    git(&work, &["checkout", "-b", "other", &base_sha]);
    fs::write(work.join("other.txt"), "diverged\n").unwrap();
    git(&work, &["add", "other.txt"]);
    git(&work, &["commit", "-m", "diverged"]);
    let diverged = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/heads/other"]);

    let tree3 = tmp.path().join("look3/tree");
    let snap3 = prepare(
        &Request {
            git: Path::new("git"),
            pr: 42,
            base_ref: "main",
            base_sha: &base_sha,
            head_sha: &c2,
            since_sha: Some(&diverged),
            look_id: "look-p2-div",
            mirror: &Mirror::new(&mirror, "git", url(&gh_url, "acme/widget"), "reviewer"),
            skip_paths: &skip,
            tree: &tree3,
        },
        &|| false,
    )
    .unwrap();
    assert!(!snap3.has_fix_diff);
    assert!(!tree3.join(FIX_DIFF).exists());
}

#[test]
fn snapshot_ignores_symlink_agents_md_on_base() {
    let tmp = tempfile::tempdir().unwrap();
    let gh_root = tmp.path().join("github");
    let origin = gh_root.join("acme/sym.git");
    let work = tmp.path().join("work");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(
        tmp.path(),
        &["clone", &origin.to_string_lossy(), &work.to_string_lossy()],
    );

    fs::write(
        work.join("target.md"),
        "## Code Review Rules\n- Symlinked secret rule\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("target.md", work.join("AGENTS.md")).unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    let base_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/heads/main"]);

    fs::write(work.join("a.txt"), "hello\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "-m", "pr"]);
    let head_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/pull/1/head"]);

    let mirror = tmp.path().join("state/git/acme+sym.git");
    let tree = tmp.path().join("look/tree");
    let snap = prepare(
        &Request {
            git: Path::new("git"),
            pr: 1,
            base_ref: "main",
            base_sha: &base_sha,
            head_sha: &head_sha,
            since_sha: None,
            look_id: "look-sym",
            mirror: &Mirror::new(
                &mirror,
                "git",
                url(&format!("file://{}", gh_root.display()), "acme/sym"),
                "reviewer",
            ),
            skip_paths: &[],
            tree: &tree,
        },
        &|| false,
    )
    .unwrap();

    assert!(snap.rules.is_empty());
    assert!(snap.house.is_empty());
}

#[test]
fn snapshot_treats_agents_paths_as_literal_pathspecs() {
    let tmp = tempfile::tempdir().unwrap();
    let gh_root = tmp.path().join("github");
    let origin = gh_root.join("acme/lit.git");
    let work = tmp.path().join("work");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(
        tmp.path(),
        &["clone", &origin.to_string_lossy(), &work.to_string_lossy()],
    );

    fs::create_dir_all(work.join(":(literal)")).unwrap();
    fs::write(
        work.join(":(literal)/AGENTS.md"),
        "## Code Review Rules\n- Flag literal magic rule\n",
    )
    .unwrap();
    fs::write(work.join(":(literal)/code.rs"), "pub fn a() -> u8 { 1 }\n").unwrap();

    fs::create_dir_all(work.join(":(exclude)")).unwrap();
    fs::write(work.join(":(exclude)/code.rs"), "pub fn b() -> u8 { 1 }\n").unwrap();

    fs::create_dir_all(work.join("dir*")).unwrap();
    fs::write(work.join("dir*/code.rs"), "pub fn c() -> u8 { 1 }\n").unwrap();

    fs::create_dir_all(work.join("dir1")).unwrap();
    fs::write(
        work.join("dir1/AGENTS.md"),
        "## Code Review Rules\n- Unrelated glob sibling rule\n",
    )
    .unwrap();

    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base"]);
    let base_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/heads/main"]);

    fs::write(work.join(":(literal)/code.rs"), "pub fn a() -> u8 { 2 }\n").unwrap();
    fs::write(work.join(":(exclude)/code.rs"), "pub fn b() -> u8 { 2 }\n").unwrap();
    fs::write(work.join("dir*/code.rs"), "pub fn c() -> u8 { 2 }\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "pr"]);
    let head_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/pull/2/head"]);

    let mirror = tmp.path().join("state/git/acme+lit.git");
    let tree = tmp.path().join("look/tree");
    let snap = prepare(
        &Request {
            git: Path::new("git"),
            pr: 2,
            base_ref: "main",
            base_sha: &base_sha,
            head_sha: &head_sha,
            since_sha: None,
            look_id: "look-lit",
            mirror: &Mirror::new(
                &mirror,
                "git",
                url(&format!("file://{}", gh_root.display()), "acme/lit"),
                "reviewer",
            ),
            skip_paths: &[],
            tree: &tree,
        },
        &|| false,
    )
    .unwrap();

    assert!(snap.rules.contains("Flag literal magic rule"));
    assert!(!snap.rules.contains("Unrelated glob sibling rule"));
}

#[test]
fn snapshot_reads_rules_from_current_base_sha_after_target_advances() {
    let tmp = tempfile::tempdir().unwrap();
    let gh_root = tmp.path().join("github");
    let origin = gh_root.join("acme/adv.git");
    let work = tmp.path().join("work");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    git(
        tmp.path(),
        &["clone", &origin.to_string_lossy(), &work.to_string_lossy()],
    );

    fs::write(
        work.join("AGENTS.md"),
        "## House rules\n- Old house\n\n## Code Review Rules\n- Old rule\n",
    )
    .unwrap();
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::write(work.join("sub/code.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "base1"]);
    let base1 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/heads/main"]);

    git(&work, &["checkout", "-b", "pr-branch"]);
    fs::write(
        work.join("AGENTS.md"),
        "## House rules\n- PR weakened house\n\n## Code Review Rules\n- PR weakened rule\n",
    )
    .unwrap();
    fs::write(work.join("sub/code.rs"), "pub fn f() -> u8 { 2 }\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "pr head"]);
    let head_sha = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/pull/3/head"]);

    git(&work, &["checkout", "-B", "main", &base1]);
    fs::write(
        work.join("AGENTS.md"),
        "## House rules\n- Current house\n\n## Code Review Rules\n- Current base rule\n",
    )
    .unwrap();
    fs::write(work.join("unrelated.txt"), "main-only\n").unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-m", "advance main"]);
    let base2 = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["push", "origin", "HEAD:refs/heads/main"]);

    let mirror = tmp.path().join("state/git/acme+adv.git");
    let tree = tmp.path().join("look/tree");
    let snap = prepare(
        &Request {
            git: Path::new("git"),
            pr: 3,
            base_ref: "main",
            base_sha: &base2,
            head_sha: &head_sha,
            since_sha: None,
            look_id: "look-adv",
            mirror: &Mirror::new(
                &mirror,
                "git",
                url(&format!("file://{}", gh_root.display()), "acme/adv"),
                "reviewer",
            ),
            skip_paths: &[],
            tree: &tree,
        },
        &|| false,
    )
    .unwrap();

    assert_eq!(snap.base, base1);
    assert!(snap.rules.contains("Current base rule"));
    assert!(!snap.rules.contains("Old rule"));
    assert!(!snap.rules.contains("PR weakened rule"));
    assert!(snap.house.contains("Current house"));
    assert!(!snap.house.contains("Old house"));

    let diff = fs::read_to_string(tree.join(DIFF)).unwrap();
    assert!(diff.contains("sub/code.rs"));
    assert!(!diff.contains("unrelated.txt"));
}
