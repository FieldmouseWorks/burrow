//! A proof check that's a command (`proofRuns`), fenced per check in a cgroup
//! of its own ([`fence`]), run through Conary's proof plugin and its producer
//! (`burrow-proof-plugin`):
//!
//! - `burrow-proof-plugin plugin CONFIG` is the plugin the flow runs
//!   ([`plugin`]), and `burrow-proof-plugin producer CONFIG` its producer
//!   ([`producer`]), which holds the key, signs and publishes;
//! - `burrow-proof work CONFIG ID` is a run's worker ([`work`]), as
//!   another user, in a unit of its own, whose exit is the verdict
//!   ([`verdict`]);
//! - `burrow-proof enter FENCE -- PROGRAM [ARG...]` runs `PROGRAM` inside
//!   its cgroup fence.

mod adopt;
pub mod blame;
pub mod fence;
pub mod inputs;
pub mod plugin;
pub mod prepared;
pub mod producer;
pub mod strikes;
pub mod turns;
pub mod work;

/// The run log in a proof run's folder.
pub const LOG: &str = "log";

/// A byte of a word systemd takes as it is in a unit's command line: no
/// quoting, no `$`, no `%`, no space.
pub fn plain(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"/._+@=,-".contains(&b)
}

/// A command's exit, as a verdict: `Some(true)` passed (0), `Some(false)`
/// failed (1 to 125); `None` is the machine failing, never a verdict: a
/// signal (128 and up, as a shell has it), a command not found or not
/// runnable (127, 126), or one no shell gives.
pub fn verdict(exit: i32) -> Option<bool> {
    match exit {
        0 => Some(true),
        1..=125 => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "producer_tests.rs"]
mod producer_tests;
