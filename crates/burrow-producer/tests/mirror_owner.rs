//! burrow-producer's `mirror` is the one place a producer makes a bare
//! mirror, fetches into one or copies one: no other code in the workspace
//! but what's named here, each with why it isn't a producer's mirror,
//! spawns `git fetch`, `git init --bare` or `git clone --mirror`.
use std::fs;
use std::path::{Path, PathBuf};

/// Code outside the mirror module that names a fetch, a bare init or a
/// mirror clone, from the workspace's root, and why that's no producer's
/// mirror. A file that stops naming one goes from here too.
const NOT_MIRRORS: &[(&str, &str)] = &[
    (
        "burrow-producer/src/mirror.rs",
        "the mirror module itself, their one owner",
    ),
    (
        "burrow-agent/src/git_config.rs",
        "`fetch` is a key of a sandbox clone's git config (remote.NAME.fetch), not a git it runs",
    ),
    (
        "burrow-agent/src/main.rs",
        "`fetch` is burrow-agent's own subcommand, which copies a sandbox's work out",
    ),
    (
        "burrow-agent/src/plugin/workspace.rs",
        "runs burrow-agent's own `fetch` subcommand",
    ),
    (
        "burrow-agent/src/save.rs",
        "saving a sandbox's work: a scratch bare repo borrowing its clone's objects, fetched from on local disk into the project: no network, no mirror",
    ),
    (
        "burrow-fix/src/brief.rs",
        "words of a fix job's brief, which its session reads: nothing it runs",
    ),
    (
        "burrow-update/src/follow.rs",
        "HOST-update's own checkout of the machine's flake, which fetches its origin's main",
    ),
    (
        "burrow-update/src/push.rs",
        "HOST-update's own checkout of the machine's flake, which fetches its origin's main",
    ),
    (
        "burrow-update/src/run.rs",
        "HOST-update's own checkout of the machine's flake, which fetches its origin's main",
    ),
    (
        "burrow-update/src/train.rs",
        "HOST-update's own checkout of the machine's flake, which fetches a train PR's branch",
    ),
    (
        "burrow-deps/src/cargo_follow/local.rs",
        "cargo-follow's own clones of an upstream and its follower, kept between its passes; not a producer's, and its fetches have no stall bound of their own (its unit's deadline is theirs)",
    ),
];

/// What in a file's code (its comments aside) says it spawns one.
fn names_one(code: &str) -> bool {
    let has = |s: &str| code.contains(s);
    has("\"fetch\"")
        || has("git fetch")
        || (has("\"init\"") && has("\"--bare\""))
        || has("init --bare")
        || has("\"--mirror\"")
        || has("clone --mirror")
}

/// A file's code: its lines but comments, up to an inline test module.
fn code(text: &str) -> String {
    let mut out = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if t == "#[cfg(test)]"
            && lines
                .peek()
                .is_some_and(|n| n.trim_start().starts_with("mod ") && n.trim_end().ends_with('{'))
        {
            break;
        }
        if t.starts_with("//") {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Whether `rel` (from a crate's root) is tests: an integration test, a
/// test module's file or folder.
fn tests(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == "tests")
        || rel
            .file_name()
            .is_some_and(|n| n == "tests.rs" || n.to_string_lossy().ends_with("_tests.rs"))
}

fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            walk(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn no_code_but_the_mirror_module_makes_fetches_into_or_copies_a_bare_mirror() {
    let root = burrow_test::manifest_dir!().parent().unwrap();
    let mut files = Vec::new();
    for krate in fs::read_dir(root).unwrap() {
        let krate = krate.unwrap().path();
        if krate.join("Cargo.toml").is_file() && krate.join("src").is_dir() {
            walk(&krate.join("src"), &mut files);
        }
    }
    let mut named = Vec::new();
    let mut read = Vec::new();
    for file in files {
        let rel = file.strip_prefix(root).unwrap().to_path_buf();
        let in_crate: PathBuf = rel.components().skip(1).collect();
        if tests(&in_crate) {
            continue;
        }
        let rel = rel.to_string_lossy().into_owned();
        if names_one(&code(&fs::read_to_string(&file).unwrap())) {
            named.push(rel.clone());
        }
        read.push(rel);
    }
    // It read the workspace: the producers' code, and the module's own.
    for producer in [
        "burrow-proof/src/producer.rs",
        "burrow-judge/src/look.rs",
        "burrow-judge/src/reviewer/snapshot.rs",
        "burrow-producer/src/mirror.rs",
    ] {
        assert!(read.iter().any(|r| r == producer), "{producer} wasn't read");
    }
    let listed: Vec<&str> = NOT_MIRRORS.iter().map(|(f, _)| *f).collect();
    let unlisted: Vec<&String> = named
        .iter()
        .filter(|n| !listed.contains(&n.as_str()))
        .collect();
    assert!(
        unlisted.is_empty(),
        "only burrow-producer's mirror module fetches into, makes or copies a bare mirror \
         (crates/burrow-producer/src/mirror.rs); these do it themselves: {unlisted:?}"
    );
    let stale: Vec<&&str> = listed
        .iter()
        .filter(|l| !named.iter().any(|n| n == *l))
        .collect();
    assert!(
        stale.is_empty(),
        "these no longer name one: take them off NOT_MIRRORS: {stale:?}"
    );
}
