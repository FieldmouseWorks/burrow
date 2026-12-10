//! Owner notices projected from external sources (such as `conary-flow`):
//! durable deduplication across passes, in-place updates when a subject's
//! marker changes, automatic close on clear, retry when GitHub is down,
//! fail-closed handling of unreadable files, and settings pause suppression.

mod common;

use std::fs;
use std::path::PathBuf;

use burrow_watchdog::RENOTIFY;
use burrow_watchdog::owner::notify_key;
use common::{H, Machine, T};
use serde_json::{Value, json};

fn machine() -> (Machine, PathBuf) {
    let mut m = Machine::new();
    let notices = m._dir.path().join("flow-owner-notices.json");
    m.cfg
        .owner_notices
        .insert("conary-flow".into(), notices.clone());
    (m, notices)
}

fn write_notices(path: &PathBuf, notices: Value, at: f64) {
    fs::write(path, json!({"at": at, "notices": notices}).to_string()).unwrap();
}

#[test]
fn owner_notices_emit_once_update_in_place_and_close_on_clear() {
    let (m, path) = machine();
    let key = "door:judge:sam/r#42:deadbeef01234567";
    let marker_v1 = "<!-- conary-owner:v1 {\"repo\":\"sam/r\",\"pr\":42,\"head\":\"aaa\"} -->";
    let marker_v2 = "<!-- conary-owner:v1 {\"repo\":\"sam/r\",\"pr\":42,\"head\":\"bbb\"} -->";
    let notice = |marker: &str| {
        json!({
            key: {
                "key": key,
                "repo": "sam/r",
                "pr": 42,
                "kind": "judge",
                "since": T - H,
                "what": "PR #42 in sam/r",
                "link": "https://github.com/sam/r/pull/42",
                "why": "The judge sent it to the owner",
                "detail": "Touches CODEOWNERS",
                "marker": marker,
                "subject": {
                    "door": "judge",
                    "repo": "sam/r",
                    "pr": 42,
                    "scope": "intent-fingerprint-1"
                }
            }
        })
    };

    // First pass: emits once via `notify ensure` and records digest.
    write_notices(&path, notice(marker_v1), T);
    m.run(T);
    let sent = m.notices();
    assert_eq!(sent.len(), 1, "{sent:?}");
    // --handled: the watchdog closes it when it clears, so the inbox never
    // sorts it into a job of its own.
    assert_eq!(sent[0][..2], ["ensure", "--handled"]);
    assert_eq!(sent[0][2], notify_key("conary-flow", key));
    assert!(sent[0][3].contains("PR #42 in sam/r"), "{:?}", sent[0]);
    assert!(sent[0][4].contains("Touches CODEOWNERS"), "{:?}", sent[0]);
    assert!(sent[0][4].contains(marker_v1), "{:?}", sent[0]);
    assert_eq!(m.opened(), 1);
    let digest = m.owner_digest();
    assert_eq!(digest.len(), 1, "{digest:?}");
    assert_eq!(digest[0][0], "The judge sent it to the owner");
    assert_eq!(
        digest[0][1],
        "[PR #42 in sam/r](https://github.com/sam/r/pull/42)"
    );
    assert!(
        burrow_watchdog::ladder::status(&m.cfg, T).contains("owner notice (judge, notified)"),
        "{}",
        burrow_watchdog::ladder::status(&m.cfg, T)
    );

    // Subsequent passes with identical notice: ZERO duplicate notify calls.
    m.run(T + 300.0);
    m.run(T + 2.0 * RENOTIFY);
    assert_eq!(m.notices().len(), 1, "must not duplicate across passes");

    // Same FP10 subject key with updated marker on a new head: updates in place
    // under the exact same notify key, still only one open issue.
    write_notices(&path, notice(marker_v2), T + 3.0 * RENOTIFY);
    m.run(T + 3.0 * RENOTIFY);
    let sent = m.notices();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1][..2], ["ensure", "--handled"]);
    assert_eq!(sent[1][2], sent[0][2], "same notify key for same subject");
    assert!(sent[1][4].contains(marker_v2), "{:?}", sent[1]);
    assert_eq!(m.opened(), 1);

    // Unchanged after update: still idempotent.
    m.run(T + 4.0 * RENOTIFY);
    assert_eq!(m.notices().len(), 2);

    // Cleared notice: closes via `notify close` and empties digest.
    write_notices(&path, json!({}), T + 5.0 * RENOTIFY);
    m.run(T + 5.0 * RENOTIFY);
    let sent = m.notices();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[2][0], "close");
    assert_eq!(sent[2][1], sent[0][2]);
    assert_eq!(m.opened(), 0);
    assert!(m.owner_digest().is_empty());
    assert!(m.state().owner_notices.is_empty());
    assert!(m.state().closing_owner_notices.is_empty());
}

#[test]
fn unreadable_owner_notice_file_fails_closed_and_retries_while_github_is_down() {
    let (m, path) = machine();
    let key = "notice:no_reviewer:sam/r#9";
    let item = json!({
        key: {
            "key": key,
            "repo": "sam/r",
            "pr": 9,
            "kind": "no_reviewer",
            "since": T - H,
            "what": "PR #9 in sam/r",
            "link": "https://github.com/sam/r/pull/9",
            "why": "No review arrived for the PR head"
        }
    });
    write_notices(&path, item, T);

    // GitHub down: attempts `ensure`, not confirmed, schedules retry at RENOTIFY.
    m.world.down.set(true);
    let (wake, _) = m.run(T);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 0);
    assert_eq!(wake, Some(T + RENOTIFY));
    assert!(!m.state().owner_notices[&format!("conary-flow\t{key}")].confirmed);

    // GitHub recovers: retries at RENOTIFY and confirms.
    m.world.down.set(false);
    m.run(T + RENOTIFY);
    assert_eq!(m.notices().len(), 2);
    assert_eq!(m.opened(), 1);
    assert!(m.state().owner_notices[&format!("conary-flow\t{key}")].confirmed);

    // Half-written / malformed projection file: fails closed, never closes the
    // open owner notice.
    fs::write(&path, "{half-written").unwrap();
    m.run(T + 2.0 * RENOTIFY);
    assert_eq!(m.notices().len(), 2, "must not close on malformed file");
    assert_eq!(m.opened(), 1);
    assert_eq!(m.owner_digest().len(), 1);
}

#[test]
fn paused_repo_suppresses_owner_notices() {
    let (m, path) = machine();
    m.cfg
        .settings
        .as_ref()
        .unwrap()
        .command(&["pause".into(), "sam/q".into()], "test")
        .unwrap();
    write_notices(
        &path,
        json!({
            "door:r2:sam/q#5:abcd": {
                "key": "door:r2:sam/q#5:abcd",
                "repo": "sam/q",
                "pr": 5,
                "kind": "r2",
                "since": T - H,
                "what": "PR #5 in sam/q",
                "link": "https://github.com/sam/q/pull/5",
                "why": "R2: a person must decide before it lands"
            }
        }),
        T,
    );
    m.run(T);
    assert!(m.notices().is_empty());
    assert!(m.owner_digest().is_empty());
}

#[test]
fn unconfirmed_owner_notice_close_schedules_retry_wake() {
    let (mut m, path) = machine();
    // No other watch sources or deadlines due: only owner notices drive wakes.
    m.cfg.sources.clear();
    let key = "notice:open_over_day:sam/r#14";
    write_notices(
        &path,
        json!({
            key: {
                "key": key,
                "repo": "sam/r",
                "pr": 14,
                "kind": "open_over_day",
                "since": T - H,
                "what": "PR #14 in sam/r",
                "why": "PR has been open over a day"
            }
        }),
        T,
    );
    let (wake, _) = m.run(T);
    assert_eq!(m.opened(), 1);
    assert_eq!(wake, None, "confirmed notice needs no retry wake");

    // Clear the notice during a GitHub outage: `notify close` leaves it pending
    // in `closing_owner_notices`, and must schedule a retry wake at `RENOTIFY`.
    write_notices(&path, json!({}), T + 60.0);
    m.world.down.set(true);
    let (wake, _) = m.run(T + 60.0);
    assert_eq!(m.opened(), 1, "close did not land while GitHub was down");
    assert_eq!(m.state().closing_owner_notices.len(), 1);
    assert_eq!(
        wake,
        Some(T + 60.0 + RENOTIFY),
        "unconfirmed close must schedule a retry wake"
    );

    // Once GitHub recovers at the retry deadline, close confirms and clears wake.
    m.world.down.set(false);
    let (wake, _) = m.run(T + 60.0 + RENOTIFY);
    assert_eq!(m.opened(), 0);
    assert!(m.state().closing_owner_notices.is_empty());
    assert_eq!(wake, None);
}

#[test]
fn malformed_single_notice_entry_fails_closed_and_retains_tracked_issues() {
    let (m, path) = machine();
    let key = "door:judge:sam/r#21:feedface01234567";
    write_notices(
        &path,
        json!({
            key: {
                "key": key,
                "repo": "sam/r",
                "pr": 21,
                "kind": "judge",
                "since": T - H,
                "what": "PR #21 in sam/r",
                "why": "The judge sent it to the owner"
            }
        }),
        T,
    );
    m.run(T);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 1);

    // Valid outer JSON with a `notices` object, but the tracked entry itself is
    // malformed: must fail closed instead of dropping the entry and closing it.
    write_notices(
        &path,
        json!({ key: { "repo": 123, "pr": "oops" } }),
        T + 60.0,
    );
    m.run(T + 60.0);
    assert_eq!(
        m.notices().len(),
        1,
        "malformed entry must not trigger notify close"
    );
    assert_eq!(m.opened(), 1);
    assert_eq!(m.state().owner_notices.len(), 1);
    assert!(m.state().closing_owner_notices.is_empty());
    assert_eq!(m.owner_digest().len(), 1);

    // A malformed sibling entry also fails the source closed rather than
    // silently treating missing entries as cleared.
    write_notices(
        &path,
        json!({ "broken": { "repo": "sam/r", "pr": "bad" } }),
        T + 120.0,
    );
    m.run(T + 120.0);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 1);
    assert_eq!(m.state().owner_notices.len(), 1);
}

#[test]
fn notice_recorded_with_notify_disabled_delivers_once_when_notifier_enabled() {
    let (mut m, path) = machine();
    m.cfg.sources.clear();
    let notifier = std::mem::take(&mut m.cfg.notify);
    assert!(!notifier.is_empty());

    let key = "door:r2:sam/r#33:0123456789abcdef";
    let id = format!("conary-flow\t{key}");
    write_notices(
        &path,
        json!({
            key: {
                "key": key,
                "repo": "sam/r",
                "pr": 33,
                "kind": "r2",
                "since": T - H,
                "what": "PR #33 in sam/r",
                "link": "https://github.com/sam/r/pull/33",
                "why": "R2: a person must decide before it lands"
            }
        }),
        T,
    );

    // Pass 1 with `cfg.notify` empty: records the digest entry, sends no
    // notification, and leaves `told = None` and `confirmed = false`.
    let (wake, _) = m.run(T);
    assert_eq!(
        wake, None,
        "disabled notifier must not schedule retry wakes"
    );
    assert!(m.notices().is_empty());
    assert_eq!(m.opened(), 0);
    assert_eq!(m.owner_digest().len(), 1);
    let tr = &m.state().owner_notices[&id];
    assert_eq!(tr.told, None);
    assert!(!tr.confirmed);

    // Repeat with `cfg.notify` still empty: stays recorded without churning.
    m.run(T + 30.0);
    assert!(m.notices().is_empty());
    assert!(!m.state().owner_notices[&id].confirmed);

    // Pass 2 with the same fingerprint after enabling `cfg.notify`: delivers
    // once via `notify ensure`, confirms delivery, and keeps one open issue.
    m.cfg.notify = notifier;
    let (wake, _) = m.run(T + 60.0);
    assert_eq!(wake, None);
    let sent = m.notices();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0][..2], ["ensure", "--handled"]);
    assert_eq!(sent[0][2], notify_key("conary-flow", key));
    assert_eq!(m.opened(), 1);
    let tr = &m.state().owner_notices[&id];
    assert_eq!(tr.told, Some(T + 60.0));
    assert!(tr.confirmed);

    // Pass 3 with the same fingerprint: does not re-send or duplicate.
    m.run(T + 120.0);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 1);
}

#[test]
fn cleared_notified_notice_retains_close_while_notify_disabled_and_closes_when_reenabled() {
    let (mut m, path) = machine();
    m.cfg.sources.clear();
    let key = "door:judge:sam/r#44:abcdef0123456789";
    let id = format!("conary-flow\t{key}");
    let notice = json!({
        key: {
            "key": key,
            "repo": "sam/r",
            "pr": 44,
            "kind": "judge",
            "since": T - H,
            "what": "PR #44 in sam/r",
            "link": "https://github.com/sam/r/pull/44",
            "why": "The judge sent it to the owner"
        }
    });

    // Step 1: notice delivered with `cfg.notify` enabled (`told = Some(T)`).
    write_notices(&path, notice.clone(), T);
    m.run(T);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 1);
    assert_eq!(m.state().owner_notices[&id].told, Some(T));

    // Step 2: disable `cfg.notify` and clear source -> retained in
    // `closing_owner_notices`, no close attempted yet, no retry wake.
    let notifier = std::mem::take(&mut m.cfg.notify);
    write_notices(&path, json!({}), T + 60.0);
    let (wake, _) = m.run(T + 60.0);
    assert_eq!(wake, None);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 1);
    assert!(m.state().owner_notices.is_empty());
    assert!(m.state().closing_owner_notices.contains_key(&id));

    // Reappearing and clearing again while still disabled must not lose the
    // pending close either.
    write_notices(&path, notice, T + 90.0);
    m.run(T + 90.0);
    assert_eq!(m.state().owner_notices[&id].told, Some(T));
    write_notices(&path, json!({}), T + 120.0);
    m.run(T + 120.0);
    assert!(m.state().closing_owner_notices.contains_key(&id));
    assert_eq!(m.notices().len(), 1);

    // Step 3: re-enable `cfg.notify` -> closes once and empties pending closes.
    m.cfg.notify = notifier;
    let (wake, _) = m.run(T + 180.0);
    assert_eq!(wake, None);
    let sent = m.notices();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1][0], "close");
    assert_eq!(sent[1][1], notify_key("conary-flow", key));
    assert_eq!(m.opened(), 0);
    assert!(m.state().closing_owner_notices.is_empty());
}

#[test]
fn missing_notice_file_is_harmless_at_cold_start_and_preserves_prior_alerts() {
    let (mut m, path) = machine();
    m.cfg.sources.clear();

    // (a) Cold start with configured file absent: harmless, zero alerts, no wake.
    assert!(!path.exists());
    let (wake, _) = m.run(T);
    assert_eq!(wake, None);
    assert!(m.notices().is_empty());
    assert_eq!(m.opened(), 0);
    assert!(m.owner_digest().is_empty());
    assert!(m.state().owner_notices.is_empty());

    // Track an active owner notice.
    let key = "door:r2:sam/r#55:fedcba9876543210";
    let id = format!("conary-flow\t{key}");
    write_notices(
        &path,
        json!({
            key: {
                "key": key,
                "repo": "sam/r",
                "pr": 55,
                "kind": "r2",
                "since": T - H,
                "what": "PR #55 in sam/r",
                "link": "https://github.com/sam/r/pull/55",
                "why": "R2: a person must decide before it lands"
            }
        }),
        T + 30.0,
    );
    m.run(T + 30.0);
    assert_eq!(m.notices().len(), 1);
    assert_eq!(m.opened(), 1);
    assert!(m.state().owner_notices.contains_key(&id));

    // (b) Removing the configured file after tracking preserves the alert and
    // sends no close.
    fs::remove_file(&path).unwrap();
    let (wake, _) = m.run(T + 60.0);
    assert_eq!(wake, None);
    assert_eq!(
        m.notices().len(),
        1,
        "missing file must not trigger notify close"
    );
    assert_eq!(m.opened(), 1);
    assert!(m.state().owner_notices.contains_key(&id));
    assert!(m.state().closing_owner_notices.is_empty());
    assert_eq!(m.owner_digest().len(), 1);

    // (c) Writing back a valid file with empty `notices` cleanly closes and
    // removes the tracked alert.
    write_notices(&path, json!({}), T + 120.0);
    let (wake, _) = m.run(T + 120.0);
    assert_eq!(wake, None);
    let sent = m.notices();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1][0], "close");
    assert_eq!(sent[1][1], notify_key("conary-flow", key));
    assert_eq!(m.opened(), 0);
    assert!(m.state().owner_notices.is_empty());
    assert!(m.state().closing_owner_notices.is_empty());
    assert!(m.owner_digest().is_empty());
}
