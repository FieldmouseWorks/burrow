//! Bounded child transport, locks, confined process-state reads, a program run
//! as another user ([`user`]), and now as a stamp since the epoch
//! ([`stamp`]).
pub mod durable;
pub mod lock;
pub mod state_reads;
pub mod systemd;
pub mod telemetry;
pub mod user;
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    process::{Pid, PidfdFlags, Signal, kill_process_group, pidfd_open, pidfd_send_signal},
};
use std::{
    collections::HashSet,
    fs,
    io::{self, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    os::unix::process::CommandExt,
    process::{Command, Output, Stdio},
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub use user::{as_user, prefixed};

/// Now, as the time since the Unix epoch: zero on a clock set before it.
pub fn stamp() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// Whether path names a program a child can be started from: a file,
/// links followed, with an execute bit.
pub fn executable(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
        Ok(())
    } else {
        Err("not an executable file".into())
    }
}

fn nonblocking(fd: &impl std::os::fd::AsFd) -> Result<(), String> {
    let flags = fcntl_getfl(fd).map_err(|e| e.to_string())?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|e| e.to_string())
}

fn read(pipe: &mut impl Read, bytes: &mut Vec<u8>, max: usize) -> Result<bool, String> {
    let mut buffer = [0; 8192];
    match pipe.read(&mut buffer) {
        Ok(0) => Ok(true),
        Ok(n) => {
            if bytes.len() + n > max {
                return Err(format!("command output exceeded {max} bytes"));
            }
            bytes.extend_from_slice(&buffer[..n]);
            Ok(false)
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Feed input and drain both pipes without blocking past `until`. Cap each
/// output, and kill and reap the process group on every exit, even if a
/// descendant holds a pipe open after the command itself has finished.
pub fn output(
    command: &mut Command,
    input: Option<&[u8]>,
    until: Instant,
    max: usize,
) -> Result<Output, String> {
    output_unless(command, input, until, max, &|| false)
}

/// Partial output returned when [`stream_unless`] fails (for example on
/// deadline or stop), preserving whatever bytes were already read.
#[derive(Debug)]
pub struct OutputError {
    pub reason: String,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// [`output`], stopped the same way, process group and all, as soon as
/// `stop` says so: the work it was for was abandoned.
pub fn output_unless(
    command: &mut Command,
    input: Option<&[u8]>,
    until: Instant,
    max: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Output, String> {
    stream_unless(command, input, Some(until), max, stop, &mut |_| {}).map_err(|e| e.reason)
}

/// `(ppid, starttime)` parsed from `/proc/<pid>/stat` (fields 4 and 22).
fn proc_identity(pid: u32) -> Option<(u32, String)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(") ")?.1;
    let mut fields = rest.split_whitespace();
    let ppid = fields.nth(1)?.parse::<u32>().ok()?;
    let starttime = fields.nth(17)?.to_owned();
    Some((ppid, starttime))
}

struct PinnedProc {
    pid: u32,
    fd: OwnedFd,
    starttime: String,
}

/// Current numeric PID referenced by `fd` via `/proc/self/fdinfo/<fd>`.
/// Returns `None` once the pinned process has been reaped (`Pid: -1`).
fn pidfd_pid(fd: &OwnedFd) -> Option<u32> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|val| val.trim().parse::<u32>().ok())
}

/// Whether `target`'s `pidfd` still refers to the same live, unreaped process
/// at `target.pid`.
fn still_pinned(target: &PinnedProc) -> bool {
    pidfd_pid(&target.fd) == Some(target.pid)
        && proc_identity(target.pid).is_some_and(|(_, st)| st == target.starttime)
}

/// Open a kernel-pinned `pidfd` for `pid` and verify its `/proc/<pid>/stat`
/// identity (and `ppid == expected_parent`, when given) while the fd is held.
/// Returns `None` if the process is gone, recycled to another parent, or
/// unverifiable.
fn pin_process(pid: u32, expected_parent: Option<&PinnedProc>) -> Option<PinnedProc> {
    let p = i32::try_from(pid).ok().and_then(Pid::from_raw)?;
    let fd = pidfd_open(p, PidfdFlags::empty()).ok()?;
    if pidfd_pid(&fd) != Some(pid) {
        return None;
    }
    let (ppid, starttime) = proc_identity(pid)?;
    if let Some(parent) = expected_parent
        && (ppid != parent.pid || !still_pinned(parent))
    {
        return None;
    }
    Some(PinnedProc { pid, fd, starttime })
}

fn collect_tree(root_pid: u32) -> Vec<PinnedProc> {
    const MAX_PIDS: usize = 256;
    let Some(root) = pin_process(root_pid, None) else {
        return Vec::new();
    };
    let mut seen = HashSet::from([root_pid]);
    let mut pinned = vec![root];
    let mut idx = 0;
    while idx < pinned.len() {
        if !still_pinned(&pinned[idx]) {
            idx += 1;
            continue;
        }
        let parent_pid = pinned[idx].pid;
        let Ok(tasks) = fs::read_dir(format!("/proc/{parent_pid}/task")) else {
            idx += 1;
            continue;
        };
        let mut discovered = Vec::new();
        for entry in tasks.flatten() {
            let Ok(children) = fs::read_to_string(entry.path().join("children")) else {
                continue;
            };
            for word in children.split_whitespace() {
                if let Ok(child) = word.parse::<u32>() {
                    discovered.push(child);
                }
            }
        }
        // Re-verify the parent stayed alive and unrecycled across the scan,
        // and verify again per child inside `pin_process`.
        if still_pinned(&pinned[idx]) {
            for child in discovered {
                if pinned.len() >= MAX_PIDS {
                    return pinned;
                }
                if seen.insert(child)
                    && let Some(target) = pin_process(child, Some(&pinned[idx]))
                {
                    pinned.push(target);
                }
            }
        }
        idx += 1;
    }
    pinned
}

/// Kill `root_pid` and its verified descendants (including any started in a
/// separate session via `setsid`) through pinned `pidfd`s so recycled PIDs are
/// never signaled.
pub fn kill_tree(root_pid: u32) {
    let targets = collect_tree(root_pid);
    for target in targets.iter().rev() {
        let _ = pidfd_send_signal(&target.fd, Signal::KILL);
    }
}

/// Like [`output`], invoking `on_tick(child_pid)` on the first poll and every
/// 200ms while waiting for the child's pipes and exit. Returning `Err(reason)`
/// from `on_tick` stops the child process tree immediately and fails with
/// `reason`.
pub fn output_observed(
    command: &mut Command,
    input: Option<&[u8]>,
    until: Instant,
    max: usize,
    on_tick: &mut dyn FnMut(u32) -> Result<(), String>,
) -> Result<Output, String> {
    stream_observed(
        command,
        input,
        Some(until),
        max,
        &|| false,
        &mut |_| {},
        Some(on_tick),
    )
    .map_err(|e| e.reason)
}

fn flush_stdout_lines(out: &[u8], emitted: &mut usize, on_stdout_line: &mut dyn FnMut(&str)) {
    while let Some(rel) = out[*emitted..].iter().position(|&b| b == b'\n') {
        let end = *emitted + rel;
        let line_bytes = out[*emitted..end]
            .strip_suffix(b"\r")
            .unwrap_or(&out[*emitted..end]);
        let line = String::from_utf8_lossy(line_bytes);
        on_stdout_line(&line);
        *emitted = end + 1;
    }
}

fn drain_stdin(
    stdin: &mut Option<std::process::ChildStdin>,
    input: &mut &[u8],
) -> Result<(), String> {
    let Some(pipe) = stdin.as_mut() else {
        return Ok(());
    };
    let mut done = input.is_empty();
    if !done {
        match pipe.write(input) {
            Ok(n) => {
                *input = &input[n..];
                done = input.is_empty();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => done = true,
            Err(e) => return Err(e.to_string()),
        }
    }
    if done {
        *stdin = None;
    }
    Ok(())
}

/// Like [`output_unless`], but with an optional deadline (`None` means no
/// internal time limit), streaming complete `\n`-terminated stdout lines via
/// `on_stdout_line` as they arrive, and returning any partial stdout/stderr in
/// [`OutputError`] if the run is stopped or times out.
pub fn stream_unless(
    command: &mut Command,
    input: Option<&[u8]>,
    until: Option<Instant>,
    max: usize,
    stop: &dyn Fn() -> bool,
    on_stdout_line: &mut dyn FnMut(&str),
) -> Result<Output, OutputError> {
    stream_observed(command, input, until, max, stop, on_stdout_line, None)
}

fn stream_observed(
    command: &mut Command,
    input: Option<&[u8]>,
    until: Option<Instant>,
    max: usize,
    stop: &dyn Fn() -> bool,
    on_stdout_line: &mut dyn FnMut(&str),
    mut on_tick: Option<&mut dyn FnMut(u32) -> Result<(), String>>,
) -> Result<Output, OutputError> {
    const TICK: Duration = Duration::from_millis(200);
    if until.is_some_and(|u| Instant::now() >= u) {
        return Err(OutputError {
            reason: "command exceeded its time limit".into(),
            stdout: Vec::new(),
            stderr: Vec::new(),
        });
    }
    let mut child = command
        .process_group(0)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| OutputError {
            reason: e.to_string(),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })?;
    let child_pid = child.id();
    let pid = Pid::from_child(&child);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut last_tick: Option<Instant> = None;
    let mut reaped = false;
    let result = (|| -> Result<Output, String> {
        let mut stdin = child.stdin.take();
        if let Some(pipe) = &stdin {
            nonblocking(pipe)?;
        }
        let mut input = input.unwrap_or_default();
        let mut stdout = child.stdout.take().ok_or("missing stdout")?;
        let mut stderr = child.stderr.take().ok_or("missing stderr")?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        let (mut out_done, mut err_done) = (false, false);
        let mut emitted = 0usize;
        loop {
            if until.is_some_and(|u| Instant::now() >= u) {
                return Err("command exceeded its time limit".into());
            }
            if stop() {
                return Err("command was stopped".into());
            }
            if last_tick.is_none_or(|t| t.elapsed() >= TICK)
                && let Some(cb) = on_tick.as_deref_mut()
            {
                cb(child_pid)?;
                last_tick = Some(Instant::now());
            }
            drain_stdin(&mut stdin, &mut input)?;
            if !out_done {
                out_done = read(&mut stdout, &mut out, max)?;
                flush_stdout_lines(&out, &mut emitted, on_stdout_line);
            }
            if !err_done {
                err_done = read(&mut stderr, &mut err, max)?;
            }
            if out_done
                && err_done
                && let Some(status) = child.try_wait().map_err(|e| e.to_string())?
            {
                reaped = true;
                return Ok(Output {
                    status,
                    stdout: std::mem::take(&mut out),
                    stderr: std::mem::take(&mut err),
                });
            }
            let wait = match until {
                Some(u) => {
                    Duration::from_millis(5).min(u.saturating_duration_since(Instant::now()))
                }
                None => Duration::from_millis(5),
            };
            sleep(wait);
        }
    })();
    if !reaped {
        kill_tree(child_pid);
    }
    let _ = kill_process_group(pid, Signal::KILL);
    let _ = child.wait();
    result.map_err(|reason| OutputError {
        reason,
        stdout: out,
        stderr: err,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_input_both_outputs_and_exit_status() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "cat; printf error >&2; exit 7"]);
        let out = output(
            &mut command,
            Some(b"input"),
            Instant::now() + Duration::from_secs(2),
            1024,
        )
        .unwrap();
        assert_eq!(out.stdout, b"input");
        assert_eq!(out.stderr, b"error");
        assert_eq!(out.status.code(), Some(7));
    }

    #[test]
    fn a_child_that_does_not_read_cannot_hold_stdin_past_the_deadline() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        let start = Instant::now();
        let input = vec![b'x'; 1024 * 1024];
        let error = output(
            &mut command,
            Some(&input),
            start + Duration::from_millis(60),
            1024,
        )
        .unwrap_err();
        assert!(error.contains("time limit"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_stop_kills_the_whole_group_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            &format!("sleep 30 & echo $! > {}; wait", pid.display()),
        ]);
        let started = Instant::now();
        // Stopped once the pid is written whole, not when the redirect
        // makes the file.
        let stop = || std::fs::read_to_string(&pid).is_ok_and(|p| p.ends_with('\n'));
        let out = output_unless(
            &mut command,
            None,
            Instant::now() + Duration::from_secs(60),
            1024,
            &stop,
        );
        assert_eq!(out.unwrap_err(), "command was stopped");
        assert!(started.elapsed() < Duration::from_secs(20));
        let child = std::fs::read_to_string(&pid).unwrap();
        // The group's sleep was killed with it; give its parent's reaping a
        // moment, since init reaps an orphan.
        let gone = (0..200).any(|_| {
            sleep(Duration::from_millis(10));
            !std::path::Path::new(&format!("/proc/{}", child.trim())).exists()
        });
        assert!(gone, "the group's other process is gone");
    }

    #[test]
    fn child_exiting_before_reading_stdin_still_returns_its_output() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'out'; printf 'err' >&2; exit 1"]);
        let input = vec![b'x'; 256 * 1024];
        let out = output(
            &mut command,
            Some(&input),
            Instant::now() + Duration::from_secs(2),
            1024,
        )
        .unwrap();
        assert_eq!(out.stdout, b"out");
        assert_eq!(out.stderr, b"err");
        assert_eq!(out.status.code(), Some(1));
    }

    #[test]
    fn bounds_each_output_pipe() {
        for script in ["printf 12345", "printf 12345 >&2"] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            assert!(
                output(
                    &mut command,
                    None,
                    Instant::now() + Duration::from_secs(2),
                    4
                )
                .unwrap_err()
                .contains("exceeded 4 bytes")
            );
        }
    }

    #[test]
    fn output_observed_stops_process_group_when_tick_returns_err() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            &format!("sleep 30 & echo $! > {}; wait", pid_file.display()),
        ]);
        let started = Instant::now();
        let err = output_observed(
            &mut command,
            None,
            Instant::now() + Duration::from_secs(30),
            1024,
            &mut |_| {
                if fs::read_to_string(&pid_file).is_ok_and(|p| p.ends_with('\n')) {
                    return Err("memory floor exhausted".into());
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err, "memory floor exhausted");
        assert!(started.elapsed() < Duration::from_secs(5));
        let child = fs::read_to_string(&pid_file).unwrap();
        let gone = (0..200).any(|_| {
            sleep(Duration::from_millis(10));
            !std::path::Path::new(&format!("/proc/{}", child.trim())).exists()
        });
        assert!(gone, "descendant process {child} still alive");
    }

    #[test]
    fn kill_tree_kills_setsid_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                &format!(
                    "setsid sh -c 'echo $$ > {}; exec sleep 30' & wait",
                    pid_file.display()
                ),
            ])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut root = command.spawn().unwrap();
        let wait_until = Instant::now() + Duration::from_secs(5);
        while !fs::read_to_string(&pid_file).is_ok_and(|p| p.ends_with('\n')) {
            assert!(
                Instant::now() < wait_until,
                "timed out waiting for setsid child"
            );
            sleep(Duration::from_millis(10));
        }
        let child = fs::read_to_string(&pid_file).unwrap();
        assert!(std::path::Path::new(&format!("/proc/{}", child.trim())).exists());
        kill_tree(root.id());
        let _ = root.wait();
        let gone = (0..200).any(|_| {
            sleep(Duration::from_millis(10));
            !std::path::Path::new(&format!("/proc/{}", child.trim())).exists()
        });
        assert!(gone, "setsid descendant {child} still alive");
    }

    #[test]
    fn pin_process_rejects_mismatched_parent_and_signals_verified_child() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let me = pin_process(std::process::id(), None).expect("self pins");
        let (ppid, starttime) = proc_identity(pid).expect("child has /proc/<pid>/stat identity");
        assert_eq!(ppid, me.pid);
        assert!(starttime.bytes().all(|b| b.is_ascii_digit()), "{starttime}");

        // A mismatched parent PID simulates a recycled PID and refuses to pin.
        let wrong_parent = PinnedProc {
            pid: me.pid.wrapping_add(1),
            fd: pidfd_open(Pid::from_raw(me.pid as i32).unwrap(), PidfdFlags::empty()).unwrap(),
            starttime: me.starttime.clone(),
        };
        assert!(pin_process(pid, Some(&wrong_parent)).is_none());
        assert!(child.try_wait().unwrap().is_none());

        // With the real live parent, the process pins and exits on pidfd signal;
        // once reaped, `still_pinned` reports false.
        let pinned = pin_process(pid, Some(&me)).expect("child pins under real parent");
        assert!(still_pinned(&pinned));
        pidfd_send_signal(&pinned.fd, Signal::KILL).unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(!still_pinned(&pinned));
    }
}
