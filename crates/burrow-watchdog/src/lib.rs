//! burrow-watchdog: work that has stopped moving gets a look before anyone
//! has to notice it (modules/watchdog.nix runs it).
//!
//! Each source (proj's jobs, say) keeps a watch file of what it waits on
//! right now, and by when each wait should have ended:
//!
//! ```text
//! {"at": EPOCH, "items": {KEY: {"what": "...", "link": URL or null,
//!   "phase": "...", "since": EPOCH, "due": EPOCH, "kick": "HANDLER[/OWNER/REPO]" or null,
//!   "wait", "wait_on", "released", "never", "paused": as its source says}}}
//! ```
//!
//! `phase` says what the item waits on, and `since` when it started waiting
//! on that: a new phase is progress, with a deadline of its own. `at` is when
//! the source last wrote the file. One that should write it at least every
//! `stale` seconds and hasn't is stuck itself, and its items wait with it:
//! one stall, not one an item. A source with typed waits (proj's) says more
//! of each ([`watch::Waiting`]): what it waits on, when that was released,
//! why it can never end, and the owner's pause it waits on.
//!
//! One rule ([`rule`]) says which items are stalls, over every source at
//! once: a wait released and not moving within `releasedGrace`, a wait
//! that can't end (a cycle, a wait on what doesn't exist, one that names
//! nothing), or one past its deadline. A wait the owner chose, a paused
//! repo's, is none of these: it's shown, and never escalated.
//!
//! A pass (burrow-events starts one when a source kicks it because its items
//! changed, when a job of its ends, and at the deadline it booked last) takes
//! each stall a step further, and no further while that step has time left:
//!
//!   1. An item that names a kick is kicked: a delivery GitHub never made,
//!      say, costs a pass, not a job. Items that share a kick share one. It's
//!      looked at again GRACE later.
//!   2. Still stuck: one agent job (proj, in the machine's own project,
//!      ahead of the line, on the stuck role) gets every stall that's ready,
//!      each named with its wait and which of the three it is, to find why
//!      and get it moving. Not a turn only waiting for a slot (`line`), which
//!      that job would only queue ahead of: that goes straight to step 3.
//!      Before it starts, a preflight ([`preflight`]) reads what the machine
//!      says of each, read-only and bounded, with no model: a failed unit
//!      systemd shows recovered gets its source's kick in place of a job
//!      (its kick step, once, looked at again GRACE later), and the job's
//!      task ends with what was read of the rest, capped. A pass that lost
//!      its state takes back the job at work under the same stalls.
//!   3. Still stuck GRACE after that job has ended, escalateAfter after it was
//!      handed, or START after it was handed if it hasn't started (what's
//!      stuck may be the slot it waits for): it goes to the steward's "Stuck
//!      in the pipeline" issue (the steward publishes escalated.json with the
//!      rest of that issue), and that's the last step. Its job, if it still
//!      waits for a slot and no other stall needs it, is withdrawn (proj
//!      withdraw): it would only take a slot for what the issue has now.
//!      proj's inbox hands the issue to a job of its own, run --unstick so it
//!      never waits in proj's line, and each new entry is that job's next
//!      turn; it puts what's truly the owner's in front of them itself.
//!   4. The owner hears, one notice a stall (notify), closed once it clears,
//!      only of what the stuck issue can't take: with no steward, when the
//!      steward is what's stuck, or when it's the stuck issue's own job
//!      (`unstick`), which the issue would only hand to itself. A notice from
//!      before the stuck issue took its stall on is closed. A stall told of
//!      keeps its job, queued or not: the only agent still on it.
//!
//! notify never says whether GitHub took a notice, so one is sent again every
//! RENOTIFY while its stall lasts (notify adds a comment at most once a day).
//! A close is sent again on every pass until `notify pending` says it got
//! through, and the stall waits beside it meanwhile: back as it was (its
//! source stale a while, say), it carries on from where it had got to, its
//! notice still open. The hourly catch-up's pass is the latest a retry waits.
//!
//! A stall whose item a run has taken up (`refresh`) hasn't cleared: it
//! waits as it was, its kick, job and issue entry kept, till the run ends.
//! A stall that clears is otherwise forgotten, and so is all it escalated,
//! its job withdrawn the same way if it never got a slot. A job that finds
//! an item legitimately waiting (a long build, a PR that has to land first)
//! doesn't sit on it: it ends by naming a condition the watchdog checks
//! without a model, and a deadline ([`hold`]):
//!
//! ```text
//! burrow-watchdog wait SOURCE KEY MINUTES CONDITION... WHY
//! ```
//!
//! `burrow-watchdog status` prints what each source waits on and how far each
//! stall has gone, changing nothing.

pub mod config;
pub mod degradations;
pub mod hold;
pub mod ladder;
pub mod owner;
pub mod preflight;
pub mod rule;
pub mod state;
pub mod units;
pub mod watch;
pub mod words;
pub mod world;

/// Seconds in a minute.
pub const MIN: f64 = 60.0;
/// For a kicked pass, or a job's fix, to show.
pub const GRACE: f64 = 5.0 * MIN;
/// For the watchdog's own job to get a slot.
pub const START: f64 = 15.0 * MIN;
/// A job that couldn't start is tried again this long after.
pub const RETRY: f64 = 5.0 * MIN;
/// A notice to the owner is sent again this often while its stall lasts.
pub const RENOTIFY: f64 = 60.0 * MIN;
/// The latest deadline a job's hold may name, in minutes from when it's
/// named.
pub const WAIT_MAX: u64 = 6 * 60;
/// How soon a pass looks again at a hold that stands. Nothing kicks one
/// when what it's held on changes (a unit's state, the machine's revision,
/// a PR, a label), so while a hold stands a pass is booked this far on, and
/// none for it once no hold does.
pub const HOLD_LOOK: f64 = 5.0 * MIN;
/// The source that publishes the stuck issue.
pub const STEWARD: &str = "autoland";
/// The source whose items are proj jobs.
pub const PROJ: &str = "proj";
/// The source whose items are the machine's failed units and crashes
/// (burrow-units).
pub const UNITS: &str = "units";
/// What the stuck issue says of each stall on it.
pub const ESCALATED: &str = "Stalled, and an agent job couldn't move it";
/// What it says of a turn waiting for a slot past its deadline, which no
/// job was handed (one would only have queued too).
pub const IN_LINE: &str = "Waiting in proj's line past its deadline";

/// The time now, in seconds since the epoch, as the watch files have it.
pub fn now() -> f64 {
    burrow_process::stamp().as_secs_f64()
}

/// Write `args` and a trailing newline to `out`. A closed pipe
/// (`BrokenPipe`) is treated as success so piping into `head` or `grep -q`
/// neither panics nor fails a `pipefail` pipeline.
fn write_line_to(
    mut out: impl std::io::Write,
    args: std::fmt::Arguments<'_>,
) -> std::io::Result<()> {
    match writeln!(out, "{args}").and_then(|()| out.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// Write `text` and a trailing newline to stdout, treating a closed pipe as
/// success and returning any other I/O error.
pub fn put_line(text: &str) -> Result<(), String> {
    write_line_to(std::io::stdout().lock(), format_args!("{text}"))
        .map_err(|e| format!("stdout: {e}"))
}

/// Write a progress line to stdout without panicking or failing a pass when
/// stdout is closed or unavailable.
pub(crate) fn say_args(args: std::fmt::Arguments<'_>) {
    let _ = write_line_to(std::io::stdout().lock(), args);
}

macro_rules! say {
    ($($arg:tt)*) => {
        $crate::say_args(format_args!($($arg)*))
    };
}
pub(crate) use say;

#[cfg(test)]
mod tests {
    use super::write_line_to;
    use std::io::{self, Write};

    struct FailWriter {
        fail_on_flush: bool,
        kind: io::ErrorKind,
    }

    impl Write for FailWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_on_flush {
                Ok(buf.len())
            } else {
                Err(io::Error::from(self.kind))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_on_flush {
                Err(io::Error::from(self.kind))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn write_line_to_handles_writes_broken_pipe_and_other_errors() {
        let mut buf = Vec::new();
        write_line_to(&mut buf, format_args!("hello")).unwrap();
        assert_eq!(buf, b"hello\n");

        write_line_to(
            FailWriter {
                fail_on_flush: false,
                kind: io::ErrorKind::BrokenPipe,
            },
            format_args!("hello"),
        )
        .unwrap();

        write_line_to(
            FailWriter {
                fail_on_flush: true,
                kind: io::ErrorKind::BrokenPipe,
            },
            format_args!("hello"),
        )
        .unwrap();

        let err = write_line_to(
            FailWriter {
                fail_on_flush: false,
                kind: io::ErrorKind::PermissionDenied,
            },
            format_args!("hello"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
