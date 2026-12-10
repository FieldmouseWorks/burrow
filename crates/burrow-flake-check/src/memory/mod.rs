//! Bound concurrent evaluations by both the machine and every visible
//! cgroup ancestor, sharing one reservation count across the machine (#1681).
//! An unreadable limit means one evaluation, never infinity.
//! Each started evaluation reserves its expected peak (learned from recent
//! runs with a [`RESERVE`] floor), an unseen key is probed alone first, a
//! local run in a heavy slot or self-hosted runner is capped at [`SHARED`]
//! evaluations (its negative's check builds at [`SHARED_BUILDS`]), and below the watch floor the biggest non-eldest evaluation—or a lone
//! evaluation on a shared host or alongside another active lease—is stopped
//! before the host's OOM guard acts.
use super::*;
use crate::reserve::{RESERVE, machine_pool, read_rss_bytes, room_and_capacity_from, watch_floor};
use std::ffi::OsStr;
use std::time::Duration;

mod batches;
mod guarded;
mod parallel;
mod watch;

pub use batches::parallel_batches;
pub use guarded::guarded_with_key;
#[cfg(test)]
pub(crate) use parallel::parallel_until_test;
pub use parallel::{parallel, parallel_until, solo};
pub use watch::Slot;

/// Available memory and effective memory ceiling (min of `MemTotal` and any
/// finite cgroup limit) for this job.
fn room_and_capacity() -> Result<(i128, Option<i128>)> {
    // MEMINFO and CGROUP_PROC stand in for /proc/meminfo and /proc/self in
    // debug/test builds only. Release builds always read real kernel paths.
    let meminfo = if cfg!(debug_assertions) {
        env::var_os("MEMINFO")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/proc/meminfo".into())
    } else {
        PathBuf::from("/proc/meminfo")
    };
    let proc = if cfg!(debug_assertions) {
        env::var_os("CGROUP_PROC")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/proc/self".into())
    } else {
        PathBuf::from("/proc/self")
    };
    room_and_capacity_from(&meminfo, &proc).map_err(err)
}

fn room() -> Result<i128> {
    room_and_capacity().map(|(free, _)| free)
}

/// Effective memory ceiling (min of `MemTotal` and any finite cgroup limit)
/// for this job, or `None` when unknown.
pub(crate) fn capacity() -> Option<i128> {
    room_and_capacity().ok().and_then(|(_, cap)| cap)
}

/// How often the watch reads the room left. An evaluation grows by tens of
/// megabytes a second, well inside the watch floor between two reads.
pub(super) const POLL: Duration = Duration::from_millis(200);
/// Route memory-budget diagnostics to stderr when stdout carries structured
/// data (such as `burrow-flake-check plan`'s canonical JSON).
static LOG_TO_STDERR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn log_to_stderr(enabled: bool) {
    LOG_TO_STDERR.store(enabled, std::sync::atomic::Ordering::SeqCst);
}
pub(super) fn note(msg: impl std::fmt::Display) {
    if LOG_TO_STDERR.load(std::sync::atomic::Ordering::SeqCst) {
        eprintln!("{msg}");
    } else {
        println!("{msg}");
    }
}
/// How many evaluations side by side `free` and `cores` give at `expected`
/// bytes each, and always at least one.
fn fits_with(free: i128, cores: usize, expected: i128) -> usize {
    cores.min((free / expected.max(1)).max(1) as usize).max(1)
}
/// How many evaluations side by side `free` and `cores` give at [`RESERVE`]
/// each, and always one.
#[cfg(test)]
fn fits(free: i128, cores: usize) -> usize {
    fits_with(free, cores, RESERVE)
}
/// How many evaluations fit concurrently while preserving `headroom`.
fn fits_budget(free: i128, headroom: i128, cores: usize, expected: i128) -> usize {
    fits_with((free - headroom).max(0), cores, expected)
}
/// How many run side by side, for the rest of the run: what the job's
/// memory, learned peak, and cores give at its start, one fewer after each
/// stop, never fewer than one.
pub struct Side(std::sync::atomic::AtomicUsize);
impl Side {
    fn new(n: usize) -> Self {
        Side(n.max(1).into())
    }
    pub fn get(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// One fewer from here on, and how many that leaves; none at one.
    pub(super) fn fewer(&self) -> Option<usize> {
        use std::sync::atomic::Ordering::SeqCst;
        self.0
            .try_update(SeqCst, SeqCst, |n| (n > 1).then(|| n - 1))
            .ok()
            .map(|n| n - 1)
    }
}
#[cfg(test)]
pub(crate) fn test_side(n: usize) -> Side {
    Side::new(n)
}
/// How many evaluations a run that shares its machine has side by side at
/// most, however much is free: one. Two of burrow's NixOS checks evaluated
/// side by side hold 40G and more, past what a slot's share of the machine
/// leaves, and the watch stopping one throws away all it had evaluated.
const SHARED: usize = 1;
/// How many of the negative's check builds a run that shares its machine
/// has side by side at most ([`build_side`]). A build is the nix daemon's,
/// not an evaluation of the run's own, and what a caught failure evaluates
/// runs alone, in its verify turn (`schedule.rs`), so two builds side by
/// side are never two evaluations.
const SHARED_BUILDS: usize = 2;
/// Whether a run shares its machine: a run in a heavy slot (`HEAVY_SLOT`,
/// which heavy sets for what it runs, a number or `all`) or a self-hosted
/// runner's job (`RUNNER_ENVIRONMENT`, which the Actions runner sets for
/// each job: `self-hosted` on a machine's own runners). Not any other, such
/// as a job on GitHub's own runners (`github-hosted`), which has its
/// machine to itself.
fn shares(slot: Option<&OsStr>, runner: Option<&OsStr>) -> bool {
    let slotted = slot.is_some_and(|s| !s.is_empty());
    let self_hosted = runner.is_some_and(|r| r == "self-hosted");
    slotted || self_hosted
}
fn shares_now() -> bool {
    shares(
        env::var_os("HEAVY_SLOT").as_deref(),
        env::var_os("RUNNER_ENVIRONMENT").as_deref(),
    )
}
/// What `free`, `headroom`, `expected`, and `cores` give, within what a run
/// that shares its machine may have.
fn sized_with(
    free: Result<i128>,
    headroom: i128,
    cores: usize,
    expected: i128,
    shared: Option<usize>,
) -> usize {
    let fit = match free {
        Ok(free) => fits_budget(free, headroom, cores, expected),
        Err(e) => {
            note(format_args!(
                "this job's memory limit is unknown ({e}): one evaluation at a time"
            ));
            1
        }
    };
    shared.map_or(fit, |n| fit.min(n))
}
#[cfg(test)]
fn sized(free: Result<i128>, cores: usize, shared: Option<usize>) -> usize {
    let fit = match free {
        Ok(free) => fits(free, cores),
        Err(e) => {
            note(format_args!(
                "this job's memory limit is unknown ({e}): one evaluation at a time"
            ));
            1
        }
    };
    shared.map_or(fit, |n| fit.min(n))
}
/// How many evaluations run side by side: what the job's memory, the
/// learned peak and its cores give, and on a machine it shares, no more
/// than [`SHARED`].
pub fn side() -> Side {
    sized_now(SHARED)
}
/// How many of the negative's check builds run side by side: as [`side`],
/// but no more than [`SHARED_BUILDS`] on a machine it shares.
pub fn build_side() -> Side {
    sized_now(SHARED_BUILDS)
}
fn sized_now(shared_cap: usize) -> Side {
    let cores = string(cmd("nproc", &[]))
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let shared = shares_now().then_some(shared_cap);
    let pool = machine_pool("apart");
    let expected = pool.expected().unwrap_or(RESERVE);
    let (free, cap) = match room_and_capacity() {
        Ok((free, cap)) => (Ok(free), cap),
        Err(e) => (Err(e), None),
    };
    let headroom = watch_floor(cap, shared.is_some());
    Side::new(sized_with(free, headroom, cores, expected, shared))
}
/// What the watch reads: the room left, what a process holds, and the floor
/// below which it sheds load.
pub struct Gauge {
    pub(super) room: Box<dyn Fn() -> Result<i128> + Sync>,
    pub(super) held: Box<dyn Fn(u32) -> i128 + Sync>,
    pub(super) floor: i128,
}
impl Gauge {
    pub(super) fn machine() -> Self {
        let cap = room_and_capacity().ok().and_then(|(_, cap)| cap);
        let floor = watch_floor(cap, shares_now());
        Gauge {
            room: Box::new(room),
            held: Box::new(read_rss_bytes),
            floor,
        }
    }
}
#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod batch_tests;
#[cfg(test)]
mod tests;
