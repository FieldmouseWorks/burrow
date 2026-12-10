use std::fs;

use super::watch::gone_quiet;
use super::{github_app, stopped};

// A turn acts as the user unless its job names an App.
#[test]
fn a_turn_acts_as_its_jobs_app_or_the_user() {
    assert_eq!(github_app(None), None);
    assert_eq!(github_app(Some(String::new())), None);
    assert_eq!(github_app(Some("other".into())), Some("other".into()));
}

// A sandbox's VM counts as stopped, everything a refused run left in it
// with it, only once `agent stop` says so: one that fails, or can't run,
// and the turn doesn't go on.
#[test]
fn a_sandbox_stopped_only_when_agent_says_so() {
    let d = tempfile::tempdir().unwrap();
    let agent = |code: i32| {
        let f = d.path().join(format!("agent-{code}"));
        let script = format!(
            "#!/bin/sh\necho \"$*\" >>{}/asked\nexit {code}\n",
            d.path().display()
        );
        burrow_test::executable(&f, script);
        f.to_str().unwrap().to_owned()
    };
    assert!(stopped(&agent(0), "web-ab12"));
    assert!(!stopped(&agent(1), "web-ab12"));
    let missing = d.path().join("no-agent");
    assert!(!stopped(missing.to_str().unwrap(), "web-ab12"));
    let asked = fs::read_to_string(d.path().join("asked")).unwrap();
    assert_eq!(asked, "stop web-ab12\nstop web-ab12\n");
}

const SECOND: i64 = 1_000_000_000;

#[test]
fn quiet_is_all_of_idle_wherever_in_a_second_the_stream_last_spoke() {
    let spoke = 100 * SECOND + 900_000_000;
    // The clock's second turned over fifteen times, in 14.1s of quiet.
    assert!(!gone_quiet(115 * SECOND, spoke, 15 * SECOND));
    assert!(!gone_quiet(spoke + 15 * SECOND - 1, spoke, 15 * SECOND));
    assert!(gone_quiet(spoke + 15 * SECOND, spoke, 15 * SECOND));
}

#[test]
fn no_idle_never_goes_quiet() {
    assert!(!gone_quiet(1000 * SECOND, 0, 0));
}

/// A turn the credit refused ends with the refusal as its result and
/// outcome, in words that name the credit, not the plan's usage.
#[test]
fn an_api_refusal_ends_the_turn_in_its_own_words() {
    use super::{Config, Job, turn_refused};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
    cfg.jobs = dir.path().join("jobs");
    let job = Job::new(&cfg, "job");
    fs::create_dir_all(&job.dir).unwrap();
    let told = std::cell::RefCell::new(String::new());
    let said = "claude-api refused: its credit has no room: today's allowance spent";
    turn_refused(&job, "1", said, &|t| told.borrow_mut().push_str(t));
    assert_eq!(*told.borrow(), said);
    assert_eq!(
        fs::read_to_string(job.turn("1", "result")).unwrap(),
        format!("{said}\n")
    );
    assert!(!cfg.jobs.join(crate::usage::FILE).exists());
}

/// A retry the credit won't admit keeps the answer an earlier run of the
/// turn gave; with none, or only an error, the refusal is the turn's end.
#[test]
fn a_refused_retry_keeps_the_answer_the_turn_has() {
    use super::answered;
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("1.jsonl");
    fs::write(&stream, "").unwrap();
    assert_eq!(answered(&stream), None);
    let error = r#"{"type":"result","is_error":true,"result":"broke"}"#;
    fs::write(
        &stream,
        format!("{{\"type\":\"burrow.run\",\"at\":1}}\n{error}\n"),
    )
    .unwrap();
    assert_eq!(answered(&stream), None);
    let good = r#"{"type":"result","is_error":false,"result":"done, no next step said"}"#;
    fs::write(
        &stream,
        format!("{{\"type\":\"burrow.run\",\"at\":1}}\n{good}\n"),
    )
    .unwrap();
    assert_eq!(
        answered(&stream).unwrap()["result"],
        "done, no next step said"
    );
}

#[test]
fn watch_escalates_sigkill_to_process_group_for_sigterm_ignoring_child_and_grandchild() {
    use super::watch::Run;
    use super::{Config, Job, now_nanos};
    use crate::record::TurnMarker;
    use rustix::process::{Pid, test_kill_process, test_kill_process_group};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
    cfg.jobs = dir.path().join("jobs");
    cfg.waits = None;
    cfg.kick.clear();
    let job = Job::new(&cfg, "watch-term");
    fs::create_dir_all(&job.dir).unwrap();
    let waitdir = job.turn("1", "waits");
    fs::create_dir_all(&waitdir).unwrap();
    fs::write(job.turn("1", "jsonl"), "").unwrap();

    let gc_pid_file = dir.path().join("grandchild.pid");
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"trap '' TERM
(trap '' TERM; exec sleep 60) &
printf '%s\n' "$!" > "$1"
wait"#,
        "sh",
    ])
    .arg(&gc_pid_file)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
    let child = cmd.spawn().unwrap();
    let pgid = Pid::from_child(&child);

    // Wait deterministically until the grandchild is spawned and its PID recorded.
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    let gc_pid = loop {
        if let Ok(text) = fs::read_to_string(&gc_pid_file)
            && let Ok(raw) = text.trim().parse::<i32>()
            && let Some(pid) = Pid::from_raw(raw)
        {
            break pid;
        }
        assert!(
            Instant::now() < ready_deadline,
            "grandchild pid was never written"
        );
        sleep(Duration::from_millis(10));
    };
    assert!(
        test_kill_process(gc_pid).is_ok(),
        "grandchild should be alive"
    );

    // Set deadline in the past so Clock::tick immediately triggers stop().
    crate::record::mark_turn(&job, "1", TurnMarker::Deadline)
        .write(format!("{}\n", now_nanos() - 1_000_000))
        .unwrap();

    let started = Instant::now();
    let (status, cut) = Run {
        cfg: &cfg,
        job: &job,
        n: "1",
        engine: "claude",
        waitdir: &waitdir,
        quiet: 0,
    }
    .watch_with(
        child,
        0,
        Duration::from_secs(10),
        Duration::from_millis(150),
    );

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "watch hung instead of escalating SIGKILL: {:?}",
        started.elapsed()
    );
    assert!(!cut);
    assert!(job.turn("1", "late").exists());
    assert_eq!(
        status.signal(),
        Some(9),
        "child should be killed by SIGKILL"
    );
    assert!(
        test_kill_process(gc_pid).is_err(),
        "SIGTERM-ignoring grandchild must be killed with its process group"
    );
    assert!(
        test_kill_process_group(pgid).is_err(),
        "process group must be empty after escalation"
    );
}

#[test]
fn watch_reaps_sigterm_ignoring_grandchild_when_child_exits_on_sigterm() {
    use super::watch::Run;
    use super::{Config, Job};
    use rustix::process::{Pid, test_kill_process, test_kill_process_group};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
    cfg.jobs = dir.path().join("jobs");
    cfg.waits = None;
    cfg.kick.clear();
    let job = Job::new(&cfg, "watch-gc");
    fs::create_dir_all(&job.dir).unwrap();
    let waitdir = job.turn("1", "waits");
    fs::create_dir_all(&waitdir).unwrap();
    let stream = job.turn("1", "jsonl");
    fs::write(&stream, "").unwrap();
    // Backdate stream mtime so --idle triggers immediately.
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1);
    fs::File::options()
        .write(true)
        .open(&stream)
        .unwrap()
        .set_modified(old)
        .unwrap();

    let gc_pid_file = dir.path().join("grandchild.pid");
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        r#"(trap '' TERM; exec sleep 60) &
printf '%s\n' "$!" > "$1"
trap 'exit 0' TERM
while true; do sleep 1; done"#,
        "sh",
    ])
    .arg(&gc_pid_file)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
    let child = cmd.spawn().unwrap();
    let pgid = Pid::from_child(&child);

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    let gc_pid = loop {
        if let Ok(text) = fs::read_to_string(&gc_pid_file)
            && let Ok(raw) = text.trim().parse::<i32>()
            && let Some(pid) = Pid::from_raw(raw)
        {
            break pid;
        }
        assert!(Instant::now() < ready_deadline);
        sleep(Duration::from_millis(10));
    };

    let started = Instant::now();
    let (_status, cut) = Run {
        cfg: &cfg,
        job: &job,
        n: "1",
        engine: "claude",
        waitdir: &waitdir,
        quiet: 1_000_000_000,
    }
    .watch_with(
        child,
        0,
        Duration::from_secs(10),
        Duration::from_millis(150),
    );

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!cut);
    assert!(job.turn("1", "quiet").exists());
    assert!(
        test_kill_process(gc_pid).is_err(),
        "grandchild ignoring SIGTERM must be killed even if leader exited on SIGTERM"
    );
    assert!(test_kill_process_group(pgid).is_err());
}
