//! Once a day, after a backup: forget what burrow.backup.keep no longer keeps
//! and prune it, read back the next share of the repository in turn (all of
//! it every verifyDays days) and every share found damaged until it reads
//! back whole, then the drill. What it finds goes to state/problems,
//! reported on every pass until the next day's upkeep finds it gone: a new
//! backup, or another share reading back fine, clears nothing.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use crate::{Run, age, child, drill, read, touch, write};

/// How long the day's upkeep holds: under a day, so a daily backstop that
/// runs a little early still does it.
const DAY: Duration = Duration::from_secs(72_000);

/// Maximum `restic check --read-data-subset` invocations per daily pass:
/// today's scheduled share plus at most one previously damaged share.
pub const MAX_CHECKS_PER_PASS: usize = 2;

pub fn maintain(run: &Run) -> Result<(), String> {
    let cfg = run.cfg;
    let state = &cfg.state;
    let maintained = state.join("maintained");
    let fresh = fs::metadata(&maintained)
        .and_then(|m| m.modified())
        .is_ok_and(|t| age(t, SystemTime::now()) < DAY);
    if fresh {
        return Ok(());
    }
    let mut problems = Vec::new();
    let pruned = child::status(
        run.restic()
            .args(["forget", "--host", &cfg.host])
            .args(cfg.keep_args())
            .args(["--prune", "-q"])
            .stdin(Stdio::null()),
        cfg.transfer_timeout(),
    )
    .map_err(|e| format!("restic forget --prune: {e}"))?
    .success();
    if !pruned {
        problems.push("restic forget --prune failed".to_owned());
    }
    let part = cursor(read(&state.join("check-next"))?.as_deref(), cfg.verify_days);
    let today = format!("{part}/{}", cfg.verify_days);
    let prior = damaged_queue(read(&state.join("damaged"))?.as_deref().unwrap_or(""));
    let (to_check, deferred) = plan_checks(&today, &prior, MAX_CHECKS_PER_PASS);
    let mut checked_damaged = Vec::new();
    for spec in &to_check {
        let whole = child::status(
            run.restic()
                .args(["check", "-q", &format!("--read-data-subset={spec}")])
                .stdin(Stdio::null())
                .stdout(io::stderr()),
            cfg.transfer_timeout(),
        )
        .map_err(|e| format!("restic check of part {spec}: {e}"))?
        .success();
        if !whole {
            checked_damaged.push(spec.clone());
            problems.push(format!(
                "restic check found damage reading part {spec} of the repository back"
            ));
        }
    }
    for spec in &deferred {
        problems.push(format!(
            "restic check previously found damage in part {spec} (recheck deferred to a later pass)"
        ));
    }
    // Rotate unchecked deferred entries ahead of checked damaged ones so every
    // damaged share gets rechecked in turn within MAX_CHECKS_PER_PASS.
    let still: String = deferred
        .iter()
        .chain(checked_damaged.iter())
        .map(|spec| format!("{spec}\n"))
        .collect();
    write(&state.join("damaged"), still.as_bytes())?;
    if !drill::drill(run, &cfg.drill) {
        problems.push("the restore drill failed".to_owned());
    }
    let listed: String = problems.iter().map(|p| format!("{p}\n")).collect();
    write(&state.join("problems"), listed.as_bytes())?;
    // Last, so an upkeep cut short is done again in full, on the same share.
    write(
        &state.join("check-next"),
        format!("{}\n", part % cfg.verify_days + 1).as_bytes(),
    )?;
    touch(&maintained)
}

/// The day's share, from the cursor kept: one that isn't a whole number
/// (cut short, say) starts over at the first, and one from a bigger
/// verifyDays folds into range.
pub fn cursor(kept: Option<&str>, days: u32) -> u32 {
    let part = kept
        .filter(|k| (1..=9).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|k| k.parse::<u32>().ok())
        .filter(|&p| p >= 1)
        .unwrap_or(1);
    (part - 1) % days + 1
}

fn parse_share(line: &str) -> Option<String> {
    let number = |s: &str| (1..=3).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
    let (n, t) = line.split_once('/')?;
    if !number(n) || !number(t) {
        return None;
    }
    let (n, t): (u32, u32) = (n.parse().ok()?, t.parse().ok()?);
    (1 <= n && n <= t && t <= 256).then(|| format!("{n}/{t}"))
}

/// The shares found damaged and not yet read back whole, as N/T: only the
/// ones restic takes (1 <= N <= T <= 256), whatever verifyDays was when they
/// were found.
pub fn damaged(kept: &str) -> BTreeSet<String> {
    kept.lines().filter_map(parse_share).collect()
}

/// Valid damaged shares in file order, deduplicated.
fn damaged_queue(kept: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut queue = Vec::new();
    for share in kept.lines().filter_map(parse_share) {
        if seen.insert(share.clone()) {
            queue.push(share);
        }
    }
    queue
}

/// Select at most `max_checks` shares for this pass (always checking `today`
/// first, followed by prior damaged shares other than `today`) and return
/// `(to_check, deferred)` in order.
fn plan_checks(
    today: &str,
    prior_damaged: &[String],
    max_checks: usize,
) -> (Vec<String>, Vec<String>) {
    let mut to_check = vec![today.to_owned()];
    let mut deferred = Vec::new();
    let prior_budget = max_checks.saturating_sub(1);
    let mut prior_taken = 0;
    for share in prior_damaged {
        if share == today {
            continue;
        }
        if prior_taken < prior_budget {
            to_check.push(share.clone());
            prior_taken += 1;
        } else {
            deferred.push(share.clone());
        }
    }
    (to_check, deferred)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cursor_starts_over_when_it_doesnt_read() {
        for (kept, days, part) in [
            (None, 30, 1),
            (Some(""), 30, 1),
            (Some("1"), 30, 1),
            (Some("7"), 30, 7),
            (Some("30"), 30, 30),
            (Some("31"), 30, 1),
            (Some("45"), 30, 15),
            (Some("0"), 30, 1),
            (Some("007"), 30, 7),
            (Some("x"), 30, 1),
            (Some("2 "), 30, 1),
            (Some("1\n2"), 30, 1),
            (Some("1234567890"), 30, 1),
            (Some("123456789"), 2, 1),
            (Some("2"), 1, 1),
        ] {
            assert_eq!(cursor(kept, days), part, "{kept:?} of {days}");
        }
    }

    #[test]
    fn only_shares_restic_takes_stay_damaged() {
        let got: Vec<String> = damaged(
            "2/2\n0/2\n3/2\n1/256\n1/257\n007/030\nx/2\n1/2/3\n1/\n/2\n2/2\n1234/5000\n1/1",
        )
        .into_iter()
        .collect();
        assert_eq!(got, ["1/1", "1/256", "2/2", "7/30"]);
    }

    #[test]
    fn plan_checks_caps_checks_per_pass_and_preserves_deferred_order() {
        let prior = vec![
            "2/30".to_owned(),
            "5/30".to_owned(),
            "7/30".to_owned(),
            "9/30".to_owned(),
        ];
        // Today is distinct: today + 1 prior checked, 3 deferred in order.
        let (to_check, deferred) = plan_checks("10/30", &prior, MAX_CHECKS_PER_PASS);
        assert_eq!(to_check, ["10/30", "2/30"]);
        assert_eq!(deferred, ["5/30", "7/30", "9/30"]);
        assert!(to_check.len() <= MAX_CHECKS_PER_PASS);

        // Today already in prior damaged: skipped for prior slot, not duplicated.
        let (to_check, deferred) = plan_checks("5/30", &prior, MAX_CHECKS_PER_PASS);
        assert_eq!(to_check, ["5/30", "2/30"]);
        assert_eq!(deferred, ["7/30", "9/30"]);
        assert!(to_check.len() <= MAX_CHECKS_PER_PASS);
    }

    #[test]
    fn damaged_queue_preserves_order_and_deduplicates() {
        let queue = damaged_queue("5/30\nbad\n2/30\n5/30\n009/030\n999/30\n7/30\n");
        assert_eq!(queue, ["5/30", "2/30", "9/30", "7/30"]);

        // Simulate FIFO rotation when deferred shares precede checked damaged ones.
        let (to_check, deferred) = plan_checks("10/30", &queue, MAX_CHECKS_PER_PASS);
        assert_eq!(to_check, ["10/30", "5/30"]);
        let rotated: Vec<String> = deferred.into_iter().chain(to_check).collect();
        assert_eq!(rotated, ["2/30", "9/30", "7/30", "10/30", "5/30"]);
    }
}
