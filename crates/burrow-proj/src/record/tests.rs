//! The record: every view is it printed, deriving it writes nothing, `proj
//! why` names each wait and what ends it, and the history notes each change
//! once and says nothing of where a job stands.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::*;
use crate::config::{Config, tests::example};
use crate::job::Job;

/// A config whose jobs live in `tmp`, with a systemctl that says the unit is
/// up when `up` is.
fn rig(tmp: &Path, up: bool) -> Config {
    let ctl = tmp.join("systemctl");
    // Up, or gone: `show` says inactive and `is-active` fails.
    let script = if up {
        "#!/bin/sh\nexit 0\n"
    } else {
        "#!/bin/sh\ncase \"$*\" in *show*) echo inactive; exit 0;; esac\nexit 3\n"
    };
    burrow_test::executable(&ctl, script);
    let mut v = example();
    v["jobs"] = tmp.join("jobs").to_str().unwrap().into();
    v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
    fs::create_dir_all(tmp.join("jobs")).unwrap();
    serde_json::from_value(v).unwrap()
}

fn job<'a>(cfg: &'a Config, id: &'a str) -> Job<'a> {
    let job = Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.path("prompt.1"), "go").unwrap();
    job
}

/// A state: its name, whether its unit is up, and the markers that make it.
type State = (&'static str, bool, fn(&Job));

/// Each state the job tests build, as its markers make it.
fn states() -> Vec<State> {
    vec![
        ("queued", true, |_| {}),
        ("running", true, |j| {
            fs::write(j.turn("1", "slot"), "s\n").unwrap()
        }),
        ("running in line", true, |j| {
            fs::write(j.turn("1", "slot"), "s\n").unwrap();
            fs::write(j.turn("1", "wait"), "100\tthe nix store lock\n").unwrap();
        }),
        ("done", false, |j| {
            fs::write(j.turn("1", "outcome"), "done").unwrap();
            fs::write(j.turn("1", "end"), "done").unwrap();
        }),
        ("awaiting", false, |j| {
            fs::write(j.turn("1", "outcome"), "done").unwrap();
            fs::write(j.turn("1", "end"), "await").unwrap();
            fs::write(j.path("await"), "sam/r#5\t100\tabc\n").unwrap();
        }),
        ("asking", false, |j| {
            fs::write(j.turn("1", "outcome"), "done").unwrap();
            fs::write(j.turn("1", "end"), "ask").unwrap();
        }),
        ("for the owner", false, |j| {
            fs::write(j.turn("1", "outcome"), "done").unwrap();
            crate::ask::ensure(j).unwrap();
            fs::write(crate::ask::host_path(j, "question-needs-owner"), "x").unwrap();
        }),
        ("held for usage", false, |j| {
            fs::write(j.turn("1", "outcome"), "failed").unwrap();
            fs::write(
                j.path("await"),
                format!("usage-limit\t1000\t{}\n", now() + 3600),
            )
            .unwrap();
        }),
        ("stopped", false, |j| {
            fs::write(j.turn("1", "stopped"), "").unwrap();
            fs::write(j.turn("1", "outcome"), "stopped").unwrap();
        }),
        ("ended without declaring", false, |j| {
            fs::write(j.turn("1", "outcome"), "done").unwrap();
            fs::write(j.turn("1", "end"), "undeclared").unwrap();
        }),
        ("failed", false, |_| {}),
        ("parked", false, |j| {
            fs::create_dir_all(crate::policy::path(j, "")).unwrap();
            fs::write(
                crate::policy::path(j, "park"),
                r#"{"state":"queued","turn":"1","first":false,"at":1,"wait":"its repository to be allowed"}"#,
            )
            .unwrap();
        }),
    ]
}

/// Every file under `dir`, with its bytes and when it last changed.
fn tree(dir: &Path) -> BTreeMap<String, (Vec<u8>, std::time::SystemTime)> {
    let mut out = BTreeMap::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(tree(&p));
        } else {
            let m = fs::metadata(&p).unwrap();
            out.insert(
                p.display().to_string(),
                (fs::read(&p).unwrap(), m.modified().unwrap()),
            );
        }
    }
    out
}

#[test]
fn every_view_is_the_record_printed() {
    for (name, up, make) in states() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = rig(tmp.path(), up);
        let j = job(&cfg, "j");
        make(&j);
        let record = derive(&j);
        let lifecycle = record.lifecycle().unwrap();
        assert_eq!(j.state(), record.stage.to_string(), "{name}");
        assert_eq!(j.lifecycle().unwrap(), lifecycle, "{name}");
        let held: Vec<String> = record
            .wait
            .iter()
            .filter(|w| w.held())
            .filter_map(Wait::line)
            .collect();
        assert_eq!(j.holds().unwrap(), held, "{name}");
        let facts = j.facts().unwrap();
        assert_eq!(facts.state, record.stage.to_string(), "{name}");
        let row = crate::snapshot::row(&j, crate::host_jobs::View::Owner);
        assert_eq!(row.state, record.stage.to_string(), "{name}");
        assert_eq!(
            row.awaits,
            record
                .awaits
                .iter()
                .map(|a| a.target.clone())
                .collect::<Vec<_>>(),
            "{name}"
        );
    }
}

#[test]
fn each_state_reads_as_main_printed_it() {
    // What `proj state` and `proj lifecycle` said of each, before the record.
    let want: &[(&str, &str, &[&str])] = &[
        ("queued", "queued", &[]),
        ("running", "running", &[]),
        ("running in line", "running", &[]),
        ("done", "done", &[]),
        ("awaiting", "done", &["await sam/r#5"]),
        ("asking", "done", &["ask"]),
        ("for the owner", "done", &["owner"]),
        ("stopped", "stopped", &[]),
        ("ended without declaring", "done", &[]),
        ("failed", "failed", &[]),
        ("parked", "parked", &[]),
    ];
    for (name, up, make) in states() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = rig(tmp.path(), up);
        let j = job(&cfg, "j");
        make(&j);
        let (state, held) = j.lifecycle().unwrap();
        if name == "held for usage" {
            assert_eq!(state, "failed");
            assert!(
                held.iter().any(|h| h.starts_with("usage claude ")),
                "{held:?}"
            );
            continue;
        }
        let (_, s, h) = want.iter().find(|w| w.0 == name).unwrap();
        assert_eq!(
            (state.as_str(), held.as_slice()),
            (*s, &h.iter().map(|x| x.to_string()).collect::<Vec<_>>()[..]),
            "{name}"
        );
    }
    // A running turn's place in line is the snapshot's, and its slot's.
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    fs::write(j.turn("1", "slot"), "s\n").unwrap();
    fs::write(
        j.turn("1", "wait"),
        "100\tthe nix store lock\n200\tthe heavy slot\n",
    )
    .unwrap();
    let row = crate::snapshot::row(&j, crate::host_jobs::View::Owner);
    assert_eq!(
        row.waiting_in_line,
        ["the nix store lock", "the heavy slot"]
    );
    assert_eq!(
        j.facts().unwrap().wait,
        Some(("100".into(), "the nix store lock".into()))
    );
}

#[test]
fn deriving_a_record_changes_nothing_on_disk() {
    for (name, up, make) in states() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = rig(tmp.path(), up);
        let j = job(&cfg, "j");
        make(&j);
        // An unnumbered outcome from before each turn kept its own: read as
        // turn 1's, never moved.
        fs::write(j.path("result"), "old").unwrap();
        let before = tree(tmp.path());
        let _ = derive(&j);
        let _ = j.state();
        let _ = j.facts();
        assert_eq!(tree(tmp.path()), before, "{name}");
    }
}

#[test]
fn why_names_each_wait_and_what_ends_it() {
    let ends: &[(&str, &str)] = &[
        (
            "queued",
            "It waits on slot, which ends with a slot coming free",
        ),
        (
            "running in line",
            "It waits on line the nix store lock, which ends with its command's turn at the nix store lock",
        ),
        (
            "awaiting",
            "It waits on await sam/r#5, which ends with a change to sam/r#5",
        ),
        (
            "asking",
            "It waits on ask, which ends with a reply to its question",
        ),
        (
            "for the owner",
            "It waits on owner, which ends with the owner's reply",
        ),
        ("held for usage", "It waits on usage claude "),
        (
            "parked",
            "It waits on policy, which ends with the settings letting it run (it waits for its repository to be allowed)",
        ),
        ("done", "It waits on nothing."),
        ("stopped", "Next: nothing: proj stop ended it."),
        (
            "ended without declaring",
            "ended without saying what comes next",
        ),
    ];
    for (name, up, make) in states() {
        let Some((_, said)) = ends.iter().find(|e| e.0 == name) else {
            continue;
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = rig(tmp.path(), up);
        let j = job(&cfg, "j");
        make(&j);
        let why = derive(&j).why("j");
        assert!(
            why.starts_with(&format!("j is {}, since ", j.state())),
            "{name}: {why}"
        );
        assert!(why.contains(said), "{name}: {why}");
        assert!(why.contains("\nNext: "), "{name}: {why}");
        let json = derive(&j).json("j");
        assert_eq!(json["stage"], j.state(), "{name}");
    }
}

/// Each path that holds a job records the wait that ends it, typed: the
/// slot its turn queued for, the line its command waits in, what it
/// awaits, its question, the limit it waits out, its park. One with
/// nothing to wait on holds none.
#[test]
fn each_state_records_the_wait_that_ends_it() {
    use crate::wait::{Kind, Rule};
    /// A state's name, and whether its waits are the ones it should hold.
    type Want = (&'static str, fn(&[Wait]) -> bool);
    let want: &[Want] = &[
        ("queued", |w| w == [Wait::Slot(Kind::Turn)]),
        ("running", <[Wait]>::is_empty),
        ("running in line", |w| {
            w == [Wait::Slot(Kind::Heavy("the nix store lock".into()))]
        }),
        ("done", <[Wait]>::is_empty),
        ("awaiting", |w| {
            w == [Wait::Changed("sam/r#5".into(), "abc".into())]
        }),
        ("asking", |w| matches!(w, [Wait::Answer(q)] if !q.owner)),
        (
            "for the owner",
            |w| matches!(w, [Wait::Answer(q)] if q.owner),
        ),
        (
            "held for usage",
            |w| matches!(w, [Wait::Usage(e, _)] if e == "claude"),
        ),
        ("parked", |w| w == [Wait::Policy(Rule::Allowed)]),
        ("stopped", <[Wait]>::is_empty),
    ];
    for (name, up, make) in states() {
        let Some((_, ok)) = want.iter().find(|e| e.0 == name) else {
            continue;
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = rig(tmp.path(), up);
        let j = job(&cfg, "j");
        make(&j);
        let wait = derive(&j).wait;
        assert!(ok(&wait), "{name}: {wait:?}");
    }

    // An --unstick turn queues for its own slot; a transfer's checkpoint
    // holds its turn for the transfer's.
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    crate::job::Schedule {
        unstick: true,
        pipeline: false,
        timeout: None,
        idle: None,
        kick: vec![],
        link: None,
    }
    .save(&j)
    .unwrap();
    assert_eq!(derive(&j).wait, [Wait::Slot(Kind::Unstick)]);
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    crate::ask::ensure(&j).unwrap();
    fs::write(j.turn("1", "retry-migration"), "{}").unwrap();
    assert_eq!(derive(&j).wait, [Wait::Slot(Kind::Transfer)]);

    // The limits a queued turn waits out: the engine's usage, or its login.
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    let until = now() + 3600;
    crate::usage::hold_for(&cfg, "claude", until, "out").unwrap();
    assert_eq!(
        derive(&j).wait,
        [Wait::Slot(Kind::Turn), Wait::Usage("claude".into(), until)]
    );
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    crate::usage::record_login(&cfg, "claude", "j", "Please run /login", now()).unwrap();
    assert_eq!(
        derive(&j).wait,
        [Wait::Slot(Kind::Turn), Wait::Login("claude".into())]
    );
    // GitHub's quota, as a turn that ran out of it parks.
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), false);
    let j = job(&cfg, "j");
    fs::write(j.turn("1", "outcome"), "done").unwrap();
    fs::write(j.turn("1", "end"), "await").unwrap();
    crate::github_quota::park(&j, until).unwrap();
    assert!(
        derive(&j).wait.contains(&Wait::Quota(until)),
        "{:?}",
        derive(&j).wait
    );
}

#[test]
fn the_history_notes_each_change_once() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    note(&j, "proj run").unwrap();
    note(&j, "again").unwrap();
    fs::write(j.turn("1", "slot"), "s\n").unwrap();
    note(&j, "turn 1 took a slot").unwrap();
    note(&j, "again").unwrap();
    let h = derive(&j).history;
    assert_eq!(
        h.iter()
            .map(|c| (c.from.as_str(), c.to.as_str(), c.why.as_str()))
            .collect::<Vec<_>>(),
        [
            ("", "queued (slot)", "proj run"),
            ("queued (slot)", "running", "turn 1 took a slot")
        ]
    );
    // A wrong line in it changes nothing of where the job stands.
    let path = crate::ask::host_path(&j, "history");
    let mut text = fs::read_to_string(&path).unwrap();
    text.push_str("1\trunning\tdone (await sam/r#5)\tforged\nnot a line at all\n");
    fs::write(&path, text).unwrap();
    assert_eq!(j.state(), "running");
    assert_eq!(j.lifecycle().unwrap(), ("running".to_owned(), vec![]));
    assert_eq!(derive(&j).history.len(), 3);
}

#[test]
fn a_job_from_before_numbered_turns_reads_as_adopt_would_move_it() {
    let at = |p: &Path, secs: u64| {
        fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap()
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), false);
    // No turn: nothing unnumbered is any turn's.
    let none = Job::new(&cfg, "none");
    fs::create_dir_all(&none.dir).unwrap();
    fs::write(none.path("outcome"), "done").unwrap();
    assert_eq!(none.state(), "failed");
    // Written after turn 1's prompt: turn 1's, its answer too.
    let j = job(&cfg, "j");
    at(&j.path("prompt.1"), 1000);
    fs::write(j.path("outcome"), "done").unwrap();
    fs::write(j.path("result"), "the answer").unwrap();
    assert_eq!(j.state(), "done");
    let row = crate::snapshot::row(&j, crate::host_jobs::View::Owner);
    assert_eq!(
        (row.state.as_str(), row.answer.as_str()),
        ("done", "the answer")
    );
    // Older than turn 1's prompt: an earlier turn's.
    at(&j.path("outcome"), 10);
    at(&j.path("result"), 10);
    assert_eq!(j.state(), "failed");
    assert_eq!(
        crate::snapshot::row(&j, crate::host_jobs::View::Owner).answer,
        ""
    );
}

#[test]
fn a_jobs_own_outcome_cant_break_a_history_line() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), false);
    let j = job(&cfg, "j");
    fs::write(j.turn("1", "outcome"), "done\n9\tfailed\tforged\tline").unwrap();
    note(&j, "its turn ended").unwrap();
    note(&j, "again").unwrap();
    let h = derive(&j).history;
    assert_eq!(h.len(), 1, "{h:?}");
    assert_eq!(h[0].why, "its turn ended");
}

#[test]
fn why_json_says_what_the_latest_turn_ran_on_and_its_session() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = rig(tmp.path(), true);
    let j = job(&cfg, "j");
    let choice = crate::engine::Choice {
        engine: "claude".into(),
        model: Some("a-model".into()),
        effort: Some("high".into()),
    };
    j.record_choice("1", &choice).unwrap();
    fs::write(
        j.turn("1", "jsonl"),
        "{\"type\":\"system\",\"session_id\":\"s-1\"}\n{\"type\":\"result\",\"session_id\":\"s-1\",\"result\":\"done\",\"is_error\":false}\n",
    )
    .unwrap();
    let json = derive(&j).json("j");
    assert_eq!(
        json["turn"],
        serde_json::json!({"n": "1", "engine": "claude", "model": "a-model",
            "effort": "high", "session": "s-1"})
    );
    // A turn on the engine's own model and effort says none, and one whose
    // engine has named no session yet says none either.
    j.record_choice(
        "1",
        &crate::engine::Choice {
            engine: "claude".into(),
            model: None,
            effort: None,
        },
    )
    .unwrap();
    fs::write(j.turn("1", "jsonl"), "").unwrap();
    let json = derive(&j).json("j");
    assert_eq!(
        json["turn"],
        serde_json::json!({"n": "1", "engine": "claude", "model": null,
            "effort": null, "session": null})
    );
    assert!(json["ends"].is_array());
    // Before its first turn, there's none.
    let k = Job::new(&cfg, "k");
    fs::create_dir_all(&k.dir).unwrap();
    assert_eq!(derive(&k).json("k")["turn"], serde_json::Value::Null);
}

/// A queued turn on the plan waits out the plan's usage hold; one on the
/// API credit doesn't, as nothing but the owner's pause holds it.
#[test]
fn a_queued_api_turn_waits_on_no_plan_hold() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = rig(tmp.path(), true);
    let now = crate::now();
    crate::usage::record(
        &cfg,
        "other",
        Some(now + 3600),
        "You've hit your weekly limit",
        now,
    )
    .unwrap();
    let plan = job(&cfg, "plan");
    let api = job(&cfg, "api");
    let choice = crate::engine::Choice {
        engine: "claude-api".into(),
        ..crate::engine::Choice::default()
    };
    crate::turn::identity::Identity::capture_choice(&api, "1", &choice).unwrap();
    let usage_wait = |job: &Job| {
        let r = derive(job);
        assert_eq!(r.stage.to_string(), "queued");
        r.wait.iter().any(|w| matches!(w, Wait::Usage { .. }))
    };
    assert!(usage_wait(&plan));
    assert!(!usage_wait(&api));
}

#[test]
fn budget_capped_turn_is_not_left_open_or_watched() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = rig(tmp.path(), false);
    let j = job(&cfg, "capped");
    fs::write(
        j.turn("1", "outcome"),
        "budget cap exceeded: lifetime job cost $25.1000 (measured) >= ceiling $25.00\n",
    )
    .unwrap();
    let r = derive(&j);
    assert_eq!(r.overdue_at, None);
    assert_eq!(r.next, "nothing: budget cap stopped it");
    assert!(!left_open(&j).unwrap());
}

fn write_budget_cap(j: &Job) {
    let snap = crate::budget::JobSnapshot::default();
    let cap = crate::budget::state::build_cap(
        j,
        "1",
        &snap,
        crate::budget::BudgetBreach {
            dimensions: vec![crate::budget::BudgetDimension::JobCost],
            summary: "lifetime job cost $25.1000 (measured) >= ceiling $25.00".into(),
        },
    );
    crate::budget::state::save_cap(j, &cap).unwrap();
}

#[test]
fn budget_cap_record_and_corrupt_cap_suppress_watching_and_open_classification() {
    for mode in [
        "persisted-absent",
        "persisted-noncap-error",
        "persisted-done-undeclared",
        "corrupt-absent",
        "corrupt-undeclared",
        "outcome-only-undeclared",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = rig(tmp.path(), false);
        cfg.host_state = Some(tmp.path().join("host-state"));
        let j = job(&cfg, "capped");
        match mode {
            "persisted-absent" => {
                write_budget_cap(&j);
            }
            "persisted-noncap-error" => {
                write_budget_cap(&j);
                fs::write(j.turn("1", "outcome"), "error\n").unwrap();
            }
            "persisted-done-undeclared" => {
                write_budget_cap(&j);
                fs::write(j.turn("1", "outcome"), "done\n").unwrap();
                fs::write(j.turn("1", "end"), "undeclared\n").unwrap();
            }
            "corrupt-absent" => {
                crate::ask::ensure(&j).unwrap();
                fs::write(crate::ask::host_path(&j, "budget-cap"), "{corrupt").unwrap();
            }
            "corrupt-undeclared" => {
                crate::ask::ensure(&j).unwrap();
                fs::write(crate::ask::host_path(&j, "budget-cap"), "{corrupt").unwrap();
                fs::write(j.turn("1", "outcome"), "done\n").unwrap();
                fs::write(j.turn("1", "end"), "undeclared\n").unwrap();
            }
            "outcome-only-undeclared" => {
                fs::write(
                    j.turn("1", "outcome"),
                    "budget cap exceeded: lifetime job cost $25.1000 (measured) >= ceiling $25.00\n",
                )
                .unwrap();
                fs::write(j.turn("1", "end"), "undeclared\n").unwrap();
            }
            _ => unreachable!(),
        }
        // An unreadable cap fails strict readers closed with its error.
        let corrupt = mode.starts_with("corrupt-");
        if corrupt {
            assert!(left_open(&j).is_err(), "{mode}: left_open must fail");
        } else {
            assert!(!left_open(&j).unwrap(), "{mode}: left_open must be false");
        }
        let r = derive(&j);
        assert_eq!(r.overdue_at, None, "{mode}: overdue_at must be None");
        assert_eq!(
            r.next, "nothing: budget cap stopped it",
            "{mode}: unexpected next"
        );
        if corrupt {
            assert!(r.at_work().is_err(), "{mode}: at_work must fail");
        } else {
            assert_eq!(r.at_work(), Ok(false), "{mode}: at_work must be false");
        }
        assert_eq!(
            crate::waits::project(&cfg, &j, None),
            None,
            "{mode}: waits::project must be None"
        );
    }
}

fn seed_capped_quota_mode(cfg: &Config, j: &Job, mode: &str, reset_at: i64) {
    match mode {
        "refusals-cmd-finish" => {
            write_budget_cap(j);
            let ds = crate::budget::DeliveryState {
                planning_bug_delivered: true,
                cap_comment_delivered: true,
                standalone_cap_delivered: true,
                ..Default::default()
            };
            crate::budget::save_delivery(j, &ds).unwrap();
            fs::write(
                j.turn("1", "outcome"),
                "budget cap exceeded: lifetime job cost $25.1000 (measured) >= ceiling $25.00\n",
            )
            .unwrap();
            let dir = j.turn_file("1", TurnFile::GithubRefusals);
            fs::create_dir_all(&dir).unwrap();
            let mut m = burrow_github::quota::Meter::new("workers", "sam", now() as u64);
            m.retry_at = Some(reset_at as u64);
            fs::write(dir.join("refusal.json"), serde_json::to_vec(&m).unwrap()).unwrap();
            crate::cmd::finish(cfg, "capped-gh").unwrap();
            assert!(
                read(&j.turn("1", "outcome"))
                    .unwrap_or_default()
                    .starts_with("budget cap exceeded"),
                "{mode}: cmd::_ended overwrote capped outcome"
            );
            assert!(!j.path("await").exists(), "{mode}: await written");
            assert!(
                !j.turn("1", "github-limit").exists(),
                "{mode}: limit written"
            );
        }
        "limit-and-pending" => {
            fs::write(
                j.turn("1", "outcome"),
                "budget cap exceeded: lifetime job cost $25.1000 (measured) >= ceiling $25.00\n",
            )
            .unwrap();
            fs::write(
                j.turn("1", "github-limit"),
                format!("{}\t{reset_at}", now() - 10),
            )
            .unwrap();
            fs::write(
                j.file(JobFile::GithubPending),
                serde_json::json!({
                    "targets": ["sam/r#1"],
                    "retry_at": reset_at as u64,
                    "turn": "1",
                    "baselines": ""
                })
                .to_string(),
            )
            .unwrap();
            assert!(!crate::github_quota::finish(j, "1").unwrap());
        }
        "corrupt-cap-with-limit" => {
            crate::ask::ensure(j).unwrap();
            fs::write(crate::ask::host_path(j, "budget-cap"), "{corrupt").unwrap();
            fs::write(
                j.turn("1", "github-limit"),
                format!("{}\t{reset_at}", now() - 10),
            )
            .unwrap();
        }
        _ => unreachable!(),
    }
}

#[test]
fn budget_capped_job_with_github_quota_state_never_becomes_quota_wait() {
    for mode in [
        "refusals-cmd-finish",
        "limit-and-pending",
        "corrupt-cap-with-limit",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = rig(tmp.path(), false);
        cfg.host_state = Some(tmp.path().join("host-state"));
        cfg.scratch = tmp.path().join("scratch");
        cfg.inbox = None;
        cfg.notify = None;
        cfg.kick.clear();
        cfg.tools.gh = tmp.path().join("gh-false");
        burrow_test::executable(&cfg.tools.gh, "#!/bin/sh\nexit 1\n");
        let j = job(&cfg, "capped-gh");
        seed_capped_quota_mode(&cfg, &j, mode, now() + 3600);
        assert_eq!(crate::github_quota::reset(&j, "1"), None, "{mode}");
        let r = derive(&j);
        assert!(
            !r.wait.iter().any(|w| matches!(w, Wait::Quota(_))),
            "{mode}: Wait::Quota emitted: {:?}",
            r.wait
        );
        assert_eq!(r.facts.as_ref().and_then(|f| f.quota_reset), None, "{mode}");
        if mode.starts_with("corrupt-") {
            // An unreadable cap fails strict readers closed with its error.
            assert!(r.at_work().is_err(), "{mode}");
        } else {
            assert_eq!(r.at_work(), Ok(false), "{mode}");
        }
        assert_eq!(r.next, "nothing: budget cap stopped it", "{mode}");
        assert_eq!(crate::waits::project(&cfg, &j, None), None, "{mode}");
        assert!(!crate::waits::may_wait(&j), "{mode}");

        crate::live::track(&cfg, "capped-gh");
        crate::live::settle(&cfg, "capped-gh", &std::collections::HashSet::new());
        // An unreadable cap is a hold that can't be read: it stays indexed
        // so a later pass looks again.
        assert_eq!(
            cfg.jobs.join(".live/capped-gh").exists(),
            mode.starts_with("corrupt-"),
            "{mode}: .live membership"
        );
    }
}

fn seed_capped_hold(j: &Job, hold: &str) {
    match hold {
        "question" => {
            crate::ask::ensure(j).unwrap();
            let q = crate::ask::Question {
                id: Some("q1".into()),
                due: now() - 60,
                recommendation: crate::ask::Recommendation {
                    default: "ship".into(),
                    one_way: false,
                    about: None,
                },
                pauses: Default::default(),
            };
            fs::write(
                crate::ask::host_path(j, "question"),
                serde_json::to_string(&q).unwrap(),
            )
            .unwrap();
            fs::write(crate::ask::host_path(j, "question-id"), "q1\n").unwrap();
        }
        "question-needs-owner" => {
            crate::ask::ensure(j).unwrap();
            fs::write(crate::ask::host_path(j, "question-needs-owner"), "x").unwrap();
            fs::write(crate::ask::host_path(j, "question-id"), "q2\n").unwrap();
        }
        "end-ask" => {
            fs::write(j.turn("1", "end"), "ask\n").unwrap();
        }
        "await-and-news" => {
            fs::write(j.turn("1", "end"), "await\n").unwrap();
            fs::write(
                j.path("await"),
                format!("sam/web#1\t{}\t{{}}\n", now() - 3600),
            )
            .unwrap();
            fs::write(j.path("await-news"), format!("1\n{}\n", now() - 60)).unwrap();
        }
        "pending-transfer" => {
            fs::remove_file(j.turn("1", "outcome")).unwrap();
            fs::write(
                j.turn_marker("1", TurnMarker::RetryMigration),
                serde_json::json!({
                    "waited": crate::now_nanos() - 10_000_000_000,
                    "said": null,
                    "deadline": null,
                    "name": "2-1-cap1",
                    "first": false
                })
                .to_string(),
            )
            .unwrap();
        }
        _ => unreachable!(),
    }
}

fn capped_hold_rig(root: &Path) -> Config {
    let mut cfg = rig(root, false);
    let ctl = root.join("systemctl-list");
    burrow_test::executable(
        &ctl,
        "#!/bin/sh\ncase \"$*\" in *show*) echo inactive; exit 0;; *list-units*) exit 0;; esac\nexit 3\n",
    );
    cfg.tools.systemctl = ctl;
    cfg.host_state = Some(root.join("host-state"));
    cfg.scratch = root.join("scratch");
    cfg.tools.gh = root.join("gh-false");
    burrow_test::executable(&cfg.tools.gh, "#!/bin/sh\nexit 1\n");
    cfg.notify = None;
    cfg.kick.clear();
    cfg.inbox = Some(
        serde_json::from_value(serde_json::json!({
            "state": root.join("inbox"),
            "labels": {"claude": "claude"},
            "unstickLabel": "stuck",
            "authors": [burrow_github::fake::author("sam")],
            "vm": false,
            "host": "box",
            "wake": root.join("inbox-wake.json"),
            "drainWake": root.join("drain-wake.json")
        }))
        .unwrap(),
    );
    crate::config::tests::set(&mut cfg, root, &[]);
    fs::create_dir_all(root.join("inbox")).unwrap();
    cfg
}

#[test]
fn budget_capped_job_with_resumption_holds_reports_no_holds_and_not_at_work() {
    for hold in [
        "question",
        "question-needs-owner",
        "end-ask",
        "await-and-news",
        "pending-transfer",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = capped_hold_rig(tmp.path());
        let id = "cap-20200101-000000-cap1";
        let j = job(&cfg, id);
        crate::policy::bind(
            &j,
            crate::policy::Identity::Repository("sam/web".into()),
            crate::policy::Kind::Automated,
        )
        .unwrap();
        write_budget_cap(&j);
        fs::write(
            j.turn("1", "outcome"),
            "budget cap exceeded: lifetime job cost $25.1000 (measured) >= ceiling $25.00\n",
        )
        .unwrap();
        // Also deliver report so prune doesn't keep it for pending reports.
        let ds = crate::budget::DeliveryState {
            planning_bug_delivered: true,
            cap_comment_delivered: true,
            planning_bug_url: Some("https://github.com/sam/web/issues/99".into()),
            ..Default::default()
        };
        crate::budget::save_delivery(&j, &ds).unwrap();
        seed_capped_hold(&j, hold);

        assert!(
            holds(&j).unwrap().is_empty(),
            "{hold}: record::holds must be empty, got {:?}",
            holds(&j)
        );
        assert!(
            j.holds().unwrap().is_empty(),
            "{hold}: Job::holds must be empty"
        );
        let r = derive(&j);
        assert_eq!(r.at_work(), Ok(false), "{hold}: at_work must be false");
        assert_eq!(r.next, "nothing: budget cap stopped it", "{hold}");
        assert_eq!(
            crate::waits::project(&cfg, &j, None),
            None,
            "{hold}: waits::project must be None"
        );

        // live::settle removes it from .live/
        crate::live::track(&cfg, id);
        crate::live::settle(&cfg, id, &std::collections::HashSet::new());
        assert!(
            !cfg.jobs.join(".live").join(id).exists(),
            "{hold}: remained in .live"
        );

        let old = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(u64::try_from(now() - 40 * 86_400).unwrap());
        let age = |p: &Path| {
            if let Ok(f) = fs::File::options().write(true).open(p) {
                let _ = f.set_modified(old);
            }
        };
        fs::write(j.turn("1", "ended"), "").unwrap();
        age(&j.turn("1", "ended"));
        age(&j.turn("1", "outcome"));

        // policy::reconcile does not park when repo is paused
        crate::config::tests::set(&mut cfg, tmp.path(), &["pause sam/web"]);
        crate::policy::reconcile(&cfg).unwrap();
        assert!(
            !crate::policy::parked(&Job::new(&cfg, id)),
            "{hold}: policy::reconcile parked ended capped job"
        );
        crate::config::tests::set(&mut cfg, tmp.path(), &["allow sam/web"]);

        // prune is not blocked by at_work
        let prune_report = crate::prune::pass(&cfg, false).unwrap();
        assert_eq!(
            prune_report.pruned, 1,
            "{hold}: expected job to be prunable, report={prune_report:?}"
        );
    }
}
