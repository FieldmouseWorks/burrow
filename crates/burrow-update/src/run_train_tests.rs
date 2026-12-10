//! Whole runs in a train repo, where what a run would push goes up as its
//! PR (train.rs): proposed and never switched to, replaced when stuck, and
//! main itself going live whatever PR is open.

use burrow_github::fake::ok;

use super::*;
use crate::status::when;
use crate::testing::{BRANCH, Clocked, checked, limited, limited_query, listed, takes_labels};

#[test]
fn in_a_train_main_goes_live_with_nothing_put_up() {
    let mut m = machine();
    m.cfg.train = Some(train());
    let main = merged(&m);
    let none = || {
        let mut gh = Fake::default();
        takes_labels(&mut gh);
        gh.on(
            "GET",
            "repos/sam/homelab/pulls?",
            vec![ok(200, json!([]), &[])],
        );
        gh
    };
    let mut gh = none();
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &main[..7])
        )
    );
    assert_eq!(m.recorded("deployed-main"), Some(main.clone()));
    assert!(gh.asked("POST").is_empty() && gh.asked("PATCH").is_empty());
    assert_eq!(m.main(), main);
    // The next run finds main running.
    assert_eq!(once(&m.cfg, &mut none(), false), 0);
    assert_eq!(said(&m), ("current".into(), "up to date".into()));
}

#[test]
fn a_pr_put_live_before_it_landed_goes_on_to_the_main_past_it() {
    let mut m = machine();
    m.cfg.train = Some(train());
    let none = || {
        let mut gh = Fake::default();
        takes_labels(&mut gh);
        gh.on(
            "GET",
            "repos/sam/homelab/pulls?",
            vec![ok(200, json!([]), &[])],
        );
        gh
    };
    // Someone puts a PR's head live by hand, stamped with the PR's own
    // commit, and the train lands it squashed: main's tree, but a commit
    // of its own, so the stamp is no ancestor of main.
    let fix = lock(&[("nixpkgs", &sha('c')), ("burrow", &sha('b'))]);
    m.origin(&["branch", "fix", "main"]);
    m.pushed("pr", "fix", "README", "why it's needed");
    let pr = m.pushed("pr", "fix", "flake.lock", &fix);
    m.work(&["fetch", "-q", "origin", "fix"]);
    m.work(&["checkout", "-q", &pr]);
    let hand = crate::running::build(&m.cfg).unwrap();
    m.runs(&hand);
    m.landed("flake.lock", &fix);
    let squashed = m.main();
    assert_eq!(once(&m.cfg, &mut none(), false), 0);
    assert_eq!(said(&m), ("current".into(), "up to date".into()));
    // main moves on before any run deploys it: the box runs a main it has
    // since moved past, so main goes live, and nothing holds.
    m.landed(
        "flake.lock",
        &lock(&[("nixpkgs", &sha('d')), ("burrow", &sha('b'))]),
    );
    let main = m.main();
    assert_ne!(main, squashed);
    assert_eq!(once(&m.cfg, &mut none(), false), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &main[..7])
        )
    );
    assert!(!m.cfg.state.join("held-since").exists());
}

/// A train repo, where its last run proposed `nixpkgs` at `c` as #8.
fn proposed() -> (Machine, String) {
    let mut m = machine();
    m.cfg.train = Some(train());
    m.upstream("nixpkgs", &sha('c'));
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "POST",
        "repos/sam/homelab/pulls",
        vec![ok(
            201,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    let main = m.main();
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            "tested, not live (it goes live after it lands): nixpkgs aaaaaaa -> ccccccc (up as https://github.com/sam/homelab/pull/8)".into()
        )
    );
    assert!(!switched(&m), "a bump is never switched to");
    assert_eq!(m.recorded("deployed"), None);
    assert_eq!(m.main(), main, "nothing but the train moves main");
    let head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_eq!(m.recorded("proposed"), Some(head.clone()));
    assert_eq!(
        gh.asked("POST")[0].2.as_ref().unwrap()["head"],
        json!(BRANCH)
    );
    let _ = fs::remove_file(m.path("calls"));
    (m, head)
}

/// GitHub with #8 open at `head`, its checks `red` or not each time it's
/// asked, and its PATCH answered.
fn open_at(head: &str, red: &[bool]) -> Fake {
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(
            200,
            listed(&[(8, head.into(), json!("sam/homelab"))]),
            &[],
        )],
    );
    let run = |red: bool| json!({"__typename": "CheckRun", "status": "COMPLETED", "conclusion": if red { "FAILURE" } else { "SUCCESS" }});
    gh.on(
        "POST",
        "graphql",
        red.iter()
            .map(|&r| ok(200, checked(head, &[run(r)], false), &[]))
            .collect(),
    );
    gh.on(
        "PATCH",
        "repos/sam/homelab/pulls/8",
        vec![ok(
            200,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    gh
}

#[test]
fn its_open_pr_is_not_ridden_and_brings_in_nothing_newer() {
    let (m, head) = proposed();
    let live = m.running();
    m.upstream("nixpkgs", &sha('d'));
    fs::remove_file(m.home("nix.log")).unwrap();
    let mut gh = open_at(&head, &[false]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "current".into(),
            "up to date (#8 waits for the train)".into()
        )
    );
    assert_eq!(m.status()["behind"], json!(8));
    assert_ne!(m.head(), head, "the PR's head is never checked out to run");
    assert_eq!(m.running(), live);
    assert!(!m.kept("nix.log").contains("flake update"), "nothing fresh");
}

#[test]
fn a_run_githubs_rate_limit_holds_off_is_booked_for_when_it_lifts() {
    let (m, head) = proposed();
    m.upstream("nixpkgs", &sha('d'));
    let held = (
        "held".to_string(),
        format!(
            "GitHub's rate limit holds its PR's lookups until {}; trying again then",
            when(2000)
        ),
    );
    let mut gh = Clocked {
        now: 1000,
        ..Clocked::default()
    };
    gh.gh
        .on("GET", "repos/sam/homelab/pulls?", vec![limited(2000)]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(said(&m), held);
    assert_eq!(m.booked(), json!({"": 2000}));
    // A push before it lifts: GitHub, with nothing scripted, isn't asked.
    let mut gh = Clocked {
        now: 1999,
        ..Clocked::default()
    };
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert!(gh.gh.asked.is_empty());
    assert_eq!(said(&m), held);
    // The run booked for when it lifts goes on, and uses its booking up.
    let mut gh = Clocked {
        gh: open_at(&head, &[false]),
        now: 2000,
    };
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "current".into(),
            "up to date (#8 waits for the train)".into()
        )
    );
    assert_eq!(m.booked(), json!({}));
    // A run it can't book is broken, not held: it exits 1.
    let mut m = m;
    m.cfg.wake = m.path("gone/update-wake.json");
    let mut gh = Clocked {
        now: 3000,
        ..Clocked::default()
    };
    gh.gh
        .on("GET", "repos/sam/homelab/pulls?", vec![limited(4000)]);
    assert_eq!(once(&m.cfg, &mut gh, false), 1);
}

#[test]
fn a_held_bump_never_holds_main_and_the_box_never_runs_a_pin_main_lacks() {
    // #8 is held by a finding about an input's own code. Unrelated changes
    // landed on main since: they go live, without the PR's pin.
    let (m, held) = proposed();
    m.upstream("nixpkgs", &sha('d'));
    let found = || {
        let mut said = checked(&held, &[], false);
        said["data"]["repository"]["pullRequest"]["reviewThreads"] = json!({"nodes": [
            {"isResolved": false, "comments": {"nodes": [{"originalCommit": {"oid": held}}]}}
        ]});
        ok(200, said, &[])
    };
    let open = |gh: &mut Fake| {
        gh.on(
            "GET",
            "repos/sam/homelab/pulls?",
            vec![ok(
                200,
                listed(&[(8, held.clone(), json!("sam/homelab"))]),
                &[],
            )],
        );
    };
    let before = m.running();
    m.landed("system.nix", "unrelated");
    let main = m.main();
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    open(&mut gh);
    gh.on("POST", "graphql", vec![found()]);
    // The held PR is stuck, but main isn't live yet: main deploys first.
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &main[..7])
        )
    );
    assert_ne!(m.running(), before);
    assert!(
        !running_lock(&m).contains(&sha('c')),
        "the held pin never ran"
    );
    assert!(!running_lock(&m).contains(&sha('d')));
    assert_eq!(m.recorded("deployed-main"), Some(main));
    // Its PR goes first in the landing line, and is otherwise untouched.
    let posts: Vec<_> = gh.asked("POST").iter().map(|a| a.1.as_str()).collect();
    assert_eq!(posts, ["repos/sam/homelab/issues/8/labels", "graphql"]);
    assert!(gh.asked("PATCH").is_empty());
    assert_eq!(
        m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]),
        held,
        "its PR is untouched"
    );
}

#[test]
fn a_red_pr_of_its_own_gets_a_fresh_bump_as_its_head_without_going_live() {
    let (m, red_head) = proposed();
    let live = m.running();
    m.upstream("nixpkgs", &sha('d'));
    let mut gh = open_at(&red_head, &[true, true]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_ne!(head, red_head);
    assert_eq!(head, m.head());
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!(
                "tested, not live (it goes live after it lands): nixpkgs aaaaaaa -> ddddddd (up as https://github.com/sam/homelab/pull/8, in place of its head {}, which was red)",
                &red_head[..7]
            )
        )
    );
    assert_eq!(m.running(), live);
    assert!(!switched(&m));
    assert_eq!(gh.asked("PATCH").len(), 1);
}

#[test]
fn a_fresh_bump_whose_rate_limited_recheck_cant_be_booked_is_broken_not_held() {
    // Red as the run looks, then GitHub's rate limit holds off the look
    // again before its fresh head goes up, with nowhere to book the run for
    // when that lifts: broken (exit 1), never held (exit 0), and its PR
    // stays as it was.
    let (mut m, red_head) = proposed();
    m.cfg.wake = m.path("gone/update-wake.json");
    m.upstream("nixpkgs", &sha('d'));
    let mut gh = open_at(&red_head, &[true]);
    let graphql = gh.answers.iter_mut().find(|(_, p, _)| p == "graphql");
    graphql.unwrap().2.push_back(limited_query(4_000_000_000));
    assert_eq!(once(&m.cfg, &mut gh, false), 1);
    assert_eq!(
        m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]),
        red_head
    );
    assert!(gh.asked("PATCH").is_empty());
}

#[test]
fn a_pr_of_its_own_held_by_a_finding_gets_a_fresh_bump_as_its_head() {
    // Green, but a reviewer's finding on its head is open: the steward won't
    // land it, so the fix for the finding is a fresh bump in its place.
    let (m, held) = proposed();
    let live = m.running();
    m.upstream("nixpkgs", &sha('d'));
    let found = || {
        let mut said = checked(&held, &[], false);
        said["data"]["repository"]["pullRequest"]["reviewThreads"] = json!({"nodes": [
            {"isResolved": false, "comments": {"nodes": [{"originalCommit": {"oid": held}}]}}
        ]});
        ok(200, said, &[])
    };
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(
            200,
            listed(&[(8, held.clone(), json!("sam/homelab"))]),
            &[],
        )],
    );
    gh.on("POST", "graphql", vec![found(), found()]);
    gh.on(
        "PATCH",
        "repos/sam/homelab/pulls/8",
        vec![ok(
            200,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_ne!(head, held);
    assert_eq!(head, m.head());
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!(
                "tested, not live (it goes live after it lands): nixpkgs aaaaaaa -> ddddddd (up as https://github.com/sam/homelab/pull/8, in place of its head {}, which was held by an open finding on it)",
                &held[..7]
            )
        )
    );
    assert_eq!(m.running(), live);
    assert_eq!(gh.asked("PATCH").len(), 1);
}

#[test]
fn a_pr_of_its_own_main_moved_under_gets_a_fresh_bump_as_its_head() {
    // Main moved where the bump did while it waited (another PR moved the
    // same pin), so its head no longer merges: no check runs on such a
    // head, so none fails, and it would wait for the train for good. A fresh
    // bump on main goes up in its place.
    let (m, stale) = proposed();
    let live = m.running();
    m.upstream("nixpkgs", &sha('d'));
    let conflicting = || {
        let mut said = checked(&stale, &[], false);
        said["data"]["repository"]["pullRequest"]["mergeable"] = json!("CONFLICTING");
        ok(200, said, &[])
    };
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(
            200,
            listed(&[(8, stale.clone(), json!("sam/homelab"))]),
            &[],
        )],
    );
    gh.on("POST", "graphql", vec![conflicting(), conflicting()]);
    gh.on(
        "PATCH",
        "repos/sam/homelab/pulls/8",
        vec![ok(
            200,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_ne!(head, stale);
    assert_eq!(head, m.head());
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!(
                "tested, not live (it goes live after it lands): nixpkgs aaaaaaa -> ddddddd (up as https://github.com/sam/homelab/pull/8, in place of its head {}, which was in conflict with main)",
                &stale[..7]
            )
        )
    );
    assert_eq!(m.running(), live);
    assert_eq!(gh.asked("PATCH").len(), 1);
}

#[test]
fn a_fresh_bump_its_pr_wont_take_changes_nothing_live() {
    let (m, red_head) = proposed();
    let live = m.running();
    m.upstream("nixpkgs", &sha('d'));
    // Red when the run began, green (a rerun) by the time it's up.
    let mut gh = open_at(&red_head, &[true, false]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "held".into(),
            "nixpkgs aaaaaaa -> ddddddd built and passed, but its PR didn't go up; the next run tries again".into()
        )
    );
    assert_eq!(m.running(), live);
    assert!(!switched(&m));
    assert_eq!(
        m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]),
        red_head
    );
}

#[test]
fn a_fresh_bump_short_of_an_input_leaves_its_red_pr_alone() {
    let (m, red_head) = proposed();
    let live = m.running();
    m.upstream("nixpkgs", &sha('d'));
    fs::write(m.home("unfetchable-burrow"), "").unwrap();
    let mut gh = open_at(&red_head, &[true]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(
        said(&m),
        (
            "held".into(),
            "its PR #8 is red, and a fresh bump is short of burrow; holding for the Claude jobs on it"
                .into()
        )
    );
    assert_eq!(m.running(), live);
    assert!(!switched(&m));
    assert_eq!(
        m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]),
        red_head
    );
}

#[test]
fn main_not_building_with_a_pr_open_never_falls_back_to_a_bump() {
    // A newer burrow would build, but it isn't on main: main's own failure
    // is main's to fix, and nothing unmerged goes live or is recorded as main.
    let (m, head) = proposed();
    let live = m.running();
    m.landed("system.nix", "unrelated");
    m.upstream("burrow", &sha('e'));
    fs::write(m.home("build-breaks"), sha('b')).unwrap();
    let mut gh = open_at(&head, &[false]);
    assert_eq!(once(&m.cfg, &mut gh, false), 1);
    assert_eq!(
        said(&m),
        ("failed".into(), "main itself doesn't build".into())
    );
    assert_eq!(m.running(), live);
    assert!(!switched(&m));
    assert_eq!(m.recorded("deployed-main"), None);
    assert!(jobs(&m).contains("doesn't build; the log is "));
    assert!(gh.asked("PATCH").is_empty());
}

#[test]
fn only_a_bump_the_old_updater_put_live_may_be_left_by_a_downgrade() {
    // The old updater's bump (a commit the clone has and main doesn't) is
    // live, recorded as its own: main's system may be a downgrade from it,
    // and the switch is told to allow that. Any other stamp, or none the
    // clone can read, keeps the switch's check.
    let stamp = |m: &Machine, rev: &str| {
        let live = m.running();
        fs::write(format!("{live}/revision"), format!("{rev}\n")).unwrap();
        fs::write(m.cfg.state.join("deployed"), format!("{live}\n")).unwrap();
    };
    let deploy = |m: &Machine| {
        m.landed("system.nix", &format!("unrelated {}", m.main()));
        assert_ne!(
            fs::read_to_string(m.path("current-system/revision"))
                .unwrap()
                .trim(),
            m.main(),
            "the running stamp must not identify the main about to deploy"
        );
        let _ = fs::remove_file(m.path("calls"));
        let mut gh = Fake::default();
        takes_labels(&mut gh);
        gh.on(
            "GET",
            "repos/sam/homelab/pulls?",
            vec![ok(200, json!([]), &[])],
        );
        assert_eq!(once(&m.cfg, &mut gh, false), 0);
        m.did("calls")
    };
    let (m, bump) = proposed();
    stamp(&m, &bump);
    let calls = deploy(&m);
    assert!(calls.contains("--allow-downgrade"), "{calls}");

    for rev in [None, Some(sha('f')), Some(String::new())] {
        let (m, _) = proposed();
        // Use this machine's main, not a previous fixture's later commit:
        // identical Git timestamps can make that commit the new main here.
        stamp(&m, &rev.unwrap_or_else(|| m.main()));
        let calls = deploy(&m);
        assert!(calls.contains("switch --toplevel"), "{calls}");
        assert!(!calls.contains("--allow-downgrade"), "{calls}");
    }
    // Once main is what runs, later deploys keep the check too.
    let calls = deploy(&m);
    assert!(!calls.contains("--allow-downgrade"), "{calls}");
}

#[test]
fn a_main_deployment_whose_history_was_rewritten_keeps_the_downgrade_check() {
    // The stamp is a commit the clone has and main doesn't, but it was
    // recorded as a main deployment: not a legacy bump.
    let (m, bump) = proposed();
    let live = m.running();
    fs::write(format!("{live}/revision"), format!("{bump}\n")).unwrap();
    fs::write(m.cfg.state.join("deployed"), format!("{live}\n")).unwrap();
    fs::write(m.cfg.state.join("deployed-main"), format!("{bump}\n")).unwrap();
    m.landed("system.nix", "unrelated");
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(200, json!([]), &[])],
    );
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let calls = m.did("calls");
    assert!(calls.contains("switch --toplevel"), "{calls}");
    assert!(!calls.contains("--allow-downgrade"), "{calls}");
}

#[test]
fn a_bump_the_old_updater_left_live_waits_while_its_pr_is_open() {
    // Switching back to main would let the old updater ride the PR again.
    let (m, bump) = proposed();
    let live = m.running();
    fs::write(format!("{live}/revision"), format!("{bump}\n")).unwrap();
    fs::write(m.cfg.state.join("deployed"), format!("{live}\n")).unwrap();
    m.landed("system.nix", "unrelated");
    let mut gh = open_at(&bump, &[false]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let (outcome, said) = said(&m);
    assert_eq!(outcome, "held");
    assert!(
        said.contains("its PR #8 is open; holding until it lands"),
        "{said}"
    );
    assert_eq!(m.running(), live);
    assert!(!switched(&m));
}

#[test]
fn a_stuck_bump_the_old_updater_left_live_goes_back_to_main_without_waiting() {
    // A red PR can't land and a fresh bump waits for main to run: holding
    // here would wait for ever. Main goes live (a downgrade is allowed from
    // a verified unmerged bump); the next run replaces the PR.
    let (m, bump) = proposed();
    let live = m.running();
    fs::write(format!("{live}/revision"), format!("{bump}\n")).unwrap();
    fs::write(m.cfg.state.join("deployed"), format!("{live}\n")).unwrap();
    m.landed("system.nix", "unrelated");
    let mut gh = open_at(&bump, &[true, true]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let calls = m.did("calls");
    assert!(calls.contains("switch --toplevel"), "{calls}");
    assert!(calls.contains("--allow-downgrade"), "{calls}");
    assert_ne!(m.running(), live);
}

/// GitHub with no PR of its own open, and its next one opened as #8.
fn none_open() -> Fake {
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "POST",
        "repos/sam/homelab/pulls",
        vec![ok(
            201,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    gh
}

#[test]
fn a_bump_main_moved_under_goes_up_with_its_pins_after_main_goes_live() {
    let mut m = machine();
    m.cfg.train = Some(train());
    m.cfg.checks = vec!["vm".into(), "boot".into()];
    m.upstream("nixpkgs", &sha('c'));
    // As the bump's first VM test ends, a change to the system lands, and
    // nixpkgs moves on upstream.
    let next = m.path("next");
    m.git(
        m.dir.path(),
        &[
            "clone",
            "-q",
            m.path("origin.git").to_str().unwrap(),
            "next",
        ],
    );
    fs::write(next.join("system.nix"), "a change\n").unwrap();
    m.git(&next, &["add", "system.nix"]);
    m.git(&next, &["commit", "-qm", "landed"]);
    fs::write(
        m.home("after-check"),
        format!(
            "rm -f {}\ngit -C {} push -q origin HEAD:main\nprintf {} >{}\n",
            m.home("during-check").display(),
            next.display(),
            sha('d'),
            m.home("upstream-nixpkgs").display()
        ),
    )
    .unwrap();
    // Main moves once both VM tests are building, as they do two at once.
    m.waiting_for_company(30);
    // It starts over, and main, which no longer runs, goes live first.
    assert_eq!(once(&m.cfg, &mut none_open(), false), 0);
    let main = m.main();
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            format!("live and confirmed: main {}", &main[..7])
        )
    );
    assert!(m.cfg.state.join("kept-bump").exists());
    // Both its VM tests ran, two at once, before main moved under it.
    let ran = m.kept("vm-tests");
    assert!(
        ["vm ", "boot "]
            .iter()
            .all(|c| ran.lines().any(|l| l.starts_with(c))),
        "{ran}"
    );

    // The next run puts up the bump it was testing, on the new main: its
    // tests, the same derivations, aren't built again.
    let before = ran.lines().count();
    assert_eq!(once(&m.cfg, &mut none_open(), false), 0);
    assert_eq!(
        said(&m),
        (
            "ok".into(),
            "tested, not live (it goes live after it lands): nixpkgs aaaaaaa -> ccccccc (up as https://github.com/sam/homelab/pull/8)".into()
        )
    );
    let built: Vec<String> = m
        .kept("vm-tests")
        .lines()
        .skip(before)
        .map(String::from)
        .collect();
    assert!(built.is_empty(), "{built:?}");
    assert_eq!(m.work(&["rev-parse", "HEAD^"]), main);
    assert!(
        !m.cfg.state.join("kept-bump").exists(),
        "done with, once up"
    );
}

#[test]
fn a_bump_held_for_its_stuck_pr_isnt_kept() {
    // #8 is red, and what's newest is its own head: a fresh bump the same
    // as it holds for the jobs on it.
    let (m, red_head) = proposed();
    let mut gh = open_at(&red_head, &[true, true]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(said(&m).0, "held", "{:?}", said(&m));
    assert!(!m.cfg.state.join("kept-bump").exists());
    // Upstream moves on: the next run brings that in, in its place.
    m.upstream("nixpkgs", &sha('d'));
    let mut gh = open_at(&red_head, &[true, true]);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert!(
        said(&m).1.contains("nixpkgs aaaaaaa -> ddddddd"),
        "{:?}",
        said(&m)
    );
    assert_ne!(
        m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]),
        red_head
    );
}
