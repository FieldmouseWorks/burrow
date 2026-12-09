//! The labels a pass keeps in each repo: burrow's made where they're
//! missing and put back where their colour or description drifted, the
//! repo's own left as they are, retired ones deleted only once nothing open
//! carries them, and nothing written by a dry pass. The stand-in GitHub
//! keeps what each write does, so a second pass reads what the first left.

use std::fs;

use burrow_house::sync::labels::Label;
use serde_json::{Value, json};

use super::github::{Repo, repo};
use super::{ALL_CLEAR, Ask, Ran, Setup, current, run_with, setup, stale, sync_with};

fn label(name: &str, color: &str, description: &str) -> Label {
    Label {
        name: name.into(),
        color: color.into(),
        description: description.into(),
    }
}

/// What burrow sets, as modules/house.nix would pass it.
fn burrows() -> Vec<Label> {
    vec![
        label(
            "hold",
            "fbca04",
            "Paused: the landing flow leaves this PR alone",
        ),
        label("needs-owner", "b60205", "Waits for the owner's call"),
        label(
            "waiting: CI",
            "c5def5",
            "Reviewed clean; waits for its CI to finish",
        ),
    ]
}

fn keeping() -> Setup<'static> {
    Setup {
        labels: burrows(),
        ..setup()
    }
}

/// A repo whose blocks are current, so only its labels can change.
fn with(labels: Vec<Label>) -> Repo {
    Repo {
        labels,
        ..repo("sam/a", Some(&current()))
    }
}

/// The label writes it asked for: method, path and body.
fn writes(ran: &Ran) -> Vec<(String, String, Option<Value>)> {
    ran.asked
        .iter()
        .filter(|(m, p, _)| m != "GET" && p.contains("/labels"))
        .cloned()
        .collect()
}

fn reads(ran: &Ran) -> Vec<&str> {
    ran.asked
        .iter()
        .filter(|(m, p, _)| m == "GET" && (p.contains("/labels") || p.contains("/issues")))
        .map(|(_, p, _)| p.as_str())
        .collect()
}

fn post(name: &str, color: &str, description: &str) -> (String, String, Option<Value>) {
    (
        "POST".into(),
        "repos/sam/a/labels".into(),
        Some(json!({"name": name, "color": color, "description": description})),
    )
}

#[test]
fn missing_labels_are_made_and_the_next_pass_writes_nothing() {
    let own = label("bug", "d73a4a", "Something isn't working");
    let ran = sync_with(&[with(vec![own.clone()])], None, &keeping());
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    assert_eq!(ran.notices(), ALL_CLEAR);
    assert_eq!(
        writes(&ran),
        [
            post(
                "hold",
                "fbca04",
                "Paused: the landing flow leaves this PR alone"
            ),
            post("needs-owner", "b60205", "Waits for the owner's call"),
            post(
                "waiting: CI",
                "c5def5",
                "Reviewed clean; waits for its CI to finish"
            ),
        ]
    );
    assert!(
        ran.out
            .contains("house-sync: sam/a: made label \"waiting: CI\"\n"),
        "{}",
        ran.out
    );
    let mut kept = vec![own];
    kept.extend(burrows());
    assert_eq!(ran.repos[0].labels, kept);
    // The next pass reads every page of what the first left (two a page,
    // the next linked by the repo's id and asked for by its name) and
    // writes nothing.
    let again = sync_with(&ran.repos, None, &keeping());
    assert_eq!(again.ok, Ok(true), "{}", again.out);
    assert_eq!(writes(&again), []);
    assert_eq!(
        reads(&again),
        [
            "repos/sam/a/labels?per_page=100",
            "repos/sam/a/labels?per_page=100&page=2",
        ]
    );
    assert!(!again.out.contains("label"), "{}", again.out);
    assert_eq!(again.repos[0].labels, kept);
}

#[test]
fn a_drifted_label_is_put_back_by_its_name_there_and_the_repos_own_are_left() {
    let own = [
        label("bug", "d73a4a", "Something isn't working"),
        label("hold-for-qa", "fbca04", ""),
    ];
    let have = vec![
        // Another case and an upper-case colour: as burrow has it.
        label(
            "Hold",
            "FBCA04",
            "Paused: the landing flow leaves this PR alone",
        ),
        // Its colour drifted.
        label("needs-owner", "d93f0b", "Waits for the owner's call"),
        own[0].clone(),
        // Its description drifted: GitHub answers null for none.
        label("waiting: CI", "c5def5", ""),
        own[1].clone(),
    ];
    let ran = sync_with(&[with(have)], None, &keeping());
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    assert_eq!(
        writes(&ran),
        [
            (
                "PATCH".into(),
                "repos/sam/a/labels/needs-owner".into(),
                Some(json!({"color": "b60205", "description": "Waits for the owner's call"})),
            ),
            (
                "PATCH".into(),
                "repos/sam/a/labels/waiting%3A%20CI".into(),
                Some(
                    json!({"color": "c5def5", "description": "Reviewed clean; waits for its CI to finish"})
                ),
            ),
        ]
    );
    for said in [
        "house-sync: sam/a: put label \"needs-owner\" back (colour d93f0b -> b60205)\n",
        "house-sync: sam/a: put label \"waiting: CI\" back (description \"\" -> \"Reviewed clean; waits for its CI to finish\")\n",
    ] {
        assert!(ran.out.contains(said), "{}", ran.out);
    }
    let after = &ran.repos[0].labels;
    // Its own are as they were, and the one only its case differs in keeps
    // its name.
    assert_eq!(after[0].name, "Hold");
    assert_eq!((&after[2], &after[4]), (&own[0], &own[1]));
    assert_eq!(after[1], burrows()[1]);
    assert_eq!(after[3], burrows()[2]);
}

#[test]
fn a_retired_label_goes_only_once_nothing_open_carries_it() {
    let s = Setup {
        retired: vec!["waiting: reviewer".into(), "stale".into(), "absent".into()],
        ..keeping()
    };
    let mut have = burrows();
    have.push(label("Waiting: Reviewer", "c5def5", "old"));
    have.push(label("stale", "ededed", ""));
    let r = Repo {
        labelled: vec![(7, "stale".into()), (8, "bug".into())],
        ..with(have)
    };
    let ran = sync_with(&[r], None, &s);
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    assert_eq!(
        writes(&ran),
        [(
            "DELETE".into(),
            "repos/sam/a/labels/Waiting%3A%20Reviewer".into(),
            None
        )]
    );
    // One it hasn't got isn't asked about.
    assert_eq!(
        reads(&ran)
            .into_iter()
            .filter(|p| p.contains("/issues"))
            .collect::<Vec<_>>(),
        [
            "repos/sam/a/issues?state=open&labels=Waiting%3A%20Reviewer&per_page=1",
            "repos/sam/a/issues?state=open&labels=stale&per_page=1",
        ]
    );
    assert!(
        ran.out
            .contains("house-sync: sam/a: deleted retired label \"Waiting: Reviewer\"\n")
            && ran
                .out
                .contains("house-sync: sam/a: kept retired label \"stale\": #7 still carries it\n"),
        "{}",
        ran.out
    );
    let left: Vec<&str> = ran.repos[0]
        .labels
        .iter()
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(left, ["hold", "needs-owner", "waiting: CI", "stale"]);
}

#[test]
fn a_dry_pass_says_what_it_would_do_and_writes_nothing() {
    let have = vec![
        label("needs-owner", "d93f0b", "Waits for the owner's call"),
        label("old", "ededed", ""),
    ];
    let r = with(have.clone());
    // Asked as `status`, and with dryRun in the config.
    let status = run_with(
        std::slice::from_ref(&r),
        &Ask {
            dry: true,
            only: None,
        },
        &Setup {
            retired: vec!["old".into()],
            ..keeping()
        },
        Default::default(),
    );
    let configured = sync_with(
        &[r],
        None,
        &Setup {
            dry_run: true,
            retired: vec!["old".into()],
            ..keeping()
        },
    );
    for ran in [status, configured] {
        assert_eq!(ran.ok, Ok(true), "{}", ran.out);
        assert_eq!(writes(&ran), []);
        assert_eq!(ran.repos[0].labels, have);
        for said in [
            "house-sync: sam/a: would make label \"hold\"\n",
            "house-sync: sam/a: would put label \"needs-owner\" back (colour d93f0b -> b60205)\n",
            "house-sync: sam/a: would make label \"waiting: CI\"\n",
            "house-sync: sam/a: would delete retired label \"old\"\n",
        ] {
            assert!(ran.out.contains(said), "{}", ran.out);
        }
    }
}

#[test]
fn with_no_labels_to_keep_github_is_asked_nothing_about_them() {
    let ran = sync_with(&[with(vec![label("bug", "d73a4a", "")])], None, &setup());
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    assert_eq!(reads(&ran), Vec::<&str>::new());
    assert_eq!(writes(&ran), []);
}

#[test]
fn labels_github_refuses_fail_the_repo_and_its_blocks_still_go_on() {
    let r = Repo {
        labels_refused: true,
        ..repo("sam/a", Some(&stale()))
    };
    let ran = sync_with(std::slice::from_ref(&r), None, &keeping());
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    // Its house PR is opened all the same, and the owner hears it failed.
    assert_eq!(ran.wrote(), ["sam/a"]);
    assert_eq!(ran.notices(), [["open", "house-sync"]]);
    assert!(
        ran.out.contains(
            "house-sync: sam/a: its labels failed, trying again next pass (POST repos/sam/a/labels: HTTP 403: Resource not accessible by integration)"
        ),
        "{}",
        ran.out
    );
    // It stops at the first write GitHub refuses.
    assert_eq!(writes(&ran).len(), 1);
    // One repo's pass says so in its exit.
    let one = sync_with(&[r], Some("sam/a"), &keeping());
    assert_eq!(one.ok, Ok(false), "{}", one.out);
}

#[test]
fn a_rate_limit_on_its_labels_holds_the_owner_off_and_books_the_pass_again() {
    const SOON: u64 = 4_000_000_000;
    let dir = tempfile::tempdir().unwrap();
    let s = Setup {
        wake: dir.path().join("wake.json"),
        ..keeping()
    };
    let held = Repo {
        labels_limited: Some(SOON),
        ..with(vec![])
    };
    let next = Repo {
        name: "sam/b".into(),
        ..with(vec![])
    };
    let ran = sync_with(&[held, next], None, &s);
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    // The rest of the owner's repos wait for the limit to lift with it.
    assert_eq!(writes(&ran), []);
    assert!(
        !ran.asked
            .iter()
            .any(|(_, p, _)| p.starts_with("repos/sam/b/")),
        "{:?}",
        ran.asked
    );
    assert!(ran.told.is_empty());
    let booked: Value = serde_json::from_slice(&fs::read(&s.wake).unwrap()).unwrap();
    assert_eq!(booked, json!({"": SOON}));
    assert!(
        ran.out.contains(&format!(
            "house-sync: sam/a: held off by GitHub's rate limit until {SOON}, booked again (GET repos/sam/a/labels?per_page=100: HTTP 403"
        )),
        "{}",
        ran.out
    );
}

#[test]
fn a_repo_whose_blocks_fail_still_gets_its_labels() {
    let r = Repo {
        source_fails: true,
        ..repo("sam/a", Some(&stale()))
    };
    let ran = sync_with(&[r], None, &keeping());
    assert_eq!(ran.ok, Ok(true), "{}", ran.out);
    assert_eq!(ran.wrote(), Vec::<String>::new());
    assert_eq!(ran.notices(), [["open", "house-sync"]]);
    assert!(
        ran.out
            .contains("house-sync: sam/a: failed, trying again next pass"),
        "{}",
        ran.out
    );
    assert_eq!(ran.repos[0].labels, burrows());
}
