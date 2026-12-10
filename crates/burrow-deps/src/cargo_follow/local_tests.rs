//! What the clones' tests (tests/cargo_follow_clones.rs) can't reach from outside: the
//! lock's turns, the names a clone may have, what a killed git left, and the
//! config every bounded program gives its git, cargo's included.

use super::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Barrier, mpsc};
use std::thread;

fn sh(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn commit(dir: &Path, files: &[(&str, &str)]) -> String {
    for (path, text) in files {
        fs::write(dir.join(path), text).unwrap();
    }
    sh(dir, &["add", "-A"]);
    sh(dir, &["commit", "-q", "-m", "c"]);
    sh(dir, &["rev-parse", "HEAD"])
}

/// `f`, failed if it hasn't ended within `limit` rather than waited on.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("it didn't end within {limit:?}"))
}

/// `f` on `n` threads let go of at once: what each returned, failed if
/// they haven't all ended within a minute rather than waited on.
fn at_once<T: Send + 'static>(n: usize, f: impl Fn() -> T + Send + Sync + 'static) -> Vec<T> {
    let f = Arc::new(f);
    within(Duration::from_secs(60), move || {
        let start = Arc::new(Barrier::new(n));
        let threads: Vec<_> = (0..n)
            .map(|_| {
                let (f, start) = (Arc::clone(&f), Arc::clone(&start));
                thread::spawn(move || {
                    start.wait();
                    f()
                })
            })
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    })
}

#[test]
fn two_holders_of_one_clone_take_turns() {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let spans = at_once(2, move || {
        Work::new(dir.path().to_path_buf())
            .held(Kind::Follower, "sam/home", |_| {
                let from = Instant::now();
                thread::sleep(Duration::from_millis(300));
                Ok((from, Instant::now()))
            })
            .unwrap()
    });
    let (a, b) = (spans[0], spans[1]);
    assert!(a.1 <= b.0 || b.1 <= a.0, "they overlapped: {a:?} {b:?}");
}

#[test]
fn only_owner_name_is_a_repo_with_a_clone() {
    for bad in [
        "", "sam", "sam/", "/up", "sam/up/x", "../up", "sam/..", "sam/u p",
    ] {
        assert!(!plain_repo(bad), "{bad:?}");
    }
    for good in ["sam/up", "Sam/Up.rs", "sam/.github", "o-1/x_y"] {
        assert!(plain_repo(good), "{good:?}");
    }
}

#[test]
fn what_a_killed_git_left_is_cleared_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path();
    for d in ["refs/heads", "objects/pack", "objects/ab", "info"] {
        fs::create_dir_all(git_dir.join(d)).unwrap();
    }
    let left = [
        "index.lock",
        "config.lock",
        "refs/heads/main.lock",
        "objects/pack/tmp_pack_1",
        "objects/ab/tmp_obj_2",
    ];
    let kept = [
        "HEAD",
        "packed-refs",
        "refs/heads/main",
        "objects/pack/pack-1.pack",
        "objects/ab/cdef",
        "info/tmp_not_an_object",
    ];
    for f in left.iter().chain(&kept) {
        fs::write(git_dir.join(f), "").unwrap();
    }
    assert_eq!(clear_killed(git_dir).unwrap(), left.len());
    for f in left {
        assert!(!git_dir.join(f).exists(), "{f} is still there");
    }
    for f in kept {
        assert!(git_dir.join(f).exists(), "{f} went");
    }
}

#[test]
fn the_git_cargo_fetches_through_runs_its_maintenance_in_the_foreground() {
    let dir = tempfile::tempdir().unwrap();
    // A crate in a git repo, and a crate that depends on it at a rev, by its
    // URL: cargo fetches it with git, as the bump's cargo does an upstream.
    let dep = dir.path().join("dep");
    fs::create_dir_all(dep.join("src")).unwrap();
    sh(&dep, &["init", "-q"]);
    let rev = commit(
        &dep,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", ""),
        ],
    );
    let home = dir.path().join("home");
    fs::create_dir_all(home.join("src")).unwrap();
    fs::write(home.join("src/lib.rs"), "").unwrap();
    let manifest = home.join("Cargo.toml");
    fs::write(
        &manifest,
        format!(
            "[package]\nname = \"home\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\ndep = {{ git = \"file://{}\", rev = \"{rev}\" }}\n",
            dep.display()
        ),
    )
    .unwrap();
    // Every git cargo starts writes what it ran and the config it read; and
    // cargo may fetch, whatever the build running the test says.
    let trace = dir.path().join("trace.json");
    let mut cmd = update_lock(&home, &manifest, &dir.path().join("cargo-home"));
    cmd.env("GIT_TRACE2_EVENT", &trace)
        .env(
            "GIT_TRACE2_CONFIG_PARAMS",
            "maintenance.autoDetach,gc.autoDetach",
        )
        .env("CARGO_NET_OFFLINE", "false");
    cargo_update(&mut cmd, &Bounds::default()).unwrap();
    assert!(home.join("Cargo.lock").is_file());
    // Each git process: what it ran, and the config it read.
    let mut ran: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut read: BTreeMap<(String, String), String> = BTreeMap::new();
    for line in fs::read_to_string(&trace).unwrap().lines() {
        let event: serde_json::Value = serde_json::from_str(line).unwrap();
        let sid = event["sid"].as_str().unwrap_or_default().to_owned();
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_owned();
        match event["event"].as_str() {
            Some("start") => {
                let argv = event["argv"].as_array().into_iter().flatten();
                ran.insert(
                    sid,
                    argv.filter_map(|a| a.as_str().map(str::to_owned)).collect(),
                );
            }
            Some("def_param") => {
                read.insert((sid, text("param")), text("value"));
            }
            _ => {}
        }
    }
    let named = |argv: &[String], word: &str| argv.iter().any(|a| a == word);
    let fetches: Vec<_> = ran
        .iter()
        .filter(|(_, argv)| named(argv, "fetch") || named(argv, "maintenance") || named(argv, "gc"))
        .collect();
    assert!(
        fetches.iter().any(|(_, argv)| named(argv, "fetch")),
        "cargo fetched with git: {ran:?}"
    );
    for (sid, argv) in fetches {
        for key in ["maintenance.autodetach", "gc.autodetach"] {
            assert_eq!(
                read.get(&(sid.clone(), key.to_owned())).map(String::as_str),
                Some("false"),
                "{argv:?} read {key} as {read:?}"
            );
        }
    }
}

#[test]
fn the_config_a_bounded_program_gives_its_git_comes_after_what_it_was_given() {
    // As the machine's App gives its credential helper: what the
    // environment already gives every git stays, and this comes after it.
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        "git config --get user.name; git config --get maintenance.autoDetach; \
         git config --get gc.autoDetach",
    ])
    .env("GIT_CONFIG_COUNT", "1")
    .env("GIT_CONFIG_KEY_0", "user.name")
    .env("GIT_CONFIG_VALUE_0", "kept");
    let out = bounded(&mut cmd, &Bounds::default(), Duration::from_secs(20)).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "kept\nfalse\nfalse\n");
    // A count git couldn't read is refused, not counted over.
    let mut cmd = Command::new("true");
    cmd.env("GIT_CONFIG_COUNT", "many");
    let err = bounded(&mut cmd, &Bounds::default(), Duration::from_secs(20)).unwrap_err();
    assert!(err.contains("isn't a count"), "{err}");
}
