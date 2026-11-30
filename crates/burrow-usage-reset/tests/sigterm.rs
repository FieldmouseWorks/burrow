use std::fs;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;

#[test]
fn sigterm_waits_for_refresh_lock_before_exiting() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let config_dir = d.join("claude-config");
    let state_dir = d.join("state");
    let meters_dir = d.join("meters");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&meters_dir).unwrap();

    let lock = config_dir.join(".oauth_refresh.lock");
    let ready = d.join("ready");
    let release = d.join("release");
    let refreshed = d.join("refreshed");
    let notify_log = d.join("notify.log");

    let claude = d.join("claude");
    burrow_test::executable(
        &claude,
        format!(
            "#!/bin/sh\n\
             mkdir -p '{}'\n\
             touch '{}'\n\
             while [ ! -e '{}' ]; do sleep 0.05; done\n\
             rmdir '{}'\n\
             touch '{}'\n",
            lock.display(),
            ready.display(),
            release.display(),
            lock.display(),
            refreshed.display(),
        ),
    );
    let tmux = d.join("tmux");
    burrow_test::executable(&tmux, "#!/bin/sh\nexit 0\n");
    let notify = d.join("notify");
    burrow_test::executable(
        &notify,
        format!("#!/bin/sh\necho \"$*\" >>'{}'\n", notify_log.display()),
    );

    let cfg = d.join("config.json");
    fs::write(
        &cfg,
        json!({
            "claude": claude,
            "tmux": tmux,
            "below": 2,
            "stateDir": state_dir,
            "meters": meters_dir,
            "notify": notify,
        })
        .to_string(),
    )
    .unwrap();

    let mut child = Command::new(burrow_test::program!("burrow-usage-reset"))
        .env("USAGE_RESET_CONFIG", &cfg)
        .env("CLAUDE_CONFIG_DIR", &config_dir)
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            Instant::now() < deadline,
            "fake claude never signaled readiness"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(lock.exists());

    // Deliver SIGTERM only to the main burrow-usage-reset process (matching
    // systemd KillMode = "mixed").
    let pid = Pid::from_child(&child);
    kill_process(pid, Signal::TERM).unwrap();

    thread::sleep(Duration::from_millis(400));
    assert!(
        child.try_wait().unwrap().is_none(),
        "burrow-usage-reset exited while .oauth_refresh.lock was held"
    );
    assert!(lock.exists());
    assert!(!refreshed.exists());

    fs::write(&release, b"go\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "burrow-usage-reset did not exit after lock cleared"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    assert!(
        refreshed.exists(),
        "claude child was interrupted mid-refresh"
    );
    assert!(!lock.exists());
    assert!(
        !notify_log.exists(),
        "graceful SIGTERM shutdown should not send a failure notice"
    );
}
