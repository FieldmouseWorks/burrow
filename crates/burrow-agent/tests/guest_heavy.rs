//! `heavy` in a plugin's VM (plugin/guest.rs), as the image wraps it
//! (modules/agents/plugin-guest.nix), against a host that serves one heavy
//! connection at a time, as plugin/vm.rs's does: a slot for a connection,
//! held until it closes, while the next connection waits.

use std::io::{self, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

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
                if writeln!(stream, "{SHARE}").is_ok() {
                    // Held until the guest lets go; the next one waits.
                    let _ = io::copy(&mut stream, &mut io::sink());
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
