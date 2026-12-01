//! Integration tests for `burrow-proof eval-start|eval-run|eval-work|eval-end`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use burrow_proof::end::Ended;
use burrow_proof::eval::{EvalKind, EvalRecord, end, run, start, work};
use serde_json::{Value, json};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_exec(path: &Path, body: &str) {
    burrow_test::executable(path, body);
}

fn which(name: &str) -> PathBuf {
    env::split_paths(&env::var_os("PATH").expect("PATH unset"))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("{name} not found on PATH"))
}

fn make_mirror(tmp: &Path) -> (PathBuf, String, String, String) {
    let bare = tmp.join("sam__r.git");
    let work = tmp.join("work");
    fs::create_dir_all(&bare).unwrap();
    fs::create_dir_all(&work).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.name", "t"]);
    git(&work, &["config", "user.email", "t@t"]);
    git(&work, &["config", "commit.gpgsign", "false"]);
    fs::write(work.join("a"), "1\n").unwrap();
    git(&work, &["add", "a"]);
    git(&work, &["commit", "-qm", "base"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    // Branch PR 7 from base touching b (clean merge with main).
    git(&work, &["checkout", "-q", "-b", "pr7"]);
    fs::write(work.join("b"), "pr7\n").unwrap();
    git(&work, &["add", "b"]);
    git(&work, &["commit", "-qm", "pr7"]);
    let pr7 = git(&work, &["rev-parse", "HEAD"]);
    // Advance main touching a (non-conflicting with pr7, conflicting with pr8).
    git(&work, &["checkout", "-q", "main"]);
    fs::write(work.join("a"), "main2\n").unwrap();
    git(&work, &["add", "a"]);
    git(&work, &["commit", "-qm", "main2"]);
    let tip = git(&work, &["rev-parse", "HEAD"]);
    // Branch PR 8 from base touching a (conflicts with main2).
    git(&work, &["checkout", "-q", "-b", "pr8", &base]);
    fs::write(work.join("a"), "pr8\n").unwrap();
    git(&work, &["add", "a"]);
    git(&work, &["commit", "-qm", "pr8"]);
    let pr8 = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &[
            "push",
            "-q",
            bare.to_str().unwrap(),
            &format!("{tip}:refs/base/main"),
            &format!("{pr7}:refs/pr/7"),
            &format!("{pr8}:refs/pr/8"),
        ],
    );
    (bare, tip, pr7, pr8)
}

fn make_fake_nix(tmp: &Path, out_path: &str) -> PathBuf {
    let nix = tmp.join("nix");
    fs::create_dir_all(&nix).unwrap();
    write_exec(
        &nix.join("nix"),
        &format!(
            "#!/bin/sh\necho \"$*\" >> {}/nix.log\nprintf '%s' '{out_path}.drv'\n",
            tmp.display()
        ),
    );
    write_exec(
        &nix.join("nix-store"),
        &format!("#!/bin/sh\nprintf '%s\\n' '{out_path}'\n"),
    );
    nix
}

fn ended(result: &str, code: &str, status: &str) -> Ended {
    Ended {
        result: result.into(),
        code: code.into(),
        status: status.into(),
    }
}

#[test]
fn eval_outputs_start_work_and_end_kicks_repo() {
    let tmp = TempDir::new().unwrap();
    let (mirror, _tip, pr7, _pr8) = make_mirror(tmp.path());
    let out_path = "/nix/store/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-proof-x";
    let nix = make_fake_nix(tmp.path(), out_path);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n");
        line
    });

    let dir = tmp.path().join("proof-eval-sam-r-7");
    fs::create_dir_all(&dir).unwrap();
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());
    let rec = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7.clone(),
        kind: EvalKind::Outputs,
        mirror: mirror.clone(),
        attrs,
        base: None,
        tip: None,
        unit: "autoland-proof-eval-sam-r-7.service".into(),
        timeout: 900,
        nix,
        git: which("git"),
        heavy: None,
        kick: Some(format!("http://127.0.0.1:{port}/kick/autoland/sam/r")),
        eval: true,
    };
    fs::write(dir.join("build.json"), serde_json::to_vec(&rec).unwrap()).unwrap();

    // Fake systemd-run captures argv.
    let srun = tmp.path().join("systemd-run");
    let captured = tmp.path().join("srun.args");
    write_exec(
        &srun,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
            captured.display()
        ),
    );
    let fake_exe = tmp.path().join("burrow-proof");
    write_exec(&fake_exe, "#!/bin/sh\nexit 0\n");
    start(&dir, &fake_exe, &srun).unwrap();
    let args = fs::read_to_string(&captured).unwrap();
    assert!(
        args.contains("--unit=autoland-proof-eval-sam-r-7.service"),
        "{args}"
    );
    assert!(args.contains("--property=RuntimeMaxSec=900s"), "{args}");
    assert!(args.contains("eval-end"), "{args}");
    assert!(args.contains("eval-run"), "{args}");

    // Run work + end, verify end.json and kick.
    run(&dir, &fake_exe).unwrap();
    let mut said = end(&dir, &ended("success", "exited", "0")).unwrap();
    assert!(said["at"].as_f64().is_some_and(|t| t > 1e9));
    said.as_object_mut().unwrap().remove("at");
    assert_eq!(
        said,
        json!({
            "state": "done",
            "exit": 0,
            "drvs": {"agents": format!("{out_path}.drv")},
            "paths": [out_path],
            "failed": false,
        })
    );
    let req = handle.join().unwrap();
    assert!(req.starts_with("POST /kick/autoland/sam/r "), "{req}");
    let log = fs::read_to_string(tmp.path().join("nix.log")).unwrap();
    assert!(
        log.contains(&format!(
            "?ref=refs/pr/7&rev={pr7}#checks.x86_64-linux.agents.drvPath"
        )),
        "{log}"
    );
}

#[test]
fn eval_merged_handles_clean_merge_conflict_and_timeout() {
    let tmp = TempDir::new().unwrap();
    let (mirror, tip, pr7, pr8) = make_mirror(tmp.path());
    let out_path = "/nix/store/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-proof-z";
    let nix = make_fake_nix(tmp.path(), out_path);
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());

    // Clean merge (PR 7 onto main): evaluates merged commit.
    let dir7 = tmp.path().join("merged-7");
    fs::create_dir_all(&dir7).unwrap();
    let rec7 = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7,
        kind: EvalKind::Merged,
        mirror: mirror.clone(),
        attrs: attrs.clone(),
        base: Some("main".into()),
        tip: Some(tip.clone()),
        unit: "autoland-proof-eval-7.service".into(),
        timeout: 900,
        nix: nix.clone(),
        git: which("git"),
        heavy: None,
        kick: None,
        eval: true,
    };
    fs::write(dir7.join("build.json"), serde_json::to_vec(&rec7).unwrap()).unwrap();
    work(&dir7).unwrap();
    let said7 = end(&dir7, &ended("success", "exited", "0")).unwrap();
    assert_eq!(said7["state"], "done");
    assert_eq!(said7["paths"], json!([out_path]));
    assert_eq!(said7["failed"], false);

    // Conflicting merge (PR 8 onto main): clean null result, no failure.
    let dir8 = tmp.path().join("merged-8");
    fs::create_dir_all(&dir8).unwrap();
    let rec8 = EvalRecord {
        number: 8,
        head: pr8,
        unit: "autoland-proof-eval-8.service".into(),
        ..rec7.clone()
    };
    fs::write(dir8.join("build.json"), serde_json::to_vec(&rec8).unwrap()).unwrap();
    work(&dir8).unwrap();
    let said8 = end(&dir8, &ended("success", "exited", "0")).unwrap();
    assert_eq!(said8["state"], "done");
    assert_eq!(said8["paths"], Value::Null);
    assert_eq!(said8["failed"], false);

    // Timeout produces timed out + failed: true even if no ran.json exists.
    let dir_to = tmp.path().join("merged-to");
    fs::create_dir_all(&dir_to).unwrap();
    fs::write(
        dir_to.join("build.json"),
        serde_json::to_vec(&rec7).unwrap(),
    )
    .unwrap();
    let said_to = end(&dir_to, &ended("timeout", "killed", "TERM")).unwrap();
    assert_eq!(said_to["state"], "timed out");
    assert_eq!(said_to["failed"], true);
}

#[test]
fn eval_run_wraps_in_heavy_when_configured() {
    let tmp = TempDir::new().unwrap();
    let (mirror, _tip, pr7, _pr8) = make_mirror(tmp.path());
    let nix = make_fake_nix(tmp.path(), "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-a");
    let dir = tmp.path().join("eval-heavy");
    fs::create_dir_all(&dir).unwrap();
    let heavy_log = tmp.path().join("heavy.log");
    let heavy = tmp.path().join("heavy");
    write_exec(
        &heavy,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 0\n",
            heavy_log.display()
        ),
    );
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());
    let rec = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7,
        kind: EvalKind::Outputs,
        mirror,
        attrs,
        base: None,
        tip: None,
        unit: "autoland-proof-eval-heavy.service".into(),
        timeout: 900,
        nix,
        git: which("git"),
        heavy: Some(heavy),
        kick: None,
        eval: true,
    };
    fs::write(dir.join("build.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    let fake_exe = tmp.path().join("burrow-proof");
    write_exec(&fake_exe, "#!/bin/sh\nexit 0\n");
    run(&dir, &fake_exe).unwrap();
    let got: Vec<String> = fs::read_to_string(&heavy_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        got,
        vec![
            "--",
            fake_exe.to_str().unwrap(),
            "eval-work",
            dir.to_str().unwrap(),
        ]
    );
}

#[test]
fn resumed_eval_clears_policy_restoring_and_finishes_done() {
    let tmp = TempDir::new().unwrap();
    let (mirror, _tip, pr7, _pr8) = make_mirror(tmp.path());
    let out_path = "/nix/store/rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr-proof-r";
    let nix = make_fake_nix(tmp.path(), out_path);
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());
    let dir = tmp.path().join("resumed-eval");
    fs::create_dir_all(&dir).unwrap();
    let rec = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7,
        kind: EvalKind::Outputs,
        mirror,
        attrs,
        base: None,
        tip: None,
        unit: "autoland-proof-eval-resumed.service".into(),
        timeout: 900,
        nix,
        git: which("git"),
        heavy: None,
        kick: None,
        eval: true,
    };
    fs::write(dir.join("build.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    fs::write(dir.join("policy-restoring"), "paused").unwrap();
    work(&dir).unwrap();
    assert!(!dir.join("policy-restoring").exists());
    let said = end(&dir, &ended("success", "exited", "0")).unwrap();
    assert_eq!(said["state"], "done", "{said}");
    assert_eq!(said["paths"], json!([out_path]));
}

#[test]
fn eval_with_heavy_omits_runtime_max_sec_and_times_out_in_work() {
    let tmp = TempDir::new().unwrap();
    let (mirror, _tip, pr7, _pr8) = make_mirror(tmp.path());
    let nix = tmp.path().join("nix");
    fs::create_dir_all(&nix).unwrap();
    // Spawn a descendant that keeps stdout/stderr open to verify deadline
    // reaping kills the process group without blocking on pipe EOF.
    write_exec(&nix.join("nix"), "#!/bin/sh\nsleep 30 &\nsleep 5\n");
    write_exec(&nix.join("nix-store"), "#!/bin/sh\nexit 0\n");

    let dir = tmp.path().join("eval-heavy-timeout");
    fs::create_dir_all(&dir).unwrap();
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());
    let heavy = tmp.path().join("heavy");
    write_exec(&heavy, "#!/bin/sh\nexit 0\n");
    let rec = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7,
        kind: EvalKind::Outputs,
        mirror,
        attrs,
        base: None,
        tip: None,
        unit: "autoland-proof-eval-heavy-timeout.service".into(),
        timeout: 1,
        nix,
        git: which("git"),
        heavy: Some(heavy),
        kick: None,
        eval: true,
    };
    fs::write(dir.join("build.json"), serde_json::to_vec(&rec).unwrap()).unwrap();

    // Waiting in heavy must not be bounded by RuntimeMaxSec.
    let srun = tmp.path().join("systemd-run");
    let captured = tmp.path().join("srun.args");
    write_exec(
        &srun,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
            captured.display()
        ),
    );
    let fake_exe = tmp.path().join("burrow-proof");
    write_exec(&fake_exe, "#!/bin/sh\nexit 0\n");
    start(&dir, &fake_exe, &srun).unwrap();
    let args = fs::read_to_string(&captured).unwrap();
    assert!(
        !args.contains("RuntimeMaxSec"),
        "heavy-queued eval unit must not set RuntimeMaxSec: {args}"
    );

    // work() enforces rec.timeout once running and end() reports timed out.
    let err = work(&dir).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    let said = end(&dir, &ended("failed", "exited", "1")).unwrap();
    assert_eq!(said["state"], "timed out", "{said}");
    assert_eq!(said["failed"], true, "{said}");
}

fn setup_leased_eval_fixture(
    tmp: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let (mirror, _tip, pr7, _pr8) = make_mirror(tmp);
    let state_dir = tmp.join("eval-state");
    fs::create_dir_all(&state_dir).unwrap();
    let meminfo = tmp.join("meminfo");
    let kb_10g: u64 = 10 << 20;
    fs::write(
        &meminfo,
        format!("MemTotal: {kb_10g} kB\nMemAvailable: {kb_10g} kB\n"),
    )
    .unwrap();

    let out_path = "/nix/store/llllllllllllllllllllllllllllllll-proof-leased";
    let nix = tmp.join("nix");
    fs::create_dir_all(&nix).unwrap();
    let seen_leases = tmp.join("seen-leases.json");
    write_exec(
        &nix.join("nix"),
        &format!(
            "#!/bin/sh\ncp '{leases}' '{seen}'\necho \"$*\" >> '{log}'\nprintf '%s' '{out_path}.drv'\n",
            leases = state_dir.join("leases.json").display(),
            seen = seen_leases.display(),
            log = tmp.join("nix.log").display(),
        ),
    );
    write_exec(
        &nix.join("nix-store"),
        &format!("#!/bin/sh\nprintf '%s\\n' '{out_path}'\n"),
    );

    let dir = tmp.join("leased-eval");
    fs::create_dir_all(&dir).unwrap();
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());
    let rec = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7,
        kind: EvalKind::Outputs,
        mirror,
        attrs,
        base: None,
        tip: None,
        unit: "autoland-proof-eval-leased.service".into(),
        timeout: 1,
        nix,
        git: which("git"),
        heavy: None,
        kick: None,
        eval: true,
    };
    fs::write(dir.join("build.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    (state_dir, meminfo, seen_leases, dir)
}

#[test]
fn eval_work_registers_lease_in_shared_pool_and_waits_when_budget_is_full() {
    use burrow_process::eval_reserve::{Admit, FLOOR, Pool};
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let (state_dir, meminfo, seen_leases, dir) = setup_leased_eval_fixture(tmp.path());

    let exe = burrow_test::program!("burrow-proof");
    // 1. With room available, `eval-work` holds an active shared lease during
    // `nix eval` and releases it before exiting.
    let ok_out = Command::new(exe)
        .args(["eval-work", dir.to_str().unwrap()])
        .env("BURROW_EVAL_STATE_DIR", &state_dir)
        .env("MEMINFO", &meminfo)
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "eval-work failed: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let during: Value = serde_json::from_slice(&fs::read(&seen_leases).unwrap()).unwrap();
    assert!(
        during["leases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["key"].as_str() == Some("proof:sam/r:agents")),
        "expected active proof lease during nix eval, got: {during}"
    );
    let after: Value =
        serde_json::from_slice(&fs::read(state_dir.join("leases.json")).unwrap()).unwrap();
    assert!(
        after["leases"].as_array().unwrap().is_empty(),
        "expected proof lease released after exit, got: {after}"
    );
    let peaks: Value =
        serde_json::from_slice(&fs::read(state_dir.join("peaks.json")).unwrap()).unwrap();
    assert!(
        peaks["peaks"]["proof:sam/r:agents"]["max"]
            .as_i64()
            .is_some(),
        "expected learned peak entry in peaks.json, got: {peaks}"
    );

    // 2. When another pool fills the 10 GiB machine (6 GiB + 4 GiB > 8 GiB
    // usable), `eval-work` blocks cleanly instead of running alongside and
    // fails closed at its deadline without invoking nix.
    fs::remove_file(tmp.path().join("nix.log")).unwrap();
    let blocker = Pool::in_dir(state_dir.clone(), "other-gate:apart".into());
    blocker.record_peak(6i128 << 30);
    let room = Ok(10i128 << 30);
    let _held = blocker
        .try_acquire(&Admit {
            room: &room,
            headroom: FLOOR,
            busy_local: 0,
            side_cap: 1,
            wait_elapsed: Duration::ZERO,
            max_wait: Duration::from_secs(5),
        })
        .unwrap()
        .unwrap();
    let blocked_out = Command::new(exe)
        .args(["eval-work", dir.to_str().unwrap()])
        .env("BURROW_EVAL_STATE_DIR", &state_dir)
        .env("MEMINFO", &meminfo)
        .output()
        .unwrap();
    assert!(!blocked_out.status.success());
    assert!(
        !tmp.path().join("nix.log").exists(),
        "nix eval must not run while machine capacity is full"
    );
}

fn wait_for_active_lease(started: &Path, pid_file: &Path, leases_path: &Path, key: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if started.exists()
            && fs::read_to_string(pid_file).is_ok_and(|p| p.ends_with('\n'))
            && let Ok(bytes) = fs::read(leases_path)
            && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            && val["leases"]
                .as_array()
                .is_some_and(|ls| ls.iter().any(|l| l["key"] == key))
        {
            return fs::read_to_string(pid_file).unwrap();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for active proof lease"
        );
        thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn eval_work_stops_nix_eval_when_host_room_drops_below_watch_floor() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let tmp = TempDir::new().unwrap();
    let (mirror, _tip, pr7, _pr8) = make_mirror(tmp.path());
    let state_dir = tmp.path().join("eval-state");
    fs::create_dir_all(&state_dir).unwrap();
    let meminfo = tmp.path().join("meminfo");
    let kb_10g: u64 = 10 << 20;
    let kb_1g: u64 = 1 << 20;
    burrow_process::eval_reserve::durable_write(
        &meminfo,
        format!("MemTotal: {kb_10g} kB\nMemAvailable: {kb_10g} kB\n").as_bytes(),
    )
    .unwrap();

    let nix = tmp.path().join("nix");
    fs::create_dir_all(&nix).unwrap();
    let started = tmp.path().join("nix.started");
    let pid_file = tmp.path().join("nix.child.pid");
    write_exec(
        &nix.join("nix"),
        &format!(
            "#!/bin/sh\nsleep 30 &\necho $! > '{pid}'\ntouch '{started}'\nwait\n",
            pid = pid_file.display(),
            started = started.display(),
        ),
    );
    write_exec(&nix.join("nix-store"), "#!/bin/sh\nexit 0\n");

    let dir = tmp.path().join("leased-eval-pressure");
    fs::create_dir_all(&dir).unwrap();
    let mut attrs = BTreeMap::new();
    attrs.insert("agents".into(), "checks.x86_64-linux.agents".into());
    let rec = EvalRecord {
        repo: "sam/r".into(),
        number: 7,
        head: pr7,
        kind: EvalKind::Outputs,
        mirror,
        attrs,
        base: None,
        tip: None,
        unit: "autoland-proof-eval-pressure.service".into(),
        timeout: 30,
        nix,
        git: which("git"),
        heavy: None,
        kick: None,
        eval: true,
    };
    fs::write(dir.join("build.json"), serde_json::to_vec(&rec).unwrap()).unwrap();

    let exe = burrow_test::program!("burrow-proof");
    let t0 = Instant::now();
    let child = Command::new(exe)
        .args(["eval-work", dir.to_str().unwrap()])
        .env("BURROW_EVAL_STATE_DIR", &state_dir)
        .env("MEMINFO", &meminfo)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let leases_path = state_dir.join("leases.json");
    let bg_pid = wait_for_active_lease(&started, &pid_file, &leases_path, "proof:sam/r:agents");

    burrow_process::eval_reserve::durable_write(
        &meminfo,
        format!("MemTotal: {kb_10g} kB\nMemAvailable: {kb_1g} kB\n").as_bytes(),
    )
    .unwrap();

    let out = child.wait_with_output().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "pressure stop took too long: {:?}",
        t0.elapsed()
    );
    assert!(!out.status.success());
    let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("stopped under memory pressure")
            || stderr.contains("stopped under memory pressure"),
        "log={log} stderr={stderr}"
    );
    assert!(!dir.join("ran.json").exists());
    assert!(!dir.join("timed-out").exists());
    let after: Value = serde_json::from_slice(&fs::read(&leases_path).unwrap()).unwrap();
    assert!(after["leases"].as_array().unwrap().is_empty(), "{after}");
    let gone = (0..200).any(|_| {
        thread::sleep(Duration::from_millis(10));
        !Path::new(&format!("/proc/{}", bg_pid.trim())).exists()
    });
    assert!(gone, "descendant process {bg_pid} still alive");

    let said = end(&dir, &ended("failed", "exited", "1")).unwrap();
    assert_eq!(said["state"], "failed", "{said}");
    assert_eq!(said["failed"], true, "{said}");
}
