//! A policy pass on a machine with thousands of job dirs, most of them long
//! finished work of repositories it denies (FieldmouseWorks/burrow#786): it
//! must not ask systemd about each of them, or the pass outlasts its unit's
//! start timeout.
use crate::config::Config;
use crate::job::Job;
use crate::wait::{Kind, Wait};
use std::fs;
use std::path::{Path, PathBuf};

const DENIED: usize = 3000;

fn calls(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A finished job of `repo`, its files written as its turn left them (plain
/// writes: thousands of synced ones would be most of the test).
fn job(cfg: &Config, id: &str, repo: &str, outcome: &str) {
    let job = Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    let admission = crate::policy::path(&job, "admission");
    fs::create_dir_all(admission.parent().unwrap()).unwrap();
    fs::write(
        admission,
        serde_json::json!({
            "identity": {"kind": "repository", "repo": repo},
            "kind": "Automated",
            "agent": null,
        })
        .to_string(),
    )
    .unwrap();
    fs::write(job.path("turns"), "1\n").unwrap();
    fs::write(job.path("prompt.1"), "work").unwrap();
    fs::write(job.turn("1", "outcome"), outcome).unwrap();
}

/// A machine whose user manager has `up` (lines as `list-units` prints them),
/// all in `state`, which it also says of each unit asked after alone. Every
/// systemctl call goes in the log.
fn rig(up: &str, state: &str) -> (tempfile::TempDir, Config, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = crate::config::tests::example();
    v["jobs"] = serde_json::json!(tmp.path().join("jobs"));
    v["settings"]["overlay"] = serde_json::json!(tmp.path().join("overlay.json"));
    v["waits"] = serde_json::json!(tmp.path().join("waits.json"));
    let mut cfg: Config = serde_json::from_value(v).unwrap();
    let log = tmp.path().join("calls");
    cfg.tools.systemctl = tmp.path().join("systemctl");
    cfg.tools.systemd_run = tmp.path().join("systemd-run");
    burrow_test::executable(
        &cfg.tools.systemctl,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\ncase \"$*\" in\n*list-units*--state=*{state}*) printf '{up}' ;;\n*list-units*) ;;\n*is-active*) test {state} = active ;;\n*ActiveState*) echo {state} ;;\n*LoadState*) echo loaded ;;\nesac\n",
            log.display()
        ),
    );
    burrow_test::executable(&cfg.tools.systemd_run, "#!/bin/sh\nexit 1\n");
    (tmp, cfg, log)
}

#[test]
fn a_pass_asks_systemd_nothing_of_each_settled_denied_job() {
    let (_tmp, cfg, log) = rig("", "inactive");
    for n in 0..DENIED {
        job(&cfg, &format!("denied-{n:05}"), "sam/elsewhere", "done");
    }
    job(&cfg, "allowed", "sam/web", "failed");
    for _ in 0..2 {
        let _ = fs::remove_file(&log);
        crate::policy::reconcile(&cfg).unwrap();
        let named: Vec<String> = calls(&log)
            .into_iter()
            .filter(|c| c.contains("denied"))
            .collect();
        assert!(
            named.is_empty(),
            "{} systemctl calls named settled denied jobs, as {:?}",
            named.len(),
            named.first()
        );
        assert!(
            calls(&log).len() < 10,
            "a pass's systemd looks grow with job dirs: {:?}",
            calls(&log)
        );
    }
}

#[test]
fn a_denied_unit_still_stopping_is_vacated_and_parked() {
    // Deactivating can still hold descendants and inherited locks.
    let (_tmp, cfg, log) = rig(
        "proj-denied.service loaded deactivating stop-sigterm the turn\\n",
        "deactivating",
    );
    job(&cfg, "denied", "sam/elsewhere", "done");
    let job = Job::new(&cfg, "denied");
    assert_eq!(job.unit(), "proj-denied.service");
    // Its unit never goes in the stand-in, so the pass ends saying so.
    let _ = crate::policy::reconcile(&cfg);
    assert!(crate::policy::parked(&job), "{:?}", calls(&log));
    assert!(
        calls(&log)
            .iter()
            .any(|c| c.contains("--kill-whom=all") && c.contains("proj-denied.service")),
        "{:?}",
        calls(&log)
    );
}

/// The same machine with an inbox whose drain has one place, and a gh
/// that logs every call and says nothing of any issue.
fn inbox_rig() -> (tempfile::TempDir, Config, PathBuf) {
    let (tmp, mut cfg, _) = rig("", "inactive");
    let asked = tmp.path().join("gh-calls");
    cfg.tools.gh = tmp.path().join("gh");
    burrow_test::executable(
        &cfg.tools.gh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\nprintf 'HTTP/2.0 404 Not Found\\n\\n{{\"message\":\"Not Found\"}}'\nexit 1\n",
            asked.display()
        ),
    );
    let inbox = cfg.inbox.as_mut().unwrap();
    inbox.state = tmp.path().join("state");
    inbox.wake = tmp.path().join("wake.json");
    inbox.triage = Some(crate::config::Triage {
        sort_unlabelled: true,
        owner_label: "needs-owner".into(),
        owner: Some("sam".into()),
        skip: Vec::new(),
        at_once: 2,
        drain: Some("claude".into()),
        drain_jobs: 1,
    });
    fs::create_dir_all(&inbox.state).unwrap();
    (tmp, cfg, asked)
}

#[test]
fn a_pass_asks_github_nothing_of_a_parked_job_it_has_no_place_for() {
    // On remi 127 inbox jobs sat parked behind three drain places, and each
    // policy pass read every one's issue before finding it had no place:
    // two thousand reads an hour of the installation's five thousand.
    let (_tmp, cfg, asked) = inbox_rig();
    let state = cfg.inbox.as_ref().unwrap().state.clone();
    // The drain's one place is taken: a handoff still enrolling.
    let taken = state.join("sam_web-1");
    fs::create_dir_all(&taken).unwrap();
    fs::write(taken.join(crate::inbox::record::File::Drained), "sam/web#1").unwrap();
    // A parked inbox job of issue 2 waits for it.
    job(&cfg, "waiting", "sam/web", "done");
    let waiting = Job::new(&cfg, "waiting");
    fs::write(waiting.path("inbox-issue"), "true\n").unwrap();
    fs::write(waiting.path("link"), "https://github.com/sam/web/issues/2").unwrap();
    let record = state.join("sam_web-2");
    fs::create_dir_all(&record).unwrap();
    fs::write(record.join(crate::inbox::record::File::Job), "waiting").unwrap();
    fs::write(
        record.join(crate::inbox::record::File::Drained),
        "sam/web#2",
    )
    .unwrap();
    crate::policy::mark(
        &waiting,
        "done",
        false,
        crate::wait::Wait::Policy(crate::wait::Rule::Allowed),
    )
    .unwrap();

    for _ in 0..2 {
        let _ = crate::policy::reconcile(&cfg);
        assert!(crate::policy::parked(&waiting));
        assert_eq!(
            calls(&asked),
            Vec::<String>::new(),
            "a pass with no place for the job asked GitHub about it"
        );
    }
    // The place frees: now its issue's labels are read before it's released.
    fs::remove_dir_all(&taken).unwrap();
    let _ = crate::policy::reconcile(&cfg);
    assert!(
        calls(&asked)
            .iter()
            .any(|c| c.contains("repos/sam/web/issues/2")),
        "{:?}",
        calls(&asked)
    );
}

// What starts a pass, with no clock behind it (burrow#1693).

/// The machine of [`rig`], its policy woken through the user's manager.
fn woken_rig(up: &str) -> (tempfile::TempDir, Config, PathBuf) {
    let (tmp, mut cfg, log) = rig(up, "inactive");
    cfg.policy_unit = Some("proj-policy.service".into());
    (tmp, cfg, log)
}

#[test]
fn an_idle_start_asks_systemd_nothing_and_a_wake_or_a_change_runs_a_pass() {
    let (tmp, mut cfg, log) = woken_rig("");
    for n in 0..DENIED {
        job(&cfg, &format!("denied-{n:05}"), "sam/elsewhere", "done");
    }
    crate::policy::reconcile_woken(&cfg).unwrap();
    // Nothing woke it and nothing it reads changed: a boot's or a switch's
    // start with the policy as it was, or a wake another pass took.
    for _ in 0..3 {
        let _ = fs::remove_file(&log);
        crate::policy::reconcile_woken(&cfg).unwrap();
        assert_eq!(calls(&log), Vec::<String>::new(), "an idle start looked");
    }
    // A job's wake: taken, and a pass.
    crate::policy::wake(&cfg);
    assert!(cfg.jobs.join(".policy-wake").exists());
    let _ = fs::remove_file(&log);
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert!(calls(&log).iter().any(|c| c.contains("list-units")));
    assert!(
        !cfg.jobs.join(".policy-wake").exists(),
        "the pass took its wake"
    );
    // A settings change: its wake, taken, and a pass.
    let settings = cfg.settings.as_mut().unwrap();
    settings.overlay = tmp.path().join("overlay.json");
    let settings = settings.clone();
    settings
        .command(&["pause".into(), "sam/web".into()], "test")
        .unwrap();
    assert!(settings.reconcile_wake().exists());
    let _ = fs::remove_file(&log);
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert!(calls(&log).iter().any(|c| c.contains("list-units")));
    assert!(!settings.reconcile_wake().exists());
    // A change written around the settings (the overlay's own path watch):
    // what it reads changed, so a pass.
    fs::write(&settings.overlay, r#"{"repos":{"sam/web":true}}"#).unwrap();
    let _ = fs::remove_file(&log);
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert!(calls(&log).iter().any(|c| c.contains("list-units")));
    // An always-pass caller (an inbox pass, as it ends) is never idle.
    let _ = fs::remove_file(&log);
    crate::policy::reconcile(&cfg).unwrap();
    assert!(calls(&log).iter().any(|c| c.contains("list-units")));
}

#[test]
fn a_pass_that_failed_leaves_the_next_start_nothing_to_skip() {
    let (tmp, cfg, log) = woken_rig("");
    job(&cfg, "denied", "sam/elsewhere", "done");
    crate::policy::reconcile_woken(&cfg).unwrap();
    // A wake, and a pass that can't list the units: its unit's restart
    // (Restart=on-failure) finds no wake left to say it must look.
    crate::policy::wake(&cfg);
    let working = fs::read(&cfg.tools.systemctl).unwrap();
    burrow_test::executable(&cfg.tools.systemctl, "#!/bin/sh\nexit 1\n");
    assert!(crate::policy::reconcile_woken(&cfg).is_err());
    assert!(!cfg.jobs.join(".policy-wake").exists());
    fs::remove_file(&cfg.tools.systemctl).unwrap();
    burrow_test::executable(&cfg.tools.systemctl, String::from_utf8(working).unwrap());
    let _ = fs::remove_file(&log);
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert!(
        calls(&log).iter().any(|c| c.contains("list-units")),
        "the restart skipped the pass the failed one owed"
    );
    drop(tmp);
}

/// Every job a pass over every folder would act on is one the index gives
/// it, whatever its state: parked, held open, its unit up; and none that's
/// settled.
#[test]
fn the_live_jobs_are_every_job_a_pass_would_act_on() {
    let (_tmp, cfg, _log) = woken_rig("proj-up.service loaded active running the turn\\n");
    let up: std::collections::HashSet<String> = ["proj-up.service".to_owned()].into();
    for n in 0..200 {
        job(&cfg, &format!("settled-{n:03}"), "sam/elsewhere", "done");
    }
    job(&cfg, "up", "sam/elsewhere", "done");
    job(&cfg, "awaits", "sam/elsewhere", "done");
    fs::write(Job::new(&cfg, "awaits").path("await"), "sam/web#1\t1\t\n").unwrap();
    // Seeded from every folder once.
    crate::policy::reconcile(&cfg).unwrap();
    // Then made live by what the index's writers do: a park, and a turn
    // that ended holding an await (proj _ended).
    job(&cfg, "parked", "sam/elsewhere", "done");
    crate::policy::mark(
        &Job::new(&cfg, "parked"),
        "queued",
        false,
        crate::wait::Wait::Policy(crate::wait::Rule::Allowed),
    )
    .unwrap();
    job(&cfg, "ended", "sam/elsewhere", "done");
    fs::write(Job::new(&cfg, "ended").path("await"), "sam/web#2\t1\t\n").unwrap();
    crate::live::track(&cfg, "ended");
    let live = crate::live::candidates(&cfg, &up).unwrap();
    let acts = |id: &str| {
        let job = Job::new(&cfg, id);
        crate::policy::pending(&job) || up.contains(&job.unit()) || !job.holds().unwrap().is_empty()
    };
    for e in fs::read_dir(&cfg.jobs).unwrap().flatten() {
        let id = e.file_name().to_string_lossy().into_owned();
        if id.starts_with('.') {
            continue;
        }
        assert_eq!(live.contains(&id), acts(&id), "{id}");
    }
    assert_eq!(
        live.into_iter().collect::<Vec<_>>(),
        ["awaits", "ended", "parked", "up"]
    );
    // And the pass acts on them: a denied job holding an await, its unit
    // long gone, is parked.
    crate::policy::reconcile(&cfg).unwrap();
    assert!(crate::policy::parked(&Job::new(&cfg, "ended")));
    assert!(crate::policy::parked(&Job::new(&cfg, "awaits")));
}

/// One `systemd-run` that logs its arguments and books, and a timer that
/// is up while `booked` exists.
fn booking_rig() -> (tempfile::TempDir, Config, PathBuf, PathBuf) {
    let (tmp, mut cfg, _) = woken_rig("");
    let runs = tmp.path().join("runs");
    let booked = tmp.path().join("booked");
    burrow_test::executable(
        &cfg.tools.systemd_run,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>'{}'\ntouch '{}'\n",
            runs.display(),
            booked.display()
        ),
    );
    fs::remove_file(&cfg.tools.systemctl).unwrap();
    burrow_test::executable(
        &cfg.tools.systemctl,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n*is-active*) test -e '{}' ;;\n*list-units*) ;;\n*) echo inactive ;;\nesac\n",
            booked.display()
        ),
    );
    let settings = cfg.settings.as_mut().unwrap();
    settings.overlay = tmp.path().join("overlay.json");
    fs::create_dir_all(&cfg.jobs).unwrap();
    (tmp, cfg, runs, booked)
}

#[test]
fn the_scopes_end_is_booked_once_after_it_and_again_after_a_reboot() {
    let (_tmp, cfg, runs, booked) = booking_rig();
    let until = crate::now() + 100;
    fs::write(
        &cfg.settings.as_ref().unwrap().overlay,
        format!(r#"{{"pipelineUntil":{until}}}"#),
    )
    .unwrap();
    crate::policy_wake::arm_expiry(&cfg).unwrap();
    crate::policy_wake::arm_expiry(&cfg).unwrap();
    let booked_runs = calls(&runs);
    assert_eq!(booked_runs.len(), 1, "{booked_runs:?}");
    // Never before its end: AccuracySec only delays.
    let secs: i64 = booked_runs[0]
        .split_whitespace()
        .find_map(|a| a.strip_prefix("--on-active="))
        .and_then(|s| s.strip_suffix('s'))
        .unwrap()
        .parse()
        .unwrap();
    assert!((100..=102).contains(&secs), "{secs}");
    assert!(booked_runs[0].ends_with("_policy_wake"));
    // A reboot (or the user's manager's restart) drops the one-shot; its
    // note stays. The next pass books it again.
    fs::remove_file(&booked).unwrap();
    crate::policy_wake::arm_expiry(&cfg).unwrap();
    assert_eq!(calls(&runs).len(), 2);
    // Over (or never set): nothing booked.
    fs::write(&cfg.settings.as_ref().unwrap().overlay, "{}").unwrap();
    fs::remove_file(&booked).unwrap();
    crate::policy_wake::arm_expiry(&cfg).unwrap();
    assert_eq!(calls(&runs).len(), 2);
}

#[test]
fn an_idle_start_books_the_scopes_end_again_once_the_user_manager_lost_it() {
    let (_tmp, cfg, runs, booked) = booking_rig();
    let until = crate::now() + 100;
    fs::write(
        &cfg.settings.as_ref().unwrap().overlay,
        format!(r#"{{"pipelineUntil":{until}}}"#),
    )
    .unwrap();
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert_eq!(calls(&runs).len(), 1, "the pass booked the scope's end");
    // The user's manager restarts mid-scope: same boot, same policy, so its
    // start of the policy is idle, and the one-shot is gone with it.
    fs::remove_file(&booked).unwrap();
    crate::policy::reconcile_woken(&cfg).unwrap();
    let booked_runs = calls(&runs);
    assert_eq!(booked_runs.len(), 2, "{booked_runs:?}");
    assert!(booked_runs[1].contains(&format!("proj-policy-expiry-{until}-")));
    // Still booked: an idle start books nothing more.
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert_eq!(calls(&runs).len(), 2);
}

#[test]
fn a_pass_left_unfinished_books_one_retry_and_a_finished_one_none() {
    let (_tmp, cfg, runs, booked) = booking_rig();
    // A denied, parked job whose lock a stop holds: its park's reason
    // can't be put right now, and nothing will say when it can.
    job(&cfg, "held", "sam/elsewhere", "done");
    let held = Job::new(&cfg, "held");
    crate::policy::mark(
        &held,
        "queued",
        false,
        crate::wait::Wait::Slot(crate::wait::Kind::Drain),
    )
    .unwrap();
    let lock = held.lock().unwrap();
    crate::policy::reconcile(&cfg).unwrap();
    crate::policy::reconcile(&cfg).unwrap();
    let retries: Vec<String> = calls(&runs)
        .into_iter()
        .filter(|r| r.contains("proj-policy-retry"))
        .collect();
    assert_eq!(
        retries.len(),
        1,
        "one retry while one is booked: {retries:?}"
    );
    assert!(retries[0].contains("--on-active=30s") && retries[0].ends_with("_policy_wake"));
    // Each try that leaves work again waits twice as long: what stays stuck
    // never becomes a clock of its own.
    for secs in [60, 120] {
        fs::remove_file(&booked).unwrap();
        crate::policy::reconcile(&cfg).unwrap();
        let last = calls(&runs).pop().unwrap();
        assert!(last.contains(&format!("--on-active={secs}s")), "{last}");
    }
    // The lock let go, the retry's pass finishes everything and books none.
    drop(lock);
    fs::remove_file(&booked).unwrap();
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert_eq!(
        crate::policy::waits_for(&held),
        Some(crate::wait::Wait::Policy(crate::wait::Rule::Allowed))
    );
    let _ = fs::remove_file(&runs);
    crate::policy::reconcile(&cfg).unwrap();
    assert_eq!(calls(&runs), Vec::<String>::new());
    // And the count starts again.
    let lock = held.lock().unwrap();
    let was: crate::policy::Park =
        serde_json::from_slice(&fs::read(crate::policy::path(&held, "park")).unwrap()).unwrap();
    let park = crate::policy::Park::new(
        &was.state,
        &was.turn,
        was.first,
        was.at,
        Wait::Slot(Kind::Drain),
    );
    fs::write(
        crate::policy::path(&held, "park"),
        serde_json::to_string(&park).unwrap(),
    )
    .unwrap();
    crate::policy::reconcile(&cfg).unwrap();
    assert!(calls(&runs).pop().unwrap().contains("--on-active=30s"));
    drop(lock);
}

#[test]
fn a_pass_that_left_work_and_couldnt_book_its_retry_fails() {
    let (_tmp, cfg, _runs, _booked) = booking_rig();
    burrow_test::executable(&cfg.tools.systemd_run, "#!/bin/sh\nexit 1\n");
    job(&cfg, "held", "sam/elsewhere", "done");
    let held = Job::new(&cfg, "held");
    crate::policy::mark(
        &held,
        "queued",
        false,
        crate::wait::Wait::Slot(crate::wait::Kind::Drain),
    )
    .unwrap();
    let lock = held.lock().unwrap();
    // Nothing else will come back for it: the policy's unit must, through
    // its own restart, so the pass says it failed.
    let err = crate::policy::reconcile_woken(&cfg).unwrap_err();
    assert!(err.contains("retry"), "{err}");
    // And left the next start nothing to skip.
    let _ = fs::remove_file(cfg.jobs.join(".policy-wake"));
    assert!(crate::policy::reconcile_woken(&cfg).is_err());
    drop(lock);
}

#[test]
fn a_one_shot_wakes_the_policys_unit_and_runs_a_pass_where_none_is() {
    let (_tmp, mut cfg, log) = woken_rig("");
    fs::create_dir_all(&cfg.jobs).unwrap();
    crate::cmd::dispatch(&cfg, &["_policy_wake".into()]).unwrap();
    assert!(cfg.jobs.join(".policy-wake").exists());
    assert!(
        calls(&log)
            .iter()
            .any(|c| c.contains("start --no-block proj-policy.service"))
    );
    cfg.policy_unit = None;
    fs::remove_file(cfg.jobs.join(".policy-wake")).unwrap();
    let _ = fs::remove_file(&log);
    crate::cmd::dispatch(&cfg, &["_policy_wake".into()]).unwrap();
    assert!(calls(&log).iter().any(|c| c.contains("list-units")));
}

#[test]
fn an_unstick_wakes_the_policy() {
    let (_tmp, cfg, _log) = woken_rig("");
    job(&cfg, "stuck", "sam/web", "done");
    crate::cmd::unstick(&cfg, "stuck").unwrap();
    assert!(cfg.jobs.join(".policy-wake").exists());
}

#[test]
fn a_turns_end_puts_what_it_left_open_before_the_policy_and_wakes_it() {
    let (_tmp, cfg, _log) = woken_rig("");
    job(&cfg, "settled", "sam/elsewhere", "done");
    crate::policy::reconcile(&cfg).unwrap();
    assert_eq!(
        crate::live::indexed(&cfg).unwrap().unwrap(),
        Vec::<String>::new()
    );
    // Its turn ends awaiting a PR, the index seeded long before.
    job(&cfg, "ended", "sam/elsewhere", "done");
    fs::write(Job::new(&cfg, "ended").path("await"), "sam/web#2\t1\t\n").unwrap();
    let _ = fs::remove_file(cfg.jobs.join(".policy-wake"));
    let _ = crate::cmd::finish(&cfg, "ended");
    assert_eq!(crate::live::indexed(&cfg).unwrap().unwrap(), ["ended"]);
    assert!(cfg.jobs.join(".policy-wake").exists());
    crate::policy::reconcile_woken(&cfg).unwrap();
    assert!(crate::policy::parked(&Job::new(&cfg, "ended")));
}

#[test]
fn a_turn_starting_after_its_policy_denied_it_wakes_the_next_pass() {
    let (_tmp, cfg, _log) = woken_rig("");
    job(&cfg, "allowed", "sam/web", "done");
    job(&cfg, "denied", "sam/elsewhere", "done");
    fs::create_dir_all(&cfg.jobs).unwrap();
    assert!(!crate::policy::wake_if_denied(&Job::new(&cfg, "allowed")));
    assert!(!cfg.jobs.join(".policy-wake").exists());
    assert!(crate::policy::wake_if_denied(&Job::new(&cfg, "denied")));
    assert!(cfg.jobs.join(".policy-wake").exists());
}
