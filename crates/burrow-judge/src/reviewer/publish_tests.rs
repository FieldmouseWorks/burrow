use super::*;
use crate::reviewer::answer::{Answer, Finding, Severity};
use crate::reviewer::files::File;
use crate::reviewer::post::{RECEIPT, STATE, plan};
use burrow_github::fake::{Fake, ok};
use serde_json::json;
use std::cell::Cell;
use std::collections::BTreeSet;

const BASE: &str = "1111111111111111111111111111111111111111";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MOVED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BOT_ID: u64 = 777;

fn sample_file() -> File {
    File {
        name: "src/lib.rs".into(),
        right: BTreeSet::from([10]),
        left: BTreeSet::new(),
    }
}

fn blocking_pending() -> PendingPost {
    let ans = Answer {
        findings: vec![Finding {
            path: "src/lib.rs".into(),
            line: Some(10),
            severity: Severity::P1,
            title: "Race condition".into(),
            body: "Missing lock".into(),
            covers: "Hold lock across write".into(),
        }],
        summary: "Found 1 bug.".into(),
    };
    PendingPost {
        id: "look-1".into(),
        queue_id: Some("q-1".into()),
        repo: "acme/widget".into(),
        pr: 9,
        head: HEAD.into(),
        base_sha: BASE.into(),
        base_ref: "main".into(),
        account_id: BOT_ID,
        plan: plan(HEAD, &ans, &[sample_file()]).unwrap(),
        before_review_id: 50,
        before_comment_id: 100,
    }
}

fn clean_pending() -> PendingPost {
    let ans = Answer {
        findings: vec![],
        summary: "Everything looks solid.".into(),
    };
    PendingPost {
        id: "look-2".into(),
        queue_id: None,
        repo: "acme/widget".into(),
        pr: 9,
        head: HEAD.into(),
        base_sha: BASE.into(),
        base_ref: "main".into(),
        account_id: BOT_ID,
        plan: plan(HEAD, &ans, &[sample_file()]).unwrap(),
        before_review_id: 50,
        before_comment_id: 100,
    }
}

fn pull_response_with_base(
    open: bool,
    head: &str,
    base_sha: &str,
    base_ref: &str,
) -> Result<burrow_github::Response, burrow_github::Failed> {
    ok(
        200,
        json!({
            "state": if open { "open" } else { "closed" },
            "title": "PR",
            "body": "",
            "base": { "sha": base_sha, "ref": base_ref },
            "head": { "sha": head }
        }),
        &[],
    )
}

fn pull_response(open: bool, head: &str) -> Result<burrow_github::Response, burrow_github::Failed> {
    pull_response_with_base(open, head, BASE, "main")
}

#[test]
fn publish_blocking_review_posts_review_then_state_comment() {
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "GET",
        "repos/acme/widget/pulls/9/reviews?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response(true, HEAD)],
    );
    gh.on(
        "POST",
        "repos/acme/widget/pulls/9/reviews",
        vec![ok(200, json!({"id": 51}), &[])],
    );
    gh.on(
        "POST",
        "repos/acme/widget/issues/9/comments",
        vec![ok(201, json!({"id": 101}), &[])],
    );

    let out = publish_pending(&mut gh, &blocking_pending(), &|| Decision::Proceed).unwrap();
    assert_eq!(out, Outcome::Posted);
    let posts = gh.asked("POST");
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].1, "repos/acme/widget/pulls/9/reviews");
    assert_eq!(posts[1].1, "repos/acme/widget/issues/9/comments");
}

#[test]
fn publish_clean_review_posts_only_state_comment() {
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response(true, HEAD)],
    );
    gh.on(
        "POST",
        "repos/acme/widget/issues/9/comments",
        vec![ok(201, json!({"id": 101}), &[])],
    );

    let out = publish_pending(&mut gh, &clean_pending(), &|| Decision::Proceed).unwrap();
    assert_eq!(out, Outcome::Posted);
    let posts = gh.asked("POST");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1, "repos/acme/widget/issues/9/comments");
}

#[test]
fn publish_withdraws_when_pr_moved_or_closed_before_posting() {
    let mut gh_moved = Fake::default();
    gh_moved.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh_moved.on(
        "GET",
        "repos/acme/widget/pulls/9/reviews?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh_moved.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response(true, MOVED)],
    );
    assert!(matches!(
        publish_pending(&mut gh_moved, &blocking_pending(), &|| Decision::Proceed).unwrap(),
        Outcome::Withdrawn(msg) if msg.contains("moved")
    ));
    assert!(gh_moved.asked("POST").is_empty());

    let mut gh_closed = Fake::default();
    gh_closed.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh_closed.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response(false, HEAD)],
    );
    assert!(matches!(
        publish_pending(&mut gh_closed, &clean_pending(), &|| Decision::Proceed).unwrap(),
        Outcome::Withdrawn(msg) if msg.contains("closed")
    ));
    assert!(gh_closed.asked("POST").is_empty());
}

#[test]
fn publish_withdraws_when_pr_base_changes_before_posting() {
    let mut gh_sha = Fake::default();
    gh_sha.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh_sha.on(
        "GET",
        "repos/acme/widget/pulls/9/reviews?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh_sha.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response_with_base(true, HEAD, MOVED, "main")],
    );
    assert!(matches!(
        publish_pending(&mut gh_sha, &blocking_pending(), &|| Decision::Proceed).unwrap(),
        Outcome::Withdrawn(msg) if msg.contains("base changed")
    ));
    assert!(gh_sha.asked("POST").is_empty());

    let mut gh_ref = Fake::default();
    gh_ref.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh_ref.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response_with_base(true, HEAD, BASE, "release")],
    );
    assert!(matches!(
        publish_pending(&mut gh_ref, &clean_pending(), &|| Decision::Proceed).unwrap(),
        Outcome::Withdrawn(msg) if msg.contains("base changed")
    ));
    assert!(gh_ref.asked("POST").is_empty());
}

#[test]
fn publish_recovers_after_crash_between_review_and_state_comment() {
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "GET",
        "repos/acme/widget/pulls/9/reviews?per_page=100",
        vec![ok(
            200,
            json!([{
                "id": 51,
                "user": { "id": BOT_ID },
                "commit_id": HEAD,
                "body": format!("<!-- {RECEIPT} {{\"commit_sha\":\"{HEAD}\"}} -->")
            }]),
            &[],
        )],
    );
    gh.on(
        "POST",
        "repos/acme/widget/issues/9/comments",
        vec![ok(201, json!({"id": 101}), &[])],
    );

    let out = publish_pending(&mut gh, &blocking_pending(), &|| Decision::Proceed).unwrap();
    assert_eq!(out, Outcome::Posted);
    let posts = gh.asked("POST");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1, "repos/acme/widget/issues/9/comments");
}

#[test]
fn publish_does_nothing_when_state_comment_already_posted() {
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(
            200,
            json!([{
                "id": 101,
                "user": { "id": BOT_ID },
                "body": format!("<!-- {STATE} {{\"commit_sha\":\"{HEAD}\",\"status\":\"completed\",\"has_any_findings\":false}} -->")
            }]),
            &[],
        )],
    );

    let out = publish_pending(&mut gh, &clean_pending(), &|| Decision::Proceed).unwrap();
    assert_eq!(out, Outcome::Posted);
    assert!(gh.asked("POST").is_empty());
}

#[test]
fn publish_same_head_pass2_ignores_older_round_markers_at_or_below_before_ids() {
    let mut gh = Fake::default();
    gh.on(
        "GET",
        "repos/acme/widget/issues/9/comments?per_page=100",
        vec![ok(
            200,
            json!([{
                "id": 100,
                "user": { "id": BOT_ID },
                "body": format!("<!-- {STATE} {{\"commit_sha\":\"{HEAD}\",\"status\":\"completed\",\"has_any_findings\":true}} -->")
            }]),
            &[],
        )],
    );
    gh.on(
        "GET",
        "repos/acme/widget/pulls/9",
        vec![pull_response(true, HEAD)],
    );
    gh.on(
        "POST",
        "repos/acme/widget/issues/9/comments",
        vec![ok(201, json!({"id": 102}), &[])],
    );

    let out = publish_pending(&mut gh, &clean_pending(), &|| Decision::Proceed).unwrap();
    assert_eq!(out, Outcome::Posted);
    let posts = gh.asked("POST");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].1, "repos/acme/widget/issues/9/comments");
}

#[test]
fn publish_aborts_or_defers_before_review_and_before_state_comment() {
    let setup = || {
        let mut gh = Fake::default();
        gh.on(
            "GET",
            "repos/acme/widget/issues/9/comments?per_page=100",
            vec![ok(200, json!([]), &[])],
        );
        gh.on(
            "GET",
            "repos/acme/widget/pulls/9/reviews?per_page=100",
            vec![ok(200, json!([]), &[])],
        );
        gh.on(
            "GET",
            "repos/acme/widget/pulls/9",
            vec![pull_response(true, HEAD)],
        );
        gh.on(
            "POST",
            "repos/acme/widget/pulls/9/reviews",
            vec![ok(200, json!({"id": 51}), &[])],
        );
        gh.on(
            "POST",
            "repos/acme/widget/issues/9/comments",
            vec![ok(201, json!({"id": 101}), &[])],
        );
        gh
    };

    let mut gh1 = setup();
    assert!(matches!(
        publish_pending(&mut gh1, &blocking_pending(), &|| Decision::Cancelled).unwrap(),
        Outcome::Withdrawn(_)
    ));
    assert!(gh1.asked("POST").is_empty());

    let mut gh2 = setup();
    assert_eq!(
        publish_pending(&mut gh2, &blocking_pending(), &|| Decision::Paused).unwrap(),
        Outcome::Deferred
    );
    assert!(gh2.asked("POST").is_empty());

    let mut gh3 = setup();
    let calls3 = Cell::new(0usize);
    assert_eq!(
        publish_pending(&mut gh3, &blocking_pending(), &|| {
            let n = calls3.get();
            calls3.set(n + 1);
            if n == 0 {
                Decision::Proceed
            } else {
                Decision::Paused
            }
        })
        .unwrap(),
        Outcome::Deferred
    );
    let p3 = gh3.asked("POST");
    assert_eq!(p3.len(), 1);
    assert_eq!(p3[0].1, "repos/acme/widget/pulls/9/reviews");

    let mut gh4 = setup();
    let calls4 = Cell::new(0usize);
    assert!(matches!(
        publish_pending(&mut gh4, &blocking_pending(), &|| {
            let n = calls4.get();
            calls4.set(n + 1);
            if n == 0 {
                Decision::Proceed
            } else {
                Decision::Cancelled
            }
        })
        .unwrap(),
        Outcome::Withdrawn(_)
    ));
    let p4 = gh4.asked("POST");
    assert_eq!(p4.len(), 1);
    assert_eq!(p4[0].1, "repos/acme/widget/pulls/9/reviews");
}

#[test]
fn pending_post_roundtrip_private_file() {
    let tmp = tempfile::tempdir().unwrap();
    let p = blocking_pending();
    let written = p.write(tmp.path()).unwrap();
    burrow_test::permissions(&written, 0o600);
    assert_eq!(PendingPost::read(&written).unwrap(), p);
}
