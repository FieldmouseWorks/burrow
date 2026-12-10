//! The cases of a wait that couldn't say what ends it, each a policy wait
//! now on the record: what keeps the job, what the watchdog hears, and what
//! lets it go on.
use super::look_tests::{Rig, released, rig};
use super::{Rule, Wait};
use crate::job::Job;
use crate::now;
use std::fs;

/// A job of `repo`'s, automated, its turn ended awaiting an issue.
fn awaiting<'a>(r: &'a Rig, id: &'static str, repo: &str) -> Job<'a> {
    let job = r.job(id, Some(repo));
    fs::write(job.turn("1", "end"), "await\n").unwrap();
    let seen = Wait::Changed(
        format!("{repo}#5"),
        r#"{"comments":0,"state":"open"}"#.into(),
    );
    fs::write(job.path("await"), seen.await_line(now() - 5).unwrap()).unwrap();
    job
}

/// The rig, publishing what the watchdog watches.
fn watched() -> Rig {
    let mut r = rig();
    r.cfg.waits = Some(r.dir.path().join("waits.json"));
    r
}

/// The watch file shows it paused: the owner's, never a stall.
fn held(r: &Rig, id: &str) -> bool {
    crate::waits::is_paused(&r.cfg, id)
}

fn on_watch(r: &Rig, id: &str) -> bool {
    crate::waits::is_watched(&r.cfg, id)
}

/// #696: a paused job's waits book no look on the clock. The pause lifting
/// is what lets them go on: the policy's pass releases its park, and the
/// next look takes its await as it would have.
#[test]
fn a_paused_job_books_nothing_and_goes_on_once_the_pause_lifts() {
    let r = rig();
    r.settings("pause sam/box");
    let job = awaiting(&r, "j1", "sam/box");
    crate::policy::reconcile(&r.cfg).unwrap();
    assert_eq!(
        crate::policy::waits_for(&job),
        Some(Wait::Policy(Rule::Paused))
    );
    r.github("open", r#"[{"body":"hi"}]"#);
    crate::watch::look(&r.cfg, "").unwrap();
    let wake: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&r.cfg.wake).unwrap()).unwrap();
    assert_eq!(wake.get(""), None, "a paused job's wait polled: {wake}");
    assert_eq!(job.turns().as_deref(), Some("1"));

    r.settings("allow sam/box");
    crate::policy::reconcile(&r.cfg).unwrap();
    assert!(released(&job));
    crate::watch::look(&r.cfg, "").unwrap();
    assert_eq!(job.turns().as_deref(), Some("2"), "its await didn't go on");
}

/// #709: the allow list holds automated work only. A job started by hand on
/// a repository it leaves out keeps running; an automated one, an older one
/// with no admission bound too (its issue says which repository it's for),
/// is parked on the repository being allowed, held quietly as a person's
/// choice (never a stall), and goes on once it is.
#[test]
fn the_allow_list_parks_only_automated_work_and_quietly() {
    let r = watched();
    let by_hand = Job::new(&r.cfg, "hand");
    fs::create_dir_all(&by_hand.dir).unwrap();
    crate::policy::bind(
        &by_hand,
        crate::policy::Identity::Repository("sam/other".into()),
        crate::policy::Kind::Manual,
    )
    .unwrap();
    by_hand.set_turns(1).unwrap();
    fs::write(by_hand.turn("1", "end"), "await\n").unwrap();
    fs::write(
        by_hand.path("await"),
        format!("sam/other#5\t{}\t{{}}\n", now() - 5),
    )
    .unwrap();
    fs::write(by_hand.turn("1", "outcome"), "done\n").unwrap();
    let automated = awaiting(&r, "auto", "sam/other");
    // From before admissions were bound: only its issue, on the host's side.
    fs::remove_file(crate::policy::path(&automated, "admission")).unwrap();
    crate::ask::ensure(&automated).unwrap();
    fs::write(crate::ask::host_path(&automated, "source"), "sam/other#5").unwrap();
    crate::live::track(&r.cfg, "hand");
    crate::live::track(&r.cfg, "auto");
    crate::policy::reconcile(&r.cfg).unwrap();

    assert!(
        !crate::policy::parked(&by_hand),
        "the allow list held work started by hand"
    );
    assert!(
        !crate::record::derive(&by_hand)
            .wait
            .iter()
            .any(|w| matches!(w, Wait::Policy(_)))
    );
    assert_eq!(
        crate::policy::waits_for(&automated),
        Some(Wait::Policy(Rule::Allowed))
    );
    let record = crate::record::derive(&automated);
    // Its park's wait first: the await it holds goes on after.
    assert_eq!(record.wait.first(), Some(&Wait::Policy(Rule::Allowed)));
    assert_eq!(record.overdue_at, None, "a person's choice read as a stall");
    assert!(held(&r, "auto") && !on_watch(&r, "auto"));

    r.settings("allow sam/other");
    crate::policy::reconcile(&r.cfg).unwrap();
    assert!(released(&Job::new(&r.cfg, "auto")));
    assert!(on_watch(&r, "auto") && !held(&r, "auto"));
}

/// #847: a job the settings denied before anything held it for the
/// watchdog (a turn that failed, so no await keeps it live) says on its
/// record that it waits on the policy, as a park does: no list beside it.
/// The watchdog's adoption holds it, and once allowed it's watched again.
#[test]
fn a_job_denied_before_its_hold_existed_is_watched_once_allowed() {
    let r = watched();
    let job = r.job("j1", Some("sam/box"));
    fs::write(job.turn("1", "outcome"), "error\n").unwrap();
    r.settings("pause sam/box");
    // Nothing kept of it, as before holds existed: not watched, not held.
    assert!(!on_watch(&r, "j1") && !held(&r, "j1"));
    let record = crate::record::derive(&job);
    assert_eq!(record.wait, [Wait::Policy(Rule::Paused)]);
    assert_eq!(record.overdue_at, None, "a person's pause read as a stall");
    crate::policy::reconcile(&r.cfg).unwrap();
    assert!(
        held(&r, "j1"),
        "the denied job wasn't kept for the watchdog"
    );

    r.settings("allow sam/box");
    assert_eq!(crate::record::derive(&job).wait, []);
    crate::policy::reconcile(&r.cfg).unwrap();
    assert!(on_watch(&r, "j1"), "allowed, it wasn't watched again");
    assert!(!held(&r, "j1"));
}
