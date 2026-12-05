//! What wakes the watcher. A lock someone holds is no reason to look again
//! unless its job has a transfer to make, and then what is, is that lock
//! freeing: not a timer.
use super::*;
use std::os::unix::fs::MetadataExt;

/// Longer than two of the two-second retries the watcher once made.
const QUIET: Duration = Duration::from_secs(5);

/// The watcher, counting each scan it makes in `scans`.
fn counted(r: &Rig) -> Child {
    burrow_test::command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "retry::tests::child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MODE, "counted")
        .env(ROOT, r.tmp.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn scans(r: &Rig) -> usize {
    fs::read_to_string(r.tmp.path().join("scans")).map_or(0, |s| s.lines().count())
}

/// How many wait, blocked, for the lock on the file with inode `ino`.
fn blocked_on(ino: u64) -> usize {
    let at = format!(":{ino} ");
    fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .filter(|l| l.contains("->") && l.contains(&at))
        .count()
}

#[test]
fn a_lock_held_on_a_job_with_nothing_to_transfer_starts_no_scan() {
    let mut r = rig();
    let job = Job::new(&r.cfg, "busy");
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    let _held = job.lock().unwrap();
    r.children.push(counted(&r));
    until(|| scans(&r) >= 1);
    sleep(QUIET);
    assert_eq!(
        scans(&r),
        1,
        "the watcher looked again with nothing changed"
    );
}

#[test]
fn a_transfer_held_up_by_its_job_lock_is_made_as_soon_as_the_lock_frees() {
    let mut r = rig();
    pending(&r, "p", true);
    let job = Job::new(&r.cfg, "p");
    let held = job.lock().unwrap();
    r.children.push(counted(&r));
    until(|| scans(&r) >= 1);
    sleep(QUIET);
    assert_eq!(
        scans(&r),
        1,
        "the watcher looked again while the lock was held"
    );
    assert!(!job.turn("1", "retry-attempt").exists());
    let freed = Instant::now();
    drop(held);
    until(|| job.turn("1", "retry-attempt").exists());
    let after = freed.elapsed();
    assert!(
        after < Duration::from_secs(2),
        "transferred {after:?} after the lock freed"
    );
    until(|| job.path("took").exists());
}

#[test]
fn the_watcher_waiting_on_a_lock_holds_up_no_turn_that_takes_it() {
    let mut r = rig();
    pending(&r, "p", true);
    let job = Job::new(&r.cfg, "p");
    let held = job.lock().unwrap();
    let ino = fs::metadata(job.path("lock")).unwrap().ino();
    r.children.push(counted(&r));
    // The watcher's wait, queued behind this lock, then a turn's.
    until(|| blocked_on(ino) == 1);
    // Its turn stopped, so the look the freed lock brings has nothing to
    // launch: a look that has holds the lock through the launch, as it
    // always did. What's timed is the wait alone.
    fs::write(job.turn("1", "stopped"), "").unwrap();
    let turn = std::thread::spawn({
        let cfg = r.cfg.clone();
        move || {
            let _turns = Job::new(&cfg, "p").lock().unwrap();
            Instant::now()
        }
    });
    until(|| blocked_on(ino) == 2);
    let freed = Instant::now();
    drop(held);
    let took = turn.join().unwrap() - freed;
    // The wait takes the lock and lets go of it at once, so the turn gets
    // it as it would with no wait queued: in a few milliseconds, though a
    // loaded runner delays any waiter by tens, a turn with no wait queued
    // too. What this guards against is a wait that held the lock, which
    // would show as seconds (a look's launch, a timer's two): don't tighten
    // it towards the milliseconds, where load alone fails it.
    assert!(
        took < Duration::from_millis(500),
        "the turn took its lock {took:?} after it freed"
    );
}

#[test]
fn a_file_named_for_a_job_outside_the_roots_wakes_no_look() {
    let mut r = rig();
    fs::create_dir_all(r.cfg.jobs.join("j")).unwrap();
    let held = r.cfg.jobs.join(".waits-held");
    fs::create_dir_all(&held).unwrap();
    r.children.push(counted(&r));
    until(|| scans(&r) >= 1);
    // What a proj from before the one watch file wrote for every job.
    fs::write(held.join("j"), "").unwrap();
    sleep(Duration::from_secs(1));
    assert_eq!(
        scans(&r),
        1,
        "a file named for a job, outside the roots, woke a look"
    );
    // A job's folder made in the jobs folder still wakes one.
    fs::create_dir(r.cfg.jobs.join("k")).unwrap();
    until(|| scans(&r) == 2);
}

#[test]
fn a_busy_usage_lock_is_looked_at_again_when_it_frees() {
    let mut r = rig();
    // A look repairs usage admission first, under this lock: busy, the
    // repair waits for the look that comes when it frees.
    let usage = File::create(r.cfg.jobs.join(".usage.lock")).unwrap();
    usage.lock().unwrap();
    let mut watcher = counted(&r);
    until(|| scans(&r) >= 1);
    sleep(QUIET);
    assert!(
        watcher.try_wait().unwrap().is_none(),
        "the watcher stopped on a busy usage lock"
    );
    r.children.push(watcher);
    assert_eq!(
        scans(&r),
        1,
        "the watcher looked again while the usage lock was held"
    );
    drop(usage);
    until(|| scans(&r) == 2);
}

#[test]
fn a_large_prune_wakes_the_watcher_a_few_times_at_most() {
    let mut r = rig();
    r.cfg.settings.as_mut().unwrap().overlay = r.tmp.path().join("overlay.json");
    r.cfg.scratch = r.tmp.path().join("scratch");
    let when = jiff::Timestamp::from_second(crate::now() - 40 * 86_400)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d-%H%M%S")
        .to_string();
    let ended = crate::now() - 30 * 86_400;
    for i in 0..200 {
        let id = format!("web-{when}-P{i:03}");
        let job = Job::new(&r.cfg, &id);
        fs::create_dir_all(&job.dir).unwrap();
        for (name, text) in [
            ("turns", "1\n"),
            ("1.outcome", "done\n"),
            ("1.slot", "1\n"),
            ("1.withdrawable", ""),
            ("1.queue-order", "x\n"),
            ("1.jsonl", "{}\n"),
        ] {
            fs::write(job.dir.join(name), text).unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(job.dir.join("1.outcome"))
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(u64::try_from(ended).unwrap()),
            )
            .unwrap();
        crate::ask::ensure(&job).unwrap();
        fs::write(
            crate::ask::host_path(&job, "history"),
            format!("{ended}\tqueued\tdone\tits turn ended\n"),
        )
        .unwrap();
    }
    r.children.push(counted(&r));
    until(|| scans(&r) >= 1);
    sleep(Duration::from_secs(1));
    let before = scans(&r);
    let report = crate::prune::pass(&r.cfg, false).unwrap();
    assert_eq!(report.pruned, 200, "{report:?}");
    sleep(Duration::from_secs(3));
    let woke = scans(&r) - before;
    assert!(
        woke <= 3,
        "a prune of 200 jobs woke the watcher {woke} times"
    );
}
