//! What proj's entry for the stall watchdog says of each job's wait, for its
//! one rule (burrow#971): what the wait names, when what ends it came about,
//! and why nothing can end it, from the record and the machine's facts. The
//! parks are 2026-11-13's.

use std::fs;

use burrow_watchdog::watch::entry;

use super::{entry_of, project, rewatch, watched as watched_ids};
use crate::job::Job;
use crate::now;
use crate::wait::look_tests::{Rig, rig};
use crate::wait::{Kind, Rule, Wait};

/// The rig, publishing what the watchdog watches.
fn watched() -> Rig {
    let mut r = rig();
    r.cfg.waits = Some(r.dir.path().join("waits.json"));
    r
}

/// Job `id`, parked on `wait`.
fn parked<'a>(r: &'a Rig, id: &'static str, wait: Wait) -> Job<'a> {
    let job = r.job(id, None);
    crate::policy::mark(&job, "done", false, wait).unwrap();
    job
}

/// Job `id`, its turn ended awaiting `target`.
fn awaiting<'a>(r: &'a Rig, id: &'static str, target: &str) -> Job<'a> {
    let job = r.job(id, None);
    fs::write(job.turn("1", "end"), "await\n").unwrap();
    let line = Wait::Changed(target.into(), "{}".into()).await_line(now() - 5);
    fs::write(job.path("await"), line.unwrap()).unwrap();
    job
}

// The park from 09:53 waited on a job that had ended, and nothing released
// it: its entry says the job it waits on, and that its wait came about when
// that job ended. That job's own deadline is gone with it, so the release
// is all the rule has, and the entry keeps no deadline.
#[test]
fn a_park_on_a_job_that_ended_is_released_by_that_end() {
    let r = rig();
    let other = r.job("o", None);
    let job = parked(&r, "j1", Wait::Job("o".into()));
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(e.waiting.wait_on, ["job:o"]);
    let ended = crate::record::end_recorded(&other).unwrap();
    assert_eq!(e.waiting.released, Some(ended as f64), "{e:?}");
    assert!(
        !e.item.due.is_finite() && e.waiting.never.is_none(),
        "{e:?}"
    );
    // As the watch file has it, and back.
    let v = e.json();
    assert!(v.get("due").is_none(), "{v}");
    assert_eq!(entry(&v), Some(e));

    // While that job is at work, nothing has come about, and its deadline
    // is the park's.
    let r = rig();
    awaiting(&r, "o", "sam/box#5");
    let job = parked(&r, "j1", Wait::Job("o".into()));
    let e = project(&r.cfg, &job, None).unwrap();
    let due = crate::record::derive(&Job::new(&r.cfg, "o"))
        .overdue_at
        .unwrap();
    assert_eq!((e.waiting.released, e.item.due), (None, due as f64));
}

// A park from before waits were typed names none, one names a job that
// doesn't exist, and one a sorting slot on a machine whose inbox sorts
// nothing: none can end, and each says why.
#[test]
fn a_park_nothing_can_end_says_why() {
    let r = rig();
    for (id, wait, says) in [
        ("orphan", Wait::Orphan, Wait::Orphan.ends()),
        (
            "on-nobody",
            Wait::Job("nobody".into()),
            "it waits on job nobody, which doesn't exist".to_owned(),
        ),
        (
            "sorting",
            Wait::Slot(Kind::Sorting),
            format!(
                "it waits for {}, and this machine's inbox sorts nothing",
                Wait::Slot(Kind::Sorting).says()
            ),
        ),
    ] {
        let job = parked(&r, id, wait);
        let e = project(&r.cfg, &job, None).unwrap_or_else(|| {
            panic!("{id}: {:?}", crate::record::derive(&job));
        });
        assert_eq!(e.waiting.never.as_deref(), Some(says.as_str()), "{id}");
    }
}

// The planner that ended awaiting GitHub's quota: its wait comes about at
// the reset, by the clock, whether that's to come or has passed; a turn
// waiting for one of the line's own slots is never released, since its
// freeing is the line working.
#[test]
fn a_park_on_githubs_quota_is_released_at_its_reset() {
    let r = rig();
    for (id, reset) in [("passed", now() - 600), ("to-come", now() + 3600)] {
        let job = parked(&r, id, Wait::Quota(reset));
        let e = project(&r.cfg, &job, None).unwrap();
        assert_eq!(e.waiting.released, Some(reset as f64), "{id}");
    }
}

// A paused repo's job is shown paused, with no deadline, never a stall; once
// the pause lifts, its wait has come about (first seen now), and the policy's
// pass that lets it go has the grace to.
#[test]
fn a_paused_repos_park_is_shown_paused() {
    let r = rig();
    r.settings("pause sam/box");
    let job = r.job("j1", Some("sam/box"));
    crate::policy::mark(&job, "done", false, Wait::Policy(Rule::Paused)).unwrap();
    let e = project(&r.cfg, &job, None).unwrap();
    assert!(e.waiting.paused.is_some(), "{e:?}");
    assert!(!e.item.due.is_finite() && e.json().get("due").is_none());
    r.settings("allow sam/box");
    let before = now() as f64;
    let e = project(&r.cfg, &job, None).unwrap();
    assert!(e.waiting.paused.is_none(), "{e:?}");
    assert!(e.waiting.released.is_some_and(|at| at >= before), "{e:?}");
    // A look later keeps when it was first seen.
    let again = project(&r.cfg, &job, Some(&e)).unwrap();
    assert_eq!(again.waiting.released, e.waiting.released);
}

// A turn awaiting a PR names it, for the rule to find a cycle through the
// PR's own wait.
#[test]
fn an_await_names_what_it_awaits() {
    let r = rig();
    let job = awaiting(&r, "fix", "sam/box#916");
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(e.waiting.wait_on, ["sam/box#916"], "{e:?}");
}

/// Job `id`, its turn ended awaiting each of `waits`.
fn awaiting_all<'a>(r: &'a Rig, id: &'static str, waits: &[Wait]) -> Job<'a> {
    let job = r.job(id, None);
    fs::write(job.turn("1", "end"), "await\n").unwrap();
    let lines: String = waits
        .iter()
        .map(|w| w.await_line(now() - 5).unwrap())
        .collect();
    fs::write(job.path("await"), lines).unwrap();
    job
}

// Any one of an await's targets ends it, so each is named, one no entry
// can be (GitHub's quota) by its label: the rule reads that as a way out
// of any cycle through the others. And a job it awaits that isn't there is
// no wait that can't end while another target can.
#[test]
fn an_await_names_each_way_out() {
    let r = rig();
    awaiting(&r, "o", "sam/box#5");
    let reset = Wait::Quota(now() + 3600);
    let job = awaiting_all(&r, "j1", &[Wait::Job("o".into()), reset.clone()]);
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(
        e.waiting.wait_on,
        ["job:o".to_owned(), reset.label()],
        "{e:?}"
    );
    let job = awaiting_all(
        &r,
        "j2",
        &[
            Wait::Job("gone".into()),
            Wait::Changed("sam/box#5".into(), "{}".into()),
        ],
    );
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(e.waiting.never, None, "{e:?}");
    let job = awaiting_all(&r, "j3", &[Wait::Job("gone".into())]);
    let e = project(&r.cfg, &job, None).unwrap();
    assert!(e.waiting.never.is_some(), "{e:?}");
}

// A park is moved by its own wait alone: what it holds under the park (an
// await) is no way out of it until the park lets it go.
#[test]
fn a_park_names_its_own_wait_alone() {
    let r = rig();
    awaiting(&r, "o", "sam/box#5");
    let job = parked(&r, "j1", Wait::Job("o".into()));
    let line = Wait::Changed("sam/box#7".into(), "{}".into()).await_line(now() - 5);
    fs::write(job.path("await"), line.unwrap()).unwrap();
    let held = crate::record::derive(&job).wait;
    assert!(held.len() > 1, "{held:?}");
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(e.waiting.wait_on, ["job:o"], "{e:?}");
}

// A quota's reset dates its release, though the watcher found the news
// only later: the release is the sooner of the two.
#[test]
fn an_await_released_by_the_clock_keeps_that_date_after_news() {
    let r = rig();
    let until = now() - 600;
    let job = awaiting_all(&r, "j1", &[Wait::Quota(until)]);
    fs::write(job.path("await-news"), format!("1\n{}\n", now() - 10)).unwrap();
    assert!(crate::record::await_news(&job).is_some());
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(e.waiting.released, Some(until as f64), "{e:?}");
}

// What happened to a job is what releases a wait on it: once the job a park
// waits on ends, the park's entry says so, though only that job was looked
// at again.
#[test]
fn a_jobs_end_brings_a_wait_on_it_up_to_date() {
    let r = watched();
    let other = awaiting(&r, "o", "sam/box#5");
    parked(&r, "j1", Wait::Job("o".into()));
    assert!(rewatch(&r.cfg, &["j1"]));
    assert_eq!(entry_of(&r.cfg, "j1").unwrap().waiting.released, None);
    fs::write(other.turn("1", "end"), "done\n").unwrap();
    fs::remove_file(other.path("await")).unwrap();
    assert!(rewatch(&r.cfg, &["o"]));
    let e = entry_of(&r.cfg, "j1").unwrap();
    assert!(e.waiting.released.is_some(), "{e:?}");
}

// A running turn is moving, whatever it holds open: one still holding an
// await on a job that has since ended isn't released, and its deadline is
// what judges it.
#[test]
fn a_running_turn_is_never_released() {
    let r = rig();
    burrow_test::executable(
        &r.cfg.tools.systemctl,
        "#!/bin/sh\ncase \"$*\" in *is-active*proj-j1.service*) exit 0 ;; *is-active*) exit 3 ;; *LoadState*) echo loaded ;; *ActiveState*proj-j1.service*) echo active ;; *ActiveState*) echo inactive ;; esac\n",
    );
    r.job("o", None);
    let job = r.job("j1", None);
    fs::remove_file(job.turn("1", "end")).unwrap();
    fs::remove_file(job.turn("1", "outcome")).unwrap();
    fs::write(job.turn("1", "slot"), "1").unwrap();
    let deadline = (now() + 3600) * 1_000_000_000;
    fs::write(job.turn("1", "deadline"), deadline.to_string()).unwrap();
    let line = Wait::Job("o".into()).await_line(now() - 5).unwrap();
    fs::write(job.path("await"), line).unwrap();
    let record = crate::record::derive(&job);
    assert_eq!(record.stage, crate::record::Stage::Running, "{record:?}");
    assert!(record.wait.contains(&Wait::Job("o".into())), "{record:?}");
    let e = project(&r.cfg, &job, None).unwrap();
    assert_eq!(e.waiting.released, None, "{e:?}");
    assert!(e.item.due.is_finite(), "{e:?}");
}

// A watch file that was written and isn't there, or isn't one (JSON, but
// no items object), is never taken for one that watches nothing: a pass
// that keeps the watchdog's jobs (prune, the live index) gets an error, and
// the next publication rebuilds it from every job, losing none it watched.
#[test]
fn a_watch_file_lost_or_that_isnt_one_is_never_read_as_empty() {
    use std::io::ErrorKind::{InvalidData, NotFound};
    for (text, kind) in [
        (None, NotFound),
        (Some("[]"), InvalidData),
        (Some("null"), InvalidData),
        (Some("\"str\""), InvalidData),
        (Some("{}"), InvalidData),
        (Some(r#"{"items": []}"#), InvalidData),
        (Some(r#"{"items": null}"#), InvalidData),
        (Some("{ not json"), InvalidData),
    ] {
        let r = watched();
        parked(&r, "orphan", Wait::Orphan);
        r.job("settled", None);
        assert!(rewatch(&r.cfg, &["orphan"]), "{text:?}");
        let file = r.cfg.waits.clone().unwrap();
        match text {
            Some(text) => fs::write(&file, text).unwrap(),
            // Lost: its jobs are in no other file.
            None => fs::remove_file(&file).unwrap(),
        }
        let e = watched_ids(&r.cfg).unwrap_err();
        assert_eq!(e.kind(), kind, "{text:?}: {e}");
        assert!(rewatch(&r.cfg, &["settled"]), "{text:?}");
        assert!(
            entry_of(&r.cfg, "orphan").is_some(),
            "{text:?}: the rebuild lost a job it watched"
        );
        assert!(watched_ids(&r.cfg).unwrap().contains("orphan"), "{text:?}");
    }
    // None written yet: prune can't say what's watched either.
    let r = watched();
    assert_eq!(watched_ids(&r.cfg).unwrap_err().kind(), NotFound);
    // One with no items yet: nothing watched.
    fs::write(r.cfg.waits.as_ref().unwrap(), r#"{"at": 1, "items": {}}"#).unwrap();
    assert!(watched_ids(&r.cfg).unwrap().is_empty());
}

// A first publication that failed wrote nothing to lose: the next is
// still the first, of the jobs it's asked about, not a rebuild from every
// job as of a watch file lost.
#[test]
fn a_first_publication_that_failed_leaves_none_written_yet() {
    let r = watched();
    parked(&r, "orphan", Wait::Orphan);
    r.job("settled", None);
    let file = r.cfg.waits.clone().unwrap();
    // What makes swapping it in fail here.
    let blocker = file.with_file_name("waits.json.new");
    fs::create_dir(&blocker).unwrap();
    assert!(!rewatch(&r.cfg, &["settled"]));
    fs::remove_dir(&blocker).unwrap();
    assert!(rewatch(&r.cfg, &["settled"]));
    assert!(file.exists());
    assert!(entry_of(&r.cfg, "orphan").is_none());
}

#[test]
fn a_budget_capped_job_is_not_watched_by_the_watchdog() {
    let r = watched();
    let job = r.job("capped", None);
    let outcome = "budget cap exceeded: session context 203144 tokens >= ceiling 200000 tokens\n";
    fs::write(job.turn("1", "outcome"), outcome).unwrap();
    assert!(
        project(&r.cfg, &job, None).is_none(),
        "a budget-capped job cannot resume and must not be watched as stalled"
    );
    let rec = crate::record::derive(&job);
    assert!(
        rec.next.contains("budget cap"),
        "expected budget cap in next, got: {}",
        rec.next
    );
}
