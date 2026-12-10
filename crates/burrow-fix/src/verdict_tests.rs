//! What the review connector last said of a PR's head, read from its
//! summary comment and reviews.

use serde_json::{Value, json};

use super::*;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const T0: &str = "2026-10-24T00:00:00Z";
const T1: &str = "2026-10-24T01:00:00Z";

fn authors() -> Vec<String> {
    vec!["chatgpt-codex-connector[bot]".into()]
}

/// The connector, as GraphQL gives its posts' author (no "[bot]").
fn connector() -> Value {
    json!({"login": "chatgpt-codex-connector", "__typename": "Bot"})
}

/// Someone writing the connector's marks by hand.
fn forger() -> Value {
    json!({"login": "mallory", "__typename": "User"})
}

/// The connector's summary comment, as it keeps it, for a review of `of`.
fn summary(author: Value, of: &str, status: &str, findings: Option<bool>, at: &str) -> Comment {
    let state = json!({
        "code_review": {"commit_sha": of, "has_any_findings": findings, "has_unresolved_findings": findings, "status": status},
        "security_review": {"commit_sha": null, "has_any_findings": null, "has_unresolved_findings": null, "status": null},
    });
    Comment {
        author,
        body: Some(format!(
            "<!-- codex-pull-request-review-summary -->\n<!-- codex-review-state:v1 {state} -->\n\n## Codex Review Summary"
        )),
        updated_at: Some(at.into()),
    }
}

/// The connector's review with findings of `on`, its receipt naming `named`.
fn receipt(author: Value, on: &str, named: &str, at: &str) -> Review {
    Review {
        author,
        body: Some(format!(
            "<!-- codex-review-receipt:v1 -->\n\n### 💡 Codex Review\n\n**Reviewed commit:** `{named}`\n"
        )),
        commit: Some(Commit { oid: on.into() }),
        submitted_at: Some(at.into()),
    }
}

fn of_with(
    reviews: Vec<Review>,
    comments: Vec<Comment>,
    review_authors: &[String],
) -> (Verdict, f64, u64) {
    let s = said(
        &Asked {
            head: HEAD.into(),
            reviews,
            comments,
            edited: None,
            retargeted: None,
            pushed: None,
        },
        review_authors,
    )
    .unwrap();
    (s.verdict, s.at, s.rounds)
}

fn of(reviews: Vec<Review>, comments: Vec<Comment>) -> (Verdict, f64, u64) {
    of_with(reviews, comments, &authors())
}

#[test]
fn nothing_said_is_no_verdict() {
    assert_eq!(of(vec![], vec![]), (Verdict::None, 0.0, 0));
}

#[test]
fn a_finished_review_of_the_head_with_nothing_found_is_clean() {
    let at = ts(T1).unwrap();
    assert_eq!(
        of(
            vec![],
            vec![summary(connector(), HEAD, "completed", Some(false), T1)]
        ),
        (Verdict::Clean, at, 0)
    );
}

#[test]
fn a_finished_review_with_findings_is_findings() {
    let (v, _, rounds) = of(
        vec![receipt(connector(), HEAD, &HEAD[..10], T0)],
        vec![summary(connector(), HEAD, "completed", Some(true), T1)],
    );
    assert_eq!((v, rounds), (Verdict::Findings, 1));
}

#[test]
fn a_review_under_way_is_running() {
    assert_eq!(
        of(
            vec![],
            vec![summary(connector(), HEAD, "running", None, T1)]
        )
        .0,
        Verdict::Running
    );
}

#[test]
fn a_review_ended_with_no_word_on_findings_says_nothing() {
    // The bug this guards (burrow#1321): Conary#511's summary said
    // completed with its findings null, and calling that running held the
    // PR as under review, and kept the owner's door from asking, until a
    // person asked by hand.
    for status in ["completed", "failed", "cancelled", "skipped"] {
        assert_eq!(
            of(vec![], vec![summary(connector(), HEAD, status, None, T1)]),
            (Verdict::None, 0.0, 0),
            "{status}"
        );
    }
}

#[test]
fn a_review_ended_with_no_word_leaves_a_receipts_findings_standing() {
    let (v, at, rounds) = of(
        vec![receipt(connector(), HEAD, &HEAD[..10], T0)],
        vec![summary(connector(), HEAD, "completed", None, T1)],
    );
    assert_eq!((v, at, rounds), (Verdict::Findings, ts(T0).unwrap(), 1));
}

#[test]
fn a_clean_review_of_another_commit_says_nothing_of_the_head() {
    assert_eq!(
        of(
            vec![],
            vec![summary(connector(), OLD, "completed", Some(false), T1)]
        )
        .0,
        Verdict::None
    );
}

#[test]
fn only_the_connectors_own_posts_count() {
    // The bug this guards: anyone can write the mark, so a PR's author
    // could call its own head clean.
    assert_eq!(
        of(
            vec![receipt(forger(), HEAD, &HEAD[..10], T0)],
            vec![summary(forger(), HEAD, "completed", Some(false), T1)]
        ),
        (Verdict::None, 0.0, 0)
    );
}

#[test]
fn findings_on_an_earlier_head_are_a_round_but_not_this_heads_verdict() {
    let (v, _, rounds) = of(
        vec![
            receipt(connector(), OLD, &OLD[..10], T0),
            receipt(connector(), HEAD, &HEAD[..10], T1),
        ],
        vec![],
    );
    assert_eq!((v, rounds), (Verdict::Findings, 2));
    let (v, _, rounds) = of(vec![receipt(connector(), OLD, &OLD[..10], T0)], vec![]);
    assert_eq!((v, rounds), (Verdict::None, 1));
}

#[test]
fn a_receipt_that_names_another_commit_than_its_own_isnt_the_heads() {
    assert_eq!(
        of(vec![receipt(connector(), HEAD, &OLD[..10], T0)], vec![]).0,
        Verdict::None
    );
}

#[test]
fn the_newest_word_on_the_head_wins() {
    // Findings first, then a clean look at the same head after their
    // answers were resolved and the review asked for again.
    assert_eq!(
        of(
            vec![receipt(connector(), HEAD, &HEAD[..10], T0)],
            vec![summary(connector(), HEAD, "completed", Some(false), T1)]
        )
        .0,
        Verdict::Clean
    );
}

/// What it says of a PR edited or retargeted at `changed`, its head pushed
/// at `pushed`.
fn after(
    changed: (Option<&str>, Option<&str>),
    pushed: Option<&str>,
    comments: Vec<Comment>,
) -> Said {
    said(
        &Asked {
            head: HEAD.into(),
            reviews: vec![],
            comments,
            edited: changed.0.map(Into::into),
            retargeted: changed.1.map(Into::into),
            pushed: pushed.map(|p| ts(p).unwrap()),
        },
        &authors(),
    )
    .unwrap()
}

#[test]
fn a_pr_retargeted_or_edited_after_its_push_is_more_than_codex_can_settle() {
    const T2: &str = "2026-10-24T02:00:00Z";
    let clean = || vec![summary(connector(), HEAD, "completed", Some(false), T2)];
    // After the push, or the same second, or with no word of when it was
    // pushed: the connector's clean, however late it came, isn't the PR's.
    for (changed, pushed) in [
        ((Some(T1), None), Some(T0)),
        ((None, Some(T1)), Some(T0)),
        ((Some(T0), Some(T1)), Some(T0)),
        ((None, Some(T1)), Some(T1)),
        ((Some(T0), None), None),
    ] {
        let s = after(changed, pushed, clean());
        assert_eq!(
            (s.verdict, s.changed),
            (Verdict::Clean, true),
            "{changed:?} {pushed:?}"
        );
    }
    // Before the push, every review of the push read it; never changed, nothing to bind.
    for (changed, pushed) in [
        ((Some(T0), Some(T0)), Some(T1)),
        ((None, None), None),
        ((None, None), Some(T1)),
    ] {
        let s = after(changed, pushed, clean());
        assert_eq!(
            (s.verdict, s.changed),
            (Verdict::Clean, false),
            "{changed:?} {pushed:?}"
        );
    }
}

#[test]
fn configured_review_authors_govern_whose_posts_count() {
    let custom_bot = json!({"login": "custom-reviewer", "__typename": "Bot"});
    let custom = vec!["custom-reviewer[bot]".to_string()];
    assert_eq!(
        of_with(
            vec![],
            vec![summary(
                custom_bot.clone(),
                HEAD,
                "completed",
                Some(false),
                T1
            )],
            &custom,
        ),
        (Verdict::Clean, ts(T1).unwrap(), 0)
    );
    assert_eq!(
        of_with(
            vec![receipt(custom_bot, HEAD, &HEAD[..10], T0)],
            vec![],
            &custom,
        ),
        (Verdict::Findings, ts(T0).unwrap(), 1)
    );
    // Unconfigured connector posts and empty review_authors are ignored.
    assert_eq!(
        of_with(
            vec![receipt(connector(), HEAD, &HEAD[..10], T0)],
            vec![summary(connector(), HEAD, "completed", Some(false), T1)],
            &custom,
        ),
        (Verdict::None, 0.0, 0)
    );
    assert_eq!(
        of_with(
            vec![],
            vec![summary(connector(), HEAD, "completed", Some(false), T1)],
            &[],
        ),
        (Verdict::None, 0.0, 0)
    );
}
