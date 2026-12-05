//! A producer's bare mirror (burrow-producer's `mirror`), with real git:
//! first use from processes at once, a mirror a killed `init` left, a fetch
//! GitHub leaves hanging, and refs no request holds any more.
//!
//! Some tests run this binary again as other processes (`child`), which
//! does nothing unless it's told what to do.
use burrow_producer::mirror::{Bounds, Lease, Mirror, Want, url};
use std::io::Read as _;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const REPO: &str = "acme/widget";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// GitHub's copy of `REPO` under `dir/github`, with a base and a head on
/// it: GitHub's root, the base and the head.
fn origin(dir: &Path) -> (String, String, String) {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    std::fs::write(work.join("README"), "base\n").unwrap();
    git(&work, &["add", "README"]);
    git(&work, &["commit", "-qm", "base"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("README"), "head\n").unwrap();
    git(&work, &["commit", "-qam", "head"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    let bare = dir.join("github").join(format!("{REPO}.git"));
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    git(
        dir,
        &["clone", "-q", "--bare", "work", bare.to_str().unwrap()],
    );
    git(&bare, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let github = format!("file://{}", dir.join("github").display());
    (github, base, head)
}

fn at(state: &Path) -> PathBuf {
    state.join("git").join(format!("{REPO}.git"))
}

fn mirror(state: &Path, github: &str, ns: &str) -> Mirror {
    Mirror::new(at(state), "git", url(github, REPO), ns)
}

/// The refs under `prefix` in the bare repo at `dir`.
fn refs(dir: &Path, prefix: &str) -> Vec<String> {
    let out = git(dir, &["for-each-ref", "--format=%(refname)", prefix]);
    out.lines().map(str::to_owned).collect()
}

fn whole(dir: &Path) -> bool {
    Command::new("git")
        .arg("--git-dir")
        .arg(dir)
        .args(["rev-parse", "--is-bare-repository"])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

/// This test binary as another process, running `child` with `env`.
fn spawn_child(env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["child", "--exact", "--nocapture", "--test-threads=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.spawn().unwrap()
}

fn finished(mut child: Child) -> Result<(), String> {
    let status = child.wait().unwrap();
    let mut said = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    if status.success() { Ok(()) } else { Err(said) }
}

/// As another process: once `CHILD_GO` exists, `fetch` wants the base and
/// the head in the mirror at `CHILD_STATE`; `hold` holds a lease on the
/// head until `CHILD_GO` is gone, having said so in `CHILD_HELD`.
#[test]
fn child() {
    let Ok(what) = std::env::var("CHILD") else {
        return;
    };
    let var = |k: &str| std::env::var(k).unwrap();
    let (state, github, go) = (
        PathBuf::from(var("CHILD_STATE")),
        var("CHILD_GITHUB"),
        PathBuf::from(var("CHILD_GO")),
    );
    let (base, head) = (var("CHILD_BASE"), var("CHILD_HEAD"));
    let m = mirror(&state, &github, &var("CHILD_NS"));
    match what.as_str() {
        "fetch" => {
            while !go.exists() {
                thread::sleep(Duration::from_millis(1));
            }
            let lease = m
                .locked(&|| false, |m| {
                    let mut lease = Lease::new();
                    m.fetch(
                        &mut lease,
                        &[
                            Want::Commit {
                                sha: &head,
                                leaf: &head,
                            },
                            Want::Commit {
                                sha: &base,
                                leaf: &base,
                            },
                        ],
                    )?;
                    assert_eq!(m.tree(&head)?.len(), 40);
                    Ok(lease)
                })
                .unwrap();
            drop(lease);
        }
        "hold" => {
            let _lease = m
                .locked(&|| false, |m| {
                    let mut lease = Lease::new();
                    m.fetch(
                        &mut lease,
                        &[Want::Commit {
                            sha: &head,
                            leaf: &head,
                        }],
                    )?;
                    Ok(lease)
                })
                .unwrap();
            std::fs::write(var("CHILD_HELD"), b"").unwrap();
            while go.exists() {
                thread::sleep(Duration::from_millis(5));
            }
        }
        other => panic!("no child does {other}"),
    }
}

#[test]
fn first_use_from_many_processes_at_once_makes_one_mirror_and_every_fetch_gets_its_commits() {
    let dir = tempfile::tempdir().unwrap();
    let (github, base, head) = origin(dir.path());
    let mut failed = Vec::new();
    for round in 0..8 {
        let state = dir.path().join(format!("state{round}"));
        let go = dir.path().join(format!("go{round}"));
        let children: Vec<Child> = (0..6)
            .map(|_| {
                spawn_child(&[
                    ("CHILD", "fetch"),
                    ("CHILD_STATE", state.to_str().unwrap()),
                    ("CHILD_GITHUB", &github),
                    ("CHILD_GO", go.to_str().unwrap()),
                    ("CHILD_BASE", &base),
                    ("CHILD_HEAD", &head),
                    ("CHILD_NS", "judge"),
                ])
            })
            .collect();
        thread::sleep(Duration::from_millis(200));
        std::fs::write(&go, b"").unwrap();
        for child in children {
            if let Err(said) = finished(child) {
                failed.push(format!("round {round}: {said}"));
            }
        }
        assert!(whole(&at(&state)), "round {round} left no whole mirror");
    }
    assert!(
        failed.is_empty(),
        "{} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// What's at a mirror's name before it's taken, made from a whole one.
type Make = fn(&Path, &Path);

#[test]
fn a_mirror_a_killed_init_left_is_made_again_and_its_leftovers_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let (github, base, head) = origin(dir.path());
    let full = dir.path().join("full.git");
    git(
        dir.path(),
        // No template: its sample hooks are executables, which fixtures
        // don't copy, and nothing a mirror needs.
        &[
            "init",
            "-q",
            "--bare",
            "--template=",
            full.to_str().unwrap(),
        ],
    );
    // As `init --bare` in place leaves a mirror when it's killed partway:
    // nothing but its HEAD, or all but its config.
    let partial: [(&str, Make); 4] = [
        // A whole one, as a killed `init` beside it leaves it.
        ("a whole one", |full, m| copy_dir(full, m)),
        ("an empty folder", |_, _| {}),
        ("only a HEAD", |full, m| {
            burrow_test::copy_file(full.join("HEAD"), m.join("HEAD"));
        }),
        ("no config", |full, m| {
            for d in ["objects", "refs"] {
                copy_dir(&full.join(d), &m.join(d));
            }
            burrow_test::copy_file(full.join("HEAD"), m.join("HEAD"));
        }),
    ];
    for (what, make) in partial {
        let state = dir.path().join(what.replace(' ', "-"));
        let m = mirror(&state, &github, "proof");
        std::fs::create_dir_all(m.dir()).unwrap();
        make(&full, m.dir());
        // And what a killed `init` beside it left.
        let left = m.dir().with_file_name(".widget.git.init-1-2");
        std::fs::create_dir_all(left.join("objects")).unwrap();
        let got = m.locked(&|| false, |m| {
            let mut lease = Lease::new();
            m.fetch(
                &mut lease,
                &[
                    Want::Commit {
                        sha: &head,
                        leaf: &head,
                    },
                    Want::Commit {
                        sha: &base,
                        leaf: &base,
                    },
                ],
            )?;
            m.tree(&head)
        });
        assert!(got.is_ok(), "{what}: {got:?}");
        assert!(whole(m.dir()), "{what}");
        assert!(!left.exists(), "{what}: a killed init's leftover stayed");
    }
}

#[test]
fn a_mirror_that_couldnt_be_checked_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let m = Mirror::new(
        at(&state),
        dir.path().join("no-git"),
        url("file:///nowhere", REPO),
        "proof",
    );
    std::fs::create_dir_all(m.dir()).unwrap();
    std::fs::write(m.dir().join("kept"), b"").unwrap();
    let got = m.locked(&|| false, |_| Ok(()));
    assert!(got.is_err());
    assert!(
        m.dir().join("kept").exists(),
        "a check that couldn't run deleted the mirror"
    );
}

/// A fetch from a GitHub that takes the connection and says nothing,
/// with `bounds`, on a thread: what it came to and how long it took, or
/// none if it hadn't ended by `wait`.
fn hung_fetch(
    state: &Path,
    git: &Path,
    github: &str,
    bounds: Bounds,
    wait: Duration,
) -> Option<(Result<(), String>, Duration)> {
    let m = Mirror::new(at(state), git, url(github, REPO), "judge").with_bounds(bounds);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let started = Instant::now();
        let got = m.locked(&|| false, |m| {
            let mut lease = Lease::new();
            m.fetch(
                &mut lease,
                &[Want::Ref {
                    name: "refs/heads/main",
                    leaf: "main",
                }],
            )
        });
        let _ = tx.send((got, started.elapsed()));
    });
    rx.recv_timeout(wait).ok()
}

fn silent_github() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut held = Vec::new();
        for conn in listener.incoming().flatten() {
            held.push(conn);
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn lock_is_free(state: &Path) -> bool {
    let m = Mirror::new(at(state), "git", "unused", "judge");
    burrow_process::lock::open_exclusive(&m.lock_path(), Duration::from_millis(200)).is_ok()
}

#[test]
fn a_fetch_github_leaves_silent_is_given_up_at_its_stall_and_lets_go_of_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let bounds = Bounds {
        stall: Duration::from_secs(1),
        fetch: Duration::from_secs(60),
        ..Bounds::default()
    };
    let (got, took) = hung_fetch(
        &state,
        Path::new("git"),
        &silent_github(),
        bounds,
        Duration::from_secs(20),
    )
    .expect("a fetch GitHub left silent hung past its stall bound");
    let why = got.unwrap_err();
    assert!(took < Duration::from_secs(15), "took {took:?}: {why}");
    assert!(lock_is_free(&state), "the repo's lock was kept");
}

#[test]
fn a_fetch_that_hangs_whatever_it_hears_is_killed_at_its_bound_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    // git as it is, but a fetch that never ends, and leaves a process of
    // its own behind it.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let pid = dir.path().join("pid");
    let fake = bin.join("git");
    burrow_test::executable(
        &fake,
        format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = fetch ]; then\n\
                 sleep 300 & echo $! > '{}'\n\
                 exec sleep 300\n\
               fi\n\
             done\n\
             exec git \"$@\"\n",
            pid.display()
        ),
    );
    let bounds = Bounds {
        fetch: Duration::from_secs(2),
        ..Bounds::default()
    };
    let (got, took) = hung_fetch(
        &state,
        &fake,
        "file:///nowhere",
        bounds,
        Duration::from_secs(30),
    )
    .expect("a hung fetch outlived its bound");
    let why = got.unwrap_err();
    assert!(took < Duration::from_secs(15), "took {took:?}: {why}");
    assert!(lock_is_free(&state), "the repo's lock was kept");
    let pid = std::fs::read_to_string(&pid).unwrap();
    let stat = format!("/proc/{}/stat", pid.trim());
    // Gone, or dead and waiting to be reaped by whoever adopted it.
    let alive = || std::fs::read_to_string(&stat).is_ok_and(|s| !s.contains(") Z "));
    let until = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < until {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive(), "what the fetch started outlived it");
}

#[test]
fn refs_no_request_holds_are_expired_and_the_held_ones_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (github, base, head) = origin(dir.path());
    let state = dir.path().join("state");
    let dir_of = at(&state);
    let mut held = Vec::new();
    for ns in ["proof", "judge", "reviewer"] {
        let m = mirror(&state, &github, ns);
        let (kept, gone) = m
            .locked(&|| false, |m| {
                let (mut kept, mut gone) = (Lease::new(), Lease::new());
                m.fetch(
                    &mut kept,
                    &[Want::Commit {
                        sha: &head,
                        leaf: "held",
                    }],
                )?;
                m.fetch(
                    &mut gone,
                    &[Want::Commit {
                        sha: &base,
                        leaf: "done",
                    }],
                )?;
                Ok((kept, gone))
            })
            .unwrap();
        drop(gone);
        held.push(kept);
        // A ref an earlier producer left, which no lease ever held.
        git(
            &dir_of,
            &["update-ref", &format!("refs/{ns}/{base}"), &base],
        );
    }
    // One no namespace of these has.
    git(&dir_of, &["update-ref", "refs/heads/kept", &base]);
    // And one another process holds, as a request in flight there does.
    let go = dir.path().join("go");
    let said = dir.path().join("held");
    std::fs::write(&go, b"").unwrap();
    let other = spawn_child(&[
        ("CHILD", "hold"),
        ("CHILD_STATE", state.to_str().unwrap()),
        ("CHILD_GITHUB", &github),
        ("CHILD_GO", go.to_str().unwrap()),
        ("CHILD_HELD", said.to_str().unwrap()),
        ("CHILD_BASE", &base),
        ("CHILD_HEAD", &head),
        ("CHILD_NS", "judge"),
    ]);
    let until = Instant::now() + Duration::from_secs(30);
    while !said.exists() {
        assert!(
            Instant::now() < until,
            "the other process never held its lease"
        );
        thread::sleep(Duration::from_millis(10));
    }
    for ns in ["proof", "judge", "reviewer"] {
        mirror(&state, &github, ns)
            .locked(&|| false, |_| Ok(()))
            .unwrap();
    }
    let mut want = vec![
        "refs/heads/kept".to_owned(),
        "refs/judge/held".to_owned(),
        format!("refs/judge/{head}"),
        "refs/proof/held".to_owned(),
        "refs/reviewer/held".to_owned(),
    ];
    want.sort();
    assert_eq!(refs(&dir_of, "refs/"), want);
    // A run's copy has only those too.
    let copy = dir.path().join("run.git");
    mirror(&state, &github, "proof")
        .locked(&|| false, |m| m.copy(&copy))
        .unwrap();
    assert_eq!(refs(&copy, "refs/"), want);
    // Once the other process and this one let go, theirs go too.
    std::fs::remove_file(&go).unwrap();
    finished(other).unwrap();
    drop(held);
    for ns in ["proof", "judge", "reviewer"] {
        mirror(&state, &github, ns)
            .locked(&|| false, |_| Ok(()))
            .unwrap();
    }
    assert_eq!(refs(&dir_of, "refs/"), ["refs/heads/kept"]);
    let leases = dir_of.with_extension("leases");
    for ns in ["proof", "judge", "reviewer"] {
        let left: Vec<_> = std::fs::read_dir(leases.join(ns)).unwrap().collect();
        assert!(left.is_empty(), "{ns}: lease files no one holds stayed");
    }
}

#[test]
fn a_fetch_negotiates_from_the_refs_an_earlier_request_left() {
    let dir = tempfile::tempdir().unwrap();
    let (github, base, head) = origin(dir.path());
    let state = dir.path().join("state");
    // git as it is, saying what it offers GitHub as what it has.
    let trace = dir.path().join("packets");
    let fake = dir.path().join("bin").join("git");
    std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
    burrow_test::executable(
        &fake,
        format!(
            "#!/bin/sh\nGIT_TRACE_PACKET='{}' exec git \"$@\"\n",
            trace.display()
        ),
    );
    let m = Mirror::new(at(&state), &fake, url(&github, REPO), "judge");
    // As a request fetches: its lease out of the lock with it, let go of
    // once it's done.
    let fetch = |sha: &str| {
        let lease = m
            .locked(&|| false, |m| {
                let mut lease = Lease::new();
                m.fetch(&mut lease, &[Want::Commit { sha, leaf: sha }])?;
                Ok(lease)
            })
            .unwrap();
        drop(lease);
    };
    // One request on the base, over and let go of; then one on the head,
    // the base's child.
    fetch(&base);
    std::fs::write(&trace, b"").unwrap();
    fetch(&head);
    let packets = std::fs::read_to_string(&trace).unwrap();
    let offered = packets
        .lines()
        .filter(|l| l.contains(&format!("have {base}")))
        .count();
    assert!(
        offered > 0,
        "the head's fetch offered nothing it had, so GitHub sends its whole history:\n{packets}"
    );
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            burrow_test::copy_file(entry.path(), dest);
        }
    }
}
