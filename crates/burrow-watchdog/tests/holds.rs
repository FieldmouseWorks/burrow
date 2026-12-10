//! No agent sits on a wait (burrow#851): a stuck-role job that finds a stall
//! legitimately waiting ends by naming what it waits on as a condition the
//! watchdog reads itself, and a deadline. While that holds nothing launches
//! another job; once it changes a job launches, and once the deadline
//! passes the stuck issue hears. On 2026-11-12 one job ran 20 turns, and
//! another 11, each re-reading everything to conclude "still waiting".

mod common;

use std::collections::BTreeMap;

use burrow_watchdog::hold::{Condition, Hold, wait};
use burrow_watchdog::{GRACE, HOLD_LOOK, MIN, START, WAIT_MAX};
use common::{H, Machine, T, item, named};
use serde_json::json;

const LANDS: &str = "sam/r#9 is open";

/// The steward's PR 7 stalled at `now`, a job handed it, and that job
/// ending by holding it on PR 9 staying open for `minutes`.
fn held(m: &Machine, minutes: u64) -> f64 {
    m.write(
        &m.steward,
        json!({"sam/r#7": item(T - 3.0 * H, T - MIN, None)}),
        T,
    );
    m.run(T);
    assert_eq!(m.runs().len(), 1);
    m.reads(LANDS, "open");
    let on = Condition::parse(&["pr", "sam/r#9", "open", "w"]).unwrap().0;
    let hold = Hold::new(on, minutes, "it lands once sam/r#9 does", T + MIN);
    let said = wait(&m.cfg, &m.world, "autoland", "sam/r#7", &hold).unwrap();
    assert!(said.contains("waiting on sam/r#9 is open until"), "{said}");
    m.state_of("job-1", "done");
    hold.until
}

// While what it waits on holds and its deadline is to come, nothing launches
// and nothing escalates, however many passes come, and a pass is booked to
// look again (at the deadline once that's sooner). At the deadline, still
// holding, the stuck issue hears, with no second job.
#[test]
fn nothing_launches_while_it_holds_and_the_deadline_escalates() {
    let m = Machine::new();
    let until = held(&m, 999);
    assert_eq!(until, T + MIN + WAIT_MAX as f64 * MIN);
    for now in [T + 2.0 * MIN, T + H, until - 1.0] {
        assert_eq!(m.run(now).0, Some(until.min(now + HOLD_LOOK)), "{now}");
    }
    assert_eq!((m.runs().len(), m.escalated().len()), (1, 0));
    assert!(m.world.read.borrow().iter().all(|r| r == LANDS));
    m.run(until);
    assert_eq!((m.runs().len(), m.escalated().len()), (1, 1));
    assert!(m.state().stalls.values().all(|st| st.hold.is_none()));
}

// Once what it waits on changes, a job launches for it again (the PR it
// waited on merged, and this one still hasn't moved), and nothing escalates.
#[test]
fn a_change_launches_a_job() {
    let m = Machine::new();
    let until = held(&m, 120);
    m.run(T + 10.0 * MIN);
    assert_eq!(m.runs().len(), 1);
    m.reads(LANDS, "merged");
    m.run(T + 20.0 * MIN);
    let runs = m.runs();
    assert_eq!((runs.len(), m.escalated().len()), (2, 0), "{runs:?}");
    let st = m.state().stalls.into_values().next().unwrap();
    assert_eq!((st.job.as_deref(), st.hold), (Some("job-2"), None));
    assert!(m.withdrawals().contains(&"job-1".to_owned()));
    assert!(until > T + 20.0 * MIN);
}

// Nothing kicks a pass when what a hold is on changes, whatever it's on: while
// one stands a pass is booked HOLD_LOOK on, well before its deadline, and
// that pass launches a job once it has changed. Then no hold stands, and
// none is booked for one.
#[test]
fn a_hold_is_looked_at_again_before_its_deadline() {
    for (words, says, holds, changed) in [
        (&["pr", "sam/r#9", "open"][..], LANDS, "open", "merged"),
        (
            &["unit", "box-build.service", "activating"][..],
            "box-build.service is activating",
            "activating",
            "failed",
        ),
        (
            &["deployed", "abc1234"][..],
            "the machine runs abc1234",
            "abc1234ff",
            "0123456",
        ),
    ] {
        let m = Machine::new();
        m.write(
            &m.steward,
            json!({"sam/r#7": item(T - 3.0 * H, T - MIN, None)}),
            T,
        );
        m.run(T);
        m.reads(says, holds);
        let on = Condition::parse(&[words, &["w"]].concat()).unwrap().0;
        let hold = Hold::new(on, 120, "it waits on that", T + MIN);
        wait(&m.cfg, &m.world, "autoland", "sam/r#7", &hold).unwrap();
        m.state_of("job-1", "done");
        let look = m.run(T + 2.0 * MIN).0.unwrap();
        assert_eq!(look, T + 2.0 * MIN + HOLD_LOOK, "{says}");
        assert!(look < hold.until, "{says}");
        m.reads(says, changed);
        let (wake, _) = m.run(look);
        assert_eq!((m.runs().len(), m.escalated().len()), (2, 0), "{says}");
        let st = m.state().stalls.into_values().next().unwrap();
        assert_eq!(
            (st.job.as_deref(), st.hold),
            (Some("job-2"), None),
            "{says}"
        );
        assert_eq!(wake, Some(look + START), "{says}");
    }
}

// A condition that changed by the time its deadline comes, with no pass
// between to see it, has a job look again: the stuck issue hears only of a
// hold that still holds, or can't be read, at its deadline.
#[test]
fn a_change_by_the_deadline_launches_a_job() {
    let m = Machine::new();
    let until = held(&m, 60);
    assert_eq!(m.run(T + 30.0 * MIN).0, Some(T + 30.0 * MIN + HOLD_LOOK));
    m.reads(LANDS, "merged");
    m.run(until + MIN);
    assert_eq!((m.runs().len(), m.escalated().len()), (2, 0));
    let st = m.state().stalls.into_values().next().unwrap();
    assert_eq!((st.job.as_deref(), st.hold), (Some("job-2"), None));
}

// A condition that can't be read holds: an unknown never ends a wait, and
// the deadline still comes.
#[test]
fn an_unread_condition_holds() {
    let m = Machine::new();
    let until = held(&m, 60);
    m.world.readings.borrow_mut().clear();
    assert_eq!(m.run(T + 30.0 * MIN).0, Some(T + 30.0 * MIN + HOLD_LOOK));
    assert_eq!((m.runs().len(), m.escalated().len()), (1, 0));
    m.run(until);
    assert_eq!(m.escalated().len(), 1);
}

// What isn't a stall can't be held, and a condition that doesn't hold now
// isn't what it waits on.
#[test]
fn what_cant_be_held() {
    let m = Machine::new();
    m.write(
        &m.steward,
        json!({"sam/r#7": item(T - 3.0 * H, T - MIN, None)}),
        T,
    );
    m.run(T);
    let on = || Condition::parse(&["pr", "sam/r#9", "open", "w"]).unwrap().0;
    let none = wait(
        &m.cfg,
        &m.world,
        "autoland",
        "sam/x#1",
        &Hold::new(on(), 30, "nothing", T),
    )
    .unwrap_err();
    assert!(none.contains("nothing to hold"), "{none}");
    m.reads(LANDS, "merged");
    let wrong = wait(
        &m.cfg,
        &m.world,
        "autoland",
        "sam/r#7",
        &Hold::new(on(), 30, "it lands first", T),
    )
    .unwrap_err();
    assert!(wrong.contains("doesn't hold now"), "{wrong}");
    assert!(m.state().stalls.values().all(|st| st.hold.is_none()));
}

// A held stall that clears for a while with nothing fixed (a switch resets
// the failed unit, which fails again on its next run) is the same stall when
// it's back before its deadline: no second job, and the stuck issue at the
// deadline. Back only after it, or in another phase: a stall of its own.
#[test]
fn a_hold_outlasts_a_clear() {
    let stalled = |m: &Machine, since: f64, now: f64| {
        m.write(
            &m.steward,
            json!({"sam/r#7": item(since, now - MIN, None)}),
            now,
        );
    };
    let m = Machine::new();
    let until = held(&m, 120);
    m.write(&m.steward, json!({}), T + 2.0 * MIN);
    assert_eq!(m.run(T + 2.0 * MIN).1, BTreeMap::new());
    stalled(&m, T + 20.0 * MIN, T + 30.0 * MIN);
    let (wake, stalls) = m.run(T + 30.0 * MIN);
    assert_eq!(
        (wake, stalls.len(), m.runs().len()),
        (Some(T + 30.0 * MIN + HOLD_LOOK), 1, 1)
    );
    assert!(m.kicks().is_empty());
    m.run(until);
    assert_eq!((m.escalated().len(), m.runs().len()), (1, 1));

    let m = Machine::new();
    held(&m, 120);
    m.write(&m.steward, json!({}), T + 2.0 * MIN);
    m.run(T + 2.0 * MIN);
    // Back overdue in the first pass after its deadline, with no pass
    // between to prune it: the expired rest is no match.
    stalled(&m, T + 3.0 * H, T + 4.0 * H);
    m.run(T + 4.0 * H);
    assert!(m.state().resting.is_empty());
    assert_eq!((m.runs().len(), m.escalated().len()), (2, 0));

    let m = Machine::new();
    held(&m, 120);
    m.write(&m.steward, json!({}), T + 2.0 * MIN);
    m.run(T + 2.0 * MIN);
    let mut next = item(T + 20.0 * MIN, T + 29.0 * MIN, None);
    next["phase"] = "waiting for review".into();
    m.write(&m.steward, json!({"sam/r#7": next}), T + 30.0 * MIN);
    m.run(T + 30.0 * MIN);
    assert_eq!(m.runs().len(), 2);
}

// A deploy wait behind its update's own PR is the update run's while one
// looks (not overdue), and back from its old since once the run has, its
// phase quoting that run's word: the very same stall, so its job's hold
// stands through every run, with no second job.
#[test]
fn a_hold_outlasts_a_run_that_looks() {
    let behind = |said: &str| {
        let mut it = named(
            "sam/r's main going live",
            &format!("3 commits; behind box-update's own PR #405; its last run: {said}"),
            T - 5.0 * H,
            T - MIN,
        );
        it["kick"] = "update".into();
        it
    };
    let m = Machine::new();
    m.write(
        &m.steward,
        json!({"deploy/sam/r": behind("current at noon")}),
        T,
    );
    m.run(T);
    m.reads("sam/r#405 is open", "open");
    let on = Condition::parse(&["pr", "sam/r#405", "open", "w"])
        .unwrap()
        .0;
    let hold = Hold::new(on, 360, "its PR waits on a fix in review", T + MIN);
    wait(&m.cfg, &m.world, "autoland", "deploy/sam/r", &hold).unwrap();
    let running = named(
        "sam/r's main going live",
        "box-update has been putting it live since then",
        T + 20.0 * MIN,
        T + 80.0 * MIN,
    );
    m.write(&m.steward, json!({"deploy/sam/r": running}), T + 21.0 * MIN);
    assert_eq!(m.run(T + 21.0 * MIN).1, BTreeMap::new());
    m.write(
        &m.steward,
        json!({"deploy/sam/r": behind("current at one")}),
        T + 25.0 * MIN,
    );
    let (wake, stalls) = m.run(T + 25.0 * MIN);
    assert_eq!(
        (wake, stalls.len(), m.kicks().len(), m.runs().len()),
        (Some(T + 25.0 * MIN + HOLD_LOOK), 1, 1, 0)
    );
}

// The status says what a held stall waits on, until when, and why.
#[test]
fn status_says_the_hold() {
    let m = Machine::new();
    held(&m, 60);
    let said = burrow_watchdog::ladder::status(&m.cfg, T + 2.0 * MIN);
    assert!(
        said.contains("waiting on sam/r#9 is open until")
            && said.contains("it lands once sam/r#9 does"),
        "{said}"
    );
}

// A snooze in flight when this watchdog is deployed is dropped: the state
// it was in reads, and its stall goes on from its job, which has ended, to
// the stuck issue, as if never snoozed.
#[test]
fn a_snooze_from_before_is_dropped() {
    let m = Machine::new();
    m.write(
        &m.steward,
        json!({"sam/r#7": item(T - 3.0 * H, T - MIN, None)}),
        T,
    );
    m.run(T);
    assert_eq!(m.runs().len(), 1);
    let file = m.cfg.state_dir.join("state.json");
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for st in saved["stalls"].as_object_mut().unwrap().values_mut() {
        st["snoozed"] = (T + 3.0 * H).into();
        st["why"] = "a long build".into();
    }
    std::fs::write(&file, saved.to_string()).unwrap();
    let st = m.state().stalls.into_values().next().unwrap();
    assert_eq!((st.job.as_deref(), st.hold), (Some("job-1"), None));
    m.state_of("job-1", "done");
    m.run(T + MIN);
    m.run(T + GRACE + MIN);
    assert_eq!((m.runs().len(), m.escalated().len()), (1, 1));
}
