//! A repo whose own setting doesn't let its work move (`settings pause`,
//! or not on the allow list): its security fixes go to a job as anywhere
//! else, and nothing else is handed over or asked for till it's allowed.

use super::*;

/// burrow-settings, with `allowed` on its allow list, for `m`'s sweep to
/// read: what pauses and allows its repos.
fn settings(m: &mut Machine, allowed: &[&str]) -> burrow_settings::Config {
    let settings = burrow_settings::Config {
        overlay: m.path("overlay.json"),
        pipeline: m.path("pipeline.json"),
        allowed: allowed.iter().map(|r| r.to_string()).collect(),
        ..Default::default()
    };
    let path = m.path("settings.json");
    fs::write(&path, serde_json::to_string(&settings).unwrap()).unwrap();
    m.settings = Some(path);
    settings
}

/// `settings VERB REPO`, as the owner says it.
fn say(settings: &burrow_settings::Config, verb: &str, repo: &str) {
    settings
        .command(&[verb.into(), repo.into()], "test")
        .unwrap();
}

/// A security fix, red: PR `n`.
fn security(n: u64) -> Value {
    pr_with(n, &["security"], "FAILURE")
}

/// What it asked of GitHub (labels made or taken off, a PR edited) and of
/// proj, from the stand-ins' log: whatever moves a PR or reads its job.
fn moved(p: &Pass) -> Vec<&String> {
    p.log
        .iter()
        .filter(|l| {
            l.starts_with("gh label")
                || l.starts_with("gh pr edit")
                || l.starts_with("gh api -X")
                || l.starts_with("proj ")
        })
        .collect()
}

#[test]
fn a_paused_repos_prs_wait_untouched_and_are_taken_up_once_it_is_allowed() {
    // A red one, a major whose CI is green (labelled on the way to its
    // job), a lock file refresh due to be asked for again, and one that's
    // green, which nothing takes up anyway.
    let prs = |m: &Machine| {
        let refresh = m.refresh(3, now() - 60, "me", LOCK);
        m.prs(&[red(1), pr(2), refresh, pr_with(4, &[], "SUCCESS")]);
    };
    // Allowed, they go as ever.
    let mut m = Machine::new();
    settings(&mut m, &[REPO]);
    prs(&m);
    let p = m.pass();
    assert!(p.task().contains("- #1 ") && p.task().contains("- #2 "));
    assert_eq!(p.asked(), rebase(3));
    assert!(p.log.iter().any(|l| l.starts_with("gh label create")));
    // Paused: nothing.
    let mut m = Machine::new();
    let s = settings(&mut m, &[REPO]);
    say(&s, "pause", REPO);
    prs(&m);
    let p = m.pass();
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    assert!(moved(&p).is_empty(), "{:#?}", p.log);
    assert!(
        p.out.contains(
            "sam/r: its settings don't let its work move, so 3 of its PRs wait till they do"
        ),
        "{}",
        p.out
    );
    // No key is kept, so nothing reads as handed over once it's allowed.
    for n in 1..=4 {
        assert_eq!(m.key(n, ""), "", "#{n}");
        assert!(!m.state(&format!("sam_r-{n}.job")).exists(), "#{n}");
    }
    // The owner's notices still list what waits on them.
    let held = m.verdict(2, "held", "main", "me");
    m.comments(2, &[held]);
    assert_eq!(m.pass().majors().0, "open");
    m.comments(2, &[]);
    say(&s, "allow", REPO);
    let p = m.pass();
    assert!(p.task().contains("- #1 ") && p.task().contains("- #2 "));
    assert_eq!(p.asked(), rebase(3));
    // One not on the allow list is paused too. A rebase! title still
    // comes off, and that's all: with it on, Renovate would redo the
    // branch on every run, each push starting the next.
    let mut m = Machine::new();
    settings(&mut m, &["sam/other"]);
    let mut rebase = red(5);
    rebase["title"] = "rebase!Update foo5 to v2".into();
    m.prs(&[red(1), rebase]);
    let p = m.pass();
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    assert_eq!(
        moved(&p),
        [&format!(
            "gh api -X PATCH repos/{REPO}/pulls/5 -f title=Update foo5 to v2"
        )],
        "{:#?}",
        p.log
    );
    assert!(p.out.contains("so 1 of its PRs wait"), "{}", p.out);
}

#[test]
fn a_paused_repos_security_fix_still_goes_to_a_job_alone_and_once() {
    let mut m = Machine::new();
    let s = settings(&mut m, &[REPO]);
    say(&s, "pause", REPO);
    let mut fix = security(5);
    fix["createdAt"] = "2000-01-01T00:00:00Z".into();
    m.prs(&[red(1), fix, pr(2)]);
    let p = m.pass();
    let task = p.task();
    assert!(
        task.contains("- #5 \"Update foo5 to v2\" (branch renovate/foo5-2.x): its CI fails\n"),
        "{task}"
    );
    assert!(!task.contains("#1 ") && !task.contains("#2 "), "{task}");
    // The owner hears why it's stuck.
    let (verb, body) = p.notice("security");
    assert_eq!(verb, "open");
    assert!(
        body.ends_with("- Update foo5 to v2: https://github.com/sam/r/pull/5 (its CI fails; its repo's settings don't let its work move, so the job it's handed waits till they do)"),
        "{body}"
    );
    // proj parks the job till the repo is allowed: at work all the while,
    // so it isn't handed over again, not even on the next day's pass.
    m.set("life-id-1", "parked\n");
    let p = m.pass();
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    assert!(p.out.contains("sam/r#5: its job id-1 is still at work"));
    m.keep(5, "", &format!("{} 2000-01-01 red\n", sha(5)));
    let p = m.pass();
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    // Once it's over, a red one goes again the next day, as anywhere.
    m.set("life-id-1", "done\n");
    assert!(m.pass().task().contains("- #5 "));
    // A green one goes to no job, so its notice names none.
    let mut m = Machine::new();
    settings(&mut m, &[]);
    let mut green = pr_with(6, &["security"], "SUCCESS");
    green["createdAt"] = "2000-01-01T00:00:00Z".into();
    m.prs(&[green]);
    let p = m.pass();
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    let (_, body) = p.notice("security");
    assert!(
        body.ends_with("(its CI is green and it still hasn't merged)"),
        "{body}"
    );
}

#[test]
fn settings_it_cant_read_hand_nothing_over() {
    let mut m = Machine::new();
    let landing = m.path("landing-record.json");
    let s = burrow_settings::Config {
        overlay: m.path("overlay.json"),
        pipeline: m.path("pipeline.json"),
        allowed: vec![REPO.to_string()],
        landing_record: Some(landing.clone()),
        ..Default::default()
    };
    let settings_path = m.path("settings.json");
    fs::write(&settings_path, serde_json::to_string(&s).unwrap()).unwrap();
    m.settings = Some(settings_path.clone());
    m.prs(&[red(1), security(5)]);

    // A config omitting settings or setting it to null is rejected at load
    // without touching GitHub or proj.
    let base: Value = serde_json::from_str(&fs::read_to_string(m.config()).unwrap()).unwrap();
    let mut omitted = base.clone();
    omitted.as_object_mut().unwrap().remove("settings");
    let mut nulled = base;
    nulled["settings"] = Value::Null;
    for (name, cfg, expected) in [
        ("omitted.json", omitted, "missing field `settings`"),
        ("null.json", nulled, "invalid type: null"),
    ] {
        let path = m.path(name);
        fs::write(&path, cfg.to_string()).unwrap();
        let out = Command::new(sweep())
            .arg(&path)
            .env("FAKE", m.path("fake"))
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{name}: {err}");
        assert!(err.contains(expected), "{name}: {err}");
        assert!(!m.path("fake/log").exists(), "{name} ran stand-ins");
        assert!(!m.path("fake/job-0").exists(), "{name} started a job");
    }

    // A malformed or unreadable landing record fails the pass closed.
    fs::write(&landing, "{").unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    assert!(
        p.err.starts_with("renovate-sweep: sam/r: settings: ")
            && p.err.contains("landing-record.json"),
        "{}",
        p.err
    );
    assert!(moved(&p).is_empty(), "{:#?}", p.log);
    fs::remove_file(&landing).unwrap();
    fs::create_dir(&landing).unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(p.jobs.is_empty() && moved(&p).is_empty(), "{:#?}", p.log);
    fs::remove_dir(&landing).unwrap();

    // A malformed or unreadable overlay fails the pass closed.
    fs::write(&s.overlay, "{").unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(p.jobs.is_empty(), "{:#?}", p.jobs);
    assert!(
        p.err.starts_with("renovate-sweep: sam/r: settings: "),
        "{}",
        p.err
    );
    assert!(moved(&p).is_empty(), "{:#?}", p.log);
    fs::remove_file(&s.overlay).unwrap();
    fs::create_dir(&s.overlay).unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(p.jobs.is_empty() && moved(&p).is_empty(), "{:#?}", p.log);
    fs::remove_dir(&s.overlay).unwrap();

    // Nor the settings file itself: malformed, missing, or unreadable.
    fs::write(&settings_path, "{").unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(
        p.jobs.is_empty() && moved(&p).is_empty() && p.err.contains("settings.json"),
        "{}",
        p.err
    );
    fs::remove_file(&settings_path).unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(
        p.jobs.is_empty() && moved(&p).is_empty() && p.err.contains("settings.json"),
        "{}",
        p.err
    );
    fs::create_dir(&settings_path).unwrap();
    let p = m.sweep(&[]);
    assert_eq!(p.code, Some(1), "{}", p.err);
    assert!(
        p.jobs.is_empty() && moved(&p).is_empty() && p.err.contains("settings.json"),
        "{}",
        p.err
    );
}
