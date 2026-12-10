//! The fences for real, in a cgroup v2 directory this test may divide:
//! BURROW_PROOF_CGROUP names it (a root shell's `/sys/fs/cgroup/x`, made
//! for it). They're ignored by default, since a build sandbox has no such
//! thing.
//!
//!   mkdir /sys/fs/cgroup/proof-test
//!   BURROW_PROOF_CGROUP=/sys/fs/cgroup/proof-test cargo test -p burrow-proof --test cgroups -- --ignored

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use burrow_process::fence::{populated, unified};
use burrow_proof::fence::clear_all;

fn program() -> &'static str {
    burrow_test::program!("burrow-proof")
}

/// A cgroup of this test's own, NAME, under BURROW_PROOF_CGROUP.
fn cgroup(name: &str) -> PathBuf {
    let root = std::env::var("BURROW_PROOF_CGROUP")
        .expect("BURROW_PROOF_CGROUP names a cgroup v2 directory");
    let dir = Path::new(&root).join(name);
    if dir.exists() {
        clear_all(&dir).unwrap();
        fs::remove_dir(&dir).unwrap();
    }
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
#[ignore = "needs a cgroup v2 directory it may divide (BURROW_PROOF_CGROUP)"]
fn enter_runs_the_program_inside_its_fence() {
    let dir = cgroup("enter");
    let fence = dir.join("check-0");
    fs::create_dir(&fence).unwrap();
    let out = Command::new(program())
        .args([
            "enter",
            fence.to_str().unwrap(),
            "--",
            "cat",
            "/proc/self/cgroup",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = unified(std::str::from_utf8(&out.stdout).unwrap())
        .unwrap()
        .to_owned();
    assert!(
        fence.ends_with(seen.trim_start_matches('/')),
        "{seen} vs {}",
        fence.display()
    );
    // One it can't enter runs nothing, and says so as a shell would.
    let out = Command::new(program())
        .args([
            "enter",
            "/no/such/cgroup",
            "--",
            "touch",
            dir.join("ran").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(126));
    assert!(!dir.join("ran").exists());
    fs::remove_dir(&fence).unwrap();
}

#[test]
#[ignore = "needs a cgroup v2 directory it may divide (BURROW_PROOF_CGROUP)"]
fn clear_all_ends_every_fence_left() {
    let dir = cgroup("left");
    let mut kids = Vec::new();
    for i in 0..2 {
        let fence = dir.join(format!("check-{i}"));
        fs::create_dir(&fence).unwrap();
        kids.push(
            Command::new(program())
                .args([
                    "enter",
                    fence.to_str().unwrap(),
                    "--",
                    "sh",
                    "-c",
                    "trap '' TERM; sleep 300",
                ])
                .spawn()
                .unwrap(),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !(populated(&dir.join("check-0")).unwrap() && populated(&dir.join("check-1")).unwrap()) {
        assert!(Instant::now() < deadline, "never entered");
        thread::sleep(Duration::from_millis(20));
    }
    // Reaped as they end, as a unit's manager would.
    let reaper = thread::spawn(move || {
        kids.into_iter()
            .map(|mut k| k.wait().unwrap())
            .collect::<Vec<_>>()
    });
    clear_all(&dir).unwrap();
    assert!(!dir.join("check-0").exists() && !dir.join("check-1").exists());
    assert!(reaper.join().unwrap().iter().all(|s| !s.success()));
    fs::remove_dir(&dir).unwrap();
}
