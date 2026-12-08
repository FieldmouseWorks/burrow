//! The lock-file wait on Renovate's comments, as REST pages them, and the
//! limits and deadlines the landing flow's grace counts.

use serde_json::{Value, json};

use super::*;

/// When the refresh in these tests has something old enough.
const RIPE: i64 = 1_793_000_000;

/// Renovate's comment on a refresh lock-age refused for age only, till
/// `ripe`, as lock-age words it, with `also` after its last line.
fn refusal(ripe: i64, also: &str) -> String {
    let at = jiff::Timestamp::from_second(ripe)
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%SZ");
    format!(
        "### ⚠️ Artifact update problem\n\nRenovate failed to update an artifact related to this branch.\n\n\
         ##### File name: undefined\n\n```\nCommand failed: /nix/store/x-lock-age/bin/lock-age main\n\
         lock-age: Cargo.lock: c 0.4.1 is too new, took 0.4.0\nlock-age: Cargo.lock: nothing in the refresh was old \
         enough, so it went back to the base's, and Renovate would commit its own instead\n\
         lock-age: nothing in the refresh is old enough until {at}\n{also}\n```\n\n"
    )
}

fn said(by: &str, body: &str) -> Value {
    json!({"user": {"login": by}, "body": body})
}

/// The wait `login`'s word on a PR says, its comments one page.
fn wait(login: &str, comments: &[Value]) -> Option<i64> {
    ripe(&[Value::from(comments.to_vec())], login)
}

#[test]
fn renovates_word_on_a_refusal_for_age_says_when() {
    // From whom Renovate comments as: the user, or an App's bot.
    assert_eq!(wait("me", &[said("me", &refusal(RIPE, ""))]), Some(RIPE));
    let bot = "sam-workers[bot]";
    assert_eq!(wait(bot, &[said(bot, &refusal(RIPE, ""))]), Some(RIPE));
}

#[test]
fn the_newest_of_renovates_comments_on_the_failure_is_the_one() {
    let (old, new) = (refusal(RIPE - 60, ""), refusal(RIPE, ""));
    assert_eq!(
        wait("me", &[said("me", &old), said("me", &new)]),
        Some(RIPE)
    );
    // The newest, whatever its time.
    assert_eq!(
        wait("me", &[said("me", &new), said("me", &old)]),
        Some(RIPE - 60)
    );
    // Of every page, and only of those on the failure.
    let pages = [
        json!([said("me", &old)]),
        json!([said("me", &new), said("me", "Edited/Blocked")]),
    ];
    assert_eq!(ripe(&pages, "me"), Some(RIPE));
    // A newest one that isn't only age says nothing, an older one's time
    // or not.
    let failed = refusal(RIPE, "error: failed to select a version");
    assert_eq!(wait("me", &[said("me", &new), said("me", &failed)]), None);
}

#[test]
fn nothing_for_anyone_elses_word_a_failure_not_only_age_or_no_login() {
    // Someone else's comment (a user who holds an App's bot's name too), a
    // failure that isn't only age, none at all, or no login to ask as.
    let cases = [
        ("me", vec![said("mallory", &refusal(RIPE, ""))]),
        (
            "sam-workers[bot]",
            vec![said("sam-workers", &refusal(RIPE, ""))],
        ),
        (
            "me",
            vec![said(
                "me",
                &refusal(RIPE, "error: failed to select a version"),
            )],
        ),
        ("me", vec![]),
        ("", vec![said("", &refusal(RIPE, ""))]),
    ];
    for (login, comments) in cases {
        assert_eq!(wait(login, &comments), None, "{login:?} {comments:?}");
    }
    // A comment by no one (a deleted user), or with no body, is no one's.
    let ghost = json!({"user": null, "body": refusal(RIPE, "")});
    let bare = json!({"user": {"login": "me"}, "body": null});
    assert_eq!(wait("me", &[ghost, bare]), None);
}

#[test]
fn only_a_refusal_whose_every_failure_is_for_age_waits() {
    let block =
        |at: &str| format!("```\nlock-age: nothing in the refresh is old enough until {at}\n```\n");
    let problem = |blocks: &str| format!("### ⚠️ Artifact update problem\n\n{blocks}");
    let (first, next) = ("2026-10-26T07:33:20Z", "2026-10-27T07:33:20Z");
    // A lock file each waiting: the later.
    let two = problem(&(block(next) + &block(first)));
    assert_eq!(when(&two), Some(RIPE + 86400));
    // Its line indented, or blank lines after it, as Renovate may print it.
    let loose = format!(
        "### ⚠️ Artifact update problem\n```\n  lock-age: nothing in the refresh is old enough until {first} \n\n \n```\n"
    );
    assert_eq!(when(&loose), Some(RIPE));
    // One that isn't: none.
    assert_eq!(
        when(&problem(&(block(first) + "```\nerror: no\n```\n"))),
        None
    );
    assert_eq!(when(&problem("```\n\n \n```\n")), None);
    // Not Renovate's comment on a failure, or nothing fenced in it: none.
    assert_eq!(when(&block(first)), None);
    assert_eq!(when(&problem(&block(first).replace("```\n", ""))), None);
    assert_eq!(
        when(&problem(&block(first).replacen("```", "```text", 1))),
        None
    );
    // A time lock-age wouldn't write, or words it doesn't: none.
    for at in [
        "2026-02-31T00:00:00Z",
        "2026-10-26 07:33:20Z",
        "2026-10-26T07:33:20+00:00",
        "2026-10-26T07:33:20Z.",
        "soon",
        "",
    ] {
        assert_eq!(when(&problem(&block(at))), None, "{at}");
    }
    let other = problem(&block(first).replace("old enough until", "old enough till"));
    assert_eq!(when(&other), None);
}

#[test]
fn the_limits_are_the_ones_the_landing_flows_grace_counts() {
    // As `lock-wait --limits` said them: ASKS STANDING RELEASES RELEASE_GAP
    // PASS.
    assert_eq!(
        [ASKS, STANDING, RELEASES, RELEASE_GAP, PASS],
        [3, 21600, 3, 600, 3600]
    );
    // The sweep's wake bound with the event queue's gap and a Renovate run
    // ahead of it, and the deadlines counted from it.
    assert_eq!(interval(7200), PASS + 20 + 7200);
    assert_eq!(recovery(7200), 3 * (21600 + interval(7200)) + drain(7200));
    // As Conary's flow pins its copy of them.
    assert_eq!(
        (interval(7200), drain(7200), recovery(7200)),
        (10_820, 50_480, 147_740)
    );
}

#[test]
fn lock_wait_defaults_agree_with_conarys_renovate_lock_wait() {
    let conary = conary_github::flow::RenovateLockWait::default();
    assert_eq!(conary.event_gap, EVENT_GAP as u64);
    assert_eq!(conary.pass, PASS as u64);
    assert_eq!(conary.asks, ASKS as u64);
    assert_eq!(conary.standing, STANDING as u64);
    assert_eq!(conary.releases, RELEASES as u64);
    assert_eq!(conary.release_gap, RELEASE_GAP as u64);
    assert_eq!(conary.interval(7200), interval(7200) as u64);
    assert_eq!(conary.drain(7200), drain(7200) as u64);
    assert_eq!(conary.recovery(7200), recovery(7200) as u64);
}
