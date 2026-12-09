//! Renovate's lock-file wait: a lock file refresh that lock-age
//! (lock_age.rs) refused only because nothing in it is old enough yet.
//! Renovate shows that as its artifacts status, red, and its comment on the
//! failure carries lock-age's output, whose last line (lock-age's `waiting`)
//! says when the first of the refresh's releases will be old enough. That's
//! no red CI for a job to fix but a date: the sweep waits for it ([`ripe`]),
//! then has Renovate refresh the branch again, which it won't by itself
//! while the branch doesn't conflict (sweep.rs).
//!
//! How far the sweep goes asking for that refresh and taking a request back
//! is configured via `burrow.updates.renovate.lockWait` and passed in
//! `Config.lock_wait`, matching Conary's `conary_github::flow::RenovateLockWait`
//! (which owns the defaults and `interval`/`drain`/`recovery` grace formulas),
//! so no stall reaches a job while the sweep is still at it.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// The status Renovate fails a refresh's artifacts with.
pub const ARTIFACTS: &str = "renovate/artifacts";
/// The title of Renovate's comment on it.
pub const PROBLEM: &str = "Artifact update problem";
/// lock-age's last line when all it refused is too young, up to the time
/// it gives (lock-age's `waiting`, whose test holds it to these words) ...
pub const WAITING: &str = "lock-age: nothing in the refresh is old enough until ";
/// ... and that time, as lock-age writes it.
pub const STAMP: &str = r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ";

/// A fenced block in Renovate's comment: from a line of three backticks
/// alone to the next line starting with them.
static BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?ms)^```\n(.*?)^```").expect("a regex"));
/// lock-age's [`WAITING`] line, all of it.
static WAITING_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\A{}({STAMP})\z", regex::escape(WAITING))).expect("a regex")
});

/// When the refresh Renovate's comment `body` is about has something old
/// enough, in seconds since the epoch, or None: only when every failure in
/// it is lock-age's for age, each block's last line its [`WAITING`] line.
pub fn when(body: &str) -> Option<i64> {
    if !body.contains(PROBLEM) {
        return None;
    }
    let mut last = None;
    for block in BLOCK.captures_iter(body) {
        let line = block[1]
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())?;
        let at: jiff::Timestamp = WAITING_LINE.captures(line)?[1].parse().ok()?;
        last = last.max(Some(at.as_second()));
    }
    last
}

/// [`when`] for the newest of Renovate's comments on the failure, of a
/// PR's comments as REST pages them (oldest first): Renovate keeps one, and
/// takes it down once the artifacts go through. `login` is who Renovate
/// comments as, as REST spells it: an App's bot as SLUG[bot], a name no
/// person's can be. An empty one is no one's.
pub fn ripe(pages: &[Value], login: &str) -> Option<i64> {
    if login.is_empty() {
        return None;
    }
    let body = pages
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .rev()
        .filter(|c| c["user"]["login"].as_str() == Some(login))
        .filter_map(|c| c["body"].as_str())
        .find(|body| body.contains(PROBLEM))?;
    when(body)
}

#[cfg(test)]
mod tests;
