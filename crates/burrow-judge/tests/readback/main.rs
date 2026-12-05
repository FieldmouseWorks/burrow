//! What the poster plans, read back by the pinned `cn` as Conary's `conary`
//! reviewer adapter reads it (`cn ingest`): the word the ledger records for
//! a PR's head is the one the poster meant, and only the reviewer's own
//! posts on that head say anything. It runs the `cn` that
//! BURROW_REVIEWER_CN names, which checks.reviewer-readback gives it:
//! Conary at the rev burrow's crates pin.

mod github;

use std::path::Path;
use std::process::{Command, Output};

use burrow_judge::reviewer::answer::{self, Answer};
use burrow_judge::reviewer::files::{self, File};
use burrow_judge::reviewer::post::{self, Plan};
use serde_json::{Value, json};

use github::{Github, Pr};

const CN: &str = "BURROW_REVIEWER_CN";
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const REVIEWER: &str = "sams-reviewer[bot]";
const REVIEWER_ID: u64 = 101;
const OTHER_ID: u64 = 102;
const STEWARD: &str = "sams-steward[bot]:100";
const IGNORED: &str = "runs the pinned cn: checks.reviewer-readback gives it";

fn cn(ledger: &Path, url: &str, args: &[&str]) -> Output {
    let cn = std::env::var_os(CN).unwrap_or_else(|| panic!("{CN} names no cn: {IGNORED}"));
    Command::new(cn)
        .args(args)
        .env_clear()
        .env("HOME", ledger)
        .env("CONARY_LEDGER", ledger)
        .env("GITHUB_API_URL", url)
        .env("CONARY_ANCHOR_REPO", "sam/ledger")
        .env("CONARY_REVIEWERS", STEWARD)
        .env("CONARY_REVIEW_AUTHORS", format!("{REVIEWER}:{REVIEWER_ID}"))
        .env("CONARY_REVIEW_ADAPTER", "conary")
        .env("CONARY_OWN_CONTEXTS", "review-settled")
        .env("GH_TOKEN", "a token")
        .output()
        .unwrap()
}

/// What GitHub holds once `by` has posted `plan`: its review, if any, then
/// its state comment, a second later.
fn posted(head: &str, plan: &Plan, by: &str, id: u64) -> Pr {
    let user = json!({"login": by, "id": id, "type": "Bot"});
    let reviews = plan
        .review
        .iter()
        .map(|r| {
            json!({
                "id": 1,
                "state": "COMMENTED",
                "user": user,
                "body": r["body"],
                "commit_id": r["commit_id"],
                "html_url": format!("https://github.com/{}/pull/{}#pullrequestreview-1", github::REPO, github::NUMBER),
                "submitted_at": "2026-11-28T10:00:00Z",
            })
        })
        .collect();
    let comments = vec![json!({
        "user": user,
        "body": plan.state,
        "created_at": "2026-11-28T10:00:01Z",
        "updated_at": "2026-11-28T10:00:01Z",
        "html_url": format!("https://github.com/{}/pull/{}#issuecomment-2", github::REPO, github::NUMBER),
    })];
    Pr {
        head: head.into(),
        reviews,
        comments,
    }
}

/// What the ledger records of the PR `github` serves, by a ledger set up
/// against it, after `cn ingest`: the head of the one revision it holds,
/// and each review result it recorded, with the head of the revision it's
/// about.
struct Recorded {
    head: String,
    reviews: Vec<(String, String)>,
}

fn ingest(github: &Github) -> Recorded {
    let dir = tempfile::tempdir().unwrap();
    let init = cn(dir.path(), &github.url, &["init"]);
    assert!(init.status.success(), "{init:?}");
    let pr = github::NUMBER.to_string();
    let got = cn(dir.path(), &github.url, &["ingest", github::REPO, &pr]);
    let unknown = github.unknown();
    assert!(
        unknown.is_empty(),
        "cn asked what the fake doesn't serve: {unknown:?}\n{got:?}"
    );
    assert!(got.status.success(), "{got:?}");
    let log = std::fs::read_to_string(dir.path().join("ops.jsonl")).unwrap();
    // Each line is {"id", "sig", "op"}. One PR at one head makes one
    // revision, and a review result names it by an id Conary hashes from its
    // base and head: the test ties each result to it by their change and
    // that one id rather than hash it again.
    let bodies: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["op"]["body"].clone())
        .collect();
    let revisions: Vec<&Value> = bodies.iter().filter(|b| b["op"] == "revision").collect();
    let [revision] = revisions[..] else {
        panic!("not one revision in\n{log}");
    };
    let head = revision["head"].as_str().unwrap().to_owned();
    let reviews: Vec<&Value> = bodies
        .iter()
        .filter(|b| b["op"] == "evidence" && b["kind"] == "review")
        .collect();
    for b in &reviews {
        assert_eq!(b["change"], revision["change"], "{log}");
        assert_eq!(b["revision"], reviews[0]["revision"], "{log}");
        assert_eq!(b["check"], "conary", "{log}");
    }
    Recorded {
        head: head.clone(),
        reviews: reviews
            .iter()
            .map(|b| (head.clone(), b["result"].as_str().unwrap().to_owned()))
            .collect(),
    }
}

fn golden_case() -> (Answer, Vec<File>) {
    let answer = answer::read(include_str!("../golden/findings-answer.json")).unwrap();
    let pages: Value = serde_json::from_str(include_str!("../golden/findings-files.json")).unwrap();
    (answer, files::read(&[pages]).unwrap())
}

fn clean() -> Answer {
    answer::read(r#"{"findings": [], "summary": "One sentence."}"#).unwrap()
}

/// The reviewer posts `answer`'s plan on HEAD, and the PR is still there:
/// each post is read as the word the plan meant, on HEAD.
fn read_as_meant(answer: &Answer, files: &[File]) -> Plan {
    let plan = post::plan(HEAD, answer, files).unwrap();
    assert_eq!(plan.blocks, answer.blocks());
    let got = ingest(&Github::serve(posted(HEAD, &plan, REVIEWER, REVIEWER_ID)));
    assert_eq!(got.head, HEAD);
    let word = if plan.blocks { "fail" } else { "pass" };
    let posts = usize::from(plan.review.is_some()) + 1;
    assert_eq!(got.reviews, vec![(HEAD.to_owned(), word.to_owned()); posts]);
    plan
}

#[test]
#[ignore = "runs the pinned cn: checks.reviewer-readback gives it"]
fn a_clean_look_is_read_as_a_pass() {
    let plan = read_as_meant(&clean(), &[]);
    assert_eq!(plan.state, include_str!("../golden/clean-state.md"));
}

#[test]
#[ignore = "runs the pinned cn: checks.reviewer-readback gives it"]
fn findings_are_read_as_a_fail_from_the_receipt_and_the_state() {
    let (answer, files) = golden_case();
    let plan = read_as_meant(&answer, &files);
    let review = serde_json::to_string_pretty(&plan.review.unwrap()).unwrap();
    assert_eq!(review, include_str!("../golden/findings-review.json"));
    assert_eq!(plan.state, include_str!("../golden/findings-state.md"));
}

#[test]
#[ignore = "runs the pinned cn: checks.reviewer-readback gives it"]
fn only_noted_findings_are_read_as_a_pass() {
    let noted = r#"{"findings": [{"path": "src/a.rs", "line": 1, "severity": "P3", "title": "t", "body": "b", "covers": ""}], "summary": "s"}"#;
    read_as_meant(&answer::read(noted).unwrap(), &[]);
}

#[test]
#[ignore = "runs the pinned cn: checks.reviewer-readback gives it"]
fn another_logins_posts_say_nothing() {
    let (answer, files) = golden_case();
    let plan = post::plan(HEAD, &answer, &files).unwrap();
    let got = ingest(&Github::serve(posted(
        HEAD,
        &plan,
        "someone-else[bot]",
        OTHER_ID,
    )));
    assert_eq!(got.head, HEAD, "the PR is recorded all the same");
    assert_eq!(got.reviews, []);
}

#[test]
#[ignore = "runs the pinned cn: checks.reviewer-readback gives it"]
fn same_login_with_another_id_says_nothing() {
    let (answer, files) = golden_case();
    let plan = post::plan(HEAD, &answer, &files).unwrap();
    let got = ingest(&Github::serve(posted(HEAD, &plan, REVIEWER, OTHER_ID)));
    assert_eq!(got.head, HEAD, "the PR is recorded all the same");
    assert_eq!(got.reviews, []);
}

#[test]
#[ignore = "runs the pinned cn: checks.reviewer-readback gives it"]
fn a_word_on_a_head_the_pr_has_left_says_nothing_of_the_new_one() {
    let moved = "89abcdef0123456789abcdef0123456789abcdef";
    for answer in [clean(), golden_case().0] {
        let plan = post::plan(HEAD, &answer, &golden_case().1).unwrap();
        let got = ingest(&Github::serve(posted(moved, &plan, REVIEWER, REVIEWER_ID)));
        assert_eq!(got.head, moved);
        assert_eq!(got.reviews, []);
    }
}
