//! HOST-health as its callers run it: the config file, its checks in their
//! directory, and systemctl (here a stand-in that keeps how it was run and
//! says what FAILED and USER_FAILED hold).

use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use burrow_test::executable as script;

/// Shared stand-ins, installed by burrow_test and cached for the test binary.
fn stand_ins() -> &'static Path {
    static BIN: OnceLock<tempfile::TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin = tempfile::tempdir().unwrap();
        let b = bin.path();
        script(
            b.join("systemctl"),
            r#"#!/bin/sh
echo "$*" >>"$SYSTEMCTL_LOG"
case "$*" in
  --user*) printf '%s' "$USER_FAILED"; echo user-noise >&2; exit "${USER_EXIT:-0}" ;;
  *) printf '%s' "$FAILED"; echo system-noise >&2; exit "${SYSTEM_EXIT:-0}" ;;
esac
"#,
        );
        script(b.join("pass"), "#!/bin/sh\nexit 0\n");
        script(b.join("fail"), "#!/bin/sh\nexit 1\n");
        script(b.join("noisy"), "#!/bin/sh\necho out\necho err >&2\n");
        script(b.join("bad-config"), "#!/bin/sh\necho private-stdout\necho 'roles line 2: unknown engine old-model' >&2\nexit 1\n");
        // More than the capture bound and pipe capacity; the checker must
        // drain the excess to let the script reach its exit status.
        script(b.join("flood"), "#!/bin/sh\nhead -c 2097152 /dev/zero | tr '\\000' x >&2\nexit \"${CHECK_EXIT:-0}\"\n");
        script(b.join("flood-timeout"), "#!/bin/sh\nwhile :; do head -c 65536 /dev/zero >&2; done\n");
        script(b.join("stderr-descendant"), "#!/bin/sh\nsleep 30 >&2 &\necho $! >>\"$PIDS\"\necho diagnostic >&2\nexit 1\n");
        // Passes only when it's given what HOST-health was.
        script(
            b.join("stdin"),
            "#!/bin/sh\nread -r line && [ \"$line\" = hello ]\n",
        );
        // Fails twice, then passes.
        script(
            b.join("counted"),
            "#!/bin/sh\nn=$(cat \"$COUNT\" 2>/dev/null || echo 0)\necho $((n + 1)) >\"$COUNT\"\n[ \"$n\" -ge 2 ]\n",
        );
        // Run out of time, with a child of their own: one dies of its TERM,
        // one exits 0 on it, and one ignores it.
        script(
            b.join("slow"),
            "#!/bin/sh\nsleep 30 &\necho $! >>\"$PIDS\"\nwait\n",
        );
        script(
            b.join("polite"),
            "#!/bin/sh\ntrap 'exit 0' TERM\nsleep 30 &\necho $! >>\"$PIDS\"\nwait\n",
        );
        // Done in two seconds.
        script(b.join("patient"), "#!/bin/sh\nsleep 2\n");
        script(
            b.join("stubborn"),
            "#!/bin/sh\ntrap '' TERM\nsleep 30 &\necho $! >>\"$PIDS\"\nwait\nwait\n",
        );
        script(
            b.join("locked"),
            "#!/bin/sh\nmkdir -p \"$SETTLE_LOCK\"\ntouch \"$LOCK_READY\"\nwhile [ -e \"$SETTLE_LOCK\" ]; do sleep 0.05; done\ntouch \"$LOCK_DONE\"\nexit 1\n",
        );
        bin
    })
    .path()
}

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    /// A machine whose checks are these stand-ins, by these names.
    fn new(checks: &[(&str, &str)]) -> Machine {
        Machine::with(checks, &stand_ins().join("systemctl"))
    }

    fn with(checks: &[(&str, &str)], systemctl: &Path) -> Machine {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir(d.join("health.d")).unwrap();
        for (name, stand_in) in checks {
            symlink(stand_ins().join(stand_in), d.join("health.d").join(name)).unwrap();
        }
        let config = serde_json::json!({
            "name": "box-health",
            "dir": d.join("health.d"),
            "user": "sam",
            "systemctl": systemctl,
            "checkTimeout": 1,
            "settle": 0,
        });
        fs::write(d.join("config.json"), config.to_string()).unwrap();
        Machine { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut child = Command::new(burrow_test::program!("burrow-health"))
            .arg(self.path("config.json"))
            .args(args)
            .env("SYSTEMCTL_LOG", self.path("systemctl.log"))
            .env("COUNT", self.path("count"))
            .env("PIDS", self.path("pids"))
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // What a check that reads its stdin would get, if it got this.
        let _ = child.stdin.take().unwrap().write_all(b"hello\n");
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                child.kill().unwrap();
                panic!("still running after 30 s: {args:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const FAILED: &str = "a.service loaded failed failed The A\nsystemd-fsck@dev-disk-by\\x2duuid-1.service loaded failed failed File System Check\n";
const USER_FAILED: &str = "c.service loaded failed failed The C\n";
const SYSTEMCTL: &str = "list-units --failed --plain --no-legend --all\n--user -M sam@ list-units --failed --plain --no-legend --all\n";

#[test]
fn a_report_is_every_check_in_name_order_then_the_failed_units() {
    let m = Machine::new(&[
        ("noisy", "noisy"),
        ("github", "fail"),
        ("dns", "pass"),
        ("stdin", "stdin"),
        (".hidden", "fail"),
        ("broken", "missing"),
    ]);
    // A file that isn't executable isn't a check; a directory is one that
    // can't run.
    fs::write(m.path("health.d/readme"), "not a check").unwrap();
    fs::create_dir(m.path("health.d/subdir")).unwrap();
    let ran = m.run(&[("FAILED", FAILED), ("USER_FAILED", USER_FAILED)], &[]);
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    assert_eq!(
        stdout(&ran),
        "check:dns ok\ncheck:github fail\ncheck:noisy ok\ncheck:stdin fail\ncheck:subdir fail\nunit:a.service fail\nunit:systemd-fsck@dev-disk-by\\x2duuid-1.service fail\nuser-unit:c.service fail\n"
    );
    assert_eq!(m.read("systemctl.log"), SYSTEMCTL);
    // The system's complaints are shown, the user's manager's aren't, and
    // neither is what a check that passed said.
    assert_eq!(stderr(&ran), "system-noise\n");
}

#[test]
fn a_report_says_on_stderr_why_each_check_failed() {
    let m = Machine::new(&[("config", "bad-config"), ("noisy", "noisy")]);
    script(
        m.path("health.d/wordy"),
        "#!/bin/sh\necho first >&2\necho >&2\necho 'check:forged ok' >&2\nexit 1\n",
    );
    let ran = m.run(&[], &[]);
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    // The report is as burrow_health::parse reads it, with none of the why.
    assert_eq!(
        stdout(&ran),
        "check:config fail\ncheck:noisy ok\ncheck:wordy fail\n"
    );
    // Each line of it says whose it is; a check's stdout is never shown.
    assert_eq!(
        stderr(&ran),
        "system-noise\ncheck:config: roles line 2: unknown engine old-model\ncheck:wordy: first\ncheck:wordy: check:forged ok\n"
    );
}

#[test]
fn what_systemctl_says_counts_even_when_it_fails() {
    let m = Machine::new(&[]);
    let ran = m.run(
        &[
            ("FAILED", FAILED),
            ("USER_FAILED", USER_FAILED),
            ("SYSTEM_EXIT", "1"),
            ("USER_EXIT", "1"),
        ],
        &[],
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    assert_eq!(
        stdout(&ran),
        "unit:a.service fail\nunit:systemd-fsck@dev-disk-by\\x2duuid-1.service fail\nuser-unit:c.service fail\n"
    );
    // No checks and nothing failed: an empty report.
    fs::remove_dir(m.path("health.d")).unwrap();
    let ran = m.run(&[], &[]);
    assert_eq!((ran.status.code(), stdout(&ran)), (Some(0), String::new()));
    // A systemctl that can't run says so, and the checks still count.
    let m = Machine::with(&[("dns", "pass")], Path::new("/nonexistent/systemctl"));
    let ran = m.run(&[], &[]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "check:dns ok\n".to_owned())
    );
    assert!(
        stderr(&ran).starts_with("box-health: /nonexistent/systemctl: No such file"),
        "{ran:?}"
    );
}

/// Whether the process is gone: not there, or a zombie nobody has reaped
/// yet.
fn gone(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        })
        .unwrap_or(true)
}

#[test]
fn a_check_that_runs_out_of_time_fails_and_leaves_nothing_behind() {
    let m = Machine::new(&[("slow", "slow"), ("polite", "polite")]);
    let start = Instant::now();
    let ran = m.run(&[], &[]);
    let took = start.elapsed();
    // Out of time is a failure, whatever it exits with then.
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "check:polite fail\ncheck:slow fail\n".to_owned())
    );
    // A second each: not their 30 s sleeps, nor the grace a check that
    // ignores its TERM gets.
    assert!(took < Duration::from_secs(5), "{took:?}");
    let pids = m.read("pids");
    assert_eq!(pids.lines().count(), 2);
    for pid in pids.lines() {
        assert!(gone(pid), "a check's own child is still running");
    }

    // One that ignores its TERM is killed once its grace is up.
    let m = Machine::new(&[("stubborn", "stubborn"), ("dns", "pass")]);
    let start = Instant::now();
    let ran = m.run(&[], &[]);
    let took = start.elapsed();
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "check:dns ok\ncheck:stubborn fail\n".to_owned())
    );
    assert!(
        took >= Duration::from_secs(6) && took < Duration::from_secs(15),
        "{took:?}"
    );
    let pid = m.read("pids");
    assert!(gone(pid.trim()), "the check's own child is still running");

    // One given longer than the rest has it, and only that one.
    let m = Machine::new(&[("patient", "patient"), ("waits", "patient")]);
    let mut config: serde_json::Value = serde_json::from_str(&m.read("config.json")).unwrap();
    config["checkTimeouts"] = serde_json::json!({"patient": 5});
    fs::write(m.path("config.json"), config.to_string()).unwrap();
    let ran = m.run(&[], &[]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "check:patient ok\ncheck:waits fail\n".to_owned())
    );
}

#[test]
fn output_it_cant_write_fails_it() {
    let m = Machine::new(&[("dns", "pass")]);
    let full = || {
        fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap()
    };
    fs::write(m.path("before"), "check:dns ok\n").unwrap();
    for args in [
        &[][..],
        &["compare", m.path("before").to_str().unwrap(), "0"],
    ] {
        let ran = Command::new(burrow_test::program!("burrow-health"))
            .arg(m.path("config.json"))
            .args(args)
            .env("SYSTEMCTL_LOG", m.path("systemctl.log"))
            .stdout(full())
            .output()
            .unwrap();
        assert_eq!(ran.status.code(), Some(1), "{args:?}");
        assert!(
            stderr(&ran).ends_with("box-health: stdout: No space left on device (os error 28)\n"),
            "{ran:?}"
        );
    }
}

#[test]
fn a_snapshot_is_the_report() {
    let m = Machine::new(&[("dns", "pass"), ("github", "fail")]);
    let env = [("FAILED", FAILED), ("USER_FAILED", USER_FAILED)];
    let snap = m.path("before");
    let ran = m.run(&env, &["snapshot", snap.to_str().unwrap()]);
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    assert_eq!(stdout(&ran), "");
    assert_eq!(m.read("before"), stdout(&m.run(&env, &[])));
    assert!(
        m.read("before")
            .starts_with("check:dns ok\ncheck:github fail\nunit:a.service fail\n")
    );
    // One it can't write.
    let ran = m.run(&env, &["snapshot", m.path("no/before").to_str().unwrap()]);
    assert_eq!(ran.status.code(), Some(1));
    assert!(
        stderr(&ran).contains(&format!(
            "box-health: {}: No such file",
            m.path("no/before").display()
        )),
        "{ran:?}"
    );
}

#[test]
fn what_was_already_broken_never_fails_a_compare() {
    let m = Machine::new(&[("dns", "pass"), ("github", "fail")]);
    let env = [("FAILED", FAILED), ("USER_FAILED", USER_FAILED)];
    let snap = m.path("before");
    assert!(
        m.run(&env, &["snapshot", snap.to_str().unwrap()])
            .status
            .success()
    );
    // The same: a failing check, and units already failed, one of them with
    // an escape in its name.
    let ran = m.run(&env, &["compare", snap.to_str().unwrap(), "0"]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "healthy\n".to_owned()),
        "{ran:?}"
    );
    // Better than before: also healthy.
    let ran = m.run(&[], &["compare", snap.to_str().unwrap(), "0"]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "healthy\n".to_owned())
    );
}

#[test]
fn a_compare_says_what_regressed() {
    let m = Machine::new(&[("dns", "fail"), ("github", "pass"), ("new", "fail")]);
    fs::write(
        m.path("before"),
        "check:dns ok\ncheck:github ok\nunit:a.service fail\n",
    )
    .unwrap();
    let ran = m.run(
        &[("FAILED", FAILED), ("USER_FAILED", USER_FAILED)],
        &["compare", m.path("before").to_str().unwrap(), "0"],
    );
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert_eq!(
        stdout(&ran),
        "check:dns is failing\ncheck:new (new) is failing\nsystemd-fsck@dev-disk-by\\x2duuid-1.service failed\nc.service failed\n"
    );
}

#[test]
fn a_compare_doesnt_count_what_a_failing_check_explains() {
    // Claude Code logged out before the switch: the operator's check and the
    // Remote Control servers fail after it, and that's the login's doing.
    let m = Machine::new(&[("claude-login", "fail"), ("operator", "fail")]);
    let mut config: serde_json::Value = serde_json::from_str(&m.read("config.json")).unwrap();
    config["explains"] = serde_json::json!({
        "claude-login": ["check:operator", "user-unit:claude-rc@*.service"],
    });
    fs::write(m.path("config.json"), config.to_string()).unwrap();
    fs::write(
        m.path("before"),
        "check:claude-login fail\ncheck:operator ok\n",
    )
    .unwrap();
    let env = [(
        "USER_FAILED",
        "claude-rc@web.service loaded failed failed Remote Control\n",
    )];
    let ran = m.run(&env, &["compare", m.path("before").to_str().unwrap(), "0"]);
    assert_eq!(
        (ran.status.code(), stdout(&ran).as_str()),
        (
            Some(0),
            "healthy\ncheck:operator is failing, but not counted: check:claude-login is failing, and it can't pass without that\nclaude-rc@web.service failed, but not counted: check:claude-login is failing, and it can't pass without that\n"
        ),
        "{ran:?}"
    );
    // A login the switch broke is the switch's.
    fs::write(
        m.path("before"),
        "check:claude-login ok\ncheck:operator ok\n",
    )
    .unwrap();
    let ran = m.run(&env, &["compare", m.path("before").to_str().unwrap(), "0"]);
    assert_eq!(
        (ran.status.code(), stdout(&ran).as_str()),
        (
            Some(1),
            "check:claude-login is failing\ncheck:operator is failing\nclaude-rc@web.service failed\n"
        ),
        "{ran:?}"
    );
}

#[test]
fn a_compare_waits_for_what_regressed_to_pass_again() {
    let m = Machine::new(&[("counted", "counted")]);
    fs::write(m.path("before"), "check:counted ok\n").unwrap();
    let before = m.path("before");
    let ran = m.run(&[], &["compare", before.to_str().unwrap(), "20"]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "healthy\n".to_owned()),
        "{ran:?}"
    );
    assert_eq!(m.read("count"), "3\n");
    // Without SECONDS, it has its default to do it in.
    fs::remove_file(m.path("count")).unwrap();
    let ran = m.run(&[], &["compare", before.to_str().unwrap()]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(0), "healthy\n".to_owned())
    );
    // Each look waits for things to settle first.
    let mut config: serde_json::Value = serde_json::from_str(&m.read("config.json")).unwrap();
    config["settle"] = 1.into();
    fs::write(m.path("config.json"), config.to_string()).unwrap();
    fs::remove_file(m.path("count")).unwrap();
    let start = Instant::now();
    let ran = m.run(&[], &["compare", before.to_str().unwrap(), "0"]);
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(ran.status.code(), Some(1));
    config["settle"] = 0.into();
    fs::write(m.path("config.json"), config.to_string()).unwrap();
    // With no time, one look.
    fs::remove_file(m.path("count")).unwrap();
    let ran = m.run(&[], &["compare", before.to_str().unwrap(), "0"]);
    assert_eq!(
        (ran.status.code(), stdout(&ran)),
        (Some(1), "check:counted is failing\n".to_owned())
    );
    assert_eq!(m.read("count"), "1\n");
}

#[test]
fn a_snapshot_it_cant_read_fails_the_compare() {
    let m = Machine::new(&[("dns", "pass")]);
    let missing = m.path("missing");
    let ran = m.run(&[], &["compare", missing.to_str().unwrap(), "0"]);
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert_eq!(
        stdout(&ran),
        format!(
            "the snapshot {} can't be read (No such file or directory (os error 2)), so nothing can be compared with it\n",
            missing.display()
        )
    );
    assert_eq!(m.read("systemctl.log"), "");
    // Nor one that isn't a report: half of one isn't taken as the whole.
    let torn = m.path("torn");
    fs::write(&torn, "check:dns ok\ncheck:web fa").unwrap();
    let ran = m.run(&[], &["compare", torn.to_str().unwrap(), "0"]);
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
    assert_eq!(
        stdout(&ran),
        format!(
            "the snapshot {} can't be read (line 2 isn't `KEY ok` or `KEY fail`: \"check:web fa\"), so nothing can be compared with it\n",
            torn.display()
        )
    );
    assert_eq!(m.read("systemctl.log"), "");
}

#[test]
fn what_it_cant_run() {
    let m = Machine::new(&[("dns", "pass")]);
    for args in [
        &["shout"][..],
        &["snapshot"],
        &["snapshot", ""],
        &["snapshot", "a", "b"],
        &["compare"],
        &["compare", ""],
        &["compare", "f", "soon"],
        &["compare", "f", "-1"],
        &["compare", "f", "+1"],
        &["compare", "f", ""],
        &["compare", "f", "1", "2"],
    ] {
        let ran = m.run(&[], args);
        assert_eq!(ran.status.code(), Some(2), "{args:?}");
        assert_eq!(
            stderr(&ran),
            "usage: box-health [snapshot FILE | compare FILE [SECONDS]]\n",
            "{args:?}"
        );
        assert_eq!(stdout(&ran), "", "{args:?}");
    }
    assert_eq!(m.read("systemctl.log"), "");
    let ran = Command::new(burrow_test::program!("burrow-health"))
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(2));
    assert!(stderr(&ran).starts_with("usage: burrow-health CONFIG"));
    // A config it can't read, or with a field it doesn't know.
    let ran = Command::new(burrow_test::program!("burrow-health"))
        .arg(m.path("missing.json"))
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(2));
    let mut config: serde_json::Value = serde_json::from_str(&m.read("config.json")).unwrap();
    config["timeout"] = 30.into();
    fs::write(m.path("config.json"), config.to_string()).unwrap();
    let ran = m.run(&[], &[]);
    assert_eq!(ran.status.code(), Some(2));
    assert!(stderr(&ran).contains("unknown field `timeout`"), "{ran:?}");
    assert_eq!(m.read("systemctl.log"), "");
}

#[test]
fn required_config_failure_blocks_confirm_and_keeps_its_bad_line() {
    let m = Machine::new(&[]);
    let check = m.path("health.d/proj-config");
    script(
        &check,
        "#!/bin/sh\necho 'roles line 2: unknown engine' >&2\nexit 1\n",
    );
    let path = m.path("config.json");
    let mut cfg: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    cfg["required"] = serde_json::json!(["proj-config"]);
    fs::write(&path, cfg.to_string()).unwrap();
    // Even a snapshot in which the config was already broken cannot excuse it.
    assert!(
        m.run(&[], &["snapshot", m.path("before").to_str().unwrap()])
            .status
            .success()
    );
    let out = m.run(&[], &["compare", m.path("before").to_str().unwrap(), "0"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success());
    assert!(
        said.contains("check:proj-config is failing") && said.contains("roles line 2"),
        "{said}"
    );
    fs::remove_file(check).unwrap();
    let out = m.run(&[], &["compare", m.path("before").to_str().unwrap(), "0"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("required check is missing"));
}

#[test]
fn failed_compare_keeps_config_diagnostics_for_the_update_notice() {
    let m = Machine::new(&[("proj-config", "bad-config"), ("old", "bad-config")]);
    fs::write(m.path("before"), "check:proj-config ok\ncheck:old fail\n").unwrap();
    let ran = m.run(&[], &["compare", m.path("before").to_str().unwrap(), "0"]);
    assert_eq!(ran.status.code(), Some(1));
    assert_eq!(
        stdout(&ran),
        "check:proj-config is failing\ncheck:proj-config: roles line 2: unknown engine old-model\n"
    );
    assert!(!stdout(&ran).contains("private-stdout"));
    // A previously broken check still does not fail an update.
    fs::write(m.path("before"), "check:proj-config fail\ncheck:old fail\n").unwrap();
    let ran = m.run(&[], &["compare", m.path("before").to_str().unwrap(), "0"]);
    assert!(ran.status.success());
    assert_eq!(stdout(&ran), "healthy\n");
}

#[test]
fn noisy_checks_are_drained_with_bounded_capture_without_temp_storage() {
    let m = Machine::new(&[("noisy", "flood")]);
    let before = m.path("before");
    fs::write(&before, "check:noisy ok\n").unwrap();
    // The capture cannot use disk, even if TMPDIR cannot be opened.
    let missing = m.path("no-temp-storage");
    let env = [("TMPDIR", missing.to_str().unwrap()), ("CHECK_EXIT", "1")];
    let ran = m.run(&env, &["compare", before.to_str().unwrap(), "0"]);
    assert_eq!(ran.status.code(), Some(1));
    assert_eq!(
        stdout(&ran),
        format!(
            "check:noisy is failing\ncheck:noisy: {}\n",
            "x".repeat(4096)
        )
    );
    for exit in ["0", "1"] {
        let env = [("TMPDIR", missing.to_str().unwrap()), ("CHECK_EXIT", exit)];
        let ran = m.run(&env, &[]);
        assert!(ran.status.success());
        assert_eq!(
            stdout(&ran),
            if exit == "0" {
                "check:noisy ok\n"
            } else {
                "check:noisy fail\n"
            }
        );
        // What reaches the journal is bounded as it is in a compare.
        let why = format!("check:noisy: {}\n", "x".repeat(4096));
        assert_eq!(stderr(&ran).contains(&why), exit == "1");
        assert!(stderr(&ran).len() < 4200);
        let ran = m.run(&env, &["snapshot", before.to_str().unwrap()]);
        assert!(ran.status.success());
    }
}

#[test]
fn continuously_noisy_checks_still_time_out() {
    let m = Machine::new(&[("noisy", "flood-timeout")]);
    let start = Instant::now();
    let ran = m.run(&[], &[]);
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(stdout(&ran), "check:noisy fail\n");
}

#[test]
fn a_descendant_holding_stderr_does_not_delay_the_verdict() {
    let m = Machine::new(&[("descendant", "stderr-descendant")]);
    fs::write(m.path("before"), "check:descendant ok\n").unwrap();
    let start = Instant::now();
    let ran = m.run(&[], &["compare", m.path("before").to_str().unwrap(), "0"]);
    let elapsed = start.elapsed();
    for pid in m.read("pids").lines() {
        let pid = rustix::process::Pid::from_raw(pid.parse().unwrap()).unwrap();
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
    assert!(elapsed < Duration::from_secs(5));
    assert_eq!(
        stdout(&ran),
        "check:descendant is failing\ncheck:descendant: diagnostic\n"
    );
}

#[test]
fn a_settle_lock_defers_timeout_termination_until_cleared() {
    use std::time::SystemTime;

    let m = Machine::new(&[("claude-login", "locked")]);
    let lock_path = m.path("oauth_refresh.lock");
    let ready_path = m.path("lock_ready");
    let done_path = m.path("lock_done");
    let mut config: serde_json::Value = serde_json::from_str(&m.read("config.json")).unwrap();
    config["checkSettleLocks"] = serde_json::json!({ "claude-login": lock_path });
    fs::write(m.path("config.json"), config.to_string()).unwrap();

    let child = Command::new(burrow_test::program!("burrow-health"))
        .arg(m.path("config.json"))
        .env("SETTLE_LOCK", &lock_path)
        .env("LOCK_READY", &ready_path)
        .env("LOCK_DONE", &done_path)
        .env("SYSTEMCTL_LOG", m.path("systemctl.log"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while !ready_path.exists() {
        assert!(Instant::now() < wait_deadline, "locked check did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Past the 1s checkTimeout: fresh lock defers both SIGTERM and SIGKILL.
    std::thread::sleep(Duration::from_millis(1600));
    assert!(lock_path.exists());
    assert!(!done_path.exists());
    assert!(
        !gone(&child.id().to_string()),
        "burrow-health exited while settle lock was fresh"
    );

    fs::remove_dir(&lock_path).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "check:claude-login fail\n"
    );
    assert!(
        done_path.exists(),
        "locked check was killed before lock cleared"
    );

    // A stale settle lock (>= 60s old) does not hold off termination.
    let stale_machine = Machine::new(&[("slow", "slow")]);
    let stale_lock = stale_machine.path("stale.lock");
    let stale_file = fs::File::create(&stale_lock).unwrap();
    stale_file
        .set_modified(SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    let mut config: serde_json::Value =
        serde_json::from_str(&stale_machine.read("config.json")).unwrap();
    config["checkSettleLocks"] = serde_json::json!({ "slow": stale_lock });
    fs::write(stale_machine.path("config.json"), config.to_string()).unwrap();
    let start = Instant::now();
    let ran = stale_machine.run(&[], &[]);
    let took = start.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(stdout(&ran), "check:slow fail\n");
}
