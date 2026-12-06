//! An issue's worker is held under its key (`enrollment::job_key`): a pass
//! that started one and failed to record it joins it on the next pass, and
//! never starts a second on the same issue; one the inbox stopped (parked)
//! lets the key go, so relabelling still starts a fresh job, and so does
//! forgetting its repo, even while the old worker is at work. A key binds
//! its job's whole start (`job_keys`): a start retried on the issue as it
//! was joins its job, and one on the issue changed, in its text or in
//! labels that route it otherwise, stops it and starts afresh, for a worker
//! and a sorting job alike.
use super::parking_tests::{fixture, on_github};
use super::sorting_tests::{Box, issue};
use crate::inbox::record::files;
use crate::job::Job;
use crate::read;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

/// The label that hands an issue to an engine, as the fixture's inbox has it.
fn engine_label(b: &Box) -> String {
    let labels = &b.cfg.inbox.as_ref().unwrap().labels;
    labels.keys().next().expect("an engine label").clone()
}

fn listed(b: &Box, n: u64, more: &[&str]) -> Value {
    let label = engine_label(b);
    let labels: Vec<&str> = more.iter().copied().chain([label.as_str()]).collect();
    let mut value = issue(n, "sam", &labels);
    value["repository_url"] = json!("https://api.github.com/repos/sam/box");
    value["created_at"] = json!("2026-01-01T00:00:00Z");
    value["state"] = json!("open");
    value
}

/// systemd as far as proj's jobs can tell, unit by unit: each turn
/// launched is a line of `launches` (its unit's name), and runs until it's
/// stopped (a line of `stopped`). Gives `launches`.
fn units(b: &Box) -> PathBuf {
    let (launches, stopped) = (b.path("launches"), b.path("stopped"));
    burrow_test::executable(
        &b.cfg.tools.systemd_run,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in --unit=*) echo \"${{a#--unit=}}\" >>'{}';; esac; done\n",
            launches.display()
        ),
    );
    burrow_test::executable(
        &b.cfg.tools.systemctl,
        format!(
            "#!/bin/sh\nu=\nfor a in \"$@\"; do case \"$a\" in proj-*.service) u=$a;; esac; done\ncase \" $* \" in *' stop '*|*' kill '*) [ -z \"$u\" ] || echo \"$u\" >>'{s}'; exit 0;; esac\nif [ -n \"$u\" ] && grep -qxF \"$u\" '{l}' 2>/dev/null && ! grep -qxF \"$u\" '{s}' 2>/dev/null; then\ncase \"$*\" in *is-active*) exit 0;; *LoadState*) echo loaded;; *ActiveState*) echo active;; esac\nelse\ncase \"$*\" in *is-active*) exit 3;; *LoadState*) echo not-found;; *ActiveState*) echo inactive;; esac\nfi\n",
            l = launches.display(),
            s = stopped.display()
        ),
    );
    launches
}

/// The jobs proj has, but the fixture's own: each worker started.
fn workers(b: &Box) -> Vec<String> {
    let mut ids: Vec<String> = fs::read_dir(&b.cfg.jobs)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|id| !id.starts_with('.') && id != "j1")
        .collect();
    ids.sort();
    ids
}

#[test]
fn a_pass_that_couldnt_record_its_worker_joins_it_on_the_next() {
    let b = fixture();
    let launches = units(&b);
    let snapshot = listed(&b, 9, &[]);
    on_github(&b, &snapshot);
    let record = b.cfg.inbox.as_ref().unwrap().state.join("sam_box-9");
    // Where the pass records its worker can't be made: the error comes
    // after the worker started.
    fs::write(&record, "").unwrap();
    let mut pass = b.pass();
    assert!(
        pass.new_issues("sam/box", std::slice::from_ref(&snapshot))
            .is_err()
    );
    let launched = || {
        fs::read_to_string(&launches)
            .unwrap_or_default()
            .lines()
            .count()
    };
    assert_eq!(launched(), 1);
    let started = workers(&b);
    let [id] = &started[..] else {
        panic!("{started:?}")
    };
    // The next pass can record it, and joins the worker at work.
    fs::remove_file(&record).unwrap();
    pass.new_issues("sam/box", &[snapshot]).unwrap();
    assert_eq!(workers(&b), started, "a second worker started");
    assert_eq!(launched(), 1, "a second turn launched");
    assert_eq!(read(&record.join("job")).as_deref(), Some(id.as_str()));
}

#[test]
fn a_keyed_worker_parked_and_relabelled_is_a_fresh_job() {
    let b = fixture();
    let launches = units(&b);
    let ready = listed(&b, 9, &[]);
    on_github(&b, &ready);
    b.pass()
        .new_issues("sam/box", std::slice::from_ref(&ready))
        .unwrap();
    let record = b.cfg.inbox.as_ref().unwrap().state.join("sam_box-9");
    let first = read(&record.join("job")).expect("a worker recorded");
    assert!(Job::new(&b.cfg, &first).at_work().unwrap());
    // Parked: the inbox stops it, and with it what held its key.
    let parked = listed(&b, 9, &["later"]);
    on_github(&b, &parked);
    b.pass()
        .jobs("sam/box", "box", std::slice::from_ref(&parked))
        .unwrap();
    let old = Job::new(&b.cfg, &first);
    assert!(old.turn("1", "stopped").exists());
    assert!(!old.at_work().unwrap(), "a parked worker still at work");
    // Relabelled: a fresh job, under the same key, never the parked one.
    let relabelled = listed(&b, 9, &["ready"]);
    on_github(&b, &relabelled);
    b.pass().new_issues("sam/box", &[relabelled]).unwrap();
    let fresh = read(&record.join("job")).expect("a fresh worker recorded");
    assert_ne!(fresh, first, "the parked worker was joined");
    assert_eq!(workers(&b).len(), 2);
    let launched = fs::read_to_string(&launches).unwrap();
    assert_eq!(launched.lines().count(), 2, "{launched}");
    assert_eq!(Job::new(&b.cfg, &fresh).turns().as_deref(), Some("1"));
}

#[test]
fn a_worker_whose_dir_was_removed_is_taken_up_afresh() {
    let b = fixture();
    units(&b);
    let ready = listed(&b, 9, &[]);
    on_github(&b, &ready);
    b.pass()
        .new_issues("sam/box", std::slice::from_ref(&ready))
        .unwrap();
    let record = b.cfg.inbox.as_ref().unwrap().state.join("sam_box-9");
    let first = read(&record.join("job")).expect("a worker recorded");
    // Its turn over and its unit gone, its dir removed by hand (not pruned):
    // the key it held is no one's, and the issue gets a job of its own.
    let old = Job::new(&b.cfg, &first);
    fs::write(b.path("stopped"), format!("{}\n", old.unit())).unwrap();
    fs::remove_dir_all(&old.dir).unwrap();
    for _ in 0..2 {
        let mut pass = b.pass();
        pass.jobs("sam/box", "box", std::slice::from_ref(&ready))
            .unwrap();
        pass.new_issues("sam/box", std::slice::from_ref(&ready))
            .unwrap();
    }
    let again = read(&record.join("job")).expect("a fresh worker recorded");
    assert_ne!(again, first);
    assert!(Job::new(&b.cfg, &again).dir.is_dir());
}

#[test]
fn a_forgotten_repos_issue_is_a_fresh_job_while_its_old_one_is_at_work() {
    let b = fixture();
    let launches = units(&b);
    let ready = listed(&b, 9, &[]);
    on_github(&b, &ready);
    b.pass()
        .new_issues("sam/box", std::slice::from_ref(&ready))
        .unwrap();
    let state = b.cfg.inbox.as_ref().unwrap().state.clone();
    let record = state.join("sam_box-9");
    let first = read(&record.join("job")).expect("a worker recorded");
    // Others' keys, one of a like name, and one the same repo's triage held.
    let keys = b.cfg.jobs.join(".keys");
    for (name, to) in [
        ("inbox+issue+sam+boxer+9+0123456789abcdef", "x1"),
        ("fix+sam+box+9", "x2"),
        ("inbox+triage+sam+box+3+0123456789abcdef", "x3"),
    ] {
        std::os::unix::fs::symlink(to, keys.join(name)).unwrap();
    }
    // Forgotten (as another spelling has it): the old worker is the
    // steward's to stop, and still at work, but it's not this issue's.
    super::forget(&b.cfg, &state, "SAM/Box").unwrap();
    assert!(Job::new(&b.cfg, &first).at_work().unwrap());
    b.pass().new_issues("sam/box", &[ready]).unwrap();
    let fresh = read(&record.join("job")).expect("a fresh worker recorded");
    assert_ne!(fresh, first, "the forgotten repo's worker was joined");
    assert_eq!(workers(&b).len(), 2);
    let launched = fs::read_to_string(&launches).unwrap();
    assert_eq!(launched.lines().count(), 2, "{launched}");
    let held = |name: &str| fs::read_link(keys.join(name)).ok();
    assert_eq!(under(&b, "inbox+issue+sam+box+9+"), [fresh]);
    let other = "inbox+issue+sam+boxer+9+0123456789abcdef";
    assert_eq!(held(other), Some(PathBuf::from("x1")));
    assert_eq!(held("fix+sam+box+9"), Some(PathBuf::from("x2")));
    assert_eq!(held("inbox+triage+sam+box+3+0123456789abcdef"), None);
}

/// The jobs held under the keys whose names start `prefix`.
fn under(b: &Box, prefix: &str) -> Vec<String> {
    let mut ids: Vec<String> = fs::read_dir(b.cfg.jobs.join(".keys"))
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .map(|e| {
            fs::read_link(e.path())
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    ids.sort();
    ids
}

fn launched(launches: &std::path::Path) -> usize {
    fs::read_to_string(launches)
        .unwrap_or_default()
        .lines()
        .count()
}

/// How an issue changes between a start and its retry.
const CHANGES: [&str; 2] = ["edited", "relabelled"];

/// `issue` changed `how`: its text edited, or `label` put on it, its text
/// the same.
fn change(how: &str, label: &str, issue: &mut Value) {
    if how == "edited" {
        issue["body"] = json!("do this instead");
    } else {
        issue["labels"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": label}));
    }
}

#[test]
fn a_worker_started_for_its_issue_as_it_was_is_stopped_for_one_started_for_it_now() {
    for how in CHANGES {
        let b = fixture();
        let launches = units(&b);
        let asked = listed(&b, 9, &[]);
        on_github(&b, &asked);
        let record = b.cfg.inbox.as_ref().unwrap().state.join("sam_box-9");
        fs::write(&record, "").unwrap();
        // Started, its record unwritten, then retried as it was: joined.
        for _ in 0..2 {
            let mut pass = b.pass();
            assert!(
                pass.new_issues("sam/box", std::slice::from_ref(&asked))
                    .is_err()
            );
        }
        let started = workers(&b);
        let [first] = &started[..] else {
            panic!("{how}: {started:?}")
        };
        assert_eq!(launched(&launches), 1, "{how}: a retry launched another");
        // Changed before the next pass, which can record its worker: the
        // one started for it as it was is no one's, and is stopped, not
        // joined. The label is the steward's stuck issue's: another role,
        // in no line.
        let mut now = asked.clone();
        change(how, "stuck", &mut now);
        on_github(&b, &now);
        fs::remove_file(&record).unwrap();
        b.pass()
            .new_issues("sam/box", std::slice::from_ref(&now))
            .unwrap();
        let fresh = read(&record.join("job")).expect(how);
        assert_ne!(
            &fresh, first,
            "{how}: the worker started for it as it was was joined"
        );
        let old = Job::new(&b.cfg, first);
        assert!(
            !old.at_work().unwrap(),
            "{how}: two workers at work on one issue"
        );
        assert!(old.turn("1", "stopped").exists(), "{how}");
        assert_eq!(launched(&launches), 2, "{how}");
        assert_eq!(
            under(&b, "inbox+issue+sam+box+9+"),
            std::slice::from_ref(&fresh),
            "{how}"
        );
        let handed = b.pass().input("sam/box", &now).unwrap();
        assert_eq!(
            files::input(&record).unwrap(),
            handed,
            "{how}: its record, as it was"
        );
        if how == "relabelled" {
            assert_eq!(
                handed,
                b.pass().input("sam/box", &asked).unwrap(),
                "its text changed"
            );
            let role = crate::job::Request::load(&Job::new(&b.cfg, &fresh))
                .unwrap()
                .role;
            assert_eq!(role.as_deref(), Some("stuck"), "routed by its labels");
        }
    }
}

#[test]
fn a_sorting_start_retried_joins_its_job_unless_the_issue_changed() {
    for how in CHANGES {
        let b = fixture();
        let launches = units(&b);
        let mut asked = issue(9, "sam", &[]);
        asked["repository_url"] = json!("https://api.github.com/repos/sam/box");
        on_github(&b, &asked);
        let sorting = b.cfg.inbox.as_ref().unwrap().state.join(".triage");
        fs::create_dir_all(&sorting).unwrap();
        let record = sorting.join("sam_box-9");
        // Where the pass records its sorting job can't be made, though
        // nothing is there to say it's being sorted: the error comes after
        // the start.
        std::os::unix::fs::symlink(b.path("nowhere"), &record).unwrap();
        assert!(
            b.pass()
                .triage("sam/box", std::slice::from_ref(&asked))
                .is_err()
        );
        let started = workers(&b);
        let [first] = &started[..] else {
            panic!("{how}: {started:?}")
        };
        // Retried on the issue as it was: the job at work is joined.
        assert!(
            b.pass()
                .triage("sam/box", std::slice::from_ref(&asked))
                .is_err()
        );
        assert_eq!(
            workers(&b),
            started,
            "{how}: a second sorting job on one issue"
        );
        assert_eq!(launched(&launches), 1, "{how}");
        // Retried once the issue changed: its verdict would be on the issue
        // as it was, so it's stopped, and the issue sorted as it stands. The
        // label is one it isn't sorted by, which its task lists all the same.
        let mut now = asked.clone();
        change(how, "bug", &mut now);
        on_github(&b, &now);
        fs::remove_file(&record).unwrap();
        b.pass()
            .triage("sam/box", std::slice::from_ref(&now))
            .unwrap();
        let fresh = read(&record.join("job")).expect(how);
        assert_ne!(
            &fresh, first,
            "{how}: the job started for it as it was was joined"
        );
        let old = Job::new(&b.cfg, first);
        assert!(
            !old.at_work().unwrap(),
            "{how}: the stale sorting job is still at work"
        );
        assert!(old.turn("1", "stopped").exists(), "{how}");
        assert_eq!(launched(&launches), 2, "{how}");
        assert_eq!(
            under(&b, "inbox+triage+sam+box+9+"),
            std::slice::from_ref(&fresh),
            "{how}"
        );
        let handed = b.pass().input("sam/box", &now).unwrap();
        assert_eq!(
            files::input(&record).unwrap(),
            handed,
            "{how}: its record, as it was"
        );
    }
}
