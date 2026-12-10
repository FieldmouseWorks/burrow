use super::{
    Fail, Job, New, find, fs, id_name, key_lock, kick_name, reply, reply_answer, run, sandbox,
    since_time, start, start_job,
};

#[test]
fn id_names() {
    for (project, name) in [
        ("web", "web"),
        ("my.repo", "my.repo"),
        (".github", "dot.github"),
        ("..x", "dot..x"),
        (".-x", "dot.-x"),
        ("-x", "dot-x"),
    ] {
        assert_eq!(id_name(project), name, "{project}");
    }
}

// Use child processes so inherited systemd environments cannot race with
// other tests. Reaching project validation proves CLI admission succeeded,
// without launching a real job or contacting systemd. A machine unit's run
// needs a role, then a key it joins by (#1609); a shell's or a job's needs
// neither, unless it's machinery (--pipeline, --owned), which needs the key.
#[test]
fn starts_need_a_role_from_units_and_a_key_from_the_machine() {
    const CHILD: &str = "PROJ_ROLELESS_START_TEST";
    const ROLE: &str = "proj run from a machine unit needs --role NAME";
    if let Ok(context) = std::env::var(CHILD) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = keyed(tmp.path(), "not-found");
        let keyed_flags = ["--key", "flaky/1", "--join"];
        // Its flags; what refuses it from a shell or a job, and from a unit.
        let starts: [(Vec<&str>, Option<&str>, Option<&str>); 8] = [
            (vec![], None, Some(ROLE)),
            (vec!["--role", "flaky"], None, Some(UNKEYED)),
            (
                vec!["--role", "flaky", "--key", "flaky/1"],
                None,
                Some(UNKEYED),
            ),
            (
                [&["--role", "flaky"][..], &keyed_flags].concat(),
                None,
                None,
            ),
            (vec!["--pipeline"], Some(UNKEYED), Some(ROLE)),
            (
                vec!["--pipeline", "--role", "flaky", "--key", "flaky/1"],
                Some(UNKEYED),
                Some(UNKEYED),
            ),
            (
                vec!["--owned", "--kick", "starter", "--role", "flaky"],
                Some(UNKEYED),
                Some(UNKEYED),
            ),
            (
                [&["--pipeline", "--role", "flaky"][..], &keyed_flags].concat(),
                None,
                None,
            ),
        ];
        for (flags, from_shell, from_unit) in starts {
            let job = context == "proj-project-123.service";
            let machine = context != "shell" && !job;
            let refused = if machine { from_unit } else { from_shell };
            let args: Vec<String> = flags
                .into_iter()
                .chain(["missing-project", "task"])
                .map(str::to_owned)
                .collect();
            let fail = run(&cfg, false, &args).unwrap_err();
            if let Some(why) = refused {
                assert_eq!(fail.code, 2, "{context}: {:?}", fail.say);
                assert_eq!(fail.say.as_deref(), Some(why), "{context}: {args:?}");
                assert!(!cfg.jobs.exists());
                continue;
            }
            assert_eq!(fail.code, 1);
            assert_eq!(
                fail.say,
                Some(format!(
                    "no such project: {}/missing-project",
                    cfg.projects.display()
                ))
            );
            assert!(!cfg.jobs.exists(), "no job created by validation");
        }
        return;
    }
    for unit in [
        None,
        Some("proj-project-123.service"),
        Some("advisory-watch.service"),
        Some("proj-inbox.service"),
    ] {
        let mut child = burrow_test::command(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "cmd::run::tests::starts_need_a_role_from_units_and_a_key_from_the_machine",
                "--nocapture",
            ])
            .env(CHILD, unit.unwrap_or("shell"))
            .env_remove("INVOCATION_ID")
            .env_remove("SYSTEMD_EXEC_PID");
        if let Some(unit) = unit {
            child
                .env("INVOCATION_ID", "0123456789abcdef0123456789abcdef")
                .env("SYSTEMD_EXEC_PID", "123");
            if unit == "proj-project-123.service" {
                child.env("PROJ_JOB", "project-123");
            } else if unit == "proj-inbox.service" {
                child.env("PROJ_JOB", "");
            }
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{unit:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn since_times() {
    for ok in ["1792800000", "2000000000", "1000000000"] {
        assert!(since_time(ok, 2000000000), "{ok}");
    }
    for bad in [
        "",
        "0",
        "soon",
        "179280000",
        "17928000000",
        "0792800000",
        "179280000x",
        "-792800000",
        "2000000001",
    ] {
        assert!(!since_time(bad, 2000000000), "{bad}");
    }
}

#[test]
fn kicks() {
    for ok in [
        "autoland",
        "proj-watch",
        "autoland/o/r",
        "proj-inbox/Sam/my.repo_x-1",
    ] {
        assert!(kick_name(ok), "{ok}");
    }
    for bad in ["", "Autoland", "a/b", "a/b/c/d", "a//c", "a/b/", "a b"] {
        assert!(!kick_name(bad), "{bad}");
    }
}

/// A config on `tmp`'s jobs and projects, whose systemctl says each
/// unit's LoadState is `load`, and that none is active.
fn keyed(tmp: &std::path::Path, load: &str) -> crate::config::Config {
    let ctl = tmp.join(format!("systemctl-{load}"));
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3 ;; *LoadState*) echo {load} ;; esac\n"
    );
    burrow_test::executable(&ctl, script);
    let mut v = crate::config::tests::example();
    v["jobs"] = tmp.join("jobs").to_str().unwrap().into();
    v["projects"] = tmp.join("projects").to_str().unwrap().into();
    v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
    serde_json::from_value(v).unwrap()
}

/// `key` held by job `id` (one that has started a turn, with `turns`), as
/// a start of `task` in project `p` with no setting but the key took it.
fn hold(tmp: &std::path::Path, key: &str, id: &str, turns: bool) {
    held_untold(tmp, key, id, turns);
    let starts = tmp.join("jobs/.keys/.starts");
    std::fs::create_dir_all(&starts).unwrap();
    let start = New::default().fingerprint("p", "task");
    std::fs::write(starts.join(key.replace('/', "+")), format!("{start}\n")).unwrap();
}

/// [`hold`], as a proj that kept no start took it.
fn held_untold(tmp: &std::path::Path, key: &str, id: &str, turns: bool) {
    let jobs = tmp.join("jobs");
    std::fs::create_dir_all(jobs.join(".keys")).unwrap();
    std::fs::create_dir_all(jobs.join(id)).unwrap();
    if turns {
        std::fs::write(jobs.join(id).join("turns"), "1\n").unwrap();
    }
    std::os::unix::fs::symlink(id, jobs.join(".keys").join(key.replace('/', "+"))).unwrap();
}

// A key finds the job holding it once that job has started a turn, or
// its unit is loaded; one that never started lets the key go. None in
// a jobs dir that isn't there yet, and what can't be read fails.
#[test]
fn a_key_finds_its_job() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    assert_eq!(find(&cfg, "k").unwrap(), None);
    hold(tmp.path(), "a/k", "a", true);
    hold(tmp.path(), "b/k", "b", false);
    assert_eq!(find(&cfg, "a/k").unwrap().as_deref(), Some("a"));
    assert_eq!(find(&cfg, "b/k").unwrap(), None);
    let link = |k: &str| std::fs::symlink_metadata(tmp.path().join("jobs/.keys").join(k));
    assert!(link("b+k").is_err(), "its key goes");
    assert!(tmp.path().join("jobs/b").exists(), "its record stays");
    let loaded = keyed(tmp.path(), "loaded");
    hold(tmp.path(), "c/k", "c", false);
    assert_eq!(find(&loaded, "c/k").unwrap().as_deref(), Some("c"));
    std::fs::write(tmp.path().join("jobs/.keys/d+k"), "d").unwrap();
    assert!(find(&cfg, "d/k").is_err(), "a key that isn't a link");
    let mute = keyed(tmp.path(), "");
    hold(tmp.path(), "e/k", "e", false);
    assert!(find(&mute, "e/k").is_err(), "a systemd that can't say");
    assert!(link("e+k").is_ok(), "and the key is kept");
    // A job whose dir was removed by hand, not pruned, holds its key only
    // while its unit is loaded; once that's gone, the key is no one's.
    hold(tmp.path(), "f/k", "f", true);
    std::fs::remove_dir_all(tmp.path().join("jobs/f")).unwrap();
    assert_eq!(find(&loaded, "f/k").unwrap().as_deref(), Some("f"));
    assert_eq!(find(&cfg, "f/k").unwrap(), None);
    assert!(link("f+k").is_err(), "its key goes");
    assert!(!tmp.path().join("jobs/f").exists(), "and nothing's made");
}

// A key is judged and let go under its own lock: one a starter takes
// over meanwhile, for a job that has started, is that job's, and stays.
#[test]
fn a_key_is_judged_under_its_own_lock() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    hold(tmp.path(), "k", "p-1", false);
    std::fs::create_dir_all(tmp.path().join("jobs/p-2")).unwrap();
    std::fs::write(tmp.path().join("jobs/p-2/turns"), "1\n").unwrap();
    let held = key_lock(&cfg, "k").unwrap();
    let finder = {
        let cfg = cfg.clone();
        std::thread::spawn(move || find(&cfg, "k").unwrap())
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    let link = tmp.path().join("jobs/.keys/k");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("p-2", &link).unwrap();
    drop(held);
    assert_eq!(finder.join().unwrap().as_deref(), Some("p-2"));
    assert!(std::fs::symlink_metadata(&link).is_ok(), "and it keeps it");
}

// A key is taken under its own lock too: a starter waits out a judgment
// under way, and finds the job that took the key over meanwhile.
#[test]
fn a_key_is_taken_under_its_own_lock() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    hold(tmp.path(), "k", "p-1", false);
    std::fs::create_dir_all(tmp.path().join("jobs/p-2")).unwrap();
    std::fs::write(tmp.path().join("jobs/p-2/turns"), "1\n").unwrap();
    let held = key_lock(&cfg, "k").unwrap();
    let starter = {
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            let new = New {
                key: Some("k".into()),
                ..New::default()
            };
            start_job(&cfg, &new, "p", "task").unwrap_err().say
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    let link = tmp.path().join("jobs/.keys/k");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink("p-2", &link).unwrap();
    drop(held);
    assert_eq!(
        starter.join().unwrap().as_deref(),
        Some("proj run: p-2 has the key k")
    );
    assert_eq!(std::fs::read_link(&link).unwrap().to_str(), Some("p-2"));
}

// A job still starting, its starter holding its lock, is waited for:
// what finds its key once the lock goes is the job, turn and all.
#[test]
fn a_start_under_way_is_waited_for() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    hold(tmp.path(), "k", "p-1", false);
    let job = crate::job::Job::new(&cfg, "p-1");
    let held = job.lock().unwrap();
    let finder = {
        let cfg = cfg.clone();
        std::thread::spawn(move || find(&cfg, "k").unwrap())
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    job.set_turns(1).unwrap();
    drop(held);
    assert_eq!(finder.join().unwrap().as_deref(), Some("p-1"));
}

// A key a started job has is refused, before any job is made; one a job
// that never started had is taken over.
#[test]
fn a_key_a_job_has_is_refused() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    hold(tmp.path(), "k", "p-1", true);
    let new = New {
        key: Some("k".into()),
        ..New::default()
    };
    let fail = start_job(&cfg, &new, "p", "task").unwrap_err();
    assert_eq!(
        (fail.code, fail.say.as_deref()),
        (1, Some("proj run: p-1 has the key k"))
    );
    let jobs: Vec<_> = std::fs::read_dir(tmp.path().join("jobs"))
        .unwrap()
        .collect();
    assert_eq!(jobs.len(), 2, "p-1 and .keys, no new job");
    let bad = New {
        key: Some("a b".into()),
        ..New::default()
    };
    assert_eq!(start_job(&cfg, &bad, "p", "task").unwrap_err().code, 2);
    hold(tmp.path(), "j", "p-2", false);
    let new = New {
        key: Some("j".into()),
        ..New::default()
    };
    // Its turn can't start here (no systemd-run), but the key is its.
    assert!(start_job(&cfg, &new, "p", "task").is_err());
    let held = std::fs::read_link(tmp.path().join("jobs/.keys/j")).unwrap();
    assert!(held.to_str() != Some("p-2") && held.to_str().unwrap().starts_with("p-"));
}

/// `keyed`, but its systemctl says every unit is active: a job with a turn
/// and no outcome is queued, at work.
fn keyed_active(tmp: &std::path::Path) -> crate::config::Config {
    let ctl = tmp.join("systemctl-active");
    burrow_test::executable(
        &ctl,
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 0 ;; *LoadState*) echo loaded ;; esac\n",
    );
    let mut cfg = keyed(tmp, "not-found");
    cfg.tools.systemctl = ctl;
    cfg
}

// With --join, a key whose job is still at work (queued through a usage
// hold, say) is that job's: the run says its id and starts nothing
// (#1211). Without it, the same key is refused.
#[test]
fn a_run_joins_the_job_at_work_under_its_key() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed_active(tmp.path());
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    hold(tmp.path(), "update/build-inputs/nixpkgs", "p-1", true);
    let joining = New {
        key: Some("update/build-inputs/nixpkgs".into()),
        join: true,
        ..New::default()
    };
    assert_eq!(start_job(&cfg, &joining, "p", "task").unwrap(), "p-1");
    assert_eq!(start_job(&cfg, &joining, "p", "task").unwrap(), "p-1");
    let jobs: Vec<_> = std::fs::read_dir(tmp.path().join("jobs"))
        .unwrap()
        .collect();
    assert_eq!(jobs.len(), 2, "p-1 and .keys, no new job");
    let refused = New {
        join: false,
        ..joining
    };
    assert_eq!(
        start_job(&cfg, &refused, "p", "task")
            .unwrap_err()
            .say
            .as_deref(),
        Some("proj run: p-1 has the key update/build-inputs/nixpkgs")
    );
}

// A key's job whose turn is over but that holds something open (an await)
// is still at work, and joined; once it holds nothing, a run with --join
// takes the key for a job of its own, and without --join it's refused.
#[test]
fn a_key_whose_job_ended_goes_to_the_next_run_that_joins() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    hold(tmp.path(), "k", "p-1", true);
    std::fs::write(tmp.path().join("jobs/p-1/1.outcome"), "done\n").unwrap();
    // Its turn over, but awaiting a PR, which resumes it: still at work,
    // and joined.
    std::fs::write(tmp.path().join("jobs/p-1/await"), "o/r#5\t1800000000\t\n").unwrap();
    let p1 = crate::job::Job::new(&cfg, "p-1");
    assert!(p1.at_work().unwrap());
    let joining = New {
        key: Some("k".into()),
        join: true,
        ..New::default()
    };
    assert_eq!(start_job(&cfg, &joining, "p", "task").unwrap(), "p-1");
    std::fs::remove_file(tmp.path().join("jobs/p-1/await")).unwrap();
    assert!(!p1.at_work().unwrap());
    let refused = New {
        key: Some("k".into()),
        ..New::default()
    };
    assert_eq!(start_job(&cfg, &refused, "p", "task").unwrap_err().code, 1);
    // Its turn can't start here (no systemd-run), but the key is its,
    // and so is the start that took it: made otherwise than p-1's.
    let joining = New {
        first: true,
        ..joining
    };
    let _ = start_job(&cfg, &joining, "p", "task");
    let held = std::fs::read_link(tmp.path().join("jobs/.keys/k")).unwrap();
    assert!(held.to_str() != Some("p-1") && held.to_str().unwrap().starts_with("p-"));
    let start = std::fs::read_to_string(tmp.path().join("jobs/.keys/.starts/k")).unwrap();
    assert_eq!(start.trim_end(), joining.fingerprint("p", "task"));
}

// A run --join with nothing to join by is refused before anything starts.
#[test]
fn join_needs_a_key() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let fail = run(&cfg, false, &args(&["--join", "p", "task"])).unwrap_err();
    assert_eq!(fail.code, 2);
}

const UNKEYED: &str = "proj run: work the machine starts (--pipeline, --owned, or from a machine unit) needs --key KEY --join, so a retried start joins the job it started";

// Work the machine starts, whoever starts it, is refused without a key it
// joins by, before any job is made: on the pipeline, owned by its starter,
// or the inbox's own (#1609). With both, it goes on. `proj run`'s flags
// are held to it too (starts_need_a_role_from_units_and_a_key_from_the_machine).
#[test]
fn machinery_needs_a_key_it_joins_by() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    let kicked = || vec!["starter".to_owned()];
    let machinery = [
        New {
            pipeline: true,
            ..New::default()
        },
        New {
            owned: true,
            kicks: kicked(),
            ..New::default()
        },
        New {
            inbox_issue: true,
            ..New::default()
        },
        New {
            usage_kind: Some("person".into()),
            ..New::default()
        },
    ];
    for new in machinery {
        for (key, join) in [(None, false), (None, true), (Some("k/1"), false)] {
            let unkeyed = New {
                key: key.map(str::to_owned),
                join,
                ..new.clone()
            };
            let fail = start_job(&cfg, &unkeyed, "p", "task").unwrap_err();
            assert_eq!(
                (fail.code, fail.say.as_deref()),
                (2, Some(UNKEYED)),
                "{unkeyed:?}"
            );
            assert!(!tmp.path().join("jobs").exists(), "{unkeyed:?}");
        }
        // Keyed and joining, it's made (its turn can't start here: no
        // systemd-run), and holds its key.
        let keyed = New {
            key: Some("k/1".into()),
            join: true,
            ..new.clone()
        };
        let _ = start_job(&cfg, &keyed, "p", "task");
        let held = std::fs::read_link(tmp.path().join("jobs/.keys/k+1")).unwrap();
        assert!(held.to_str().unwrap().starts_with("p-"), "{new:?}");
        std::fs::remove_dir_all(tmp.path().join("jobs")).unwrap();
    }
    // Work a person starts needs none.
    let _ = start_job(&cfg, &New::default(), "p", "task");
    assert!(tmp.path().join("jobs").exists());
}

// A starter whose start went through, and that failed after it (its record
// unwritten, its id lost), starts again under the same key: it joins the
// job it started, which is at work, and nothing else is made.
/// proj in `tmp`, with project `p`, where a turn launches (a line of the
/// file it gives), and from then systemd has its unit running.
fn launching(tmp: &std::path::Path) -> (crate::config::Config, std::path::PathBuf) {
    let mut cfg = keyed(tmp, "not-found");
    std::fs::create_dir_all(tmp.join("projects/p")).unwrap();
    let launches = tmp.join("launches");
    let run_fake = tmp.join("systemd-run");
    burrow_test::executable(
        &run_fake,
        format!("#!/bin/sh\necho >>'{}'\n", launches.display()),
    );
    let ctl = tmp.join("systemctl-launched");
    burrow_test::executable(
        &ctl,
        format!(
            "#!/bin/sh\nif [ -e '{}' ]; then\ncase \"$*\" in *is-active*) exit 0 ;; *LoadState*) echo loaded ;; *ActiveState*) echo active ;; esac\nelse\ncase \"$*\" in *is-active*) exit 3 ;; *LoadState*) echo not-found ;; *ActiveState*) echo inactive ;; esac\nfi\n",
            launches.display()
        ),
    );
    cfg.tools.systemd_run = run_fake;
    cfg.tools.systemctl = ctl;
    (cfg, launches)
}

#[test]
fn a_start_retried_after_an_error_past_it_joins_the_job_it_started() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (cfg, launches) = launching(tmp.path());
    let machinery = New {
        pipeline: true,
        key: Some("fix/sam/box/7/abc".into()),
        join: true,
        ..New::default()
    };
    let id = start_job(&cfg, &machinery, "p", "task").unwrap();
    let launched = || std::fs::read_to_string(&launches).unwrap_or_default().len();
    assert_eq!(launched(), 1);
    assert!(Job::new(&cfg, &id).at_work().unwrap());
    assert_eq!(start_job(&cfg, &machinery, "p", "task").unwrap(), id);
    assert_eq!(launched(), 1, "a second turn launched");
    let jobs: Vec<_> = std::fs::read_dir(tmp.path().join("jobs"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| !n.to_string_lossy().starts_with('.'))
        .collect();
    assert_eq!(jobs, [std::ffi::OsString::from(&id)], "a second job made");
}

#[test]
fn question_state_follows_resume_source_and_only_successful_starts() {
    for source in ["operator", "issue-author", "update", "watcher", "cutoff"] {
        for succeeds in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = keyed(tmp.path(), "not-found");
            cfg.tools.systemd_run = if succeeds { "true" } else { "false" }.into();
            let job = Job::new(&cfg, "j1");
            fs::create_dir_all(&job.dir).unwrap();
            crate::policy::bind(
                &job,
                crate::policy::Identity::Local,
                crate::policy::Kind::Manual,
            )
            .unwrap();
            job.set_turns(1).unwrap();
            fs::write(job.path("session"), "s1\n").unwrap();
            fs::write(job.turn("1", "end"), "ask\n").unwrap();
            fs::write(job.path("open-question"), "ask\n").unwrap();
            if source == "cutoff" {
                fs::write(
                    job.turn("1", "jsonl"),
                    "{\"type\":\"system\",\"session_id\":\"s1\"}\n",
                )
                .unwrap();
            } else {
                fs::write(job.turn("1", "outcome"), "done\n").unwrap();
            }
            let result = match source {
                "operator" => {
                    crate::cmd::dispatch(&cfg, &["reply".into(), "j1".into(), "answer".into()])
                }
                "issue-author" => reply_answer(&cfg, "j1", "answer", true),
                "update" => reply(&cfg, "j1", "update", true, None),
                "cutoff" => reply(&cfg, "j1", "retry", true, Some("1")),
                "watcher" => {
                    let _held = job.lock().unwrap();
                    start(&cfg, "j1", "watcher update", false).map_err(|e| Fail::new(1, e))
                }
                _ => unreachable!(),
            };
            assert_eq!(result.is_ok(), succeeds, "{source}: {result:?}");
            let answered = matches!(source, "operator" | "issue-author") && succeeds;
            assert_eq!(
                job.path("question-answered-through").exists(),
                answered,
                "{source}, succeeds={succeeds}"
            );
            assert_eq!(
                job.path("open-question").exists(),
                !answered,
                "{source}, succeeds={succeeds}"
            );
            assert_eq!(
                job.turns().as_deref(),
                Some(if succeeds { "2" } else { "1" })
            );
            let response = crate::cmd::declaration_tests::response(&cfg, "j1", "ask");
            assert_eq!(
                response.contains("with your question"),
                answered,
                "{source}: {response}"
            );
            if succeeds {
                let prompt = fs::read_to_string(job.path("prompt.2")).unwrap();
                assert_eq!(
                    prompt.contains("Do not repeat the question"),
                    !answered,
                    "{source}: {prompt}"
                );
            } else {
                assert_eq!(
                    fs::read_to_string(job.path("open-question")).unwrap(),
                    "ask\n"
                );
                assert!(!job.path("prompt.2").exists());
            }
        }
    }
}

#[path = "tests/shared.rs"]
mod shared;

/// A `--vm` job's sandbox is made for the engine its route runs a sandboxed
/// turn on (`agent new PROJECT --engine E`), and its request records both
/// the sandbox and that engine, which its turns then keep to.
#[test]
fn a_jobs_sandbox_is_made_for_its_routed_engine_and_recorded() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg: crate::config::Config =
        serde_json::from_value(crate::config::tests::example()).unwrap();
    cfg.jobs = tmp.path().join("jobs");
    cfg.host_state = Some(tmp.path().join("host"));
    crate::config::tests::set(&mut cfg, tmp.path(), &["role work claude-api"]);
    let calls = tmp.path().join("agent-calls");
    let agent = tmp.path().join("agent");
    burrow_test::executable(
        &agent,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\necho web-7\n",
            calls.display()
        ),
    );
    let job = Job::new(&cfg, "web-job");
    fs::create_dir_all(&job.dir).unwrap();
    let mut request = crate::job::Request {
        project: "/projects/web".into(),
        role: Some("work".into()),
        ..Default::default()
    };
    request.save(&job).unwrap();
    sandbox(
        &cfg,
        agent.to_str().unwrap(),
        &job,
        "web",
        &mut request,
        &crate::policy::Identity::Local,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&calls).unwrap(),
        "new web --engine claude-api\n"
    );
    let recorded = crate::job::Request::load(&job).unwrap();
    assert_eq!(recorded.agent.as_deref(), Some("web-7"));
    assert_eq!(recorded.agent_engine.as_deref(), Some("claude-api"));
}

/// Helper: install a fixture plugin into `cfg`'s settings with `models_json`.
fn install_run_plugin(
    tmp: &std::path::Path,
    cfg: &mut crate::config::Config,
    engine: &str,
    models_json: &str,
) {
    use burrow_github::Author;
    use burrow_settings::plugins::{OwnerAuth, sha256_file};
    let bwrap = tmp.join("fake-bwrap");
    if !bwrap.exists() {
        burrow_test::executable(
            &bwrap,
            r#"#!/bin/sh
set -eu
target=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --ro-bind) if [ "$3" = "/plugin/bin" ]; then target="$2"; fi; shift 3 ;;
    --ro-bind-try|--setenv) shift 3 ;;
    --tmpfs|--proc|--dev|--chdir) shift 2 ;;
    --unshare-all|--die-with-parent|--new-session|--clearenv) shift ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
exec env -i PATH="/bin:/usr/bin" "$target"
"#,
        );
    }
    let first_model = serde_json::from_str::<Vec<serde_json::Value>>(models_json)
        .unwrap()
        .first()
        .and_then(|m| m["id"].as_str())
        .map(|m| format!(r#""{m}""#))
        .unwrap_or_else(|| "null".into());
    let src = tmp.join(format!("{engine}-fixture"));
    burrow_test::executable(
        &src,
        format!(
            r#"#!/bin/sh
set -eu
IFS= read -r req || true
case "$req" in
  *'"kind":"describe"'*)
    printf '%s\n' '{{"contract":"conary-plugin v1","by":{{"engine":"{engine}","session":null}},"kind":"describe","versions":["conary-plugin v1","conary-plugin v2","conary-plugin v3","conary-plugin v4","conary-plugin v5"],"kinds":[],"v2_kinds":["job"],"v4_kinds":[],"models":{models_json},"capabilities":{{"sandbox":"none","network":false,"devices":[],"mcp":false}},"meters":[]}}'
    ;;
  *)
    printf '%s\n' '{{"contract":"conary-plugin v5","by":{{"engine":"{engine}","session":null}},"execution":{{"model":{first_model},"effort":null,"context":{{"kind":"fresh"}}}},"kind":"job","summary":"ok","next":{{"step":"done"}}}}'
    ;;
esac
"#
        ),
    );
    let hash = sha256_file(&src).unwrap();
    let systemd_run = tmp.join("fake-systemd-run");
    if !systemd_run.exists() {
        burrow_test::executable(&systemd_run, "#!/bin/sh\nexit 0\n");
    }
    cfg.tools.systemd_run = systemd_run;
    let settings = cfg.settings.as_mut().unwrap();
    settings.overlay = tmp.join("settings/overlay.json");
    settings.engines = vec!["claude".into(), "claude-api".into()];
    settings.owners = vec![Author {
        login: "sam".into(),
        id: 42,
    }];
    settings.plugins_dir = Some(tmp.join("settings/plugins"));
    settings.plugin_fallback = Some("claude".into());
    settings.plugin_sandbox = Some(bwrap);
    let auth = OwnerAuth {
        id: 42,
        login: "sam".into(),
        actor: "host:id:42:sam".into(),
    };
    settings
        .command_as(
            &auth,
            &[
                "plugin",
                "install",
                engine,
                "release",
                src.to_str().unwrap(),
                "1.0.0",
                &hash,
            ]
            .map(String::from),
        )
        .unwrap();
}

/// `proj run` rejects model-effort pairs that are not offered together by an
/// installed plugin, and rejects effort-without-model on a multi-model plugin.
#[test]
fn proj_run_validates_per_model_effort_pairs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = keyed(tmp.path(), "not-found");
    cfg.host_state = Some(tmp.path().join("host"));
    fs::create_dir_all(cfg.projects.join("demo")).unwrap();
    install_run_plugin(
        tmp.path(),
        &mut cfg,
        "third",
        r#"[{"id":"m1","efforts":["low"]},{"id":"m2","efforts":["high"]}]"#,
    );

    // Cross-model effort pair (m1 with m2's effort "high") is rejected up front.
    let bad_pair = New {
        engine: Some("third".into()),
        model: Some("m1".into()),
        effort: Some("high".into()),
        local_work: true,
        ..Default::default()
    };
    let fail = start_job(&cfg, &bad_pair, "demo", "task").unwrap_err();
    assert_eq!(fail.code, 2, "{:?}", fail.say);
    assert!(
        fail.say.as_deref().unwrap_or_default().contains("m1"),
        "{:?}",
        fail.say
    );

    // Effort without model on a multi-model plugin is rejected up front.
    let missing_model = New {
        engine: Some("third".into()),
        effort: Some("low".into()),
        local_work: true,
        ..Default::default()
    };
    let fail = start_job(&cfg, &missing_model, "demo", "task").unwrap_err();
    assert_eq!(fail.code, 2, "{:?}", fail.say);
    assert!(
        fail.say
            .as_deref()
            .unwrap_or_default()
            .contains("requires a model"),
        "{:?}",
        fail.say
    );

    // Valid (m1, low) pair passes validation and creates the job.
    let ok = New {
        engine: Some("third".into()),
        model: Some("m1".into()),
        effort: Some("low".into()),
        local_work: true,
        ..Default::default()
    };
    let id = start_job(&cfg, &ok, "demo", "task").unwrap();
    let recorded = crate::job::Request::load(&Job::new(&cfg, &id)).unwrap();
    assert_eq!(recorded.engine.as_deref(), Some("third"));
    assert_eq!(recorded.model.as_deref(), Some("m1"));
    assert_eq!(recorded.effort.as_deref(), Some("low"));
}

/// `proj run` validates `--model` and `--effort` against the job's effective
/// route engine, taking repository-scoped routes and live meter hops into
/// account.
#[test]
fn proj_run_validates_against_repo_scoped_and_live_hopped_route_engine() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = keyed(tmp.path(), "not-found");
    cfg.host_state = Some(tmp.path().join("host"));
    cfg.tools.git = "git".into();
    cfg.meters = Some(tmp.path().join("meters"));
    fs::create_dir_all(cfg.meters.as_ref().unwrap()).unwrap();
    fs::create_dir_all(cfg.projects.join("demo")).unwrap();
    install_run_plugin(
        tmp.path(),
        &mut cfg,
        "third",
        r#"[{"id":"third-m1","efforts":["low"]},{"id":"third-m2","efforts":["high"]}]"#,
    );
    let settings = cfg.settings.as_ref().unwrap();
    settings
        .command(
            &["offer", "claude", "models", "claude-m1"].map(String::from),
            "host",
        )
        .unwrap();
    settings
        .command(&["role", "work", "claude"].map(String::from), "host")
        .unwrap();
    settings
        .command(&["role", "work@sam/box", "third"].map(String::from), "host")
        .unwrap();

    // Case 1: repo-scoped route (`work@sam/box -> third`).
    assert_repo_scoped_run_validation(&cfg);

    // Case 2: live meter hop (`work` routes `claude over 80 third`, with
    // `claude` at 90% and `third` at 10% so turn startup selects `third`).
    assert_live_hop_run_validation(&cfg);
}

fn assert_repo_scoped_run_validation(cfg: &crate::config::Config) {
    // A claude-only model must be rejected because sam/box routes to `third`.
    let wrong_for_repo = New {
        role: Some("work".into()),
        model: Some("claude-m1".into()),
        admission: Some(crate::policy::Identity::Repository("sam/box".into())),
        ..Default::default()
    };
    let fail = start_job(cfg, &wrong_for_repo, "demo", "task").unwrap_err();
    assert_eq!(fail.code, 2, "{:?}", fail.say);
    assert!(
        fail.say.as_deref().unwrap_or_default().contains("third"),
        "{:?}",
        fail.say
    );

    // A valid model-effort pair for `third` must be accepted for sam/box.
    let right_for_repo = New {
        role: Some("work".into()),
        model: Some("third-m1".into()),
        effort: Some("low".into()),
        admission: Some(crate::policy::Identity::Repository("sam/box".into())),
        ..Default::default()
    };
    let id = start_job(cfg, &right_for_repo, "demo", "task").unwrap();
    let req = crate::job::Request::load(&Job::new(cfg, &id)).unwrap();
    assert_eq!(req.model.as_deref(), Some("third-m1"));
    assert_eq!(req.override_engine.as_deref(), Some("third"));

    // Also verify repository resolution from the project's git origin remote
    // when `admission` is not pre-supplied.
    let git_proj = cfg.projects.join("box");
    fs::create_dir_all(&git_proj).unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&git_proj)
        .status()
        .unwrap();
    assert!(status.success());
    let status = std::process::Command::new("git")
        .args(["remote", "add", "origin", "https://github.com/sam/box.git"])
        .current_dir(&git_proj)
        .status()
        .unwrap();
    assert!(status.success());
    let wrong_for_git_repo = New {
        role: Some("work".into()),
        model: Some("claude-m1".into()),
        ..Default::default()
    };
    let fail = start_job(cfg, &wrong_for_git_repo, "box", "task").unwrap_err();
    assert_eq!(fail.code, 2, "{:?}", fail.say);
    assert!(
        fail.say.as_deref().unwrap_or_default().contains("third"),
        "{:?}",
        fail.say
    );
    let right_for_git_repo = New {
        role: Some("work".into()),
        model: Some("third-m1".into()),
        effort: Some("low".into()),
        ..Default::default()
    };
    let id_git = start_job(cfg, &right_for_git_repo, "box", "task").unwrap();
    assert_eq!(
        crate::job::Request::load(&Job::new(cfg, &id_git))
            .unwrap()
            .model
            .as_deref(),
        Some("third-m1")
    );
}

fn assert_live_hop_run_validation(cfg: &crate::config::Config) {
    let settings = cfg.settings.as_ref().unwrap();
    settings
        .command(
            &["role", "work", "claude", "over", "80", "third"].map(String::from),
            "host",
        )
        .unwrap();
    let now = crate::now();
    for (eng, used) in [("claude", 90.0), ("third", 10.0)] {
        fs::write(
            cfg.meters.as_ref().unwrap().join(format!("{eng}.json")),
            serde_json::json!({
                "windows": {"seven_day": {"used": used, "resets_at": now + 86400}},
                "credits": false,
                "read_at": now,
            })
            .to_string(),
        )
        .unwrap();
    }

    // Primary engine's model is rejected because live meters hop to `third`.
    let wrong_for_hop = New {
        role: Some("work".into()),
        model: Some("claude-m1".into()),
        local_work: true,
        ..Default::default()
    };
    let fail = start_job(cfg, &wrong_for_hop, "demo", "task").unwrap_err();
    assert_eq!(fail.code, 2, "{:?}", fail.say);
    assert!(
        fail.say.as_deref().unwrap_or_default().contains("third"),
        "{:?}",
        fail.say
    );

    // Effective hopped engine's model is accepted.
    let right_for_hop = New {
        role: Some("work".into()),
        model: Some("third-m1".into()),
        effort: Some("low".into()),
        local_work: true,
        ..Default::default()
    };
    let id2 = start_job(cfg, &right_for_hop, "demo", "task").unwrap();
    let req2 = crate::job::Request::load(&Job::new(cfg, &id2)).unwrap();
    assert_eq!(req2.model.as_deref(), Some("third-m1"));
    assert_eq!(req2.override_engine.as_deref(), Some("third"));
}

#[test]
fn lower_layers_require_a_configured_system_unit() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    // Keyed and joining, as a unit's run is (starter::check), wherever the
    // test runs.
    let unit = ["--role", "fix", "--key", "fix/1", "--join"];
    for layer in ["train", "proofs", "review"] {
        let args: Vec<String> = unit
            .into_iter()
            .chain(["--layer", layer, "missing-project", "task"])
            .map(str::to_owned)
            .collect();
        let fail = run(&cfg, false, &args).unwrap_err();
        assert_eq!(fail.code, 2, "{layer}: {:?}", fail.say);
        assert_eq!(
            fail.say.as_deref(),
            Some("proj run --layer: only configured system units may assign a layer below jobs")
        );
        assert!(!cfg.jobs.exists(), "{layer}: no job created by validation");
    }
    let args: Vec<String> = unit
        .into_iter()
        .chain(["--layer", "jobs", "missing-project", "task"])
        .map(str::to_owned)
        .collect();
    let fail = run(&cfg, false, &args).unwrap_err();
    assert_eq!(fail.code, 1, "{:?}", fail.say);
    assert_eq!(
        fail.say,
        Some(format!(
            "no such project: {}/missing-project",
            cfg.projects.display()
        ))
    );
    assert!(!cfg.jobs.exists(), "jobs: no job created by validation");
}

// A key is joined only by a start the same as the one that took it: one
// that differs in its project, its task or any setting (its slot, its
// line, its App, its limits, what it's about, its role, its sandbox, its
// layer) is refused while that job is at work, with nothing launched or
// made and the key still that job's.
#[test]
fn a_start_joins_only_the_job_a_start_the_same_as_it_made() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (cfg, launches) = launching(tmp.path());
    let first = New {
        pipeline: true,
        key: Some("fix/sam/box/7/abc".into()),
        join: true,
        ..New::default()
    };
    let id = start_job(&cfg, &first, "p", "task").unwrap();
    assert_eq!(start_job(&cfg, &first, "p", "task").unwrap(), id);
    let launched = || std::fs::read_to_string(&launches).unwrap().lines().count();
    let jobs = || {
        let mut ids: Vec<String> = std::fs::read_dir(tmp.path().join("jobs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        ids.sort();
        ids
    };
    std::fs::create_dir_all(tmp.path().join("projects/q")).unwrap();
    let other = |what: &str, new: New, p: &str, task: &str| {
        let fail = start_job(&cfg, &new, p, task).unwrap_err();
        assert_eq!(fail.code, 1, "{what}: {:?}", fail.say);
        let said = fail.say.unwrap_or_default();
        assert!(said.contains("started otherwise"), "{what}: {said}");
        assert_eq!(launched(), 1, "{what}: launched");
        assert_eq!(jobs(), std::slice::from_ref(&id), "{what}: a job made");
        let held = std::fs::read_link(tmp.path().join("jobs/.keys/fix+sam+box+7+abc")).unwrap();
        assert_eq!(held.to_str(), Some(id.as_str()), "{what}: the key went");
    };
    other("its project", first.clone(), "q", "task");
    other("its task", first.clone(), "p", "task, worded anew");
    let made = |set: fn(&mut New)| {
        let mut new = first.clone();
        set(&mut new);
        new
    };
    for (what, new) in [
        ("its slot", made(|n| n.first = true)),
        ("its line", made(|n| n.unstick = true)),
        ("its App", made(|n| n.app = Some("workers".into()))),
        ("its limit", made(|n| n.limit = Some("5m".into()))),
        (
            "what it's about",
            made(|n| n.link = Some("https://github.com/sam/box/pull/7".into())),
        ),
        ("its kicks", made(|n| n.kicks = vec!["autoland".into()])),
        ("its role", made(|n| n.role = Some("update".into()))),
        ("its sandbox", made(|n| n.vm = true)),
        (
            "its layer",
            made(|n| n.layer = Some(burrow_settings::pipeline::Layer::Proofs)),
        ),
    ] {
        other(what, new, "p", "task");
    }
    assert_eq!(
        start_job(&cfg, &first, "p", "task").unwrap(),
        id,
        "the same, still joined"
    );
    assert_eq!(launched(), 1);
}

// Each of a start's settings, its project and its task is what it is, in
// its own place, whether it's set or not; neither its key nor its join is.
#[test]
fn a_start_is_made_as_every_setting_it_was_given() {
    let base = New::default();
    let made: [fn(&mut New); 24] = [
        |n| n.inbox_issue = true,
        |n| n.task_source = Some("x".into()),
        |n| n.usage_kind = Some("x".into()),
        |n| n.local_work = true,
        |n| n.admission = Some(crate::policy::Identity::Local),
        |n| n.admission = Some(crate::policy::Identity::Repository("x".into())),
        |n| n.vm = true,
        |n| n.first = true,
        |n| n.pipeline = true,
        |n| n.unstick = true,
        |n| n.owned = true,
        |n| n.kicks = vec!["x".into()],
        |n| n.kicks = vec!["x".into(), "x".into()],
        |n| n.limit = Some("x".into()),
        |n| n.limit = Some(String::new()),
        |n| n.idle = Some("x".into()),
        |n| n.link = Some("x".into()),
        |n| n.app = Some("x".into()),
        |n| n.since = Some("x".into()),
        |n| n.engine = Some("x".into()),
        |n| n.model = Some("x".into()),
        |n| n.effort = Some("x".into()),
        |n| n.role = Some("x".into()),
        |n| n.layer = Some(burrow_settings::pipeline::Layer::Jobs),
    ];
    let mut seen = std::collections::HashSet::from([base.fingerprint("p", "t")]);
    assert!(seen.insert(base.fingerprint("q", "t")), "its project");
    assert!(seen.insert(base.fingerprint("p", "u")), "its task");
    for set in made {
        let mut new = New::default();
        set(&mut new);
        assert!(seen.insert(new.fingerprint("p", "t")), "{new:?}");
    }
    let keyed = New {
        key: Some("k".into()),
        join: true,
        ..New::default()
    };
    assert_eq!(keyed.fingerprint("p", "t"), base.fingerprint("p", "t"));
}

// A key a proj that kept no start took is no start's: joined by none
// while its job is at work.
#[test]
fn a_key_taken_with_no_start_kept_is_joined_by_none() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed_active(tmp.path());
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    held_untold(tmp.path(), "k", "p-1", true);
    let joining = New {
        key: Some("k".into()),
        join: true,
        ..New::default()
    };
    let fail = start_job(&cfg, &joining, "p", "task").unwrap_err();
    assert!(
        fail.say
            .as_deref()
            .is_some_and(|s| s.contains("started otherwise")),
        "{:?}",
        fail.say
    );
    let held = std::fs::read_link(tmp.path().join("jobs/.keys/k")).unwrap();
    assert_eq!(held.to_str(), Some("p-1"));
}

#[test]
fn join_existing_checks_held_key_before_creating_temp_job_dir() {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    use std::mem::MaybeUninit;

    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = keyed_active(tmp.path());
    std::fs::create_dir_all(tmp.path().join("projects/p")).unwrap();
    hold(tmp.path(), "k", "p-1", true);

    // Watch jobs/ for any created or removed entries: --join must resolve
    // via the held key before creating or deleting a temporary job dir.
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).unwrap();
    inotify::add_watch(
        &fd,
        &cfg.jobs,
        WatchFlags::CREATE | WatchFlags::DELETE | WatchFlags::MOVED_TO | WatchFlags::MOVED_FROM,
    )
    .unwrap();

    let joining = New {
        key: Some("k".into()),
        join: true,
        ..New::default()
    };
    let joined = start_job(&cfg, &joining, "p", "task");
    let mismatched = start_job(
        &cfg,
        &New {
            first: true,
            ..joining
        },
        "p",
        "task",
    );

    assert_eq!(joined.unwrap(), "p-1");
    let err = mismatched.unwrap_err();
    assert!(
        err.say
            .as_deref()
            .is_some_and(|s| s.contains("started otherwise")),
        "{:?}",
        err.say
    );

    let mut buf = [MaybeUninit::uninit(); 4096];
    let mut events = inotify::Reader::new(&fd, &mut buf);
    assert_eq!(
        events.next().unwrap_err(),
        rustix::io::Errno::AGAIN,
        "join_existing must not create or delete any temporary job dir in jobs/"
    );

    // Sanity check that the watch catches directory creation/removal in jobs/.
    let probe = cfg.jobs.join("probe");
    std::fs::create_dir(&probe).unwrap();
    std::fs::remove_dir(&probe).unwrap();
    assert!(
        events.next().is_ok(),
        "inotify watch should observe entries created in jobs/"
    );
}

fn admitted_cfg(tmp: &std::path::Path) -> (crate::config::Config, std::path::PathBuf) {
    let mut cfg = keyed(tmp, "not-found");
    cfg.tools.systemd_run = "true".into();
    let pipeline = tmp.join("pipeline.json");
    burrow_settings::pipeline::seed(&pipeline, burrow_settings::pipeline::Level::Jobs).unwrap();
    cfg.settings = Some(burrow_settings::Config {
        overlay: tmp.join("overlay.json"),
        pipeline: pipeline.clone(),
        allowed: vec!["sam/box".into()],
        host_roles: crate::config::tests::HOST_ROLES.map(String::from).into(),
        ..Default::default()
    });
    std::fs::create_dir_all(tmp.join("projects/p")).unwrap();
    (cfg, pipeline)
}

#[test]
fn if_admitted_cli_and_policy_refusal_never_creates_job_dir() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (cfg, pipeline) = admitted_cfg(tmp.path());

    // proj reply rejects --if-admitted with exit code 2.
    let args: Vec<String> = ["--if-admitted", "p-1", "hi"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(run(&cfg, true, &args).unwrap_err().code, 2);

    // proj run parses --if-admitted and refuses below the job's layer without creating a job.
    burrow_settings::pipeline::seed(&pipeline, burrow_settings::pipeline::Level::Review).unwrap();
    let cli_args: Vec<String> = [
        "--if-admitted",
        "--role",
        "sweeper",
        "--key",
        "sweep/cli",
        "--join",
        "--local-work",
        "p",
        "task",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let cli_fail = run(&cfg, false, &cli_args).unwrap_err();
    assert_eq!(cli_fail.code, 1);
    assert!(
        cli_fail
            .say
            .as_deref()
            .is_some_and(|s| s.contains("admission denied")),
        "{:?}",
        cli_fail.say
    );
    assert!(!cfg.jobs.exists());
    burrow_settings::pipeline::seed(&pipeline, burrow_settings::pipeline::Level::Jobs).unwrap();

    // if_admitted does not change the start fingerprint (same as join).
    let base = New {
        role: Some("sweeper".into()),
        ..New::default()
    };
    let gated = New {
        if_admitted: true,
        ..base.clone()
    };
    assert_eq!(
        gated.fingerprint("p", "task"),
        base.fingerprint("p", "task")
    );

    // Denied repo: --if-admitted refuses without creating a job dir or key.
    let denied = New {
        role: Some("sweeper".into()),
        admission: Some(crate::policy::Identity::Repository("sam/paused".into())),
        key: Some("sweep/paused".into()),
        join: true,
        if_admitted: true,
        ..New::default()
    };
    let fail = start_job(&cfg, &denied, "p", "task").unwrap_err();
    assert_eq!(fail.code, 1);
    assert!(
        fail.say
            .as_deref()
            .is_some_and(|s| s.contains("admission denied")),
        "{:?}",
        fail.say
    );
    assert!(
        !cfg.jobs.exists(),
        "denied --if-admitted must not create jobs dir"
    );
}

#[test]
fn if_admitted_launches_when_admitted_and_refuses_to_park_on_turn_start() {
    let tmp = tempfile::TempDir::new().unwrap();
    let (cfg, pipeline) = admitted_cfg(tmp.path());

    // Pipeline level below layer: refused without creating any job dir.
    burrow_settings::pipeline::seed(&pipeline, burrow_settings::pipeline::Level::Review).unwrap();
    let allowed_repo = New {
        role: Some("sweeper".into()),
        admission: Some(crate::policy::Identity::Repository("sam/box".into())),
        key: Some("sweep/box".into()),
        join: true,
        if_admitted: true,
        ..New::default()
    };
    let fail = start_job(&cfg, &allowed_repo, "p", "task").unwrap_err();
    assert_eq!(fail.code, 1);
    assert!(
        !cfg.jobs.exists(),
        "below-level --if-admitted must not create jobs dir"
    );

    // Raise pipeline level to Jobs: now admitted, launches without parking.
    burrow_settings::pipeline::seed(&pipeline, burrow_settings::pipeline::Level::Jobs).unwrap();
    let id = start_job(&cfg, &allowed_repo, "p", "task").unwrap();
    assert!(!crate::policy::parked(&Job::new(&cfg, &id)));

    // TOCTOU guard: turn::start_if_admitted directly refuses to park even if
    // policy flips to denied after the job directory exists.
    let race = Job::new(&cfg, "race");
    std::fs::create_dir_all(&race.dir).unwrap();
    crate::job::Request {
        project: tmp.path().join("projects/p").display().to_string(),
        ..Default::default()
    }
    .save(&race)
    .unwrap();
    crate::policy::bind(
        &race,
        crate::policy::Identity::Repository("sam/paused".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    let err = crate::turn::start_if_admitted(&cfg, "race", "task", false).unwrap_err();
    assert!(
        matches!(&err, crate::turn::NotStarted::Refused(e) if e.contains("admission denied")),
        "{err:?}"
    );
    assert!(!crate::policy::parked(&race));
    assert_eq!(race.turns(), None);
}

#[path = "tests/admitted.rs"]
mod admitted;

#[path = "tests/roles.rs"]
mod roles;
