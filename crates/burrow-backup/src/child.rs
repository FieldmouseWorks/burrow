//! Bounded child execution: every restic/rclone subprocess runs in a session
//! of its own (via `setsid`) with an explicit timeout, so a hung remote never
//! holds HOST-backup forever and restic's rclone foreground-group juggling
//! never touches the caller's controlling terminal.

use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read};
use std::process::{Child, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, getpgid, kill_process, kill_process_group};

/// Grace period after SIGTERM before SIGKILLing a timed-out process group.
const GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);
const PGID_POLL: Duration = Duration::from_millis(5);

/// A command configured to run bounded in its own session via `setsid --`.
pub struct Command(std::process::Command);

impl Command {
    /// Constructs a new `Command` that launches `program` in a fresh session.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        let mut cmd = std::process::Command::new("setsid");
        cmd.arg("--").arg(program);
        Self(cmd)
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.0.arg(arg);
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.0.args(args);
        self
    }

    pub fn env<K, V>(&mut self, key: K, val: V) -> &mut Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.0.env(key, val);
        self
    }

    pub fn envs<I, K, V>(&mut self, vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self.0.envs(vars);
        self
    }

    pub fn stdin<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.0.stdin(cfg);
        self
    }

    pub fn stdout<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.0.stdout(cfg);
        self
    }

    pub fn stderr<T: Into<Stdio>>(&mut self, cfg: T) -> &mut Self {
        self.0.stderr(cfg);
        self
    }
}

/// Run `cmd` to completion within `timeout`, preserving its configured stdio.
pub fn status(cmd: &mut Command, timeout: Duration) -> Result<ExitStatus, String> {
    status_with_grace(cmd, timeout, GRACE)
}

/// Run `cmd` and capture stdout and stderr within `timeout`.
pub fn output(cmd: &mut Command, timeout: Duration) -> Result<Output, String> {
    output_with_grace(cmd, timeout, GRACE)
}

/// Run `cmd` with piped stdout, passing each line to `on_line`, within
/// `timeout`.
pub fn lines(
    cmd: &mut Command,
    timeout: Duration,
    on_line: impl FnMut(String),
) -> Result<ExitStatus, String> {
    lines_with_grace(cmd, timeout, GRACE, on_line)
}

fn status_with_grace(
    cmd: &mut Command,
    timeout: Duration,
    grace: Duration,
) -> Result<ExitStatus, String> {
    let mut child = spawn_session(cmd)?;
    let deadline = Instant::now() + timeout;
    match wait_until(&mut child, deadline)? {
        Some(status) => Ok(status),
        None => {
            terminate_group(&mut child, grace);
            Err(timed_out(timeout))
        }
    }
}

fn recv_output(
    rx: &mpsc::Receiver<io::Result<Vec<u8>>>,
    deadline: Instant,
    stream: &str,
) -> Result<Option<Vec<u8>>, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(res) => res
            .map(Some)
            .map_err(|e| format!("reading child {stream}: {e}")),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => Err(format!("{stream} reader panicked")),
    }
}

fn terminate_pipes(
    group: Pid,
    grace: Duration,
    rxs: &[&mpsc::Receiver<io::Result<Vec<u8>>>],
    out_reader: thread::JoinHandle<()>,
    err_reader: thread::JoinHandle<()>,
) {
    let _ = kill_process_group(group, Signal::TERM);
    let grace_deadline = Instant::now() + grace;
    for rx in rxs {
        let _ = rx.recv_timeout(grace_deadline.saturating_duration_since(Instant::now()));
    }
    let _ = kill_process_group(group, Signal::KILL);
    let _ = out_reader.join();
    let _ = err_reader.join();
}

fn output_with_grace(
    cmd: &mut Command,
    timeout: Duration,
    grace: Duration,
) -> Result<Output, String> {
    let mut child = spawn_session(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
    let group = Pid::from_child(&child);
    let stdout = child.stdout.take().ok_or("missing child stdout")?;
    let stderr = child.stderr.take().ok_or("missing child stderr")?;
    let (out_tx, out_rx) = mpsc::sync_channel(1);
    let (err_tx, err_rx) = mpsc::sync_channel(1);
    let out_reader = thread::spawn(move || {
        let _ = out_tx.send(read_all(stdout));
    });
    let err_reader = thread::spawn(move || {
        let _ = err_tx.send(read_all(stderr));
    });

    let deadline = Instant::now() + timeout;
    let waited = wait_until(&mut child, deadline);
    match waited {
        Ok(Some(status)) => {
            let stdout = match recv_output(&out_rx, deadline, "stdout") {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    terminate_pipes(group, grace, &[&out_rx, &err_rx], out_reader, err_reader);
                    return Err(timed_out(timeout));
                }
                Err(e) => {
                    terminate_pipes(group, grace, &[&err_rx], out_reader, err_reader);
                    return Err(e);
                }
            };
            let stderr = match recv_output(&err_rx, deadline, "stderr") {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    terminate_pipes(group, grace, &[&err_rx], out_reader, err_reader);
                    return Err(timed_out(timeout));
                }
                Err(e) => {
                    terminate_pipes(group, grace, &[], out_reader, err_reader);
                    return Err(e);
                }
            };
            let _ = out_reader.join();
            let _ = err_reader.join();
            Ok(Output {
                status,
                stdout,
                stderr,
            })
        }
        Ok(None) => {
            terminate_group(&mut child, grace);
            let _ = out_reader.join();
            let _ = err_reader.join();
            Err(timed_out(timeout))
        }
        Err(e) => {
            terminate_group(&mut child, grace);
            let _ = out_reader.join();
            let _ = err_reader.join();
            Err(e)
        }
    }
}

fn lines_with_grace(
    cmd: &mut Command,
    timeout: Duration,
    grace: Duration,
    mut on_line: impl FnMut(String),
) -> Result<ExitStatus, String> {
    let mut child = spawn_session(cmd.stdout(Stdio::piped()))?;
    let stdout = child.stdout.take().ok_or("missing child stdout")?;
    let (tx, rx) = mpsc::sync_channel::<io::Result<String>>(1024);
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            terminate_group(&mut child, grace);
            drop(rx);
            let _ = reader.join();
            return Err(timed_out(timeout));
        }
        match rx.recv_timeout(remaining) {
            Ok(Ok(line)) => on_line(line),
            Ok(Err(e)) => {
                terminate_group(&mut child, grace);
                drop(rx);
                let _ = reader.join();
                return Err(e.to_string());
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                terminate_group(&mut child, grace);
                drop(rx);
                let _ = reader.join();
                return Err(timed_out(timeout));
            }
        }
    }
    let _ = reader.join();
    match wait_until(&mut child, deadline) {
        Ok(Some(status)) => Ok(status),
        Ok(None) => {
            terminate_group(&mut child, grace);
            Err(timed_out(timeout))
        }
        Err(e) => {
            terminate_group(&mut child, grace);
            Err(e)
        }
    }
}

fn spawn_session(cmd: &mut Command) -> Result<Child, String> {
    // Do NOT call `.process_group(0)` here: if `getpgrp() == getpid()`,
    // util-linux `setsid` forks and exits instead of calling `setsid()` in
    // place, breaking PID/PGID tracking and exit-status waiting.
    cmd.0.spawn().map_err(|e| e.to_string())
}

fn read_all(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    pipe.read_to_end(&mut buf)?;
    Ok(buf)
}

fn wait_until(child: &mut Child, deadline: Instant) -> Result<Option<ExitStatus>, String> {
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(Some(status));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        thread::sleep(POLL.min(deadline - now));
    }
}

/// Stop the entire session's process group cleanly (wait until `setsid` puts
/// the child in its own group, then TERM, brief grace, KILL) and reap the
/// direct child so no restic/rclone descendant lingers.
fn terminate_group(child: &mut Child, grace: Duration) {
    let pid = Pid::from_child(child);
    let pgid_deadline = Instant::now() + grace;
    let mut in_own_group = false;
    loop {
        match getpgid(Some(pid)) {
            Ok(pgid) if pgid == pid => {
                in_own_group = true;
                break;
            }
            Ok(_) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = kill_process_group(pid, Signal::KILL);
                    return;
                }
                let now = Instant::now();
                if now >= pgid_deadline {
                    break;
                }
                thread::sleep(PGID_POLL.min(pgid_deadline - now));
            }
            Err(_) => {
                let _ = child.try_wait();
                return;
            }
        }
    }
    if !in_own_group {
        // Never signal the parent's process group if `setsid` has not run yet.
        let _ = kill_process(pid, Signal::KILL);
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = child.wait();
        return;
    }
    let _ = kill_process_group(pid, Signal::TERM);
    let grace_deadline = Instant::now() + grace;
    if matches!(wait_until(child, grace_deadline), Ok(Some(_))) {
        // Still clean up any lingering member of the group.
        let _ = kill_process_group(pid, Signal::KILL);
        return;
    }
    let _ = kill_process_group(pid, Signal::KILL);
    let _ = child.wait();
}

fn timed_out(timeout: Duration) -> String {
    if timeout.as_secs() > 0 && timeout.subsec_nanos() == 0 {
        format!("timed out after {}s", timeout.as_secs())
    } else {
        format!("timed out after {}ms", timeout.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn wait_gone(pid: &str) -> bool {
        let proc_dir = format!("/proc/{}", pid.trim());
        (0..200).any(|_| {
            if !Path::new(&proc_dir).exists() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
            false
        })
    }

    #[test]
    fn completed_commands_return_status_output_and_lines() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 7"]);
        let st =
            status_with_grace(&mut cmd, Duration::from_secs(5), Duration::from_millis(50)).unwrap();
        assert_eq!(st.code(), Some(7));

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf 'hello'; printf 'oops' >&2; exit 3"]);
        let out =
            output_with_grace(&mut cmd, Duration::from_secs(5), Duration::from_millis(50)).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"hello");
        assert_eq!(out.stderr, b"oops");

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "printf 'one\\ntwo\\n'"]);
        let mut got = Vec::new();
        let st = lines_with_grace(
            &mut cmd,
            Duration::from_secs(5),
            Duration::from_millis(50),
            |l| got.push(l),
        )
        .unwrap();
        assert!(st.success());
        assert_eq!(got, ["one", "two"]);
    }

    #[test]
    fn hung_children_and_descendants_are_terminated_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        // A shell that ignores SIGTERM and spawns a grandchild sleep (like a
        // stuck restic + rclone pair). All three helpers must kill the whole
        // group and return a timeout error promptly.
        for mode in ["status", "output", "lines"] {
            let pid_file = dir.path().join(format!("{mode}.pid"));
            let script = format!(
                "trap '' TERM; sleep 60 & echo $! > {}; wait",
                pid_file.display()
            );
            let mut cmd = Command::new("sh");
            cmd.args(["-c", &script]).stdin(Stdio::null());
            let start = Instant::now();
            let err = match mode {
                "status" => status_with_grace(
                    &mut cmd,
                    Duration::from_millis(150),
                    Duration::from_millis(50),
                )
                .unwrap_err(),
                "output" => output_with_grace(
                    &mut cmd,
                    Duration::from_millis(150),
                    Duration::from_millis(50),
                )
                .unwrap_err(),
                "lines" => lines_with_grace(
                    &mut cmd,
                    Duration::from_millis(150),
                    Duration::from_millis(50),
                    |_| {},
                )
                .unwrap_err(),
                _ => unreachable!(),
            };
            assert!(err.contains("timed out"), "{mode}: {err}");
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "{mode}: took {:?}",
                start.elapsed()
            );
            if let Ok(pid) = std::fs::read_to_string(&pid_file)
                && !pid.trim().is_empty()
            {
                assert!(wait_gone(&pid), "{mode}: grandchild {pid} still alive");
            }
        }
    }

    #[test]
    fn output_times_out_when_orphaned_descendant_keeps_pipes_open() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("orphan.pid");
        let script = format!("sleep 60 & echo $! > {}; printf hi", pid_file.display());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", &script]).stdin(Stdio::null());
        let start = Instant::now();
        let err = output_with_grace(
            &mut cmd,
            Duration::from_millis(150),
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took {:?}",
            start.elapsed()
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        assert!(!pid.trim().is_empty());
        assert!(wait_gone(&pid), "orphan grandchild {pid} still alive");
    }

    #[test]
    fn children_run_in_own_session_without_controlling_terminal() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "cat /proc/$$/stat; (exec </dev/tty) 2>/dev/null && echo HAS_TTY || echo NO_TTY",
        ])
        .stdin(Stdio::null());
        let out =
            output_with_grace(&mut cmd, Duration::from_secs(5), Duration::from_millis(50)).unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let mut lines = stdout.lines();
        let stat = lines.next().expect("missing /proc/$$/stat line");
        let close = stat.rfind(')').expect("malformed /proc/$$/stat");
        let pid = stat[..close]
            .split_whitespace()
            .next()
            .expect("missing pid");
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        let pgrp = fields[2];
        let session = fields[3];
        let tty_nr = fields[4];
        assert_eq!(pgrp, pid, "stat: {stat}");
        assert_eq!(session, pid, "stat: {stat}");
        assert_eq!(tty_nr, "0", "stat: {stat}");
        assert!(stdout.contains("NO_TTY"), "{stdout}");
        assert!(!stdout.contains("HAS_TTY"), "{stdout}");
    }
}
