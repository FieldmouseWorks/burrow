use std::fs;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use burrow_settings::pipeline::Level;
use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use serde_json::json;

struct Fixture {
    claude: PathBuf,
    config_dir: PathBuf,
    lock: PathBuf,
    ready: PathBuf,
    release: PathBuf,
    refreshed: PathBuf,
    notify_log: PathBuf,
    cfg: PathBuf,
}

fn setup(d: &Path) -> Fixture {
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

    burrow_settings::pipeline::seed(&d.join("pipeline.json"), Level::Jobs).unwrap();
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
            "pipeline": d.join("pipeline.json"),
        })
        .to_string(),
    )
    .unwrap();

    Fixture {
        claude,
        config_dir,
        lock,
        ready,
        release,
        refreshed,
        notify_log,
        cfg,
    }
}

// Below `jobs` a pass does nothing: claude never starts, nothing is told,
// and it exits clean, so its unit isn't failed.
#[test]
fn below_jobs_no_pass_runs() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let f = setup(d);
    for level in [Level::Off, Level::Review] {
        burrow_settings::pipeline::seed(&d.join("pipeline.json"), level).unwrap();
        let out = Command::new(burrow_test::program!("burrow-usage-reset"))
            .env("USAGE_RESET_CONFIG", &f.cfg)
            .env("CLAUDE_CONFIG_DIR", &f.config_dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{level}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains(&format!("the pipeline is at {level}")),
            "{said}"
        );
        assert!(!f.ready.exists() && !f.notify_log.exists(), "{level}");
    }
}

fn wait_until(deadline: Instant, mut cond: impl FnMut() -> bool, what: &str) {
    while !cond() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigterm_waits_for_refresh_lock_before_exiting() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let f = setup(d);

    let notify_sock_path = d.join("notify.sock");
    let notify_sock = UnixDatagram::bind(&notify_sock_path).unwrap();
    notify_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();

    let mut child = Command::new(burrow_test::program!("burrow-usage-reset"))
        .env("USAGE_RESET_CONFIG", &f.cfg)
        .env("CLAUDE_CONFIG_DIR", &f.config_dir)
        .env("NOTIFY_SOCKET", &notify_sock_path)
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !f.ready.exists() {
        assert!(
            Instant::now() < deadline,
            "fake claude never signaled readiness"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(f.lock.exists());

    // Deliver SIGTERM only to the main burrow-usage-reset process (matching
    // systemd KillMode = "mixed").
    let pid = Pid::from_child(&child);
    kill_process(pid, Signal::TERM).unwrap();

    let mut buf = [0u8; 256];
    let n = notify_sock
        .recv(&mut buf)
        .expect("burrow-usage-reset did not send EXTEND_TIMEOUT_USEC while waiting on lock");
    assert_eq!(
        std::str::from_utf8(&buf[..n]).unwrap(),
        "EXTEND_TIMEOUT_USEC=120000000"
    );

    thread::sleep(Duration::from_millis(400));
    assert!(
        child.try_wait().unwrap().is_none(),
        "burrow-usage-reset exited while .oauth_refresh.lock was held"
    );
    assert!(f.lock.exists());
    assert!(!f.refreshed.exists());

    fs::write(&f.release, b"go\n").unwrap();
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
        f.refreshed.exists(),
        "claude child was interrupted mid-refresh"
    );
    assert!(!f.lock.exists());
    assert!(
        !f.notify_log.exists(),
        "graceful SIGTERM shutdown should not send a failure notice"
    );
}

#[test]
fn sigterm_under_pipeline_stop_skips_timeout_extension() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let f = setup(d);

    let notify_sock_path = d.join("notify.sock");
    let notify_sock = UnixDatagram::bind(&notify_sock_path).unwrap();
    notify_sock
        .set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();

    let mut child = Command::new(burrow_test::program!("burrow-usage-reset"))
        .env("USAGE_RESET_CONFIG", &f.cfg)
        .env("CLAUDE_CONFIG_DIR", &f.config_dir)
        .env("NOTIFY_SOCKET", &notify_sock_path)
        .spawn()
        .unwrap();

    wait_until(
        Instant::now() + Duration::from_secs(5),
        || f.ready.exists(),
        "fake claude never signaled readiness",
    );
    assert!(f.lock.exists());

    // Lower pipeline below `jobs` before sending SIGTERM, matching pipeline stop.
    burrow_settings::pipeline::seed(&d.join("pipeline.json"), Level::Off).unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();

    let mut buf = [0u8; 256];
    let recv = notify_sock.recv(&mut buf);
    assert!(
        recv.is_err(),
        "unexpected systemd notification under pipeline stop: {:?}",
        recv.map(|n| String::from_utf8_lossy(&buf[..n]).into_owned())
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "burrow-usage-reset exited immediately before lock cleared or budget elapsed"
    );

    fs::write(&f.release, b"go\n").unwrap();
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
    assert!(!f.lock.exists());
}

#[test]
fn claude_login_group_sigterm_waits_for_refresh_lock() {
    let dir = tempfile::tempdir().unwrap();
    let f = setup(dir.path());

    let mut child = Command::new(burrow_test::program!("burrow-claude-login"))
        .arg(&f.claude)
        .arg("dev")
        .env("CLAUDE_CONFIG_DIR", &f.config_dir)
        .process_group(0)
        .spawn()
        .unwrap();

    wait_until(
        Instant::now() + Duration::from_secs(5),
        || f.ready.exists(),
        "fake claude never signaled readiness",
    );
    assert!(f.lock.exists());

    kill_process_group(Pid::from_child(&child), Signal::TERM).unwrap();
    thread::sleep(Duration::from_millis(400));
    assert!(
        child.try_wait().unwrap().is_none(),
        "burrow-claude-login exited while .oauth_refresh.lock was held"
    );
    assert!(f.lock.exists());
    assert!(!f.refreshed.exists());

    fs::write(&f.release, b"go\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "burrow-claude-login did not exit after lock cleared"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    assert!(
        f.refreshed.exists(),
        "claude child was interrupted mid-refresh"
    );
    assert!(!f.lock.exists());
}
