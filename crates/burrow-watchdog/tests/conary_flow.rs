//! End-to-end integration of `conary-flow` watch and owner-notice projections
//! into `burrow-watchdog`: overdue PRs reach the watchdog with their deadline
//! and `conary-flow` repo kick, paused repos never stall, and owner notices
//! emit cleanly and idempotently.

mod common;

use std::fs;
use std::path::PathBuf;

use burrow_watchdog::GRACE;
use burrow_watchdog::config::Source;
use burrow_watchdog::owner::notify_key;
use burrow_watchdog::rule::Kind;
use common::{H, Machine, T};
use serde_json::{Value, json};

fn machine() -> (Machine, PathBuf, PathBuf) {
    let mut m = Machine::new();
    let watch = m._dir.path().join("conary-flow-watch.json");
    let notices = m._dir.path().join("conary-flow-owner-notices.json");
    m.cfg.sources.insert(
        "conary-flow".into(),
        Source {
            file: watch.clone(),
            about: "Conary's landing flow (conary-flow)".into(),
            look: "cn flow status OWNER/REPO.".into(),
            kick: Some("conary-flow".into()),
            stale: Some(7200.0),
        },
    );
    m.cfg
        .owner_notices
        .insert("conary-flow".into(), notices.clone());
    (m, watch, notices)
}

fn write_notices(path: &PathBuf, notices: Value, at: f64) {
    fs::write(path, json!({"at": at, "notices": notices}).to_string()).unwrap();
}

#[test]
fn conary_flow_overdue_pr_reaches_watchdog_with_kick_and_paused_repo_never_stalls() {
    let (m, watch, notices) = machine();
    // Exact JSON shape emitted by `burrow-landing watch`:
    // - sam/r#42 is overdue and held by conaryd, with conary-flow/sam/r kick;
    // - sam/q#11 is in a conary-flow-paused repo (no `due`, `paused` set, no kick).
    m.write(
        &watch,
        json!({
            "sam/r#42": {
                "repo": "sam/r",
                "what": "PR #42 in sam/r",
                "phase": "Ready to merge",
                "since": T - 3.0 * H,
                "due": T - 60.0,
                "link": "https://github.com/sam/r/pull/42",
                "kick": "conary-flow/sam/r",
                "wait": "merge",
                "wait_on": ["merge:sam/r#42"]
            },
            "sam/q#11": {
                "repo": "sam/q",
                "what": "PR #11 in sam/q",
                "phase": "Waiting for CI",
                "since": T - 3.0 * H,
                "link": "https://github.com/sam/q/pull/11",
                "kick": null,
                "wait": "checks",
                "paused": "conary-flow's repository pause to lift (maintenance)"
            }
        }),
        T,
    );
    write_notices(&notices, json!({}), T);

    let (wake, stalls) = m.run(T);
    assert_eq!(
        stalls.len(),
        1,
        "only unpaused overdue PR stalls: {stalls:?}"
    );
    let st = stalls.values().next().unwrap();
    assert_eq!(st.source, "conary-flow");
    assert_eq!(st.key, "sam/r#42");
    assert_eq!(st.kind, Some(Kind::Overdue));
    assert_eq!(st.item.due, T - 60.0);
    assert_eq!(st.item.kick.as_deref(), Some("conary-flow/sam/r"));
    assert_eq!(m.kicks(), ["conary-flow/sam/r"]);
    assert_eq!(wake, Some(T + GRACE));

    let status = burrow_watchdog::ladder::status(&m.cfg, T);
    assert!(status.contains("PAUSED sam/q#11"), "{status}");
    assert!(status.contains("OVERDUE sam/r#42"), "{status}");

    // Still stuck after GRACE: hands to watchdog agent job with conary-flow look guidance.
    m.write(
        &watch,
        fs::read(&watch)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap()["items"]
            .clone(),
        T + GRACE,
    );
    m.run(T + GRACE);
    let runs = m.runs();
    assert_eq!(runs.len(), 1);
    let task = runs[0].last().unwrap();
    assert!(task.contains("PR #42 in sam/r"), "{task}");
    assert!(task.contains("cn flow status"), "{task}");
}

#[test]
fn conary_flow_owner_notice_publishes_idempotently_alongside_watch_pass() {
    let (m, watch, notices) = machine();
    m.write(&watch, json!({}), T);
    let key = "door:r2:sam/r#55:1234567890abcdef";
    write_notices(
        &notices,
        json!({
            key: {
                "key": key,
                "repo": "sam/r",
                "pr": 55,
                "kind": "r2",
                "since": T - H,
                "what": "PR #55 in sam/r",
                "link": "https://github.com/sam/r/pull/55",
                "why": "R2: a person must decide before it lands",
                "marker": "<!-- conary-owner:v1 {} -->"
            }
        }),
        T,
    );

    m.run(T);
    m.run(T + 300.0);
    let sent = m.notices();
    assert_eq!(sent.len(), 1, "idempotent across passes: {sent:?}");
    assert_eq!(sent[0][..2], ["ensure", "--handled"]);
    assert_eq!(sent[0][2], notify_key("conary-flow", key));
    assert_eq!(m.owner_digest().len(), 1);
}
