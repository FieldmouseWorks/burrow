//! The inbox's waits, read by one look with nothing kicked: a park on its
//! slots goes on at whichever look sees the slot free, and a job held on a
//! usage limit keeps what it claimed.
use super::pass_release_tests::{drained_pair, wake_lock};
use super::sorting_tests::Box;
use crate::inbox::record::files;
use crate::job::Job;
use crate::wait::{Kind, Wait};
use std::fs;

/// A drained worker parked on the drain slot "active" holds: the watcher's
/// look is all there is (no kick, no inbox pass).
fn parked_on_the_drain(fixture: &mut Box) -> std::path::PathBuf {
    let launched = drained_pair(fixture);
    fixture.cfg.wake = fixture.path("watch.json");
    let job = Job::new(&fixture.cfg, "waiting");
    crate::turn::start(&fixture.cfg, job.id, "the await changed", false).unwrap();
    assert_eq!(
        crate::policy::waits_for(&job),
        Some(Wait::Slot(Kind::Drain))
    );
    launched
}

#[test]
fn one_watcher_look_releases_a_park_on_the_drain_once_its_slot_is_free() {
    let mut fixture = Box::new();
    let launched = parked_on_the_drain(&mut fixture);
    let job = Job::new(&fixture.cfg, "waiting");
    crate::watch::look(&fixture.cfg, "").unwrap();
    assert!(crate::policy::parked(&job), "released with its slot taken");
    assert!(!launched.exists());

    fs::remove_file(fixture.path("active")).unwrap();
    crate::watch::look(&fixture.cfg, "").unwrap();
    assert!(launched.exists(), "the free slot's park wasn't released");
    assert!(!crate::policy::parked(&job));
    assert_eq!(job.turns().as_deref(), Some("2"));
}

/// #869's park: it waited for a release the inbox pass would send as it
/// ended, and nothing else would. It names that pass now, and once no pass
/// holds the inbox, the next look lets it go, the pass's release lost.
#[test]
fn a_park_on_the_inbox_pass_goes_on_at_the_next_look_when_its_release_is_lost() {
    let mut fixture = Box::new();
    let launched = parked_on_the_drain(&mut fixture);
    let job = Job::new(&fixture.cfg, "waiting");
    fs::remove_file(fixture.path("active")).unwrap();
    let pass = wake_lock(&fixture);
    pass.lock().unwrap();
    crate::policy::reconcile(&fixture.cfg).unwrap();
    assert_eq!(
        crate::policy::waits_for(&job),
        Some(Wait::Slot(Kind::Inbox))
    );
    assert_eq!(
        crate::record::derive(&job).next,
        format!("it goes on once {}", Wait::Slot(Kind::Inbox).ends())
    );
    // A look while the pass holds the inbox leaves it waiting.
    crate::watch::look(&fixture.cfg, "").unwrap();
    assert!(crate::policy::parked(&job));

    // The pass ends and never sends its release: nothing is kicked.
    drop(pass);
    crate::watch::look(&fixture.cfg, "").unwrap();
    assert!(
        launched.exists(),
        "the park waited on a release that never came"
    );
    assert!(!crate::policy::parked(&job));
    assert_eq!(job.turns().as_deref(), Some("2"));
}

/// #573: a turn that ended on the engine's usage limit is held for its
/// reset, and resumed then; until it is, what its brief names stays its
/// own, whatever its outcome says. It's let go once nothing holds it.
#[test]
fn a_job_held_on_a_usage_limit_keeps_its_claim() {
    let b = Box::new();
    b.job_ending(
        "lane",
        "usage limit; waiting for its reset",
        Some("await"),
        "kept",
    );
    let d = b.record("lane");
    let lane = d.with_file_name("sam_box-100");
    fs::rename(d, &lane).unwrap();
    fs::write(lane.join(files::File::Issue), "sam/box#100\n").unwrap();
    super::Pass::hand(&lane, "Deliver #7").unwrap();
    let job = Job::new(&b.cfg, "lane");
    let p = b.pass();
    let reset = crate::now() + 3600;
    let usage = Wait::Usage("claude".into(), reset);
    fs::write(job.path("await"), usage.await_line(crate::now()).unwrap()).unwrap();
    assert!(crate::record::derive(&job).wait.contains(&usage));
    assert_eq!(p.claimer("sam/box", "7").as_deref(), Some("lane"));
    fs::remove_file(job.path("await")).unwrap();
    assert_eq!(p.claimer("sam/box", "7"), None);
}
