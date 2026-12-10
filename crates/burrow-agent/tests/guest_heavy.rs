//! `heavy` in a plugin's VM (plugin/guest.rs), as the image wraps it
//! (modules/agents/plugin-guest.nix), against a host that serves one heavy
//! connection at a time, as plugin/vm.rs's does: a slot for a connection,
//! held until it closes, while the next connection waits.

use std::io::{self, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use burrow_test::Within;

/// The share the host's slot has.
const SHARE: &str = "3";

/// A VM's `heavy` on PATH, and the host's socket it reaches.
struct Vm {
    dir: tempfile::TempDir,
    socket: PathBuf,
    /// Connections the host has taken a slot for.
    slots: Arc<AtomicUsize>,
}

impl Vm {
    fn new() -> Vm {
        Vm::hosted(|mut stream| {
            // Held until the guest lets go; the next one waits.
            let _ = io::copy(&mut stream, &mut io::sink());
        })
    }

    /// A host that lets go of each slot `after` it gave it, as one whose
    /// `_hold` heavy stopped does.
    fn letting_go(after: Duration) -> Vm {
        Vm::hosted(move |stream| {
            thread::sleep(after);
            drop(stream);
        })
    }

    /// A VM whose host gives a slot for each connection, then does `hold`
    /// with it.
    fn hosted(hold: impl Fn(UnixStream) + Send + 'static) -> Vm {
        Vm::hosted_grant(SHARE, hold)
    }

    fn hosted_grant(grant: &'static str, hold: impl Fn(UnixStream) + Send + 'static) -> Vm {
        let dir = tempfile::tempdir().unwrap();
        let guest = burrow_test::program!("burrow-agent-guest");
        burrow_test::executable(
            dir.path().join("heavy"),
            format!("#!/bin/sh\nexec {guest} heavy \"$@\"\n"),
        );
        let socket = dir.path().join("heavy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let slots = Arc::new(AtomicUsize::new(0));
        let taken = slots.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                taken.fetch_add(1, Ordering::SeqCst);
                if writeln!(stream, "{grant}").is_ok() {
                    hold(stream);
                }
            }
        });
        Vm { dir, socket, slots }
    }

    /// `heavy ARGS...` in the VM, with `HEAVY_SLOT` as `slot`, run to its
    /// end or for 30 seconds, when it and all it started are killed.
    fn heavy(&self, slot: Option<&str>, args: &[&str]) -> Within {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            [self.dir.path().to_owned()]
                .into_iter()
                .chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let mut c = burrow_test::command(self.dir.path().join("heavy"));
        c.args(args)
            .env("PATH", path)
            .env("HEAVY_SOCKET", &self.socket)
            .env_remove(burrow_heavy::TIMEOUT)
            .env_remove("HEAVY_SLOT");
        if let Some(slot) = slot {
            c.env("HEAVY_SLOT", slot);
        }
        burrow_test::output_within(&mut c, Duration::from_secs(30))
    }

    fn slots(&self) -> usize {
        self.slots.load(Ordering::SeqCst)
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn a_nested_heavy_runs_in_the_outer_slot_without_a_second_connection() {
    let say = "echo $HEAVY_SLOT $HEAVY_JOBS $CARGO_BUILD_JOBS; exit 7";
    for (deep, args) in [
        (2, &["--", "heavy", "--", "sh", "-c", say][..]),
        (3, &["--", "heavy", "--", "heavy", "sh", "-c", say]),
    ] {
        let vm = Vm::new();
        let run = vm.heavy(None, args);
        assert!(
            !run.killed,
            "{deep} deep: still waiting after 30s, the inner call on the host's one connection: {}",
            text(&run.output.stderr)
        );
        assert_eq!(
            run.output.status.code(),
            Some(7),
            "{deep} deep: {}",
            text(&run.output.stderr)
        );
        assert_eq!(
            text(&run.output.stdout),
            format!("host {SHARE} {SHARE}\n"),
            "{deep} deep"
        );
        assert_eq!(vm.slots(), 1, "{deep} deep");
    }
}

#[test]
fn a_command_a_nested_heavy_cant_start_fails_as_a_shell_says() {
    let vm = Vm::new();
    let run = vm.heavy(None, &["--", "heavy", "--", "./no-such-command"]);
    assert!(
        !run.killed,
        "still waiting after 30s, the inner call on the host's one connection: {}",
        text(&run.output.stderr)
    );
    assert_eq!(
        run.output.status.code(),
        Some(127),
        "{}",
        text(&run.output.stderr)
    );
    assert_eq!(vm.slots(), 1);
}

#[test]
fn outside_a_slot_heavy_takes_one_of_the_hosts() {
    // Unset, or empty as burrow-heavy reads it: neither is a slot.
    for slot in [None, Some("")] {
        let vm = Vm::new();
        let run = vm.heavy(slot, &["--", "sh", "-c", "echo $HEAVY_SLOT $HEAVY_JOBS"]);
        assert!(!run.killed, "{slot:?}: {}", text(&run.output.stderr));
        assert!(
            run.output.status.success(),
            "{slot:?}: {}",
            text(&run.output.stderr)
        );
        assert_eq!(
            text(&run.output.stdout),
            format!("host {SHARE}\n"),
            "{slot:?}"
        );
        assert_eq!(vm.slots(), 1, "{slot:?}");
    }
}

/// Whether process `pid` has gone (or is only a zombie, waiting for whoever
/// it was handed to).
fn gone(pid: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat.rsplit_once(") ").map(|(_, rest)| &rest[..1]);
        if matches!(state, None | Some("Z")) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_slot_the_host_lets_go_of_stops_the_command_and_all_it_started() {
    // heavy on the host stopped its `_hold` (a ceiling, a restart): the
    // slot is another run's now, so the command mustn't go on unslotted.
    let vm = Vm::letting_go(Duration::from_millis(500));
    let pid = vm.dir.path().join("pid");
    let script = format!("sleep 60 & echo $! > {}; wait", pid.display());
    let started = Instant::now();
    let run = vm.heavy(None, &["--", "sh", "-c", &script]);
    assert!(
        !run.killed,
        "still running after 30s, unslotted: {}",
        text(&run.output.stderr)
    );
    assert_eq!(
        run.output.status.code(),
        Some(124),
        "{}",
        text(&run.output.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert!(
        text(&run.output.stderr).contains("the host let go of its slot"),
        "{}",
        text(&run.output.stderr)
    );
    let child = std::fs::read_to_string(&pid).unwrap();
    assert!(
        gone(child.trim()),
        "the command's own child {} went on",
        child.trim()
    );
    assert_eq!(vm.slots(), 1);
}

#[test]
fn a_command_past_its_timeout_is_stopped_and_its_slot_let_go() {
    let vm = Vm::new();
    let pid = vm.dir.path().join("pid");
    let script = format!("sleep 60 & echo $! > {}; wait", pid.display());
    let started = Instant::now();
    let run = vm.heavy(None, &["--timeout", "1", "--", "sh", "-c", &script]);
    assert!(
        !run.killed,
        "still running after 30s: {}",
        text(&run.output.stderr)
    );
    assert_eq!(
        run.output.status.code(),
        Some(124),
        "{}",
        text(&run.output.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    let child = std::fs::read_to_string(&pid).unwrap();
    assert!(
        gone(child.trim()),
        "the command's own child {} went on",
        child.trim()
    );
    // The host saw the connection close: the next run gets a slot.
    let next = vm.heavy(None, &["--", "true"]);
    assert!(
        !next.killed && next.output.status.success(),
        "{}",
        text(&next.output.stderr)
    );
    assert_eq!(vm.slots(), 2);
}

#[test]
fn a_cancelled_heavy_stops_its_command_and_keeps_its_status() {
    // The command is in a group of its own: heavy's TERM reaches it.
    let vm = Vm::new();
    let pid = vm.dir.path().join("pid");
    let script = format!(
        "sleep 60 & echo $! > {}; kill -TERM $PPID; wait",
        pid.display()
    );
    let run = vm.heavy(None, &["--", "sh", "-c", &script]);
    assert!(
        !run.killed,
        "still running after 30s: {}",
        text(&run.output.stderr)
    );
    // sh, stopped by TERM: 128 and its number, as a shell says it.
    assert_eq!(
        run.output.status.code(),
        Some(143),
        "{}",
        text(&run.output.stderr)
    );
    let child = std::fs::read_to_string(&pid).unwrap();
    assert!(
        gone(child.trim()),
        "the command's own child {} went on",
        child.trim()
    );
}

#[test]
fn a_command_that_ignores_term_is_killed_after_the_hosts_grace() {
    let vm = Vm::hosted_grant("3 1", |stream| {
        thread::sleep(Duration::from_millis(300));
        drop(stream);
    });
    let pid = vm.dir.path().join("pid");
    let script = format!(
        "trap '' TERM INT HUP; sleep 60 & echo $! > {}; wait",
        pid.display()
    );
    let started = Instant::now();
    let run = vm.heavy(None, &["--", "sh", "-c", &script]);
    let elapsed = started.elapsed();
    assert!(
        !run.killed,
        "still running after 30s: {}",
        text(&run.output.stderr)
    );
    assert_eq!(
        run.output.status.code(),
        Some(124),
        "{}",
        text(&run.output.stderr)
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "expected host 1s grace before KILL, took {elapsed:?}"
    );
    let child = std::fs::read_to_string(&pid).unwrap();
    assert!(
        gone(child.trim()),
        "the command's own child {} went on",
        child.trim()
    );
}
