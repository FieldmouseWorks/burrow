// What proj tells the stall watchdog a job waits on, from what rewatch would
// find of its latest turn: a turn in line or running is watched to its
// deadline (one waiting in line inside its run as one in line for a slot
// is), one that ended without saying what comes next is due at once, one that
// failed once proj-inbox has had time to resume it, an await to its deadline past proj-watch's, and a question for a
// person, a finished job, a stopped turn and an --owned job's end aren't
// watched at all. And what a running turn waits in line for: only a waiter
// that still holds its file, so one that died mid-wait never stops the
// turn's clock.

use std::fs::{self, File};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use burrow_watchdog::watch::Item;
use serde_json::json;

use super::{Facts, job_wait, waiting};
use crate::config::Config;
use crate::config::tests::example;

/// The facts, one "KEY VALUE..." each (an await's or a wait's split again
/// at its first space: what it waits for keeps its own).
fn facts(lines: &[&str]) -> Facts {
    let mut f = Facts::default();
    for l in lines {
        let (k, v) = l.split_once(' ').unwrap();
        let pair = || {
            let (a, b) = v.split_once(' ').unwrap();
            (a.to_owned(), b.to_owned())
        };
        match k {
            "id" => f.id = v.into(),
            "turn" => f.turn = v.into(),
            "state" => f.state = v.into(),
            "owned" => f.owned = true,
            "unstick" => f.unstick = true,
            "stopped" => f.stopped = true,
            "capped" => f.capped = true,
            "end" => f.end = Some(v.into()),
            "link" => f.link = Some(v.into()),
            "queued" => f.queued = v.parse().unwrap(),
            "slot" => f.slot = v.parse().unwrap(),
            "ended" => f.ended = v.parse().unwrap(),
            "deadline" => f.deadline = v.parse().unwrap(),
            "wait" => f.wait = Some(pair()),
            "await" => f.awaits.push(pair()),
            _ => panic!("no such fact: {k}"),
        }
    }
    f
}

const BASE: [&str; 6] = [
    "id web-1",
    "turn 2",
    "queued 1000",
    "slot 2000",
    "ended 3000",
    "deadline 5600",
];

/// The wait for BASE and more, which must hold of `want`.
fn case(more: &[&str], want: impl Fn(&Item) -> bool) {
    let cfg: Config = serde_json::from_value(example()).unwrap();
    let all: Vec<&str> = BASE.iter().chain(more).copied().collect();
    let got = job_wait(&cfg, &facts(&all)).unwrap_or_else(|| panic!("nothing from {more:?}"));
    assert!(want(&got), "{got:?} from {more:?}");
    // Always the watchdog's whole form.
    let keys: Vec<String> = json!(got).as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "claude", "due", "kick", "line", "link", "phase", "refresh", "since", "unstick", "what"
        ]
    );
}

/// Nothing to watch for these facts alone.
fn none(lines: &[&str]) {
    let cfg: Config = serde_json::from_value(example()).unwrap();
    assert_eq!(job_wait(&cfg, &facts(lines)), None, "{lines:?}");
}

fn none_more(more: &[&str]) {
    none(&BASE.iter().chain(more).copied().collect::<Vec<_>>());
}

/// Out of usage, no turn takes a slot till it resets (usage.rs): a turn in
/// line is due a stall's time after that, not after it came, and says why.
/// From 2026-11-01 to 11-04 every turn was refused, and each went to the
/// stuck issue as an error of its own.
#[test]
fn out_of_usage_a_turn_in_line_is_due_from_the_reset() {
    let cfg: Config = serde_json::from_value(example()).unwrap();
    let mut f = facts(
        &BASE
            .iter()
            .chain(&["state queued"])
            .copied()
            .collect::<Vec<_>>(),
    );
    f.spent = Some(crate::usage::Spent {
        engine: crate::usage::DEFAULT_ENGINE.into(),
        owner: false,
        login: false,
        until: 50_000,
        said: "You've hit your monthly spend limit".into(),
        job: "web-1".into(),
        at: 900,
        back: None,
        admission: None,
        told: 900,
        last: Some(900),
    });
    let w = job_wait(&cfg, &f).unwrap();
    assert_eq!((w.since, w.due), (1000.0, 57_200.0));
    assert!(w.line);
    assert!(
        w.phase
            .starts_with("turn 2 is waiting in line: Claude is out of usage until ")
            && w.phase
                .ends_with("(\"You've hit your monthly spend limit\")"),
        "{}",
        w.phase
    );
    // One that came after the reset's own stall is held to its own.
    f.queued = 60_000;
    assert_eq!(job_wait(&cfg, &f).unwrap().due, 67_200.0);
    // Back sooner than its reset: a stall from then, and said so.
    f.queued = 1000;
    f.spent.as_mut().unwrap().back = Some(20_000);
    let w = job_wait(&cfg, &f).unwrap();
    assert_eq!(w.due, 27_200.0);
    assert!(
        w.phase
            .starts_with("turn 2 is waiting in line for a slot, which usage was out for till "),
        "{}",
        w.phase
    );
    // Back after it: from the reset.
    f.spent.as_mut().unwrap().back = Some(70_000);
    assert_eq!(job_wait(&cfg, &f).unwrap().due, 57_200.0);
}

#[test]
#[expect(clippy::too_many_lines, reason = "legacy test")]
fn waits() {
    // In line: watched for stallAfterMinutes from when it was started.
    case(&["state queued"], |w| {
        w.since == 1000.0
            && w.due == 8200.0
            && w.kick.is_none()
            && w.line
            && w.what == "proj job web-1"
            && w.phase == "turn 2 is waiting in line for a slot"
    });
    // An --owned job's turns wait in line like anyone's.
    case(&["state queued", "owned 1"], |w| {
        w.due == 8200.0 && !w.unstick
    });
    // An --unstick job's say so, in line for its own slot or at work: the
    // watchdog tells the owner of its stall, as the stuck issue would only
    // hand it to itself.
    case(&["state queued", "unstick 1"], |w| {
        w.due == 8200.0
            && w.line
            && w.unstick
            && w.phase
                == "turn 2 is waiting for the --unstick slot, which another --unstick turn holds"
    });
    case(&["state running", "unstick 1"], |w| {
        w.due == 6200.0 && w.unstick
    });
    // Running: to its deadline, and GRACE for proj to have stopped it.
    case(&["state running"], |w| {
        w.since == 2000.0 && w.due == 6200.0 && !w.line && w.phase == "turn 2 is running"
    });
    // No timeout: nothing to hold it to.
    none(&["id web-1", "turn 2", "slot 2000", "state running"]);
    // Waiting in line inside its run (its deadline moving on meanwhile):
    // watched as a turn in line is, from when it started waiting, and says
    // for what.
    case(
        &["state running", "wait 2500 the heavy-run lock (gate)"],
        |w| {
            w.since == 2500.0
                && w.due == 9700.0
                && !w.line
                && w.phase == "turn 2 is running, and waiting in line: the heavy-run lock (gate)"
        },
    );
    let cfg: Config = serde_json::from_value(example()).unwrap();
    let w = job_wait(
        &cfg,
        &facts(&[
            "id web-1",
            "turn 2",
            "slot 2000",
            "state running",
            "wait 2500 a lock",
        ]),
    )
    .unwrap();
    assert!(w.since == 2500.0 && w.due == 9700.0, "{w:?}");
    // One whose time can't be read is nothing to watch.
    none_more(&["state running", "wait soon a lock"]);
    // Ended, a wait it left is nothing to watch.
    none_more(&["state done", "end done", "wait 2500 a lock"]);

    // Ended without saying what comes next, even when asked again: due at once.
    case(&["state done", "end undeclared"], |w| {
        w.since == 3000.0
            && w.due == 3000.0
            && w.kick.is_none()
            && w.phase.contains("without saying what comes next")
    });
    // Ended in a failure, or an error: due at once too, and says which.
    case(&["state timed out after 4h"], |w| {
        w.since == 3000.0 && w.due == 3120.0 && w.phase.contains("ended (timed out after 4h)")
    });
    case(&["state error", "end done"], |w| {
        w.due == 3120.0 && w.phase.contains("ended (error)")
    });
    case(&["state failed"], |w| w.due == 3120.0);
    // A question for a person, a finished job, and a turn that didn't have
    // to say (a sandbox's, or one from before turns said) aren't watched.
    none_more(&["state done", "end ask"]);
    none_more(&["state done", "end done"]);
    none_more(&["state done"]);
    // Nor is a turn proj stop ended, or how an --owned job's ended: its
    // starter acts on that.
    none_more(&["state failed", "stopped 1"]);
    none_more(&["state done", "end undeclared", "stopped 1"]);
    none_more(&["state timed out after 1h", "owned 1"]);
    none_more(&["state done", "end undeclared", "owned 1"]);

    // Awaiting GitHub: the longest wait sets the deadline, past
    // proj-watch's own (awaitHours), and its repo's proj-watch is kicked
    // first.
    case(
        &[
            "state done",
            "end await",
            "await a/b#1 5000",
            "await c/d#2 4000",
        ],
        |w| {
            w.since == 4000.0
                && w.due == (4000 + 86400 + 600) as f64
                && w.kick.as_deref() == Some("proj-watch/c/d")
                && w.phase.contains("a/b#1, c/d#2")
        },
    );
    // A line whose time can't be read is passed over, not the deadline.
    case(
        &[
            "state done",
            "end await",
            "await a/b#1 5000",
            "await c/d#2 soon",
        ],
        |w| w.since == 5000.0 && w.kick.as_deref() == Some("proj-watch/a/b"),
    );
    // Its awaits gone (proj-watch resumed it, or a stop took them): nothing.
    none_more(&["state done", "end await"]);

    // What the job is about, when it says.
    case(
        &[
            "state done",
            "end undeclared",
            "link https://github.com/a/b/issues/7",
        ],
        |w| w.link.as_deref() == Some("https://github.com/a/b/issues/7"),
    );
    case(&["state queued"], |w| w.link.is_none());
}

/// A file a waiter holds locked, written at `at`, until it's dropped: the
/// waiter dying.
fn hold(path: &std::path::Path, text: &str, at: u64) -> Held {
    fs::write(path, text).unwrap();
    let f = File::options().read(true).write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(at))
        .unwrap();
    f.lock().unwrap();
    Held(f)
}

/// A waiter's locked file, which unlocks as it's dropped rather than only
/// closing. A waiter is a process of its own, and its lock goes when it
/// dies; here it's a file in a test process whose other tests spawn
/// children (git, in pick's), and a child forked while the file is open
/// shares its lock until it execs, so closing the file alone can leave it
/// held a moment longer.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.unlock().unwrap();
    }
}

// What a running turn waits in line for, from its wait dir: the oldest file
// a live waiter holds locked.
#[test]
fn waiting_in_line() {
    let w = tempfile::tempdir().unwrap();
    let saw = |want: Option<(i64, &str)>| {
        assert_eq!(waiting(w.path()), want.map(|(t, s)| (t, s.to_owned())));
    };
    saw(None);
    // Held: when it was written, and its first line, control characters
    // dropped.
    let a = hold(
        &w.path().join("a"),
        "the heavy-run lock\x07 (held by the gate)\nmore\n",
        1000,
    );
    saw(Some((1000, "the heavy-run lock (held by the gate)")));
    // Two held: the oldest.
    let b = hold(&w.path().join("b"), "the gate lock\n", 2000);
    saw(Some((1000, "the heavy-run lock (held by the gate)")));
    // The oldest's waiter dies mid-wait, its file left behind: no longer a
    // wait, and gone.
    drop(a);
    saw(Some((2000, "the gate lock")));
    assert!(
        !w.path().join("a").exists(),
        "a dead waiter's file was kept"
    );
    // Just made, not locked yet: neither a wait nor removed.
    fs::write(w.path().join("c"), "").unwrap();
    saw(Some((2000, "the gate lock")));
    assert!(
        w.path().join("c").exists(),
        "a waiter's new file was removed before it could lock it"
    );
    // A line too long is cut to 200 characters; an empty one is a wait all
    // the same.
    drop(b);
    let d = hold(&w.path().join("d"), &format!("{}\n", "0".repeat(300)), 3000);
    saw(Some((3000, &"0".repeat(200))));
    drop(d);
    let e = hold(&w.path().join("e"), "", 4000);
    saw(Some((4000, "something")));
    drop(e);
    // The new file, now old and still not held, goes too.
    File::options()
        .write(true)
        .open(w.path().join("c"))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    saw(None);
    assert_eq!(fs::read_dir(w.path()).unwrap().count(), 0);
}

#[test]
fn a_queued_turn_held_by_github_quota_is_not_stalled_before_the_reset() {
    let cfg: Config = serde_json::from_value(example()).unwrap();
    let stall = cfg.stall_queued();
    let f = Facts {
        id: "q".into(),
        turn: "1".into(),
        state: "queued".into(),
        queued: 1000,
        ..Facts::default()
    };
    // Unrelated installations keep the ordinary deadline.
    assert_eq!(job_wait(&cfg, &f).unwrap().due, (1000 + stall) as f64);
    let held = Facts {
        quota_reset: Some((1000, 1000 + 2 * stall)),
        ..f.clone()
    };
    let wait = job_wait(&cfg, &held).unwrap();
    assert_eq!(wait.due, (1000 + 3 * stall) as f64);
    assert!(wait.phase.contains("GitHub"));
    // Unstick turns (the emergency queue) are held by it as well.
    let unstick = Facts {
        unstick: true,
        ..held
    };
    assert_eq!(
        job_wait(&cfg, &unstick).unwrap().due,
        (1000 + 3 * stall) as f64
    );
}

#[test]
fn a_policy_hold_is_not_a_queue_stall() {
    let cfg: Config = serde_json::from_value(example()).unwrap();
    let f = Facts {
        id: "j".into(),
        turn: "1".into(),
        state: "queued".into(),
        queued: 1000,
        ..Facts::default()
    };
    assert!(job_wait(&cfg, &f).is_some(), "an eligible wait is watched");
    assert!(
        job_wait(
            &cfg,
            &Facts {
                state: "parked".into(),
                ..f
            }
        )
        .is_none()
    );
}

#[test]
fn a_budget_capped_job_is_not_watched() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = example();
    v["jobs"] = dir.path().join("jobs").to_str().unwrap().into();
    v["hostState"] = dir.path().join("host-state").to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let job = crate::job::Job::new(&cfg, "cap-1");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(job.turn("1", "started"), "1000\n").unwrap();
    fs::write(
        job.turn("1", "outcome"),
        "budget cap exceeded: session context 212405 tokens >= ceiling 200000 tokens\n",
    )
    .unwrap();

    let f = job.facts().unwrap();
    assert_eq!(job_wait(&cfg, &f), None);
    let rec = crate::record::derive(&job);
    assert!(rec.wait.is_empty(), "{:?}", rec.wait);
    assert_eq!(rec.next, "nothing: budget cap stopped it");
    assert_eq!(job.at_work(), Ok(false));
    assert_eq!(super::project(&cfg, &job, None), None);
}

#[test]
fn a_budget_capped_job_with_quota_question_and_policy_has_no_waits() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = example();
    v["jobs"] = dir.path().join("jobs").to_str().unwrap().into();
    v["hostState"] = dir.path().join("host-state").to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let job = crate::job::Job::new(&cfg, "cap-residual");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(job.turn("1", "started"), "1000\n").unwrap();
    fs::write(
        job.turn("1", "outcome"),
        "budget cap exceeded: session context 212405 tokens >= ceiling 200000 tokens\n",
    )
    .unwrap();
    fs::write(job.turn("1", "end"), "ask\n").unwrap();
    fs::write(job.turn("1", "github-limit"), "1000\t1200\n").unwrap();
    let host_dir = dir.path().join("host-state/cap-residual");
    fs::create_dir_all(&host_dir).unwrap();
    fs::write(host_dir.join("question-id"), "q1\n").unwrap();
    fs::write(host_dir.join("question"), "{\"question\":\"why?\"}\n").unwrap();
    fs::write(host_dir.join("question-needs-owner"), "1\n").unwrap();

    assert_eq!(crate::github_quota::finish(&job, "1"), Ok(false));
    assert!(!crate::record::left_open(&job).unwrap());
    let rec = crate::record::derive(&job);
    assert!(rec.wait.is_empty(), "{:?}", rec.wait);
    assert_eq!(rec.next, "nothing: budget cap stopped it");
    assert_eq!(job.at_work(), Ok(false));
    assert_eq!(super::project(&cfg, &job, None), None);
}

#[test]
fn running_turn_under_unavailable_telemetry_stop_stays_watched() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = example();
    v["jobs"] = dir.path().join("jobs").to_str().unwrap().into();
    v["hostState"] = dir.path().join("host-state").to_str().unwrap().into();
    v["budgets"]["unavailableTelemetry"] = "stop".into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let job = crate::job::Job::new(&cfg, "run-1");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(job.turn("1", "started"), "1000\n").unwrap();
    fs::write(job.turn("1", "deadline"), "5000000000000\n").unwrap();
    fs::write(
        job.turn("1", "jsonl"),
        "{\"type\":\"burrow.run\",\"engine\":\"claude\",\"model\":\"test-model\"}\n",
    )
    .unwrap();

    // Active running turns use `stopped_by_cap`, not `snapshot_job`, so
    // unfinalized telemetry never marks them capped or drops their watch.
    let mut f = Facts {
        id: "run-1".into(),
        turn: "1".into(),
        state: "running".into(),
        slot: 1000,
        deadline: 5000,
        capped: crate::budget::stopped_by_cap(&job),
        ..Facts::default()
    };
    assert!(!f.capped);
    assert!(job_wait(&cfg, &f).is_some());

    // Even if `budget-cap` is persisted while stopping the running unit hangs,
    // `job_wait` still watches the running turn until it ends.
    f.capped = true;
    assert!(job_wait(&cfg, &f).is_some());
}

#[test]
fn unreadable_budget_cap_propagates_errors_in_strict_readers() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = example();
    v["jobs"] = dir.path().join("jobs").to_str().unwrap().into();
    v["hostState"] = dir.path().join("host-state").to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let job = crate::job::Job::new(&cfg, "corrupt-cap");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(job.turn("1", "outcome"), "failed\n").unwrap();
    let host_dir = dir.path().join("host-state/corrupt-cap");
    fs::create_dir_all(&host_dir).unwrap();
    fs::write(host_dir.join("budget-cap"), "{not valid json").unwrap();

    assert!(crate::record::holds(&job).is_err());
    assert!(job.at_work().is_err());
    assert!(crate::record::left_open(&job).is_err());
    assert!(crate::github_quota::finish(&job, "1").is_err());
}

fn inactive_cfg(tmp: &tempfile::TempDir) -> Config {
    let ctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &ctl,
        "#!/bin/sh\ncase \"$*\" in *show*) echo inactive; exit 0;; esac\nexit 3\n",
    );
    let mut v = example();
    v["jobs"] = tmp.path().join("jobs").to_str().unwrap().into();
    v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    fs::create_dir_all(&cfg.jobs).unwrap();
    cfg
}

fn ended_job<'a>(cfg: &'a Config, id: &'a str, outcome: &str) -> crate::job::Job<'a> {
    let job = crate::job::Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.prompt("1"), "go\n").unwrap();
    fs::write(job.turn("1", "outcome"), outcome).unwrap();
    job
}

#[test]
fn a_budget_capped_job_with_a_cap_record_and_quota_refusals_is_not_watched() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = inactive_cfg(&tmp);
    let job = ended_job(
        &cfg,
        "capped-1",
        "budget cap exceeded: session context 219128 tokens >= ceiling 200000 tokens\n",
    );
    crate::budget::record_cap(
        &job,
        "1",
        &crate::budget::snapshot_job(&job),
        crate::budget::BudgetBreach {
            dimensions: vec![crate::budget::BudgetDimension::SessionContext],
            summary: "session context 219128 tokens >= ceiling 200000 tokens".into(),
        },
    )
    .unwrap();

    let f = job.facts().unwrap();
    assert!(
        job_wait(&cfg, &f).is_none(),
        "a budget-capped job must not be watched as stalled: {:?}",
        job_wait(&cfg, &f)
    );
    assert!(
        !crate::record::left_open(&job).unwrap(),
        "a budget-capped job must not be considered left_open"
    );
    assert!(
        super::project(&cfg, &job, None).is_none(),
        "a budget-capped job must not project a watchdog entry"
    );

    // Residual quota refusals and GithubLimit on an ended capped job must
    // neither overwrite its outcome nor project a released stall (tested
    // without host/question so github_quota::reset cannot short-circuit).
    let refusals_dir = job.turn("1", "github-refusals");
    fs::create_dir_all(&refusals_dir).unwrap();
    let meter = burrow_github::quota::Meter {
        app: "proj".into(),
        owner: "o".into(),
        at: 900,
        remaining: Some(0),
        reset: Some(1000),
        retry_at: Some(1000),
    };
    fs::write(
        refusals_dir.join("rest.json"),
        serde_json::to_string(&meter).unwrap(),
    )
    .unwrap();
    fs::write(job.turn("1", "github-limit"), "100\t1000\n").unwrap();
    assert!(!crate::github_quota::finish(&job, "1").unwrap());
    assert_eq!(crate::github_quota::reset(&job, "1"), None);
    let rec = crate::record::derive(&job);
    assert!(rec.wait.is_empty(), "capped job waits: {:?}", rec.wait);
    assert!(!rec.at_work().unwrap());
    assert!(rec.next.contains("budget cap stopped it"), "{}", rec.next);
    assert!(!super::may_wait(&job));
    assert!(super::project(&cfg, &job, None).is_none());

    // An earlier reversible question past its deadline on an ended capped job
    // must also not project a released stall.
    let q = crate::ask::Question {
        id: Some("q1".into()),
        recommendation: crate::ask::Recommendation {
            default: "proceed".into(),
            one_way: false,
            about: None,
        },
        due: 1000,
        pauses: Default::default(),
    };
    fs::write(
        crate::ask::host_path(&job, "question"),
        serde_json::to_string(&q).unwrap(),
    )
    .unwrap();
    fs::write(crate::ask::host_path(&job, "question-id"), "q1\n").unwrap();
    assert!(super::project(&cfg, &job, None).is_none());

    // An active running capped unit is still watched until it exits.
    assert!(
        job_wait(
            &cfg,
            &Facts {
                id: "capped-running".into(),
                turn: "1".into(),
                state: "running".into(),
                capped: true,
                slot: 2000,
                deadline: 5600,
                ..Facts::default()
            }
        )
        .is_some()
    );
}

#[test]
fn uncapped_or_unreadable_budget_cap_jobs_are_still_watched() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = inactive_cfg(&tmp);

    // Unreadable budget-cap state on an uncapped job must propagate in
    // left_open and fail safe (capped = false) in facts().
    let corrupt = ended_job(&cfg, "corrupt-1", "failed\n");
    crate::ask::ensure(&corrupt).unwrap();
    fs::write(crate::ask::host_path(&corrupt, "budget-cap"), "{not-json").unwrap();
    assert!(crate::record::left_open(&corrupt).is_err());
    let cf = corrupt.facts().unwrap();
    assert!(!cf.capped);
    assert!(job_wait(&cfg, &cf).is_some());

    // An uncapped ended job whose transcript exceeds a lowered ceiling must
    // still be watched (never treated as capped without a persisted cap).
    let lowered = ended_job(&cfg, "lowered-1", "failed\n");
    fs::write(
        lowered.turn("1", "jsonl"),
        "{\"type\":\"result\",\"usage\":{\"input_tokens\":500000,\"output_tokens\":10}}\n",
    )
    .unwrap();
    let lf = lowered.facts().unwrap();
    assert!(!lf.capped);
    assert!(crate::record::left_open(&lowered).unwrap());
    assert!(job_wait(&cfg, &lf).is_some());
}
