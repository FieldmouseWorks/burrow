//! The one stall rule over every recorded wait, with the stalls of
//! 2026-11-13: each is caught as the kind it is and kicked, a healthy wait
//! isn't, and a paused repo's work is shown as paused, never stalled.
//!
//! proj's items (the `line` source here) say what proj's own `Wait` found:
//! what each waits on (`wait_on`), when what ends it came about
//! (`released`), and why it can never end (`never`). The PR flow's items say
//! the same of a PR (its `Next` carries `wait_on`). Each deadline is far off
//! where it isn't the point, so only the rule under test can catch it.

mod common;

use std::path::PathBuf;

use burrow_watchdog::config::Source;
use burrow_watchdog::rule::Kind;
use burrow_watchdog::state::Stall;
use burrow_watchdog::{GRACE, MIN};
use common::{H, Machine, T, named};
use serde_json::{Value, json};

/// A machine with the PR flow as a source too.
fn machine() -> (Machine, PathBuf) {
    let mut m = Machine::new();
    let flow = m._dir.path().join("flow.json");
    m.cfg.sources.insert(
        "flow".into(),
        Source {
            file: flow.clone(),
            about: "the PR flow".into(),
            look: "cn flow status.".into(),
            kick: Some("flow".into()),
            stale: None,
        },
    );
    (m, flow)
}

/// The one stall of `key`, as the pass left it.
fn stall(stalls: &std::collections::BTreeMap<String, Stall>, key: &str) -> Stall {
    let hit: Vec<&Stall> = stalls.values().filter(|st| st.key == key).collect();
    let [st] = &hit[..] else {
        panic!("{key}: {stalls:?}")
    };
    (*st).clone()
}

/// An item due a day on, saying what it waits on and how.
fn waits(what: &str, phase: &str, kick: &str, more: Value) -> Value {
    let mut it = named(what, phase, T - 2.0 * H, T + 24.0 * H);
    it["kick"] = kick.into();
    for (k, v) in more.as_object().unwrap() {
        it[k] = v.clone();
    }
    it
}

// A fix job ended its turn awaiting its own PR while the flow's wait for
// that PR named the job: each waits on the other, so neither can end. Both
// are caught at once, though neither is near its deadline, and kicked.
#[test]
fn a_fix_job_awaiting_its_own_pr_while_the_pr_waits_on_it() {
    let (m, flow) = machine();
    let pr = "https://github.com/sam/r/pull/916";
    m.write(
        &flow,
        json!({"sam/r#916": waits("PR #916 in sam/r", "waiting on its fix job", "flow/sam/r",
            json!({"link": pr, "wait_on": ["job:sam-r-fix-1"]}))}),
        T,
    );
    m.write(
        &m.line,
        json!({"sam-r-fix-1": waits("proj job sam-r-fix-1", "waiting on GitHub (proj await)", "proj-watch/sam/r",
            json!({"link": pr, "wait": format!("await {pr}"), "wait_on": [pr]}))}),
        T,
    );
    let (_, stalls) = m.run(T);
    for key in ["sam/r#916", "sam-r-fix-1"] {
        let st = stall(&stalls, key);
        assert_eq!(st.kind, Some(Kind::CantEnd), "{key}");
        assert!(
            st.said
                .as_deref()
                .unwrap()
                .contains("whose own wait comes back to it"),
            "{st:?}"
        );
    }
    assert_eq!(m.kicks(), ["flow/sam/r", "proj-watch/sam/r"]);

    // A fix job awaiting its PR's CI while the PR waits on that CI, not on
    // it, is no cycle.
    let (m, flow) = machine();
    m.write(
        &flow,
        json!({"sam/r#916": waits("PR #916 in sam/r", "waiting for CI", "flow/sam/r",
            json!({"link": pr, "wait_on": ["checks:sam/r@abc123"]}))}),
        T,
    );
    m.write(
        &m.line,
        json!({"sam-r-fix-1": waits("proj job sam-r-fix-1", "waiting on GitHub (proj await)", "proj-watch/sam/r",
            json!({"link": pr, "wait_on": [pr]}))}),
        T,
    );
    assert!(m.run(T).1.is_empty());
}

// The job parked from 09:53 for a release nothing sends: what its park
// waits on ended two hours ago, and it never moved. That job's deadline
// went with it, so the park has none, only its release. And a park from
// before waits were typed, which names none: nothing can end it.
#[test]
fn a_park_with_no_release_and_an_orphan_park() {
    let m = Machine::new();
    let mut park = waits(
        "proj job sam-r-869",
        "parked, waiting for job sam-r-12 to end",
        "proj-watch",
        json!({"wait": "job sam-r-12", "wait_on": ["job:sam-r-12"], "released": T - 2.0 * H}),
    );
    park.as_object_mut().unwrap().remove("due");
    m.write(
        &m.line,
        json!({
            "sam-r-869": park,
            "sam-r-870": waits("proj job sam-r-870", "parked, waiting for nothing it names", "proj-watch",
                json!({"wait": "orphan", "never": "it names no wait, so nothing ends it"})),
        }),
        T,
    );
    let (_, stalls) = m.run(T);
    let st = stall(&stalls, "sam-r-869");
    assert_eq!(st.kind, Some(Kind::Released));
    assert!(
        st.said.as_deref().unwrap().contains("hasn't moved since"),
        "{st:?}"
    );
    // Kept with no deadline, and read back so.
    assert!(!st.item.due.is_finite());
    assert!(!stall(&m.state().stalls, "sam-r-869").item.due.is_finite());
    let st = stall(&stalls, "sam-r-870");
    assert_eq!(st.kind, Some(Kind::CantEnd));
    assert_eq!(
        st.said.as_deref(),
        Some("it names no wait, so nothing ends it")
    );
    assert_eq!(m.kicks(), ["proj-watch"]);
}

// A finished planner still held its sorting slot: it ended awaiting GitHub's
// quota, which reset at 18:11, and the pass that would let the slot go kept
// failing. Its wait was released ten minutes ago with no step since; the
// issue waiting for that slot is past its own deadline in line.
#[test]
fn a_finished_planner_holding_a_sorting_slot_with_github_refusing() {
    let m = Machine::new();
    let reset = T - 10.0 * MIN;
    let mut waiter = named(
        "proj job sam-r-962",
        "parked, waiting for a sorting slot",
        T - H,
        T - MIN,
    );
    waiter["line"] = true.into();
    waiter["wait"] = "slot".into();
    m.write(
        &m.line,
        json!({
            "sam-r-959": waits("proj job sam-r-959", "waiting for GitHub quota reset", "proj-watch",
                json!({"wait": format!("quota GitHub {reset}"), "released": reset})),
            "sam-r-962": waiter,
        }),
        T,
    );
    let (_, stalls) = m.run(T);
    let planner = stall(&stalls, "sam-r-959");
    assert_eq!(planner.kind, Some(Kind::Released));
    assert_eq!(stall(&stalls, "sam-r-962").kind, Some(Kind::Overdue));
    // The planner's look kicked; the waiter in line straight to the stuck
    // issue, whose publisher is kicked.
    assert_eq!(m.kicks(), ["proj-watch", "autoland"]);
    let got = m.escalated();
    assert!(got.iter().any(|e| e[1] == "proj job sam-r-962"), "{got:?}");
}

// A PR whose awaited CI finished ten minutes ago, and nothing has stepped
// since: released, though its deadline is hours off. Within the grace it's
// still the flow's to move, and its look is booked for the grace's end.
#[test]
fn a_pr_whose_ci_finished_ten_minutes_ago() {
    let (m, flow) = machine();
    let pr = |released: f64| {
        json!({"sam/r#8": waits("PR #8 in sam/r", "waiting for CI: build", "flow/sam/r",
            json!({"link": "https://github.com/sam/r/pull/8", "wait": "checks",
                   "wait_on": ["checks:sam/r@abc123"], "released": released}))})
    };
    m.write(&flow, pr(T - MIN), T);
    let (wake, stalls) = m.run(T);
    assert!(stalls.is_empty());
    assert_eq!(wake, Some(T - MIN + GRACE));
    m.write(&flow, pr(T - 10.0 * MIN), T);
    let (_, stalls) = m.run(T);
    let st = stall(&stalls, "sam/r#8");
    assert_eq!(st.kind, Some(Kind::Released));
    assert_eq!(st.wait.as_deref(), Some("checks"));
    assert_eq!(m.kicks(), ["flow/sam/r"]);
}

// An item with no deadline and nothing else for the rule to read is
// malformed, and left out; with its release, it's kept, and status says it
// has no deadline.
#[test]
fn a_wait_with_no_deadline_needs_something_else() {
    let m = Machine::new();
    let mut bare = named("proj job web-1", "turn 1 is running", T - H, T);
    bare.as_object_mut().unwrap().remove("due");
    let mut released = bare.clone();
    released["released"] = T.into();
    m.write(&m.line, json!({"web-1": bare, "web-2": released}), T);
    let said = burrow_watchdog::ladder::status(&m.cfg, T);
    assert!(!said.contains("web-1"), "{said}");
    assert!(
        said.contains("web-2: turn 1 is running (since") && said.contains("no deadline"),
        "{said}"
    );
}

// A healthy wait isn't flagged: nothing released, nothing that can't end,
// its deadline to come; its look booked for that deadline.
#[test]
fn a_healthy_wait_is_left_be() {
    let (m, flow) = machine();
    m.write(
        &flow,
        json!({"sam/r#8": waits("PR #8 in sam/r", "waiting for CI: build", "flow/sam/r",
            json!({"link": "https://github.com/sam/r/pull/8", "wait_on": ["checks:sam/r@abc123"]}))}),
        T,
    );
    m.write(
        &m.line,
        json!({"web-1": waits("proj job web-1", "waiting on GitHub (proj await)", "proj-watch/sam/r",
            json!({"wait_on": ["https://github.com/sam/r/pull/8"]}))}),
        T,
    );
    let (wake, stalls) = m.run(T);
    assert!(stalls.is_empty() && m.kicks().is_empty());
    assert_eq!(wake, Some(T + 24.0 * H));
}

// A paused repo's jobs are shown as paused, never stalled: proj's own
// pause (no deadline at all) and the settings' pause of a repo whose item
// is past its deadline alike. Status shows both.
#[test]
fn a_paused_repos_jobs_are_shown_as_paused() {
    let m = Machine::new();
    let settings = m.cfg.settings.as_ref().unwrap();
    settings
        .command(&["pause".into(), "sam/q".into()], "test")
        .unwrap();
    let mut overdue = named("proj job sam-q-1", "turn 1 is running", T - H, T - MIN);
    overdue["repo"] = "sam/q".into();
    overdue["kick"] = "proj-watch/sam/q".into();
    m.write(
        &m.line,
        json!({
            "sam-q-1": overdue,
            "sam-r-2": {"what": "proj job sam-r-2", "phase": "parked", "since": T - H, "link": null,
                        "kick": null, "wait": "policy", "paused": "its repository's pause to lift"},
        }),
        T,
    );
    let (_, stalls) = m.run(T + H);
    assert!(stalls.is_empty(), "{stalls:?}");
    assert!(m.kicks().is_empty() && m.runs().is_empty() && m.notices().is_empty());
    let said = burrow_watchdog::ladder::status(&m.cfg, T + H);
    assert!(
        said.contains("PAUSED sam-q-1: turn 1 is running")
            && said.contains("until the settings to let sam/q's work move")
            && said.contains("PAUSED sam-r-2: parked")
            && said.contains("until its repository's pause to lift"),
        "{said}"
    );
}

// The stuck role is told the wait and which of the three it is, and so is
// the stuck issue.
#[test]
fn the_kind_is_named_up_the_ladder() {
    let m = Machine::new();
    m.write(
        &m.line,
        json!({"sam-r-870": waits("proj job sam-r-870", "parked, waiting for nothing it names", "proj-watch",
            json!({"wait": "orphan", "never": "it names no wait, so nothing ends it"}))}),
        T,
    );
    m.run(T);
    m.run(T + GRACE);
    let runs = m.runs();
    let [job] = &runs[..] else { panic!("{runs:?}") };
    assert!(
        job[job.len() - 1]
            .contains("It's can't end (it names no wait, so nothing ends it). Its wait: orphan."),
        "{}",
        job[job.len() - 1]
    );
    m.state_of("job-1", "done");
    m.run(T + GRACE + MIN);
    m.run(T + 2.0 * GRACE + MIN);
    let got = m.escalated();
    let [entry] = &got[..] else { panic!("{got:?}") };
    assert!(
        entry[2].ends_with("; can't end (it names no wait, so nothing ends it)"),
        "{entry:?}"
    );
}
