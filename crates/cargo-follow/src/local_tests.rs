use super::*;
use crate::manifest::Rules;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Barrier, mpsc};
use std::thread;

const UP: &str = "sam/up";
const HOME: &str = "sam/home";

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

/// A GitHub on the disk, with the upstream at two commits and the follower
/// at one, and the machine's clones of them in `work`.
struct Fixture {
    dir: tempfile::TempDir,
    /// The upstream's two commits.
    pin: String,
    head: String,
    /// The follower's.
    base: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let up = dir.path().join("gh").join(UP);
        let home = dir.path().join("gh").join(HOME);
        for repo in [&up, &home] {
            fs::create_dir_all(repo).unwrap();
            sh(repo, &["init", "-q"]);
        }
        let pin = commit(&up, &[("lib.rs", "pub fn f() {}\n")]);
        let head = commit(&up, &[("lib.rs", "pub fn f() -> u8 { 1 }\n")]);
        // A manifest with no pin on the upstream, so a bump goes as far as
        // moving it (past every git it runs) and stops there; and a tracked
        // Cargo.lock, which is no git's lock.
        let base = commit(
            &home,
            &[("Cargo.toml", "[workspace]\n"), ("Cargo.lock", "# lock\n")],
        );
        Fixture {
            dir,
            pin,
            head,
            base,
        }
    }

    fn gh(&self) -> String {
        self.dir.path().join("gh").to_string_lossy().into_owned()
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    /// The machine's clones, fetched from `github`, in bounds a test
    /// waits out.
    fn work(&self, github: &str) -> Work {
        Work {
            root: self.root(),
            github: github.into(),
            bounds: Bounds {
                stall: Duration::from_secs(1),
                fetch: Duration::from_secs(20),
                lock: Duration::from_secs(20),
                local: Duration::from_secs(20),
            },
        }
    }

    fn follow(&self) -> Follow {
        Follow {
            url: "https://github.com/sam/up".into(),
            upstream: UP.into(),
            rules: Rules::default(),
            pin: self.pin.clone(),
            deps: vec!["up".into()],
        }
    }

    fn clone_of(&self, kind: Kind, repo: &str) -> PathBuf {
        self.work("").place(kind, repo).unwrap().clone
    }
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

/// A remote at 127.0.0.1 that hands each connection, its request read, to
/// `answer` on a thread of its own: its URL.
fn remote(answer: impl Fn(TcpStream) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let answer = Arc::clone(&answer);
            thread::spawn(move || {
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                answer(conn);
            });
        }
    });
    url
}

/// Whether the clone is a repository git finds nothing wrong in.
fn sound(git_dir: &Path) -> bool {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["fsck", "--no-progress", "--no-dangling"])
        .output()
        .unwrap();
    if !out.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
    }
    out.status.success()
}

#[test]
fn an_upstreams_changes_come_from_its_clone_made_once_and_kept() {
    let fx = Fixture::new();
    let mut work = fx.work(&fx.gh());
    let f = fx.follow();
    assert_eq!(
        work.changes(&f, &fx.pin, &fx.head).unwrap(),
        vec!["lib.rs".to_string()]
    );
    let clone = fx.clone_of(Kind::Upstream, UP);
    assert_eq!(sh(&clone, &["rev-parse", "--is-bare-repository"]), "true");
    assert_eq!(
        work.changes(&f, &fx.pin, &fx.pin).unwrap(),
        Vec::<String>::new()
    );
    assert!(sound(&clone));
}

#[test]
fn a_fetch_that_hears_nothing_gives_up_at_its_stall_bound() {
    let fx = Fixture::new();
    // Says nothing to the request, and holds the connection until it's
    // dropped.
    let silent = remote(|mut conn| {
        let mut buf = [0; 4096];
        while conn.read(&mut buf).is_ok_and(|n| n > 0) {}
    });
    let mut work = fx.work(&silent);
    let (f, pin, head) = (fx.follow(), fx.pin.clone(), fx.head.clone());
    let started = Instant::now();
    let err = within(Duration::from_secs(60), move || {
        work.changes(&f, &pin, &head).unwrap_err()
    });
    // git gave it up itself, at a second of nothing, well before the
    // fetch's own bound would have killed it.
    assert!(err.contains("too slow"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(15), "{err}");
    // And the clone it was fetching into is whole: the next fetch fills it.
    let mut work = fx.work(&fx.gh());
    assert_eq!(
        work.changes(&fx.follow(), &fx.pin, &fx.head).unwrap(),
        vec!["lib.rs".to_string()]
    );
    assert!(sound(&fx.clone_of(Kind::Upstream, UP)));
}

#[test]
fn a_fetch_that_never_ends_is_killed_at_its_bound_with_every_git_it_started() {
    let fx = Fixture::new();
    // Answers, then trickles its answer out forever: only the fetch's own
    // bound ends it, its stall bound past it (so no pause in the trickle,
    // however loaded the machine, ends it first). The connection is held by
    // git's transport helper, a process the fetch starts: it's closed once
    // a write fails.
    let (closed_tx, closed) = mpsc::channel();
    let trickle = remote(move |mut conn| {
        let head = "HTTP/1.1 200 OK\r\n\
                    Content-Type: application/x-git-upload-pack-advertisement\r\n\
                    Transfer-Encoding: chunked\r\n\r\n";
        let mut said = conn.write_all(head.as_bytes());
        while said.is_ok() {
            thread::sleep(Duration::from_millis(50));
            said = conn.write_all(b"1\r\n#\r\n").and_then(|()| conn.flush());
        }
        let _ = closed_tx.send(Instant::now());
    });
    let mut work = fx.work(&trickle);
    work.bounds.fetch = Duration::from_secs(2);
    work.bounds.stall = Duration::from_secs(60);
    let (f, pin, head) = (fx.follow(), fx.pin.clone(), fx.head.clone());
    let started = Instant::now();
    let err = within(Duration::from_secs(60), move || {
        work.changes(&f, &pin, &head).unwrap_err()
    });
    let ended = Instant::now();
    assert!(err.contains("time limit"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(15), "{err}");
    // Its helper went with it: nothing of it still reads from the remote.
    let at = closed
        .recv_timeout(Duration::from_secs(5))
        .expect("the fetch's transport helper outlived it");
    assert!(at < ended + Duration::from_secs(5));
    // The lock was let go of, and the clone is whole: the next fetch takes
    // it at once and fills it.
    let mut work = fx.work(&fx.gh());
    work.bounds.lock = Duration::from_millis(500);
    assert_eq!(
        work.changes(&fx.follow(), &fx.pin, &fx.head).unwrap(),
        vec!["lib.rs".to_string()]
    );
    assert!(sound(&fx.clone_of(Kind::Upstream, UP)));
}

#[test]
fn a_remote_that_asks_for_a_password_is_refused_never_asked_on_a_terminal() {
    let fx = Fixture::new();
    let locked = remote(|mut conn| {
        let _ = conn.write_all(
            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"\r\n\
              Content-Length: 0\r\nConnection: close\r\n\r\n",
        );
    });
    let mut work = fx.work(&locked);
    let (f, pin, head) = (fx.follow(), fx.pin.clone(), fx.head.clone());
    let err = within(Duration::from_secs(60), move || {
        work.changes(&f, &pin, &head).unwrap_err()
    });
    assert!(err.contains("terminal prompts disabled"), "{err}");
}

#[test]
fn a_clone_waits_for_its_lock_and_gives_up_at_its_bound() {
    let fx = Fixture::new();
    let mut work = fx.work(&fx.gh());
    work.bounds.lock = Duration::from_millis(300);
    let place = work.place(Kind::Upstream, UP).unwrap();
    fs::create_dir_all(place.lock.parent().unwrap()).unwrap();
    let other = burrow_process::lock::open_exclusive(&place.lock, Duration::from_secs(1)).unwrap();
    let err = work.changes(&fx.follow(), &fx.pin, &fx.head).unwrap_err();
    assert!(err.contains("lock"), "{err}");
    assert!(!place.clone.exists(), "nothing touched the clone");
    drop(other);
    assert_eq!(
        work.changes(&fx.follow(), &fx.pin, &fx.head).unwrap(),
        vec!["lib.rs".to_string()]
    );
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
    let fx = Arc::new(Fixture::new());
    let spans = at_once(2, move || {
        fx.work("")
            .held(Kind::Follower, HOME, |_| {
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
fn passes_at_once_on_one_clone_each_get_their_answer_and_leave_it_whole() {
    let fx = Arc::new(Fixture::new());
    let each = Arc::clone(&fx);
    let answers = at_once(6, move || {
        each.work(&each.gh())
            .changes(&each.follow(), &each.pin, &each.head)
    });
    for answer in answers {
        assert_eq!(answer.unwrap(), vec!["lib.rs".to_string()]);
    }
    assert!(sound(&fx.clone_of(Kind::Upstream, UP)));
}

#[test]
fn a_clone_a_killed_init_left_half_made_is_made_again() {
    let fx = Fixture::new();
    let mut work = fx.work(&fx.gh());
    let upstream = work.place(Kind::Upstream, UP).unwrap();
    let follower = work.place(Kind::Follower, HOME).unwrap();
    // A directory with no repository in it at each clone's name, as an
    // init killed before it wrote one left; and what one cut short left
    // aside.
    fs::create_dir_all(&upstream.clone).unwrap();
    fs::create_dir_all(follower.clone.join(".git")).unwrap();
    fs::create_dir_all(&upstream.aside).unwrap();
    fs::write(upstream.aside.join("HEAD"), "half\n").unwrap();
    assert_eq!(
        work.changes(&fx.follow(), &fx.pin, &fx.head).unwrap(),
        vec!["lib.rs".to_string()]
    );
    assert!(sound(&upstream.clone));
    assert!(!upstream.aside.exists());
    let err = work
        .bump(HOME, &fx.base, "Cargo.toml", &fx.follow(), &fx.head)
        .unwrap_err();
    assert!(err.contains("no dependency takes"), "{err}");
    assert_eq!(sh(&follower.clone, &["rev-parse", "HEAD"]), fx.base);
}

#[test]
fn a_checkout_a_killed_git_left_locked_is_unlocked_by_the_next_pass() {
    let fx = Fixture::new();
    let mut work = fx.work(&fx.gh());
    let bump = |work: &mut Work| {
        work.bump(HOME, &fx.base, "Cargo.toml", &fx.follow(), &fx.head)
            .unwrap_err()
    };
    let err = bump(&mut work);
    assert!(err.contains("no dependency takes"), "{err}");
    // What a checkout and a fetch killed partway leave: the index's lock,
    // HEAD's, a ref's, and a pack half written.
    let clone = fx.clone_of(Kind::Follower, HOME);
    let git_dir = clone.join(".git");
    fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    for left in [
        "index.lock",
        "HEAD.lock",
        "refs/heads/main.lock",
        "objects/pack/tmp_pack_x",
    ] {
        fs::write(git_dir.join(left), "").unwrap();
    }
    let err = bump(&mut work);
    assert!(err.contains("no dependency takes"), "{err}");
    for left in ["index.lock", "HEAD.lock", "refs/heads/main.lock"] {
        assert!(!git_dir.join(left).exists(), "{left} is still there");
    }
    assert!(!git_dir.join("objects/pack/tmp_pack_x").exists());
    // The work tree is no git's: its Cargo.lock is the follower's own.
    assert_eq!(
        fs::read_to_string(clone.join("Cargo.lock")).unwrap(),
        "# lock\n"
    );
    assert!(sound(&git_dir));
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
fn a_repo_that_isnt_owner_name_has_no_clone() {
    for bad in [
        "", "sam", "sam/", "/up", "sam/up/x", "../up", "sam/..", "sam/u p",
    ] {
        assert!(!plain_repo(bad), "{bad:?}");
    }
    for good in ["sam/up", "Sam/Up.rs", "sam/.github", "o-1/x_y"] {
        assert!(plain_repo(good), "{good:?}");
    }
    let fx = Fixture::new();
    let mut f = fx.follow();
    f.upstream = "../../up".into();
    let err = fx
        .work(&fx.gh())
        .changes(&f, &fx.pin, &fx.head)
        .unwrap_err();
    assert!(err.contains("OWNER/NAME"), "{err}");
    assert!(!fx.root().exists());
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
