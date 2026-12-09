use super::*;
use crate::waits::{entry_of, is_paused, is_watched};

#[test]
fn queued_automation_reloads_scope_and_explicitly_vacates_sorting() {
    let tmp = TempDir::new().unwrap();
    clones(&tmp);
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 4);
    cfg.projects = tmp.path().to_path_buf();
    let settings = burrow_settings::Config {
        overlay: tmp.path().join("overlay.json"),
        pipeline: burrow_test::pipeline_jobs(),
        allowed: vec!["sam/box".into(), "sam/web".into()],
        pipeline_repos: vec!["sam/box".into()],
        ..Default::default()
    };
    cfg.settings = Some(settings.clone());
    let job = Job::new(&cfg, "queued");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(
        job.path("project"),
        tmp.path().join("web").to_str().unwrap(),
    )
    .unwrap();
    fs::write(job.path("role"), "steward-judged").unwrap();
    assert!(!crate::slot::automation_paused(&cfg, &job));
    settings
        .command(&["pipeline".into(), (now() + 60).to_string()], "test")
        .unwrap();
    assert!(crate::slot::automation_paused(&cfg, &job));
    assert!(cfg.settings_line().contains("paused: sam/burrow, sam/web"));
    crate::policy::bind(
        &job,
        crate::policy::Identity::Repository("sam/web".into()),
        crate::policy::Kind::Sorting,
    )
    .unwrap();
    fs::write(job.path("role"), "triage").unwrap();
    assert!(crate::slot::automation_paused(&cfg, &job));
    fs::write(job.path("role"), "planner").unwrap();
    assert!(crate::slot::automation_paused(&cfg, &job));
    fs::remove_file(job.path("role")).unwrap();
    fs::write(job.path("usage-kind"), "inbox").unwrap();
    assert!(
        crate::slot::automation_paused(&cfg, &job),
        "roleless inbox also pauses"
    );
    fs::write(job.path("role"), "steward-judged").unwrap();
    fs::write(
        job.path("project"),
        tmp.path().join("box").to_str().unwrap(),
    )
    .unwrap();
    assert!(
        crate::slot::automation_paused(&cfg, &job),
        "mutable project metadata cannot replace bound identity"
    );
    crate::policy::bind(
        &job,
        crate::policy::Identity::Repository("sam/box".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    assert!(!crate::slot::automation_paused(&cfg, &job));
    settings
        .command(&["pause".into(), "sam/box".into()], "test")
        .unwrap();
    assert!(crate::slot::automation_paused(&cfg, &job));
}

#[test]
fn a_missing_policy_never_opts_a_repository_in() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = config(&jobs_dir(&tmp), 4);
    cfg.settings = None;
    assert!(cfg.paused("sam/new"));
}

#[test]
fn paused_turns_follow_a_deployed_policy() {
    {
        let mode = "paused-hand-over";
        let tmp = TempDir::new().unwrap();
        clones(&tmp);
        let jobs = jobs_dir(&tmp);
        let _kid = waiter_to(mode, &jobs, &tmp, "paused", 1);
        let handed = jobs.join("paused/handed");
        until("a paused turn follows the deployed policy", || {
            handed.exists()
        });
        assert_eq!(fs::read_to_string(handed).unwrap(), "unmarked\n");
        assert!(!jobs.join("paused/took").exists());
    }
}

pub(super) fn bind_fixture(jobs: &Path, max_jobs: usize) {
    let cfg = config(jobs, max_jobs);
    for entry in fs::read_dir(jobs)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
    {
        let id = entry.file_name().to_string_lossy().into_owned();
        let job = Job::new(&cfg, &id);
        if !crate::policy::path(&job, "admission").exists() {
            let identity =
                crate::policy::identify(&cfg, &crate::pick::project(&job), false, true).unwrap();
            crate::policy::bind(&job, identity, crate::policy::Kind::Automated).unwrap();
        }
    }
}

#[test]
fn unresolved_automation_is_closed_and_local_work_is_explicit() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 4);
    let job = Job::new(&cfg, "unknown");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.path("project"), "/missing/project").unwrap();
    fs::write(job.path("role"), "steward-judged").unwrap();
    assert!(crate::policy::identify(&cfg, "/missing/project", true, false).is_err());
    assert!(crate::policy::denied(&job));
    assert!(!crate::policy::path(&job, "admission").exists());
    let local = crate::policy::identify(&cfg, "/missing/project", true, true).unwrap();
    crate::policy::bind(&job, local, crate::policy::Kind::Automated).unwrap();
    assert!(!crate::policy::denied(&job));
}

#[test]
fn an_emergency_waiter_rechecks_policy_after_its_lock_is_released() {
    let tmp = TempDir::new().unwrap();
    clones(&tmp);
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let held = File::create(jobs.join(".slots/unstick")).unwrap();
    held.lock().unwrap();
    let job = Job::new(&cfg, "u");
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(
        job.path("project"),
        tmp.path().join("web").to_str().unwrap(),
    )
    .unwrap();
    fs::write(job.path("unstick"), "").unwrap();
    let _kid = spawn_child(
        "take",
        &jobs,
        1,
        &["_exec".into(), "u".into(), "1".into(), "normal".into()],
    );
    sleep(Duration::from_secs(2));
    cfg.settings
        .as_ref()
        .unwrap()
        .command(&["pause".into(), "sam/web".into()], "test")
        .unwrap();
    held.unlock().unwrap();
    sleep(Duration::from_secs(3));
    assert!(!job.turn("1", "slot").exists());
    assert_eq!(took(&jobs, "u"), None);
    cfg.settings
        .as_ref()
        .unwrap()
        .command(&["allow".into(), "sam/web".into()], "test")
        .unwrap();
    until("an emergency waiter resumes", || took(&jobs, "u").is_some());
}

#[test]
fn an_unlisted_repository_can_sort_until_explicitly_paused() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let job = Job::new(&cfg, "sorting");
    fs::create_dir_all(&job.dir).unwrap();
    crate::policy::bind(
        &job,
        crate::policy::Identity::Repository("sam/new".into()),
        crate::policy::Kind::Sorting,
    )
    .unwrap();
    assert!(!crate::policy::denied(&job));
    cfg.settings
        .as_ref()
        .unwrap()
        .command(&["pause".into(), "sam/new".into()], "test")
        .unwrap();
    assert!(crate::policy::denied(&job));
}

// A waiter whose repository the settings pause keeps its place but is neither
// in the line status shows nor offered a slot by a look, so it reserves nothing.
#[test]
fn a_paused_waiter_holds_no_place_in_the_line() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    clones(&tmp);
    let mut cfg = config(&jobs, 6);
    let _holder = line_of_size(&tmp, &jobs, 4);
    for j in ["job1", "job2"] {
        fs::write(jobs.join(j).join("role"), "work\n").unwrap();
    }
    cfg.settings
        .as_mut()
        .unwrap()
        .allowed
        .retain(|r| r != "sam/box");
    let got = crate::snapshot::Snapshot::take(&cfg, 0).unwrap().in_line();
    let ids: Vec<&str> = got
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(!ids.contains(&"job1"), "{got}");
    assert!(ids.contains(&"job2"), "{got}");
    let seen = look(&cfg, "none", &Job::new(&cfg, "job0"), Class::Normal).unwrap();
    assert!(seen.line.iter().all(|w| !w.name.ends_with("job1")));
    assert!(seen.line.iter().any(|w| w.name.ends_with("job2")));
    assert_eq!(in_queue(&jobs), 4, "its place is kept");
}

#[test]
fn a_bound_repository_survives_a_lost_origin_and_cannot_change_identity() {
    let tmp = TempDir::new().unwrap();
    clones(&tmp);
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 1);
    let dir = jobs.join("identity");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("project"),
        tmp.path().join("box").to_str().unwrap(),
    )
    .unwrap();
    let job = Job::new(&cfg, "identity");
    assert!(!crate::policy::denied(&job));
    fs::write(dir.join("project"), "/missing/project").unwrap();
    assert!(
        !crate::policy::denied(&job),
        "bound repository survives a lost origin"
    );
    drop(job);
    cfg.settings
        .as_mut()
        .unwrap()
        .allowed
        .retain(|r| r != "sam/box");
    let job = Job::new(&cfg, "identity");
    assert!(
        crate::policy::denied(&job),
        "paused repo with lost origin stays paused"
    );
    fs::write(
        dir.join("project"),
        tmp.path().join("web").to_str().unwrap(),
    )
    .unwrap();
    assert!(
        crate::policy::denied(&job),
        "metadata cannot change the repository"
    );
}

#[test]
fn an_unparsed_nonempty_origin_never_grants_a_local_exemption() {
    let tmp = TempDir::new().unwrap();
    clones(&tmp);
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let project = tmp.path().join("box");
    git(&[
        "-C",
        project.to_str().unwrap(),
        "remote",
        "set-url",
        "origin",
        "https://github.com:443/sam/box.git",
    ]);
    assert!(!matches!(
        crate::policy::identify(&cfg, project.to_str().unwrap(), true, false),
        Ok(crate::policy::Identity::Local)
    ));
}

#[test]
fn legacy_inbox_identity_comes_from_its_host_owned_source() {
    let tmp = TempDir::new().unwrap();
    clones(&tmp);
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let job = Job::new(&cfg, "legacy");
    fs::create_dir_all(&job.dir).unwrap();
    crate::ask::ensure(&job).unwrap();
    fs::write(crate::ask::host_path(&job, "source"), "sam/web#7").unwrap();
    fs::write(
        job.path("project"),
        tmp.path().join("box").to_str().unwrap(),
    )
    .unwrap();
    cfg.settings
        .as_ref()
        .unwrap()
        .command(&["pause".into(), "sam/web".into()], "test")
        .unwrap();
    assert!(
        crate::policy::denied(&job),
        "writable metadata cannot replace trusted legacy source"
    );
}

#[test]
fn restoration_reserves_order_until_the_earlier_worker_registers() {
    {
        let tmp = TempDir::new().unwrap();
        clones(&tmp);
        let jobs = jobs_dir(&tmp);
        let cfg = config(&jobs, 1);
        for (id, order) in [("earlier", "1-1-earlier"), ("later", "2-2-later")] {
            let job = Job::new(&cfg, id);
            fs::create_dir_all(&job.dir).unwrap();
            fs::write(
                job.path("project"),
                tmp.path().join("web").to_str().unwrap(),
            )
            .unwrap();
            job.set_turns(1).unwrap();
            crate::policy::bind(
                &job,
                crate::policy::Identity::Local,
                crate::policy::Kind::Manual,
            )
            .unwrap();
            fs::write(crate::policy::path(&job, "order"), order).unwrap();
            fs::write(crate::policy::path(&job, "restoring"), "reserved").unwrap();
        }
        let later = Job::new(&cfg, "later");
        assert!(crate::policy::earlier_pending(&later));
        let _child = spawn_child(
            "take",
            &jobs,
            1,
            &["_exec".into(), "later".into(), "1".into(), "normal".into()],
        );
        sleep(Duration::from_secs(3));
        assert!(
            !later.path("took").exists(),
            "later restoration overtook unpublished earlier work"
        );
        crate::policy::accepted(&Job::new(&cfg, "earlier")).unwrap();
        until("the registered restoration's slot", || {
            later.path("took").exists()
        });
        assert!(!crate::policy::path(&later, "restoring").exists());
    }
}

#[test]
fn an_unpause_mid_scan_restarts_order_before_resuming_later_work() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 1);
    cfg.tools.systemctl = tmp.path().join("systemctl");
    cfg.tools.systemd_run = tmp.path().join("systemd-run");
    let settings = cfg.settings.as_ref().unwrap();
    settings
        .command(&["allow".into(), "sam/web".into()], "test")
        .unwrap();
    let allowed = tmp.path().join("allowed.json");
    burrow_test::copy_file(&settings.overlay, &allowed);
    settings
        .command(&["pause".into(), "sam/web".into()], "test")
        .unwrap();
    for (id, first, order) in [
        ("earlier", true, "1-1-earlier"),
        ("later", false, "2-2-later"),
    ] {
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        crate::policy::bind(
            &job,
            crate::policy::Identity::Repository("sam/web".into()),
            crate::policy::Kind::Automated,
        )
        .unwrap();
        crate::policy::mark(
            &job,
            "queued",
            first,
            crate::wait::Wait::Policy(crate::wait::Rule::Allowed),
        )
        .unwrap();
        fs::write(crate::policy::path(&job, "order"), order).unwrap();
    }
    // The first job was observed paused. Release while checking its unit,
    // after it has been passed over but before the later job is examined.
    burrow_test::executable(
        &cfg.tools.systemctl,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*ActiveState*proj-earlier.service*) cp '{}' '{}' ;;\nesac\ncase \"$*\" in\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
            allowed.display(),
            settings.overlay.display()
        ),
    );
    let starts = tmp.path().join("starts");
    burrow_test::executable(
        &cfg.tools.systemd_run,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\n",
            starts.display()
        ),
    );
    crate::policy::reconcile(&cfg).unwrap();
    let starts = fs::read_to_string(starts).unwrap();
    let first = starts
        .find("_exec earlier first")
        .expect("earlier worker resumes");
    let later = starts
        .find("_exec later normal")
        .expect("later worker resumes");
    assert!(first < later, "release crossed the ordered scan: {starts}");
}

#[test]
fn a_policy_pass_rewatches_what_the_watchdog_watches_not_every_job() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 1);
    cfg.waits = Some(tmp.path().join("waits.json"));
    cfg.tools.systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &cfg.tools.systemctl,
        "#!/bin/sh\n# As systemd answers for a unit that isn't running.\ncase \"$*\" in\n*is-active*) exit 3 ;;\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
    );
    // Two jobs whose turn failed: one the watchdog watches, and one long
    // done whose wait it settled (on remi, every job since October).
    for id in ["watched", "settled"] {
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("prompt.1"), "work").unwrap();
        crate::policy::bind(
            &job,
            crate::policy::Identity::Local,
            crate::policy::Kind::Manual,
        )
        .unwrap();
    }
    crate::waits::rewatch(&cfg, &["watched"]);
    assert!(is_watched(&cfg, "watched"));
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_watched(&cfg, "watched"));
    assert!(
        entry_of(&cfg, "settled").is_none(),
        "a policy pass put a settled job back in the watch"
    );
    let published: serde_json::Value =
        serde_json::from_slice(&fs::read(cfg.waits.as_ref().unwrap()).unwrap()).unwrap();
    let items: Vec<&String> = published["items"].as_object().unwrap().keys().collect();
    assert_eq!(items, ["watched"]);
}

#[test]
fn a_watch_a_pause_keeps_from_the_watchdog_comes_back_when_its_repo_does() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 1);
    cfg.waits = Some(tmp.path().join("waits.json"));
    cfg.tools.systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &cfg.tools.systemctl,
        "#!/bin/sh\n# As systemd answers for a unit that isn't running.\ncase \"$*\" in\n*is-active*) exit 3 ;;\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
    );
    let settings = cfg.settings.clone().unwrap();
    let say = |words: &[&str]| {
        settings
            .command(
                &words.iter().map(|w| w.to_string()).collect::<Vec<_>>(),
                "test",
            )
            .unwrap()
    };
    say(&["allow", "sam/web"]);
    // A failed turn the watchdog watches, with nothing that parks it (no
    // question, await or retry), and a settled one it doesn't.
    for id in ["failed", "settled"] {
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("prompt.1"), "work").unwrap();
        crate::policy::bind(
            &job,
            crate::policy::Identity::Repository("sam/web".into()),
            crate::policy::Kind::Automated,
        )
        .unwrap();
    }
    crate::waits::rewatch(&cfg, &["failed"]);
    let watched = |id: &str| is_watched(&cfg, id);
    assert!(watched("failed"));
    // A pass while nothing is denied: the jobs denied before there were
    // holds are adopted once, and there are none, so a later pause doesn't
    // take the settled job for one of them.
    crate::policy::reconcile(&cfg).unwrap();
    assert!(jobs.join(".waits-held/.adopted").exists());
    // Paused: shown to the watchdog as paused, never a stall, and not
    // forgotten.
    say(&["pause", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(!watched("failed"));
    assert!(is_paused(&cfg, "failed"));
    // Allowed again: watched again, and the settled job still isn't.
    say(&["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(watched("failed"));
    assert!(!is_paused(&cfg, "failed"));
    assert!(entry_of(&cfg, "settled").is_none());
    // Stopped, it has no wait to keep or give back.
    say(&["pause", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    fs::write(Job::new(&cfg, "failed").turn("1", "stopped"), "").unwrap();
    say(&["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(entry_of(&cfg, "failed").is_none());
}

#[test]
fn a_job_denied_before_there_were_holds_is_watched_when_its_repo_is_allowed() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = watch_config(&tmp, &jobs);
    let settings = cfg.settings.clone().unwrap();
    let say = |w: &[&str]| {
        settings
            .command(&w.iter().map(|w| w.to_string()).collect::<Vec<_>>(), "test")
            .unwrap()
    };
    say(&["allow", "sam/web"]);
    say(&["pause", "sam/web"]);
    // Failed turns: one in a paused repo, whose watch a proj before
    // `.waits-held` dropped with nothing to keep it, and one settled in a
    // repo that's allowed.
    for (id, repo) in [("denied", "sam/web"), ("settled", "sam/api")] {
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("prompt.1"), "work").unwrap();
        crate::policy::bind(
            &job,
            crate::policy::Identity::Repository(repo.into()),
            crate::policy::Kind::Automated,
        )
        .unwrap();
    }
    say(&["allow", "sam/api"]);
    let watched = |id: &str| is_watched(&cfg, id);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(!watched("denied"));
    assert!(
        is_paused(&cfg, "denied"),
        "a job denied before holds existed wasn't shown paused"
    );
    assert!(entry_of(&cfg, "settled").is_none());
    say(&["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(watched("denied"), "allowed again, it wasn't watched");
    assert!(!watched("settled"));
}

fn watch_config(tmp: &TempDir, jobs: &std::path::Path) -> Config {
    let mut cfg = config(jobs, 1);
    cfg.waits = Some(tmp.path().join("waits.json"));
    cfg.tools.systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &cfg.tools.systemctl,
        "#!/bin/sh\n# As systemd answers for a unit that isn't running.\ncase \"$*\" in\n*is-active*) exit 3 ;;\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
    );
    books_policy_wakes(tmp, &mut cfg);
    cfg
}

/// The user's manager books the policy's own one-shots, which a pass that
/// leaves work needs (crate::policy_wake::retry), and starts nothing else.
fn books_policy_wakes(tmp: &TempDir, cfg: &mut Config) {
    cfg.tools.systemd_run = tmp.path().join("systemd-run");
    burrow_test::executable(
        &cfg.tools.systemd_run,
        "#!/bin/sh\ncase \"$*\" in\n*' _policy_wake') exit 0 ;;\nesac\nexit 1\n",
    );
}

fn awaiting<'a>(cfg: &'a Config, id: &'a str, repo: &str) -> Job<'a> {
    let job = Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.path("prompt.1"), "work").unwrap();
    fs::write(job.turn("1", "outcome"), "done").unwrap();
    fs::write(job.turn("1", "end"), "await").unwrap();
    fs::write(job.path("await"), "sam/web#1\t1000\t\n").unwrap();
    crate::policy::bind(
        &job,
        crate::policy::Identity::Repository(repo.into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    job
}

#[test]
fn a_held_watch_survives_a_failed_restore_until_it_is_committed() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = watch_config(&tmp, &jobs);
    let settings = cfg.settings.clone().unwrap();
    let say = |w: &[&str]| {
        settings
            .command(&w.iter().map(|w| w.to_string()).collect::<Vec<_>>(), "test")
            .unwrap()
    };
    say(&["allow", "sam/web"]);
    awaiting(&cfg, "held", "sam/web");
    crate::waits::rewatch(&cfg, &["held"]);
    say(&["pause", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_paused(&cfg, "held"));
    // The restored watch can't be written: it stays paused.
    let blocker = tmp.path().join("waits.json.new");
    fs::create_dir(&blocker).unwrap();
    say(&["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(
        is_paused(&cfg, "held"),
        "the pause went before the watch was written"
    );
    fs::remove_dir(&blocker).unwrap();
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_watched(&cfg, "held"));
}

#[test]
fn a_parked_await_stays_held_until_its_release_is_committed() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = watch_config(&tmp, &jobs);
    let job = awaiting(&cfg, "parked", "sam/web");
    fs::write(
        crate::policy::path(&job, "park"),
        r#"{"state":"done","turn":"1","first":false,"at":1,"wait":"its repository to be allowed"}"#,
    )
    .unwrap();
    // Its repo is allowed: what ends the park came about, and its release
    // is the policy pass's to commit. Watched as released meanwhile, so a
    // release that fails is a stall, never lost.
    crate::waits::rewatch(&cfg, &["parked"]);
    let e = entry_of(&cfg, "parked").unwrap();
    assert!(
        e.waiting.released.is_some() && e.waiting.paused.is_none(),
        "a park whose wait ended wasn't watched as released, so a failed release would lose it: {e:?}"
    );
    // A park from before waits were typed that names none is an orphan:
    // watched, overdue at once, never held quietly (burrow#972).
    fs::write(
        crate::policy::path(&job, "park"),
        r#"{"state":"done","turn":"1","first":false,"at":1}"#,
    )
    .unwrap();
    crate::waits::rewatch(&cfg, &["parked"]);
    let e = entry_of(&cfg, "parked").unwrap();
    assert_eq!((e.item.since, e.item.due), (1.0, 1.0));
    assert!(
        e.waiting.never.is_some() && e.waiting.paused.is_none(),
        "{e:?}"
    );
}

#[test]
fn enabling_the_watchdog_registers_live_work_not_settled_jobs() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = watch_config(&tmp, &jobs);
    // systemd, noting what it was asked: one job's unit is up.
    let asked = tmp.path().join("asked");
    burrow_test::executable(
        &cfg.tools.systemctl,
        format!(
            "#!/bin/sh\necho \"$*\" >>'{}'\ncase \"$*\" in\n*list-units*) echo 'proj-running.service loaded active running proj job' ;;\n*is-active*proj-running.service) exit 0 ;;\n*is-active*) exit 3 ;;\n*ActiveState*proj-running.service) echo active ;;\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
            asked.display()
        ),
    );
    awaiting(&cfg, "live", "sam/web");
    let running = Job::new(&cfg, "running");
    fs::create_dir_all(&running.dir).unwrap();
    running.set_turns(1).unwrap();
    fs::write(running.path("prompt.1"), "work").unwrap();
    fs::write(running.turn("1", "slot"), "1").unwrap();
    fs::write(running.turn("1", "deadline"), "4000000000").unwrap();
    crate::policy::bind(
        &running,
        crate::policy::Identity::Local,
        crate::policy::Kind::Manual,
    )
    .unwrap();
    let settled = Job::new(&cfg, "settled");
    fs::create_dir_all(&settled.dir).unwrap();
    settled.set_turns(1).unwrap();
    fs::write(settled.path("prompt.1"), "work").unwrap();
    // Allowed: one the policy denies is held once the watchdog is there
    // (a_job_denied_before_there_were_holds_is_watched_when_its_repo_is_allowed).
    crate::policy::bind(
        &settled,
        crate::policy::Identity::Local,
        crate::policy::Kind::Manual,
    )
    .unwrap();
    // Nothing was ever published for any (no watchdog then).
    assert!(!cfg.waits.as_ref().unwrap().exists());
    crate::waits::rewatch_all(&cfg);
    assert!(is_watched(&cfg, "live"));
    assert!(is_watched(&cfg, "running"));
    assert!(entry_of(&cfg, "settled").is_none());
    // The units that are up are asked once; a settled job's own never is.
    let asked = fs::read_to_string(&asked).unwrap();
    assert_eq!(asked.matches("list-units").count(), 1, "{asked}");
    assert!(!asked.contains("proj-settled.service"), "{asked}");
}

#[test]
#[expect(clippy::too_many_lines, reason = "legacy test")]
fn enabling_the_watchdog_preserves_watch_eligibility_for_owned_and_refused_work() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = watch_config(&tmp, &jobs);
    let asked = tmp.path().join("asked");
    burrow_test::executable(
        &cfg.tools.systemctl,
        format!(
            "#!/bin/sh\necho \"$*\" >>'{}'\ncase \"$*\" in\n*list-units*) echo 'proj-ownedqueued.service loaded active running'; echo 'proj-ownedrunning.service loaded active running'; echo 'proj-ownedlock.service loaded active running' ;;\n*is-active*proj-ownedqueued.service|*is-active*proj-ownedrunning.service|*is-active*proj-ownedlock.service) exit 0 ;;\n*is-active*) exit 3 ;;\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
            asked.display()
        ),
    );
    let cases = [
        ("ownedqueued", true),
        ("ownedrunning", true),
        ("ownedlock", true),
        ("retry", true),
        ("await-failed", true),
        ("quota-refused", true),
        ("owned-quota-refused", true),
        ("quota-no-await", true),
        ("quota-pending", true),
        ("quota-refusal-only", true),
        ("owned-ended", false),
        ("completed", false),
        ("stopped", false),
        ("settled-failure", false),
    ];
    for (id, _) in cases {
        let job = awaiting(&cfg, id, "sam/web");
        match id {
            "ownedqueued" | "ownedrunning" | "ownedlock" | "retry" => {
                fs::remove_file(job.path("await")).unwrap();
                fs::remove_file(job.turn("1", "outcome")).unwrap();
                if id == "retry" {
                    fs::write(job.turn("1", "retry-migration"), "{}").unwrap();
                } else if id != "ownedqueued" {
                    fs::write(job.turn("1", "slot"), "1").unwrap();
                    fs::write(job.turn("1", "deadline"), "4000000000").unwrap();
                    if id == "ownedlock" {
                        fs::write(job.turn("1", "wait"), "1000\theavy slot").unwrap();
                    }
                }
            }
            "quota-refused" | "owned-quota-refused" | "quota-no-await" | "quota-pending" => {
                fs::write(job.turn("1", "outcome"), "GitHub quota; waiting for reset").unwrap();
                if id == "quota-pending" {
                    fs::write(
                        job.file(crate::record::JobFile::GithubPending),
                        r#"{"targets":["sam/web#1"],"retry_at":2000,"turn":"1"}"#,
                    )
                    .unwrap();
                } else {
                    crate::github_quota::park(&job, 2000).unwrap();
                }
                if matches!(id, "quota-no-await" | "quota-pending") {
                    fs::remove_file(job.path("await")).unwrap();
                }
            }
            "quota-refusal-only" => {
                fs::remove_file(job.path("await")).unwrap();
                fs::write(job.turn("1", "outcome"), "failed").unwrap();
                let mut meter = burrow_github::quota::Meter::new("workers", "sam", 1000);
                meter.retry_at = Some(2000);
                meter
                    .record_public(&job.turn("1", "github-refusals"))
                    .unwrap();
            }
            "await-failed" | "owned-ended" => {
                fs::write(job.turn("1", "outcome"), "failed").unwrap();
            }
            "completed" => {
                fs::write(job.turn("1", "end"), "done").unwrap();
            }
            "stopped" => {
                fs::write(job.turn("1", "stopped"), "").unwrap();
            }
            "settled-failure" => {
                fs::remove_file(job.path("await")).unwrap();
                fs::write(job.turn("1", "outcome"), "failed").unwrap();
            }
            _ => unreachable!(),
        }
        if id.starts_with("owned") {
            let mut request = crate::job::Request::load(&job).unwrap();
            request.owned = true;
            request.save(&job).unwrap();
        }
    }
    // No registry exists on enable, or after disabling and re-enabling.
    for _ in 0..2 {
        let file = cfg.waits.as_ref().unwrap();
        assert!(!file.exists());
        let before = now() as f64;
        crate::waits::rewatch_all(&cfg);
        for (id, watched) in cases {
            let published = entry_of(&cfg, id);
            assert_eq!(published.is_some(), watched, "{id}");
            if let Some(published) = published {
                let published = published.item;
                let job = Job::new(&cfg, id);
                let facts = job.facts().unwrap();
                let expected = crate::waits::job_wait(&cfg, &facts).unwrap();
                if matches!(id, "quota-pending" | "quota-refusal-only") {
                    // No durable start marker: reset facts use observation time.
                    let since = published.since;
                    assert!(since >= before && since <= now() as f64, "{id}");
                } else {
                    assert_eq!(published.since, expected.since, "{id}");
                }
                assert_eq!(published.due, expected.due, "{id}");
                assert_eq!(published.phase, expected.phase, "{id}");
            }
        }
        // Turned off (a pass then has no watch file), its file gone, and on.
        let mut off = cfg.clone();
        off.waits = None;
        assert!(crate::waits::rewatch(&off, &[]));
        fs::remove_file(file).unwrap();
    }
    let asked = fs::read_to_string(asked).unwrap();
    assert_eq!(asked.matches("list-units").count(), 2, "{asked}");
    assert!(
        !asked.contains(&Job::new(&cfg, "settled-failure").unit()),
        "{asked}"
    );
}

/// A denied job whose turn failed, its repo `sam/web` paused.
fn denied_failure(cfg: &Config, id: &str) {
    let job = Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.path("prompt.1"), "work").unwrap();
    crate::policy::bind(
        &job,
        crate::policy::Identity::Repository("sam/web".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
}

fn adoption_cfg(tmp: &TempDir) -> (Config, std::path::PathBuf) {
    let jobs = jobs_dir(tmp);
    let mut cfg = config(&jobs, 1);
    cfg.waits = Some(tmp.path().join("waits.json"));
    cfg.tools.systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &cfg.tools.systemctl,
        "#!/bin/sh\ncase \"$*\" in\n*is-active*) exit 3 ;;\n*ActiveState*) echo inactive ;;\n*LoadState*) echo not-found ;;\nesac\n",
    );
    books_policy_wakes(tmp, &mut cfg);
    (cfg, jobs)
}

fn say(cfg: &Config, words: &[&str]) {
    cfg.settings
        .as_ref()
        .unwrap()
        .command(
            &words.iter().map(|w| w.to_string()).collect::<Vec<_>>(),
            "test",
        )
        .unwrap();
}

#[test]
fn a_denied_failure_in_a_stretch_without_the_watchdog_is_found_when_it_returns() {
    let tmp = TempDir::new().unwrap();
    let (mut cfg, jobs) = adoption_cfg(&tmp);
    say(&cfg, &["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(jobs.join(".waits-held/.adopted").exists());
    // The watchdog is off; a job fails, its repo is paused.
    let waits = cfg.waits.take();
    denied_failure(&cfg, "late");
    say(&cfg, &["pause", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(
        !jobs.join(".waits-held/.adopted").exists(),
        "a stretch without the watchdog left the marker"
    );
    cfg.waits = waits;
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_paused(&cfg, "late"));
    say(&cfg, &["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_watched(&cfg, "late"));
}

#[cfg(unix)]
#[test]
fn adoption_waits_for_an_unreadable_job_to_be_readable() {
    let tmp = TempDir::new().unwrap();
    let (cfg, jobs) = adoption_cfg(&tmp);
    say(&cfg, &["allow", "sam/web"]);
    denied_failure(&cfg, "legacy");
    say(&cfg, &["pause", "sam/web"]);
    let job = Job::new(&cfg, "legacy");
    let outcome = job.turn("1", "outcome");
    fs::write(&outcome, "failed").unwrap();
    burrow_test::permissions(&outcome, 0o0);
    if fs::read(&outcome).is_ok() {
        return; // running as root: nothing is unreadable
    }
    crate::policy::reconcile(&cfg).unwrap();
    assert!(
        !jobs.join(".waits-held/.adopted").exists(),
        "adoption completed past a file it couldn't read"
    );
    burrow_test::permissions(&outcome, 0o644);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_paused(&cfg, "legacy"));
    assert!(jobs.join(".waits-held/.adopted").exists());
}

#[cfg(unix)]
#[test]
fn adoption_refuses_a_link_where_a_job_state_file_should_be() {
    let tmp = TempDir::new().unwrap();
    let (cfg, jobs) = adoption_cfg(&tmp);
    say(&cfg, &["allow", "sam/web"]);
    denied_failure(&cfg, "legacy");
    say(&cfg, &["pause", "sam/web"]);
    let job = Job::new(&cfg, "legacy");
    // /dev/zero would never end; the confined reader refuses the link.
    std::os::unix::fs::symlink("/dev/zero", job.turn("1", "outcome")).unwrap();
    crate::policy::reconcile(&cfg).unwrap();
    assert!(!jobs.join(".waits-held/.adopted").exists());
    // A named pipe in place of turns is refused without blocking.
    fs::remove_file(job.turn("1", "outcome")).unwrap();
    fs::remove_file(job.path("turns")).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(job.path("turns"))
            .status()
            .unwrap()
            .success()
    );
    crate::policy::reconcile(&cfg).unwrap();
    assert!(!jobs.join(".waits-held/.adopted").exists());
}

#[test]
fn jobs_an_adoption_found_stay_its_when_the_policy_moves_before_it_ends() {
    let tmp = TempDir::new().unwrap();
    let (cfg, jobs) = adoption_cfg(&tmp);
    say(&cfg, &["allow", "sam/web"]);
    denied_failure(&cfg, "legacy");
    // Found while denied, recorded, and the repo allowed before it ended.
    fs::create_dir_all(jobs.join(".waits-held")).unwrap();
    say(&cfg, &["pause", "sam/web"]);
    let snapshot = cfg.settings.as_ref().unwrap().snapshot().unwrap();
    fs::write(
        jobs.join(".waits-held/.adopting"),
        serde_json::to_vec(&serde_json::json!({"policies": [snapshot], "found": ["legacy"]}))
            .unwrap(),
    )
    .unwrap();
    say(&cfg, &["allow", "sam/web"]);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(is_watched(&cfg, "legacy"));
    assert!(jobs.join(".waits-held/.adopted").exists());
    assert!(!jobs.join(".waits-held/.adopting").exists());
}

#[cfg(unix)]
#[test]
fn a_proj_with_a_successor_leaves_adoption_to_it_without_waiting_on_its_lock() {
    let tmp = TempDir::new().unwrap();
    let (mut cfg, jobs) = adoption_cfg(&tmp);
    let deployed = tmp.path().join("deployed");
    burrow_test::executable(
        &deployed,
        "#!/bin/sh\ncase $1 in\n_handover_format) echo 1 ;;\n_rewatch_all) exit 0 ;;\n*) exit 2 ;;\nesac\n",
    );
    cfg.deployed = deployed;
    // Another pass holds the adoption lock; this one must not wait for it.
    let lock = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(jobs.join(".adopt.lock"))
        .unwrap();
    lock.lock().unwrap();
    crate::waits::rewatch_all(&cfg);
    assert!(!jobs.join(".waits-held/.adopted").exists());
}

// Below a job's layer it's denied, whatever it is but manual (docs/CANON.md,
// The pipeline switch): a local or sorting one below `jobs`, a fix the
// broker started (`proofs`) below `proofs`; a level that can't be read is
// `off`. A manual one never is, and the level's raise lets each back.
#[test]
fn the_level_denies_automated_work_below_its_layer() {
    use crate::policy::{Identity, Kind, bind_in, denied};
    use burrow_settings::pipeline::{Layer, Level, seed};
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 4);
    let pipeline = tmp.path().join("pipeline.json");
    cfg.settings = Some(burrow_settings::Config {
        overlay: tmp.path().join("overlay.json"),
        pipeline: pipeline.clone(),
        allowed: vec!["sam/box".into()],
        ..Default::default()
    });
    let box_ = || Identity::Repository("sam/box".into());
    let made = [
        ("local", Identity::Local, Kind::Automated, Layer::Jobs),
        ("sorting", box_(), Kind::Sorting, Layer::Jobs),
        ("fix", box_(), Kind::Automated, Layer::Proofs),
        ("manual", box_(), Kind::Manual, Layer::Jobs),
    ]
    .map(|(id, identity, kind, layer)| {
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        bind_in(&job, identity, kind, layer).unwrap();
        job
    });
    let denials = || made.each_ref().map(denied);
    assert_eq!(denials(), [true, true, true, false], "never set");
    seed(&pipeline, Level::Review).unwrap();
    assert_eq!(denials(), [true, true, false, false], "review");
    fs::write(&pipeline, "{").unwrap();
    assert_eq!(denials(), [true, true, true, false], "unreadable");
    seed(&pipeline, Level::Jobs).unwrap();
    assert_eq!(denials(), [false, false, false, false], "jobs");
}

// A turn the settings came to deny between being picked and saying it has
// its slot parks there, on the rule that denies it, and takes no slot.
#[test]
fn a_turn_denied_as_it_takes_its_slot_parks_on_that_rule() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let cfg = config(&jobs, 1);
    let job = Job::new(&cfg, "u");
    fs::create_dir_all(&job.dir).unwrap();
    crate::policy::bind(
        &job,
        crate::policy::Identity::Repository("sam/web".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    job.set_turns(1).unwrap();
    cfg.settings
        .as_ref()
        .unwrap()
        .command(&["pause".into(), "sam/web".into()], "test")
        .unwrap();
    let refused = super::super::took_slot(&job, "1", "1", "turn").unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::WouldBlock);
    assert!(!job.turn("1", "slot").exists());
    assert_eq!(
        crate::policy::waits_for(&job),
        Some(crate::wait::Wait::Policy(crate::wait::Rule::Paused))
    );
}

#[test]
fn status_line_skips_empty_queue_and_retry_admission_checks_retry_pending_first() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 4);
    let git_log = tmp.path().join("git.calls");
    let fake_git = tmp.path().join("fake-git");
    burrow_test::executable(
        &fake_git,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
            git_log.display()
        ),
    );
    cfg.tools.git = fake_git;
    // Historical finished jobs with no policy-admission bound: a status scan
    // must never spawn git or write policy-admission for any of them.
    for i in 0..30 {
        let id = format!("old-{i:02}");
        let job = Job::new(&cfg, &id);
        fs::create_dir_all(&job.dir).unwrap();
        fs::write(
            job.path("project"),
            tmp.path().join("missing").display().to_string(),
        )
        .unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.turn("1", "outcome"), "done\n").unwrap();
    }
    // Corrupt retry checkpoint on a job while .queue is empty: slot::line
    // skips retry::admission completely when .queue has no entries.
    let corrupt = Job::new(&cfg, "corrupt");
    fs::create_dir_all(&corrupt.dir).unwrap();
    corrupt.set_turns(1).unwrap();
    fs::write(corrupt.turn("1", "retry-migration"), "{not json").unwrap();
    assert!(crate::slot::line(&cfg).is_empty());
    assert!(!git_log.exists(), "empty queue line spawned git");
    for i in 0..30 {
        assert!(
            !crate::policy::path(&Job::new(&cfg, &format!("old-{i:02}")), "admission").exists(),
            "empty queue line wrote policy-admission"
        );
    }

    // Remove the corrupt job and verify retry::admission checks retry_pending
    // first without touching unbound non-retrying jobs or spawning git.
    fs::remove_dir_all(&corrupt.dir).unwrap();
    let policy = crate::policy::View::load(&cfg);
    assert!(
        crate::retry::admission_read(&cfg, &policy)
            .unwrap()
            .is_empty()
    );
    assert!(crate::retry::admission(&cfg).unwrap().is_empty());
    assert!(
        !git_log.exists(),
        "retry::admission spawned git for non-retrying jobs"
    );
    for i in 0..30 {
        assert!(
            !crate::policy::path(&Job::new(&cfg, &format!("old-{i:02}")), "admission").exists(),
            "retry::admission wrote policy-admission for non-retrying job"
        );
    }
}

#[test]
fn status_line_and_retry_admission_use_live_index_and_stay_readonly() {
    let tmp = TempDir::new().unwrap();
    let jobs = jobs_dir(&tmp);
    let mut cfg = config(&jobs, 4);
    let git_log = tmp.path().join("git.calls");
    let fake_git = tmp.path().join("fake-git");
    burrow_test::executable(
        &fake_git,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
            git_log.display()
        ),
    );
    cfg.tools.git = fake_git;
    let checkpoint = |name: &str, waited: i64| {
        serde_json::json!({
            "waited": waited,
            "said": null,
            "deadline": null,
            "name": name,
            "first": false,
            "retained": true,
        })
        .to_string()
    };

    // Seed the live index and verify retry::admission restricts its scan to
    // live jobs when valid (ignoring an unindexed job with corrupt checkpoint).
    crate::live::candidates(&cfg, &Default::default()).unwrap();
    let unindexed = Job::new(&cfg, "unindexed");
    fs::create_dir_all(&unindexed.dir).unwrap();
    unindexed.set_turns(1).unwrap();
    fs::write(unindexed.turn("1", "retry-migration"), "{not json").unwrap();

    let live_retry = Job::new(&cfg, "live-retry");
    fs::create_dir_all(&live_retry.dir).unwrap();
    live_retry.set_turns(1).unwrap();
    crate::policy::bind(
        &live_retry,
        crate::policy::Identity::Repository("sam/web".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    fs::write(
        live_retry.turn("1", "retry-migration"),
        checkpoint("2-1000-live-retry", 1000),
    )
    .unwrap();
    crate::live::track(&cfg, "live-retry");

    let policy = crate::policy::View::load(&cfg);
    let pending = crate::retry::admission_read(&cfg, &policy).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, "live-retry");

    // Non-empty .queue with an unbound pending retry and a paused bound retry:
    // slot::line hides the paused one and never binds or spawns git for the unbound one.
    let unbound = Job::new(&cfg, "unbound");
    fs::create_dir_all(&unbound.dir).unwrap();
    fs::write(
        unbound.path("project"),
        tmp.path().join("missing").display().to_string(),
    )
    .unwrap();
    unbound.set_turns(1).unwrap();
    fs::write(
        unbound.turn("1", "retry-migration"),
        checkpoint("2-1001-unbound", 1001),
    )
    .unwrap();
    crate::live::track(&cfg, "unbound");
    fs::write(jobs.join(".queue/2-1001-unbound"), "999999\n").unwrap();

    let paused = Job::new(&cfg, "paused-retry");
    fs::create_dir_all(&paused.dir).unwrap();
    paused.set_turns(1).unwrap();
    crate::policy::bind(
        &paused,
        crate::policy::Identity::Repository("sam/box".into()),
        crate::policy::Kind::Automated,
    )
    .unwrap();
    cfg.settings
        .as_ref()
        .unwrap()
        .command(&["pause".into(), "sam/box".into()], "test")
        .unwrap();
    fs::write(
        paused.turn("1", "retry-migration"),
        checkpoint("2-1002-paused-retry", 1002),
    )
    .unwrap();
    crate::live::track(&cfg, "paused-retry");
    fs::write(jobs.join(".queue/2-1002-paused-retry"), "999999\n").unwrap();

    let line = crate::slot::line(&cfg);
    let shown: Vec<&str> = line.iter().map(|w| w.job.as_str()).collect();
    assert_eq!(shown, ["unbound"]);
    assert!(
        !crate::policy::path(&unbound, "admission").exists(),
        "slot::line wrote policy-admission during read-only status"
    );
    assert!(
        !git_log.exists(),
        "slot::line spawned git during read-only status"
    );
}
