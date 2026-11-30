//! Bounded child execution: every restic/rclone subprocess runs in a process
//! group of its own with an explicit timeout, so a hung remote never holds
//! HOST-backup forever.

use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

/// Grace period after SIGTERM before SIGKILLing a timed-out process group.
const GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);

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
    let mut child = spawn_group(cmd)?;
    let deadline = Instant::now() + timeout;
    match wait_until(&mut child, deadline)? {
        Some(status) => Ok(status),
        None => {
            terminate_group(&mut child, grace);
            Err(timed_out(timeout))
        }
    }
}

fn output_with_grace(
    cmd: &mut Command,
    timeout: Duration,
    grace: Duration,
) -> Result<Output, String> {
    let mut child = spawn_group(cmd.stdout(Stdio::piped()).stderr(Stdio::piped()))?;
    let stdout = child.stdout.take().ok_or("missing child stdout")?;
    let stderr = child.stderr.take().ok_or("missing child stderr")?;
    let out_reader = thread::spawn(move || read_all(stdout));
    let err_reader = thread::spawn(move || read_all(stderr));

    let deadline = Instant::now() + timeout;
    let waited = wait_until(&mut child, deadline);
    match waited {
        Ok(Some(status)) => {
            let stdout = out_reader
                .join()
                .map_err(|_| "stdout reader panicked".to_owned())?
                .map_err(|e| format!("reading child stdout: {e}"))?;
            let stderr = err_reader
                .join()
                .map_err(|_| "stderr reader panicked".to_owned())?
                .map_err(|e| format!("reading child stderr: {e}"))?;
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
    let mut child = spawn_group(cmd.stdout(Stdio::piped()))?;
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

fn spawn_group(cmd: &mut Command) -> Result<Child, String> {
    cmd.process_group(0).spawn().map_err(|e| e.to_string())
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

/// Stop the entire process group cleanly (TERM, brief grace, then KILL) and
/// reap the direct child so no restic/rclone descendant lingers.
fn terminate_group(child: &mut Child, grace: Duration) {
    let group = Pid::from_child(child);
    let _ = kill_process_group(group, Signal::TERM);
    let grace_deadline = Instant::now() + grace;
    if matches!(wait_until(child, grace_deadline), Ok(Some(_))) {
        // Still clean up any lingering member of the group.
        let _ = kill_process_group(group, Signal::KILL);
        return;
    }
    let _ = kill_process_group(group, Signal::KILL);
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
}
