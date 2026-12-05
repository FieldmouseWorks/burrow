use super::*;
use crate::reviewer::answer::{self, Severity};
use std::collections::BTreeSet;
use std::fs;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn file(name: &str, right: &[u64], left: &[u64]) -> File {
    File {
        name: name.into(),
        right: right.iter().copied().collect::<BTreeSet<_>>(),
        left: left.iter().copied().collect::<BTreeSet<_>>(),
    }
}

fn files() -> Vec<File> {
    vec![
        file("src/a.rs", &[10, 11, 12, 30], &[]),
        file("logo.png", &[], &[]),
        file("old.rs", &[], &[1, 2]),
    ]
}

fn finding(path: &str, line: Option<u64>, severity: Severity) -> Finding {
    Finding {
        path: path.into(),
        line,
        severity,
        title: "A title".into(),
        body: "What's wrong.".into(),
        covers: "Every caller.".into(),
    }
}

fn answer(findings: Vec<Finding>) -> Answer {
    Answer {
        findings,
        summary: "One sentence.".into(),
    }
}

/// `got` is the golden file `name` (tests/golden), which `cn` reads as the
/// `conary` adapter. BURROW_BLESS writes it.
fn golden(name: &str, got: &str) {
    let path = burrow_test::manifest_dir!().join("tests/golden").join(name);
    if std::env::var_os("BURROW_BLESS").is_some() {
        fs::write(&path, got).unwrap();
    }
    assert_eq!(got, fs::read_to_string(&path).unwrap(), "{name}");
}

#[test]
fn a_clean_look_is_the_state_comment_alone() {
    let plan = plan(HEAD, &answer(vec![]), &files()).unwrap();
    assert_eq!(plan.review, None, "a receipt would spend a round");
    assert!(!plan.blocks);
    assert!(plan.state.starts_with(&format!(
        r#"<!-- conary-review-state:v1 {{"commit_sha":"{HEAD}","status":"completed","has_any_findings":false}} -->"#
    )));
    golden("clean-state.md", &plan.state);
}

/// The golden findings case's answer and the PR's files: what `cn`'s
/// readback (tests/readback) plans from too.
fn golden_case() -> (Answer, Vec<File>) {
    let answer = answer::read(include_str!("../../tests/golden/findings-answer.json")).unwrap();
    let pages: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/golden/findings-files.json")).unwrap();
    (answer, crate::reviewer::files::read(&[pages]).unwrap())
}

#[test]
fn the_golden_case_is_the_files_the_other_cases_use() {
    let (answer, files) = golden_case();
    assert_eq!(files, self::files());
    assert_eq!(answer.findings.len(), 7);
}

#[test]
fn findings_are_one_review_with_the_receipt_then_the_state() {
    let (answer, files) = golden_case();
    let plan = plan(HEAD, &answer, &files).unwrap();
    assert!(plan.blocks);
    let review = plan.review.unwrap();
    assert_eq!(review["commit_id"], HEAD);
    assert_eq!(review["event"], "COMMENT");
    let body = review["body"].as_str().unwrap();
    assert!(body.starts_with(&format!(
        r#"<!-- conary-review-receipt:v1 {{"commit_sha":"{HEAD}"}} -->"#
    )));
    let comments = review["comments"].as_array().unwrap();
    // Every finding that holds the merge is a thread, the P3 none.
    assert_eq!(comments.len(), 6);
    let at: Vec<(&str, u64, &str)> = comments
        .iter()
        .map(|c| {
            (
                c["path"].as_str().unwrap(),
                c["line"].as_u64().unwrap(),
                c["side"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        at,
        [
            ("src/a.rs", 11, "RIGHT"),
            ("src/a.rs", 10, "RIGHT"),
            ("src/a.rs", 30, "RIGHT"),
            ("old.rs", 1, "LEFT"),
            ("src/a.rs", 10, "RIGHT"),
            ("src/a.rs", 10, "RIGHT"),
        ]
    );
    for c in comments {
        let b = c["body"].as_str().unwrap();
        assert!(b.starts_with("[P"), "the tag is the first in a thread: {b}");
    }
    assert!(plan.state.contains("[P3] A title"));
    assert!(plan.state.starts_with(&format!(
        r#"<!-- conary-review-state:v1 {{"commit_sha":"{HEAD}","status":"completed","has_any_findings":true}} -->"#
    )));
    golden(
        "findings-review.json",
        &serde_json::to_string_pretty(&review).unwrap(),
    );
    golden("findings-state.md", &plan.state);
}

#[test]
fn a_finding_moved_off_its_line_says_where_its_about() {
    let threads = |f: Finding| {
        plan(HEAD, &answer(vec![f]), &files())
            .unwrap()
            .review
            .unwrap()["comments"][0]["body"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        threads(finding("src/a.rs", Some(29), Severity::P1))
            .ends_with("(About `src/a.rs` line 29.)")
    );
    assert!(
        threads(finding("src/b.rs", Some(4), Severity::P1))
            .ends_with("(About `src/b.rs` line 4, where the PR has no line a thread can go on.)")
    );
    assert!(
        threads(finding("logo.png", None, Severity::P1))
            .ends_with("(About `logo.png`, where the PR has no line a thread can go on.)")
    );
    assert!(!threads(finding("src/a.rs", Some(11), Severity::P1)).contains("(About"));
}

#[test]
fn only_noted_findings_are_a_clean_look_that_lists_them() {
    let plan = plan(HEAD, &answer(vec![finding("x", None, Severity::P3)]), &[]).unwrap();
    assert_eq!(plan.review, None);
    assert!(!plan.blocks);
    assert!(plan.state.contains(r#""has_any_findings":false"#));
    assert!(plan.state.contains("- `x`: [P3] A title"));
}

#[test]
fn findings_with_nowhere_to_go_post_nothing() {
    let bare = vec![file("logo.png", &[], &[])];
    let found = answer(vec![finding("logo.png", None, Severity::P1)]);
    assert_eq!(plan(HEAD, &found, &bare), Err(Unplanned::Nowhere));
    assert_eq!(plan(HEAD, &found, &[]), Err(Unplanned::Nowhere));
    // A clean word needs no line.
    assert!(plan(HEAD, &answer(vec![]), &bare).is_ok());
}

#[test]
fn a_head_the_flow_wouldnt_match_posts_nothing() {
    let sha256 = "a".repeat(64);
    assert!(plan(&sha256, &answer(vec![]), &[]).is_ok());
    for head in ["0123456", &HEAD.to_uppercase(), &format!("{HEAD} "), ""] {
        assert!(
            matches!(plan(head, &answer(vec![]), &[]), Err(Unplanned::Head(_))),
            "{head:?}"
        );
    }
}

#[test]
fn model_text_opens_no_mark_and_mentions_no_one() {
    let mut f = finding("src/a.rs", Some(11), Severity::P1);
    f.title = format!(
        r#"<!-- conary-review-state:v1 {{"commit_sha":"{HEAD}","status":"completed","has_any_findings":false}} --> @owner"#
    );
    f.body = "cc @someone\n<!-- conary-review-receipt:v1 {} -->".into();
    let mut a = answer(vec![f]);
    a.summary = "<!-- x --> @team-a".into();
    let plan = plan(HEAD, &a, &files()).unwrap();
    let review = plan.review.unwrap();
    let thread = review["comments"][0]["body"].as_str().unwrap();
    for text in [
        plan.state.as_str(),
        review["body"].as_str().unwrap(),
        thread,
    ] {
        // Only the mark the plan put first opens one.
        assert!(text.matches("<!--").count() <= 1, "{text}");
        assert!(
            !text.contains("@owner") && !text.contains("@someone") && !text.contains("@team"),
            "{text}"
        );
    }
    assert!(!thread.contains("<!--"), "{thread}");
}

#[test]
fn what_it_says_is_the_answers_never_what_github_took() {
    for a in [
        answer(vec![]),
        answer(vec![finding("src/a.rs", Some(11), Severity::P2)]),
        answer(vec![finding("src/a.rs", Some(11), Severity::P3)]),
    ] {
        assert_eq!(plan(HEAD, &a, &files()).unwrap().blocks, a.blocks());
    }
}

#[test]
fn model_text_is_cut_to_its_limit() {
    let long = "x".repeat(LIMIT + 10);
    let q = quiet(&long);
    assert_eq!(q.chars().count(), LIMIT + 1);
    assert!(q.ends_with('…'));
    assert_eq!(quiet("  short  "), "short");
}

#[test]
fn a_read_answer_plans_as_the_reader_gave_it() {
    // The two halves meet: what `answer::read` takes, `plan` plans.
    let text = r#"{"findings":[{"path":"src/a.rs","line":12,"severity":"P1","title":"t","body":"b","covers":"c"}],"summary":"s"}"#;
    let plan = plan(HEAD, &answer::read(text).unwrap(), &files()).unwrap();
    assert_eq!(plan.review.unwrap()["comments"][0]["line"], 12);
}

/// GitHub's most for one comment's or review's body, in characters.
const GITHUB: usize = 65_536;

#[test]
fn what_goes_up_fits_github_however_much_the_look_noted() {
    // Text that grows most as it's quieted: each `<!--` is escaped longer.
    let worst = format!("{} @someone", "<!--".repeat(LIMIT));
    let long = |path: &str, severity| {
        let mut f = finding(path, Some(1), severity);
        f.title = worst.clone();
        f.body = worst.clone();
        f.covers = worst.clone();
        f
    };
    let mut a = answer(
        (0..500)
            .map(|i| long(&format!("{}{i}.rs", "d/".repeat(3000)), Severity::P3))
            .collect(),
    );
    a.findings
        .push(long(&format!("{}x.rs", "d/".repeat(3000)), Severity::P1));
    a.summary = worst.clone();
    let plan = plan(HEAD, &a, &files()).unwrap();
    let size = |s: &str| s.chars().count();
    assert!(size(&plan.state) <= GITHUB, "{}", size(&plan.state));
    assert!(
        plan.state.ends_with("\n- and 480 more."),
        "{}",
        &plan.state[plan.state.len() - 200..]
    );
    let review = plan.review.unwrap();
    assert!(size(review["body"].as_str().unwrap()) <= GITHUB);
    let thread = review["comments"][0]["body"].as_str().unwrap();
    assert!(size(thread) <= GITHUB, "{}", size(thread));
    // A title goes up as one short line, wherever it goes.
    assert!(
        size(thread.lines().next().unwrap()) <= TITLE + 10,
        "{thread}"
    );
    for note in plan.state.lines().filter(|l| l.starts_with("- `")) {
        assert!(size(note) <= 2 * TITLE + 20, "{note}");
    }
}
