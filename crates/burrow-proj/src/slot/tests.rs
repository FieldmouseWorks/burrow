// What a look at the line costs: git at most once a project, however many
// wait, and the note of who's next lets every other waiter skip its look, for
// as long as it's fresh. A look forks nothing else: slots' locks and the
// waiters' files are all read in this process, so git is all there is to count.
//
// What takes real processes runs in a child of this test binary (test
// `child`), told what to do by CHILD_ENV. Its arguments carry the _exec the
// line's liveness check looks for, past libtest, which reads them as more
// names of tests to run.

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process};
use tempfile::TempDir;

use super::{
    LOOK_EVERY, NEXT_FRESH, entry, line, look, look_due, note_next, place_left, successor, take,
};
use crate::config::Config;
use crate::config::tests::example;
use crate::job::Job;
use crate::now;
use crate::pick::{Class, Slot};

const CHILD_ENV: &str = "BURROW_PROJ_TEST_CHILD";
const JOBS_ENV: &str = "BURROW_PROJ_TEST_JOBS";
const MAX_JOBS_ENV: &str = "BURROW_PROJ_TEST_MAX_JOBS";

fn config(jobs: &Path, max_jobs: usize) -> Config {
    let mut v = example();
    v["jobs"] = jobs.to_str().unwrap().into();
    v["meters"] = serde_json::json!(jobs.join("meters"));
    v["settings"]["overlay"] = serde_json::json!(jobs.join("settings.json"));
    if jobs.join("notify").exists() {
        v["notify"] = serde_json::json!(jobs.join("notify"));
    }
    v["maxJobs"] = max_jobs.into();
    v["pipelineSlots"] = 0.into();
    v["maxJobsPerProject"] = 4.into();
    v["minFreeMemory"] = 0.into();
    v["maxWait"] = 99999.into();
    v["pipelineRepos"] = serde_json::json!(["sam/burrow", "sam/box"]);
    v["leadRepos"] = serde_json::json!([]);
    v["flake"] = "/nowhere".into();
    v["tools"]["git"] = "git".into();
    serde_json::from_value(v).unwrap()
}

fn jobs_dir(tmp: &TempDir) -> std::path::PathBuf {
    let jobs = tmp.path().join("jobs");
    fs::create_dir_all(jobs.join(".queue")).unwrap();
    fs::create_dir_all(jobs.join(".slots")).unwrap();
    jobs
}

fn git(args: &[&str]) {
    assert!(
        Command::new("git")
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
}

fn clones(tmp: &TempDir) {
    for (name, url) in [
        ("burrow", "https://github.com/sam/burrow"),
        ("box", "https://github.com/sam/box"),
        ("web", "https://github.com/sam/web"),
    ] {
        let p = tmp.path().join(name);
        git(&["init", "-q", p.to_str().unwrap()]);
        git(&["-C", p.to_str().unwrap(), "remote", "add", "origin", url]);
    }
}

/// A process that dies with the test.
struct Kid(Child);

impl Drop for Kid {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_child(what: &str, jobs: &Path, max_jobs: usize, args: &[String]) -> Kid {
    admission::bind_fixture(jobs, max_jobs);
    let child = burrow_test::command(env::current_exe().unwrap())
        .args([
            "--exact",
            "slot::tests::child",
            "--nocapture",
            "--test-threads=1",
        ])
        .args(args)
        .env(CHILD_ENV, what)
        .env(JOBS_ENV, jobs)
        .env(MAX_JOBS_ENV, max_jobs.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Kid(child)
}

// Not a test of its own: what spawn_child asks for, run in the child, which
// stays up (its stdin never closes) so what it holds stays held. Run plain, it
// does nothing.
#[test]
fn child() {
    let Ok(what) = env::var(CHILD_ENV) else {
        return;
    };
    let jobs = env::var(JOBS_ENV).unwrap();
    let max_jobs: usize = env::var(MAX_JOBS_ENV).unwrap().parse().unwrap();
    let mut cfg = config(Path::new(&jobs), max_jobs);
    let mut held = None;
    // A deployed proj to hand over to, saying whether the turn could still be
    // withdrawn when it got it. Written here, where nothing else forks, so no
    // child holds it open for writing as it's run.
    if matches!(what.as_str(), "hand-over" | "stay" | "paused-hand-over") {
        let id = env::args().skip_while(|a| a != "_exec").nth(1).unwrap();
        let stub = cfg.jobs.join("deployed");
        burrow_test::executable(
            &stub,
            format!(
                r#"#!/bin/sh
case $1 in
  _handover_format) echo 1 ;;
  _retry_format) echo 4 ;;
  _exec) if [ -e "{jobs}/$2/1.withdrawable" ]; then echo marked; else echo unmarked; fi >"{jobs}/$2/.handed" && mv "{jobs}/$2/.handed" "{jobs}/$2/handed" ;;
esac
"#
            ),
        );
        cfg.deployed = stub;
        cfg.tools.bash = "sh".into();
        cfg.tools.flock = "true".into();
        if what.starts_with("paused-") {
            cfg.settings.as_mut().unwrap().allowed.clear();
            fs::write(cfg.jobs.join(&id).join("role"), "work").unwrap();
            super::take_engine(&cfg, &id, "1", Class::Normal, true, "claude").unwrap_err();
        } else if what == "hand-over" {
            take(&cfg, &id, "1", Class::Normal, true).unwrap_err();
        } else {
            held = Some(take(&cfg, &id, "1", Class::Normal, false).unwrap());
            publish(&cfg.jobs.join(&id).join("took"), &now().to_string());
        }
    }
    if what == "soon" {
        cfg.max_wait = 4;
    }
    if what == "take" || what == "leave" || what == "soon" {
        let id = env::args().skip_while(|a| a != "_exec").nth(1).unwrap();
        held = Some(take(&cfg, &id, "1", Class::Normal, true).unwrap());
        // Work the turn leaves behind: a sleep in the background of a shell
        // that's gone, so nothing's child, which ignores TERM.
        if what == "leave" {
            let left = cfg.jobs.join(&id).join("left");
            assert!(
                Command::new("sh")
                    .args([
                        "-c",
                        r#"trap '' TERM; sleep 600 </dev/null >/dev/null 2>&1 & echo $! >"$0""#
                    ])
                    .arg(&left)
                    .stdin(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
        }
        publish(&cfg.jobs.join(&id).join("took"), &now().to_string());
    }
    let _ = std::io::stdin().read(&mut [0]);
    drop(held);
}

/// Writes what the child tells the test as a whole file or none: a temp file
/// renamed into place, so a test that sees `path` exist never reads it empty.
fn publish(path: &Path, content: &str) {
    let tmp = path.with_file_name(format!(".{}", path.file_name().unwrap().to_string_lossy()));
    fs::write(&tmp, content).unwrap();
    fs::rename(&tmp, path).unwrap();
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{what}, after 30s"
        );
        sleep(Duration::from_millis(20));
    }
}

fn in_queue(jobs: &Path) -> usize {
    fs::read_dir(jobs.join(".queue")).unwrap().count()
}

/// One process stands in for N waiters, all --pipeline, across three projects:
/// its command line has each one's _exec.
fn line_of_size(tmp: &TempDir, jobs: &Path, n: usize) -> Kid {
    let mut args = Vec::new();
    for i in 0..n {
        let j = format!("job{i}");
        args.extend(["_exec".to_owned(), j.clone(), "1".into(), "normal".into()]);
        fs::create_dir_all(jobs.join(&j)).unwrap();
        let p = ["burrow", "box", "web"][i % 3];
        let project = tmp.path().join(p);
        fs::write(
            jobs.join(&j).join("project"),
            format!("{}\n", project.display()),
        )
        .unwrap();
        File::create(jobs.join(&j).join("pipeline")).unwrap();
        crate::policy::bind(
            &Job::new(&config(jobs, 1), &j),
            crate::policy::Identity::Repository(format!("sam/{p}")),
            crate::policy::Kind::Automated,
        )
        .unwrap();
    }
    let kid = spawn_child("hold", jobs, 1, &args);
    let pid = kid.0.id();
    until("the holder's command line", || {
        fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.windows(5).any(|w| w == b"_exec"))
    });
    for i in 0..n {
        fs::write(
            jobs.join(".queue").join(format!("2-{}-job{i}", 1000 + i)),
            format!("{pid}\n"),
        )
        .unwrap();
    }
    kid
}

// The stand-in git is written and run where nothing else forks: a child forked
// elsewhere in this process while it's open to write would fail its exec.
#[test]
fn a_look_runs_git_once_a_project() {
    let tmp = TempDir::new().unwrap();
    let status = burrow_test::command(env::current_exe().unwrap())
        .args([
            "--exact",
            "slot::tests::counted_look",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BURROW_PROJ_TEST_COUNT", tmp.path())
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn counted_look() {
    let Ok(dir) = env::var("BURROW_PROJ_TEST_COUNT") else {
        return;
    };
    let tmp = TempDir::new_in(dir).unwrap();
    let jobs = jobs_dir(&tmp);
    clones(&tmp);
    let log = tmp.path().join("git.log");
    let stub = tmp.path().join("git");
    burrow_test::executable(
        &stub,
        format!(
            "#!/bin/sh\necho \"$*\" >>{}\nexec git \"$@\"\n",
            log.display()
        ),
    );
    let mut cfg = config(&jobs, 6);
    cfg.tools.git = stub;
    let _holder = line_of_size(&tmp, &jobs, 60);
    let seen = look(&cfg, "none", &Job::new(&cfg, "none"), Class::Normal).unwrap();
    let runs = fs::read_to_string(&log).unwrap().lines().count();
    assert_eq!(runs, 3, "a look's git runs for 3 projects");
    assert_eq!(seen.line.len(), 60);
    assert_eq!(seen.line[0].class, Class::Pipeline, "job0, in burrow");
    assert_eq!(seen.line[2].class, Class::Steward, "job2, in web");
    assert!(seen.line[0].project.ends_with("/burrow"));
}

// Turns that are gone lose their place; a pid that's another's does too.
#[test]
fn a_look_clears_dead_places() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    clones(&tmp);
    let cfg = config(&jobs, 6);
    let _holder = line_of_size(&tmp, &jobs, 2);
    let queue = jobs.join(".queue");
    fs::write(
        queue.join("2-3000-job9"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();
    fs::write(queue.join("2-3001-job8"), "999999999\n").unwrap();
    fs::write(queue.join("2-3002-job7"), "").unwrap();
    let seen = look(&cfg, "none", &Job::new(&cfg, "none"), Class::Normal).unwrap();
    assert_eq!(seen.line.len(), 2);
    assert_eq!(in_queue(&jobs), 2, "dead places stayed");
}

// A taken slot reads as its N.who, or as not known; a free one as free.
#[test]
fn a_look_reads_the_slots() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 6);
    let slots = jobs.join(".slots");
    let (a, b) = (
        File::create(slots.join("1")).unwrap(),
        File::create(slots.join("2")).unwrap(),
    );
    a.try_lock().unwrap();
    b.try_lock().unwrap();
    fs::write(slots.join("1.who"), "normal\t/src/my web\n").unwrap();
    let seen = look(&cfg, "none", &Job::new(&cfg, "none"), Class::Normal).unwrap();
    assert_eq!(
        seen.slots[0],
        Slot::Held {
            class: Some(Class::Normal),
            project: "/src/my web".into()
        }
    );
    assert_eq!(
        seen.slots[1],
        Slot::Held {
            class: None,
            project: "-".into()
        }
    );
    assert_eq!(seen.slots[2], Slot::Free);
    assert!(seen.busy);
    // What it found free it let go of: it's still there for the taking.
    let c = File::create(slots.join("3")).unwrap();
    c.try_lock().unwrap();
    a.unlock().unwrap();
    b.unlock().unwrap();
    c.unlock().unwrap();
    let seen = look(&cfg, "none", &Job::new(&cfg, "none"), Class::Normal).unwrap();
    assert!(seen.slots.iter().all(|s| *s == Slot::Free));
    assert!(!seen.busy);
}

// Who looks: nobody else while the note is fresh, its name always, and everyone
// once it's old, torn or gone, or once they haven't looked in LOOK_EVERY.
#[test]
fn who_looks() {
    let now = 1_000_000;
    let due = |note: &str, me: &str, looked: i64| look_due(Some(note), me, looked, now);
    let note = format!("{now}\t/q/next\n");
    assert!(!due(&note, "/q/other", now), "fresh, naming another");
    assert!(due(&note, "/q/next", now), "fresh, naming it");
    assert!(due(&note, "/q/other", 0), "never looked");
    assert!(
        due(&note, "/q/other", now - LOOK_EVERY),
        "hasn't looked in LOOK_EVERY"
    );
    let two = format!("{now}\t/q/next\t/q/2-1-b\n");
    assert!(due(&two, "/q/2-1-b", now), "named second");
    assert!(due(&two, "/q/next", now), "named first");
    assert!(!due(&two, "/q/2-1", now), "one its name starts");
    assert!(!due(&two, "/q/other", now), "naming two others");
    assert!(!due(&format!("{now}\t\n"), "/q/other", now), "nobody goes");
    assert!(!due(&format!("{now}\n"), "/q/other", now), "nobody goes");
    let old = format!("{}\t/q/next\n", now - NEXT_FRESH);
    assert!(due(&old, "/q/other", now), "an old note");
    let ahead = format!("{}\t/q/next\n", now + 100);
    assert!(due(&ahead, "/q/other", now), "a note from the future");
    assert!(due("12x\n", "/q/other", now), "torn: not a time");
    assert!(
        due(&format!("{now}\t/q/next"), "/q/other", now),
        "torn: no newline yet"
    );
    assert!(due("", "/q/other", now), "an empty note");
    assert!(look_due(None, "/q/other", now, now), "no note");
}

// What pick says becomes the note, every name of it; nothing, a note of nobody.
// A bash turn still in line when a machine switches reads the same note.
#[test]
fn the_note_is_what_pick_said() {
    let tmp = TempDir::new().unwrap();
    let slots = tmp.path();
    let at = now();
    let read = || fs::read_to_string(slots.join(".next")).unwrap();
    note_next(slots, &["/q/a".into(), "/q/b".into()]).unwrap();
    assert_eq!(read(), format!("{at}\t/q/a\t/q/b\n"));
    assert!(look_due(Some(&read()), "/q/a", at, at));
    assert!(look_due(Some(&read()), "/q/b", at, at));
    assert!(!look_due(Some(&read()), "/q/c", at, at));
    note_next(slots, &[]).unwrap();
    assert!(!look_due(Some(&read()), "/q/a", at, at));
}

fn waiter(jobs: &Path, tmp: &TempDir, id: &str, max_jobs: usize) -> Kid {
    waiter_to("take", jobs, tmp, id, max_jobs)
}

fn waiter_to(what: &str, jobs: &Path, tmp: &TempDir, id: &str, max_jobs: usize) -> Kid {
    fs::create_dir_all(jobs.join(id)).unwrap();
    fs::write(
        jobs.join(id).join("project"),
        format!("{}\n", tmp.path().join("web").display()),
    )
    .unwrap();
    crate::policy::bind(
        &Job::new(&config(jobs, max_jobs), id),
        crate::policy::Identity::Repository("sam/web".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    spawn_child(
        what,
        jobs,
        max_jobs,
        &["_exec".into(), id.into(), "1".into(), "normal".into()],
    )
}

fn took(jobs: &Path, id: &str) -> Option<i64> {
    fs::read_to_string(jobs.join(id).join("took"))
        .ok()?
        .parse()
        .ok()
}

/// Waiters joining the line one at a time, so their order is known, all then
/// given time to have looked and found nothing free.
fn waiters(jobs: &Path, tmp: &TempDir, ids: &[&str], max_jobs: usize) -> Vec<Kid> {
    let mut kids = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        kids.push(waiter(jobs, tmp, id, max_jobs));
        until("a waiter's place", || in_queue(jobs) == i + 1);
    }
    sleep(Duration::from_secs(3));
    kids
}

/// How soon a free slot goes to the next in line: a look or two each, a pass
/// apart, however loaded the runner, and well short of LOOK_EVERY, the
/// fallback a waiter the note skips looks again by. A head that took the slot
/// only then, not as it came free, would miss this.
const SOON: Duration = Duration::from_secs(LOOK_EVERY as u64 / 2);

/// Waits for each of `next` to take a slot, within SOON of `freed`, failing the
/// moment any of `behind` takes one instead.
fn only_next_take(jobs: &Path, freed: Instant, next: &[&str], behind: &[&str]) {
    loop {
        for w in behind {
            assert_eq!(took(jobs, w), None, "{w} took a slot ahead of {next:?}");
        }
        if next.iter().all(|w| took(jobs, w).is_some()) {
            return;
        }
        assert!(
            freed.elapsed() < SOON,
            "{next:?} not all in a slot {:?} after it freed",
            freed.elapsed()
        );
        sleep(Duration::from_millis(20));
    }
}

// Whole, with real processes: the line's head takes the free slot as it frees,
// not at a later fallback, with the rest of the line skipping their looks.
#[test]
fn the_head_takes_a_slot_as_it_frees() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let held = File::create(jobs.join(".slots/1")).unwrap();
    held.try_lock().unwrap();
    let _kids = waiters(&jobs, &tmp, &["w0", "w1", "w2", "w3", "w4"], 1);
    let freed = Instant::now();
    held.unlock().unwrap();
    let behind = ["w1", "w2", "w3", "w4"];
    only_next_take(&jobs, freed, &["w0"], &behind);
    for w in behind {
        assert_eq!(took(&jobs, w), None, "{w} took a slot w0 holds");
    }
    until("w0's place goes", || in_queue(&jobs) == 4);
}

// Two slots free at once: both go in a look or two, the next two in line, with
// the note's skipping holding up neither.
#[test]
fn two_free_slots_both_go() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let (a, b) = (
        File::create(jobs.join(".slots/1")).unwrap(),
        File::create(jobs.join(".slots/2")).unwrap(),
    );
    a.try_lock().unwrap();
    b.try_lock().unwrap();
    let _kids = waiters(&jobs, &tmp, &["w0", "w1", "w2", "w3", "w4"], 2);
    let freed = Instant::now();
    a.unlock().unwrap();
    b.unlock().unwrap();
    let behind = ["w2", "w3", "w4"];
    only_next_take(&jobs, freed, &["w0", "w1"], &behind);
    for w in behind {
        assert_eq!(took(&jobs, w), None, "{w} went ahead of the line");
    }
    until("their places go", || in_queue(&jobs) == 3);
}

// All of the line, in the order pick takes them, each with its wait, and only
// read.
#[test]
fn the_line_as_status_shows_it() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    clones(&tmp);
    let mut cfg = config(&jobs, 6);
    cfg.lead_repos = vec!["sam/burrow".into()];
    let _holder = line_of_size(&tmp, &jobs, 4);
    let got = crate::snapshot::Snapshot::take(&cfg, 0).unwrap().in_line();
    let rows: Vec<Vec<&str>> = got
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    let who: Vec<(&str, &str)> = rows.iter().map(|r| (r[0], r[1])).collect();
    assert_eq!(
        who,
        [
            ("job0", "lead"),
            ("job3", "lead"),
            ("job1", "pipeline"),
            ("job2", "steward")
        ]
    );
    assert_eq!(in_queue(&jobs), 4, "it changed the line");
    // Its wait is from when its place was made, not its name's WHEN (the epoch
    // here, as for a job started --since long ago).
    let wait = rows[0][2];
    assert!(wait.starts_with("0m"), "{wait}");
    let (m, s) = wait.strip_suffix('s').unwrap().split_once('m').unwrap();
    assert!(
        m.parse::<i64>().is_ok() && s.len() == 2 && s.parse::<i64>().is_ok(),
        "{wait}"
    );
    assert!(rows[0][3].ends_with("/burrow"));
    // Nobody in line, or no line at all, is nothing to show.
    let none = TempDir::new().unwrap();
    assert!(line(&config(none.path(), 6)).is_empty());
}

// A turn's place: one whose job was started --since a time (the steward's, from
// when its PR was opened) stands from then, ahead of turns that came before it
// but whose work began later, with --first ones ahead of the rest, and the names
// sort that way.
#[test]
fn a_place_dates_from_when_the_work_began() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let place = |id: &str, given: Class| {
        fs::create_dir_all(jobs.join(id)).unwrap();
        entry(&Job::new(&cfg, id), id, given)
    };
    let new = place("new", Class::Normal);
    fs::create_dir_all(jobs.join("old-pr")).unwrap();
    fs::write(jobs.join("old-pr/since"), "1792800000\n").unwrap();
    let old = place("old-pr", Class::Normal);
    let asked = place("asked", Class::First);
    assert_eq!(old, "2-1792800000000000000-old-pr");
    let when = new
        .strip_prefix("2-")
        .unwrap()
        .strip_suffix("-new")
        .unwrap();
    assert_eq!(when.len(), 19, "{new}");
    assert!(when.bytes().all(|b| b.is_ascii_digit()), "{new}");
    let mut names = [new.as_str(), old.as_str(), asked.as_str()];
    names.sort();
    assert_eq!(names, [asked.as_str(), old.as_str(), new.as_str()]);
    assert_eq!(
        place("old-pr", Class::First),
        "1-1792800000000000000-old-pr"
    );
}

// maxWait goes by how long a turn has waited, not by its place's WHEN: one whose
// work began long ago (--since) waits among the normal turns until it has waited
// maxWait itself, then goes among the --first ones from the same WHEN.
#[test]
fn max_wait_goes_by_when_it_came() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let held = File::create(jobs.join(".slots/1")).unwrap();
    held.try_lock().unwrap();
    let since = now() - 7200;
    fs::create_dir_all(jobs.join("late")).unwrap();
    fs::write(jobs.join("late/since"), format!("{since}\n")).unwrap();
    // Before it came, so a slow runner only lengthens what's measured: it goes
    // among the --first ones once a whole-second now() is maxWait (4) past
    // when it came, so more than 3s after this.
    let started = Instant::now();
    let _late = waiter_to("soon", &jobs, &tmp, "late", 1);
    let normal = jobs.join(format!(".queue/2-{since}000000000-late"));
    let first = jobs.join(format!(".queue/1-{since}000000000-late"));
    until("late's place among the normal turns", || normal.exists());
    until("late's place among the --first ones", || first.exists());
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "among the --first ones after {:?}, not maxWait",
        started.elapsed()
    );
}

// A hand-over's place is the job's own, under this pid, and it came when that
// place was made, whatever WHEN its name has.
#[test]
fn a_place_left_by_a_hand_over() {
    let tmp = TempDir::new().unwrap();
    let q = tmp.path();
    fs::write(q.join("2-5000000000-web-1"), "42\n").unwrap();
    fs::write(q.join("1-6000000000-my-web-1"), "42\n").unwrap();
    fs::write(q.join("2-7000000000-web-2"), "43\n").unwrap();
    fs::write(q.join(".2-8000000000-web-3.new"), "44\n").unwrap();
    let made = now() - 600;
    File::options()
        .write(true)
        .open(q.join("2-5000000000-web-1"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(made as u64))
        .unwrap();
    assert_eq!(
        place_left(q, "web-1", 42),
        Some(("2-5000000000-web-1".to_owned(), made))
    );
    assert_eq!(place_left(q, "web-1", 43), None);
    assert_eq!(place_left(q, "web-3", 44), None);
    assert_eq!(place_left(q, "web-9", 42), None);
}

// Who's handed over to: only a proj that isn't this one and prints the same
// format. Scripts are written and run where nothing else forks, as above.
#[test]
fn who_is_handed_over_to() {
    let tmp = TempDir::new().unwrap();
    let status = burrow_test::command(env::current_exe().unwrap())
        .args([
            "--exact",
            "slot::tests::successors",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BURROW_PROJ_TEST_COUNT", tmp.path())
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn successors() {
    let Ok(dir) = env::var("BURROW_PROJ_TEST_COUNT") else {
        return;
    };
    let dir = Path::new(&dir).canonicalize().unwrap();
    let mut cfg = config(&dir, 1);
    let script = |name: &str, body: &str| {
        let p = dir.join(name);
        burrow_test::executable(&p, format!("#!/bin/sh\n{body}\n"));
        p
    };
    let new = script("new", "[ \"$1\" = _handover_format ] && echo 1");
    let other = script("other", "echo 2");
    let older = script("older", "echo 'usage: proj run|reply' >&2; exit 2");
    cfg.me = dir.join("me");
    cfg.deployed = dir.join("nowhere");
    assert_eq!(successor(&cfg), None, "nothing deployed");
    cfg.deployed = new.clone();
    assert_eq!(successor(&cfg).as_ref(), Some(&new));
    cfg.me = new.clone();
    assert_eq!(successor(&cfg), None, "it's this one");
    cfg.me = dir.join("me");
    let link = dir.join("link");
    std::os::unix::fs::symlink(&new, &link).unwrap();
    cfg.deployed = link;
    assert_eq!(successor(&cfg).as_ref(), Some(&new), "its store path");
    cfg.deployed = other;
    assert_eq!(successor(&cfg), None, "another format");
    cfg.deployed = older;
    assert_eq!(successor(&cfg), None, "from before the hand-over");
}

// An --unstick turn takes its own slot, past the rest, and joins no line; only
// another holds it up.
#[test]
fn an_unstick_turn_takes_its_own_slot() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let held = File::create(jobs.join(".slots/1")).unwrap();
    held.try_lock().unwrap();
    fs::create_dir_all(jobs.join("u")).unwrap();
    fs::write(jobs.join("u/project"), "/src/web\n").unwrap();
    fs::write(jobs.join("u/unstick"), "").unwrap();
    admission::bind_fixture(&jobs, 1);
    let slot = take(&cfg, "u", "1", Class::Normal, true).unwrap();
    assert_eq!(
        fs::read_to_string(jobs.join("u/1.slot")).unwrap(),
        "unstick\n"
    );
    assert_eq!(
        fs::read_to_string(jobs.join(".slots/unstick.who")).unwrap(),
        "unstick\t/src/web\n"
    );
    assert_eq!(in_queue(&jobs), 0);
    let another = File::create(jobs.join(".slots/unstick")).unwrap();
    assert!(another.try_lock().is_err(), "the slot isn't held");
    slot.unlock().unwrap();
    held.unlock().unwrap();
}

/// What a test's turn left running, killed however the test ends.
struct Left(Pid);

impl Drop for Left {
    fn drop(&mut self) {
        let _ = kill_process(self.0, Signal::KILL);
    }
}

/// Whether a slot is free, as a waiter would find it. Let go of by unlocking,
/// not by closing: a child another test forks meanwhile shares the file until
/// it execs.
fn free(slot: &Path) -> bool {
    let f = File::create(slot).unwrap();
    let ok = f.try_lock().is_ok();
    if ok {
        f.unlock().unwrap();
    }
    ok
}

/// Job w0's lock, held as proj withdraw would hold it. Let go of by unlocking,
/// as [`free`] says.
fn job_lock(jobs: &Path) -> File {
    fs::create_dir_all(jobs.join("w0")).unwrap();
    let lock = File::create(jobs.join("w0/lock")).unwrap();
    lock.try_lock().unwrap();
    lock
}

// A turn says it has its slot (N.slot, proj state's running) only under its
// job's lock, which proj withdraw looks and stops under: with that held, the
// head of the line takes the free slot and waits to say so.
#[test]
fn a_turn_says_it_has_its_slot_under_its_jobs_lock() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let lock = job_lock(&jobs);
    let _kid = waiter(&jobs, &tmp, "w0", 1);
    let slot = jobs.join(".slots/1");
    until("w0 takes the free slot", || !free(&slot));
    sleep(Duration::from_secs(2));
    assert!(!jobs.join("w0/1.slot").exists(), "said so under the lock");
    assert!(jobs.join("w0/1.withdrawable").exists());
    assert_eq!(took(&jobs, "w0"), None);
    lock.unlock().unwrap();
    until("w0 says so", || took(&jobs, "w0").is_some());
    assert_eq!(fs::read_to_string(jobs.join("w0/1.slot")).unwrap(), "1\n");
}

// An --unstick turn the same, in the slot of its own it takes.
#[test]
fn an_unstick_turn_says_so_under_its_jobs_lock_too() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let lock = job_lock(&jobs);
    fs::write(jobs.join("w0/unstick"), "").unwrap();
    let _kid = waiter(&jobs, &tmp, "w0", 1);
    let slot = jobs.join(".slots/unstick");
    until("w0 takes its slot", || slot.exists() && !free(&slot));
    sleep(Duration::from_secs(2));
    assert!(!jobs.join("w0/1.slot").exists(), "said so under the lock");
    lock.unlock().unwrap();
    until("w0 says so", || took(&jobs, "w0").is_some());
    assert_eq!(
        fs::read_to_string(jobs.join("w0/1.slot")).unwrap(),
        "unstick\n"
    );
}

// A turn handed over to the deployed proj stops saying it may be withdrawn
// first, under its job's lock, before the compatible successor can take a slot.
#[test]
fn a_turn_handed_over_may_be_withdrawn_no_more() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let lock = job_lock(&jobs);
    let _kid = waiter_to("hand-over", &jobs, &tmp, "w0", 1);
    until("w0 says it may be withdrawn", || {
        jobs.join("w0/1.withdrawable").exists()
    });
    sleep(Duration::from_secs(3));
    let handed = jobs.join("w0/handed");
    assert!(!handed.exists(), "handed over under its job's lock");
    assert!(jobs.join("w0/1.withdrawable").exists());
    lock.unlock().unwrap();
    until("w0 is handed over", || handed.exists());
    assert_eq!(fs::read_to_string(handed).unwrap(), "unmarked\n");
}

// A turn waiting again partway through (refused for usage, turn.rs) isn't
// handed over: the deployed proj would start it afresh. It stays on its own.
#[test]
fn a_turn_under_way_isnt_handed_over() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let _kid = waiter_to("stay", &jobs, &tmp, "w0", 1);
    until("w0 takes its slot", || took(&jobs, "w0").is_some());
    assert!(!jobs.join("w0/handed").exists());
}

/// The machine out of usage until well after the test, as usage.rs keeps it.
fn out_of_usage(jobs: &Path) {
    let until = now() + 3600;
    fs::write(
        jobs.join(crate::usage::LEGACY_FILE),
        format!(r#"{{"until": {until}, "said": "You've hit your monthly spend limit", "job": "x", "at": 1}}"#),
    )
    .unwrap();
}

/// Clear both the v2 hold store and its legacy mirror under the usage lock so
/// a concurrent `usage::remind` cannot resurrect the hold right after removal.
fn clear_usage(jobs: &Path) {
    let _lock = crate::usage::lock(&config(jobs, 1)).unwrap();
    let _ = fs::remove_file(jobs.join(crate::usage::FILE));
    let _ = fs::remove_file(jobs.join(crate::usage::LEGACY_FILE));
}

// Out of usage, no turn takes a slot, free as it is; back, it does.
#[test]
fn out_of_usage_no_turn_takes_a_slot() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    out_of_usage(&jobs);
    let _kid = waiter(&jobs, &tmp, "w0", 1);
    sleep(Duration::from_secs(4));
    assert_eq!(took(&jobs, "w0"), None);
    assert_eq!(in_queue(&jobs), 1, "it keeps its place in line");
    clear_usage(&jobs);
    until("w0 takes its slot", || took(&jobs, "w0").is_some());
}

// An --unstick turn already waiting on the --unstick slot when the turn
// holding it was refused for usage doesn't take it once that lets it go.
#[test]
fn an_unstick_turn_waiting_on_its_slot_waits_out_a_refusal() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let census = File::create(jobs.join(".slots/.admission-lock")).unwrap();
    census.lock().unwrap();
    let held = File::create(jobs.join(".slots/unstick")).unwrap();
    held.try_lock().unwrap();
    fs::create_dir_all(jobs.join("u")).unwrap();
    fs::write(jobs.join("u/project"), "/src/web\n").unwrap();
    fs::write(jobs.join("u/unstick"), "").unwrap();
    let _kid = spawn_child(
        "take",
        &jobs,
        1,
        &["_exec".into(), "u".into(), "1".into(), "normal".into()],
    );
    sleep(Duration::from_secs(2));
    out_of_usage(&jobs);
    held.unlock().unwrap();
    sleep(Duration::from_secs(4));
    assert_eq!(took(&jobs, "u"), None);
    assert!(!jobs.join("u/1.slot").exists());
    clear_usage(&jobs);
    until("u takes its slot", || took(&jobs, "u").is_some());
}

// A slot stays with what its turn left running: with the turn's process
// killed and the work it left (detached, and deaf to TERM) still up, no
// waiter can take it; once that's gone, it's free. A numbered slot and the
// --unstick one alike.
#[test]
fn a_slot_stays_with_what_its_turn_left() {
    for (id, slot) in [("t", "1"), ("u", "unstick")] {
        let tmp = TempDir::new().unwrap();
        let jobs = jobs_dir(&tmp);
        fs::create_dir_all(jobs.join(id)).unwrap();
        fs::write(jobs.join(id).join("project"), "/src/web\n").unwrap();
        if slot == "unstick" {
            fs::write(jobs.join(id).join("unstick"), "").unwrap();
        }
        let turn = spawn_child(
            "leave",
            &jobs,
            1,
            &["_exec".into(), id.into(), "1".into(), "normal".into()],
        );
        until("the turn takes its slot", || took(&jobs, id).is_some());
        let pid: i32 = fs::read_to_string(jobs.join(id).join("left"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let left = Left(Pid::from_raw(pid).unwrap());
        let slot = jobs.join(".slots").join(slot);
        drop(turn);
        kill_process(left.0, Signal::TERM).unwrap();
        sleep(Duration::from_millis(500));
        assert!(
            !free(&slot),
            "{id}: the slot went with its turn while what it left still runs"
        );
        drop(left);
        until("the slot frees once what was left is gone", || free(&slot));
    }
}

#[test]
fn a_job_with_known_unstick_keeps_the_unstick_slot_when_its_schedule_is_unreadable() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let job = crate::job::Job::new(&cfg, "u");
    fs::create_dir_all(jobs.join("u")).unwrap();
    fs::write(jobs.join("u/project"), "/src/web\n").unwrap();
    admission::bind_fixture(&jobs, 1);
    crate::ask::ensure(&job).unwrap();
    fs::write(crate::ask::host_path(&job, "schedule"), "{not json").unwrap();

    let _slot = super::take_with_unstick(&cfg, "u", "1", Class::Normal, false, true).unwrap();
    assert_eq!(
        fs::read_to_string(jobs.join("u/1.slot")).unwrap(),
        "unstick\n"
    );
}

#[test]
fn an_unreadable_schedule_without_known_unstick_fails_slot_admission() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let job = crate::job::Job::new(&cfg, "j");
    fs::create_dir_all(jobs.join("j")).unwrap();
    fs::write(jobs.join("j/project"), "/src/web\n").unwrap();
    admission::bind_fixture(&jobs, 1);
    crate::ask::ensure(&job).unwrap();
    fs::write(crate::ask::host_path(&job, "schedule"), "{not json").unwrap();

    let err = super::take_with_unstick(&cfg, "j", "1", Class::Normal, false, false).unwrap_err();
    assert!(
        err.to_string().contains("couldn't read the job's schedule"),
        "{err}"
    );
    assert!(!jobs.join("j/1.slot").exists());
}

#[test]
fn unreadable_pipeline_waiter_preserves_pipeline_reservation_in_look() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 3);
    cfg.pipeline_slots = 1;
    cfg.max_jobs_per_project = 2;
    fs::create_dir_all(jobs.join("pipe")).unwrap();
    fs::create_dir_all(jobs.join("ord")).unwrap();
    fs::write(jobs.join("pipe/project"), "/src/pipe\n").unwrap();
    fs::write(jobs.join("ord/project"), "/src/ord\n").unwrap();
    admission::bind_fixture(&jobs, 3);

    fs::create_dir_all(jobs.join(".slots")).unwrap();
    fs::create_dir_all(jobs.join(".queue")).unwrap();
    let slot1 = File::create(jobs.join(".slots/1")).unwrap();
    slot1.try_lock().unwrap();
    fs::write(jobs.join(".slots/1.who"), "normal\t/src/other\n").unwrap();

    let pipe_kid = spawn_child(
        "hold",
        &jobs,
        1,
        &["_exec".into(), "pipe".into(), "1".into(), "normal".into()],
    );
    let pipe_pid = pipe_kid.0.id();
    until("the pipeline waiter's command line", || {
        fs::read(format!("/proc/{pipe_pid}/cmdline"))
            .is_ok_and(|c| c.windows(5).any(|w| w == b"_exec"))
    });
    fs::write(jobs.join(".queue/0-100-pipe"), format!("{pipe_pid}\n")).unwrap();

    let pipe_job = Job::new(&cfg, "pipe");
    crate::ask::ensure(&pipe_job).unwrap();
    fs::write(crate::ask::host_path(&pipe_job, "schedule"), "{not json").unwrap();

    let ord_queue = jobs.join(".queue/2-200-ord");
    fs::write(&ord_queue, format!("{}\n", std::process::id())).unwrap();

    let ord_job = Job::new(&cfg, "ord");
    let seen = super::look(&cfg, "2-200-ord", &ord_job, Class::Normal).unwrap();
    assert!(
        seen.line
            .iter()
            .any(|w| w.name == "0-100-pipe" && w.class == Class::Pipeline),
        "{:?}",
        seen.line
    );
    let picked = crate::pick::pick_budget(&cfg, &seen.slots, &seen.line, 1);
    let selected: Vec<&str> = picked
        .iter()
        .map(|&(i, _)| seen.line[i].name.as_str())
        .collect();
    assert_eq!(selected, vec!["0-100-pipe"]);

    fs::remove_file(jobs.join(".queue/0-100-pipe")).unwrap();
    fs::create_dir_all(jobs.join("bad")).unwrap();
    fs::write(jobs.join("bad/project"), "/src/bad\n").unwrap();
    admission::bind_fixture(&jobs, 3);
    let bad_kid = spawn_child(
        "hold",
        &jobs,
        1,
        &["_exec".into(), "bad".into(), "1".into(), "normal".into()],
    );
    let bad_pid = bad_kid.0.id();
    until("the unreadable non-pipeline waiter's command line", || {
        fs::read(format!("/proc/{bad_pid}/cmdline"))
            .is_ok_and(|c| c.windows(5).any(|w| w == b"_exec"))
    });
    fs::write(jobs.join(".queue/2-100-bad"), format!("{bad_pid}\n")).unwrap();

    let bad_job = Job::new(&cfg, "bad");
    crate::ask::ensure(&bad_job).unwrap();
    fs::write(crate::ask::host_path(&bad_job, "schedule"), "{not json").unwrap();

    let err = match super::look(&cfg, "2-200-ord", &ord_job, Class::Normal) {
        Err(e) => e,
        Ok(_) => panic!("expected unreadable non-pipeline schedule to fail look"),
    };
    assert!(
        err.to_string().contains("couldn't read job bad's schedule"),
        "{err}"
    );
}

mod reset;
mod usage;

mod admission;

mod github;

mod retained;
