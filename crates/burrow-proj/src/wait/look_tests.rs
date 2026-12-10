//! One look, and no kick: each wait a job is held on ends by whichever look
//! reads its fact next, the policy's pass or the watcher's, and one that
//! hasn't ended stays as it is.
use super::{Kind, Question, Rule, Wait};
use crate::config::Config;
use crate::job::Job;
use crate::policy::{Identity, parked, path};
use crate::{now, read};
use std::fs;

pub(crate) struct Rig {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) cfg: Config,
}

/// Nothing woken by anything: kicks dropped, no unit up, GitHub saying
/// `issue` of every issue and `comments` comments on it.
pub(crate) fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
    cfg.jobs = dir.path().join("jobs");
    fs::create_dir_all(&cfg.jobs).unwrap();
    cfg.scratch = dir.path().join("scratch");
    cfg.wake = dir.path().join("wake.json");
    cfg.kick.clear();
    cfg.notify = None;
    cfg.inbox = None;
    cfg.tools.systemctl = dir.path().join("systemctl");
    burrow_test::executable(
        &cfg.tools.systemctl,
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3 ;; *LoadState*) echo not-found ;; *ActiveState*) echo inactive ;; esac\n",
    );
    cfg.tools.systemd_run = "true".into();
    cfg.tools.gh = dir.path().join("gh");
    crate::config::tests::set(&mut cfg, dir.path(), &[]);
    let r = Rig { dir, cfg };
    r.github("open", "[]");
    r
}

impl Rig {
    pub(super) fn github(&self, state: &str, comments: &str) {
        burrow_test::executable(
            &self.cfg.tools.gh,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*comments*) printf 'HTTP/2.0 200 OK\\n\\n{comments}' ;;\n*) printf 'HTTP/2.0 200 OK\\n\\n{{\"state\":\"{state}\"}}' ;;\nesac\n"
            ),
        );
    }

    /// A change through the settings door, to the overlay the rig made.
    pub(crate) fn settings(&self, line: &str) {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        self.cfg
            .settings
            .as_ref()
            .unwrap()
            .command(&args, "test")
            .unwrap();
    }

    /// A job whose one turn ended, bound to `repo`'s automated work or, with
    /// none, to the machine's own.
    pub(crate) fn job(&self, id: &'static str, repo: Option<&str>) -> Job<'_> {
        let job = Job::new(&self.cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        let (identity, kind) = match repo {
            Some(r) => (
                Identity::Repository(r.into()),
                crate::policy::Kind::Automated,
            ),
            None => (Identity::Local, crate::policy::Kind::Manual),
        };
        crate::policy::bind(&job, identity, kind).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("session"), "s1\n").unwrap();
        fs::write(job.turn("1", "end"), "done\n").unwrap();
        fs::write(job.turn("1", "outcome"), "done\n").unwrap();
        job
    }

    /// The job, parked on `wait`.
    fn parked(&self, wait: Wait) -> Job<'_> {
        let job = self.job("j1", None);
        crate::policy::mark(&job, "done", false, wait).unwrap();
        job
    }

    /// A job awaiting `wait`, as its turn ended on it.
    fn awaiting(&self, wait: &Wait) -> Job<'_> {
        let job = self.job("j1", None);
        fs::write(job.turn("1", "end"), "await\n").unwrap();
        fs::write(job.path("await"), wait.await_line(now() - 5).unwrap()).unwrap();
        job
    }

    /// Another job, still at work (it awaits a PR) or over.
    fn other(&self, at_work: bool) {
        let o = self.job("o", None);
        if at_work {
            let line = Wait::Changed("sam/box#5".into(), "{}".into()).await_line(1);
            fs::write(o.turn("1", "end"), "await\n").unwrap();
            fs::write(o.path("await"), line.unwrap()).unwrap();
        }
    }
}

/// Whether the policy's pass let the park go: it's gone, and its release
/// noted, as one that went on.
pub(super) fn released(job: &Job) -> bool {
    !parked(job) && path(job, "released").exists()
}

/// One policy look at a park on `wait`, after `setup`.
fn policy_look(wait: Wait, setup: impl FnOnce(&Rig)) -> bool {
    let r = rig();
    setup(&r);
    let job = r.parked(wait);
    crate::policy::reconcile(&r.cfg).unwrap();
    released(&job)
}

#[test]
fn one_policy_look_releases_a_park_on_another_job_once_that_job_is_over() {
    let wait = || Wait::Job("o".into());
    assert!(!policy_look(wait(), |r| r.other(true)));
    assert!(policy_look(wait(), |r| r.other(false)));
}

#[test]
fn one_policy_look_releases_a_park_on_usage_once_the_meter_lets_go() {
    let wait = || Wait::Usage("claude".into(), now() + 3600);
    assert!(!policy_look(wait(), |r| {
        crate::usage::hold_for(&r.cfg, "claude", now() + 3600, "out").unwrap();
    }));
    assert!(policy_look(wait(), |_| ()));
}

#[test]
fn one_policy_look_releases_a_park_on_githubs_quota_once_it_resets() {
    assert!(!policy_look(Wait::Quota(now() + 3600), |_| ()));
    assert!(policy_look(Wait::Quota(now() - 1), |_| ()));
}

#[test]
fn one_policy_look_releases_a_park_on_a_login_once_the_engine_is_logged_in() {
    let wait = || Wait::Login("claude".into());
    assert!(!policy_look(wait(), |r| {
        crate::usage::record_login(&r.cfg, "claude", "j1", "Please run /login", now()).unwrap();
    }));
    assert!(policy_look(wait(), |_| ()));
}

#[test]
fn one_policy_look_releases_a_paused_park_once_the_pause_lifts() {
    let look = |paused: bool| {
        let r = rig();
        if paused {
            r.settings("pause sam/box");
        }
        let job = r.job("j1", Some("sam/box"));
        crate::policy::mark(&job, "done", false, Wait::Policy(Rule::Paused)).unwrap();
        crate::policy::reconcile(&r.cfg).unwrap();
        let wait = crate::policy::waits_for(&job);
        (released(&job), wait)
    };
    assert_eq!(look(true), (false, Some(Wait::Policy(Rule::Paused))));
    assert_eq!(look(false), (true, None));
}

/// A park written before waits were typed, naming none: it never ends
/// quietly, whatever the machine says, and the watchdog is told of it.
#[test]
fn a_park_with_no_wait_is_an_orphan_no_look_releases() {
    let mut r = rig();
    r.cfg.waits = Some(r.dir.path().join("waits.json"));
    let job = r.job("j1", None);
    fs::write(
        path(&job, "park"),
        r#"{"state":"done","turn":"1","first":false,"at":1}"#,
    )
    .unwrap();
    fs::write(path(&job, "order"), "2-1-j1").unwrap();
    crate::live::track(&r.cfg, "j1");
    assert_eq!(crate::policy::waits_for(&job), Some(Wait::Orphan));
    crate::policy::reconcile(&r.cfg).unwrap();
    crate::watch::look(&r.cfg, "").unwrap();
    assert!(parked(&job), "an orphan park was released");
    assert_eq!(
        crate::record::derive(&job).wait,
        vec![Wait::Orphan],
        "the record names no wait it keeps quietly"
    );
    // Found by the look though nothing published it before: on the watch,
    // overdue since it was parked, never held as a pause is.
    let e = crate::waits::entry_of(&r.cfg, "j1").unwrap();
    assert_eq!(e.item.due, 1.0, "{e:?}");
    // And one the watchdog's rule says can never end.
    assert!(
        e.waiting.paused.is_none() && e.waiting.never.is_some(),
        "{e:?}"
    );
}

/// The release that would have come from the policy's own wake is lost:
/// the watcher's next look sees the park's wait over and lets it go.
#[test]
fn one_watcher_look_releases_a_park_whose_wait_ended() {
    let look = |at_work: bool| {
        let r = rig();
        r.other(at_work);
        let job = r.parked(Wait::Job("o".into()));
        crate::watch::look(&r.cfg, "").unwrap();
        released(&job)
    };
    assert!(!look(true));
    assert!(look(false));
}

/// One watcher look at a job awaiting `wait`, GitHub saying `issue` of it:
/// whether its next turn started, and the await it keeps.
fn watcher_look(wait: &Wait, setup: impl FnOnce(&Rig)) -> (bool, Option<String>) {
    let r = rig();
    setup(&r);
    let job = r.awaiting(wait);
    crate::watch::look(&r.cfg, "").unwrap();
    (
        job.turns().as_deref() == Some("2"),
        read(&job.path("await")),
    )
}

#[test]
fn one_watcher_look_resumes_a_pr_await_once_the_pr_changes() {
    let seen = r#"{"comments":0,"state":"open"}"#;
    let wait = Wait::Changed("sam/box#5".into(), seen.into());
    let (resumed, kept) = watcher_look(&wait, |_| ());
    assert!(!resumed);
    assert!(kept.is_some_and(|k| k.starts_with("sam/box#5\t")));
    let (resumed, _) = watcher_look(&wait, |r| r.github("open", r#"[{"body":"hi"}]"#));
    assert!(resumed, "a new comment didn't end the await");
}

#[test]
fn one_watcher_look_resumes_a_job_await_once_that_job_is_over() {
    let wait = Wait::Job("o".into());
    let (resumed, kept) = watcher_look(&wait, |r| r.other(true));
    assert!(!resumed);
    assert!(kept.is_some_and(|k| k.starts_with("job:o\t")));
    assert!(watcher_look(&wait, |r| r.other(false)).0);
}

#[test]
fn one_watcher_look_resumes_a_plan_await_once_its_step_lands() {
    let wait = Wait::Plan("sam/box#9".into());
    let (resumed, kept) = watcher_look(&wait, |_| ());
    assert!(!resumed);
    assert!(kept.is_some_and(|k| k.starts_with("plan:sam/box#9\t")));
    assert!(watcher_look(&wait, |r| r.github("closed", "[]")).0);
}

/// GitHub releasing an await (a PR changed, a plan step landed) is said only
/// to the watcher. When the turn it would start can't, the job is released
/// all the same, from when the watcher first found it, which every look after
/// keeps; and it's no longer released once a turn has started.
#[test]
fn an_await_github_released_whose_turn_couldnt_start_is_released() {
    let seen = r#"{"comments":0,"state":"open"}"#;
    for (wait, state, comments) in [
        (
            Wait::Changed("sam/box#5".into(), seen.into()),
            "open",
            r#"[{"body":"hi"}]"#,
        ),
        (Wait::Plan("sam/box#9".into()), "closed", "[]"),
    ] {
        let mut r = rig();
        r.cfg.waits = Some(r.dir.path().join("waits.json"));
        // Its next turn starts only once `up` is there.
        let up = r.dir.path().join("up");
        r.cfg.tools.systemd_run = r.dir.path().join("systemd-run");
        burrow_test::executable(
            &r.cfg.tools.systemd_run,
            format!("#!/bin/sh\ntest -e '{}'\n", up.display()),
        );
        let job = r.awaiting(&wait);
        let released = || crate::waits::entry_of(&r.cfg, "j1").and_then(|e| e.waiting.released);
        crate::watch::look(&r.cfg, "").unwrap();
        assert_eq!(released(), None, "{wait:?}");
        r.github(state, comments);
        let before = now();
        crate::watch::look(&r.cfg, "").unwrap();
        assert_eq!(job.turns().as_deref(), Some("1"), "{wait:?}");
        assert!(crate::record::awaiting(&job), "{wait:?}");
        assert!(released().is_some_and(|at| at >= before as f64), "{wait:?}");
        // First found before this look: the looks after keep that.
        let first = before - 600;
        fs::write(job.path("await-news"), format!("1\n{first}\n")).unwrap();
        crate::watch::look(&r.cfg, "").unwrap();
        assert!(crate::waits::rewatch(&r.cfg, &["j1"]));
        assert_eq!(released(), Some(first as f64), "{wait:?}");
        fs::write(&up, "").unwrap();
        crate::watch::look(&r.cfg, "").unwrap();
        assert_eq!(job.turns().as_deref(), Some("2"), "{wait:?}");
        // Another turn's: what that turn's run clears with its await.
        assert_eq!(crate::record::await_news(&job), None, "{wait:?}");
        assert_eq!(released(), None, "{wait:?}");
    }
}

/// A job awaiting two others, one over and one still at work: the watcher
/// finds the one over, and when the turn it would start can't, the job is
/// released from then, though the other hasn't ended.
#[test]
fn an_await_on_jobs_one_over_whose_turn_couldnt_start_is_released() {
    let mut r = rig();
    r.cfg.waits = Some(r.dir.path().join("waits.json"));
    r.cfg.tools.systemd_run = "false".into();
    r.job("a", None);
    r.other(true);
    let job = r.job("j1", None);
    fs::write(job.turn("1", "end"), "await\n").unwrap();
    let mut lines = String::new();
    for id in ["a", "o"] {
        lines.push_str(&Wait::Job(id.into()).await_line(now() - 5).unwrap());
    }
    fs::write(job.path("await"), lines).unwrap();
    let before = now();
    crate::watch::look(&r.cfg, "").unwrap();
    assert_eq!(job.turns().as_deref(), Some("1"));
    assert!(crate::record::awaiting(&job));
    let entry = crate::waits::entry_of(&r.cfg, "j1").unwrap();
    assert_eq!(entry.waiting.wait_on, ["job:a", "job:o"]);
    assert!(
        entry.waiting.released.is_some_and(|at| at >= before as f64),
        "{entry:?}"
    );
}

/// A reversible question's deadline is what ends its wait on an answer
/// (no reply needed): the watcher reads it as it looks.
#[test]
fn one_watcher_look_resumes_an_unanswered_question_once_its_deadline_passes() {
    let look = |due: i64| {
        let r = rig();
        let job = r.job("j1", None);
        fs::write(job.turn("1", "end"), "ask\n").unwrap();
        let control = r.cfg.jobs.join(".question-control").join("j1");
        fs::create_dir_all(&control).unwrap();
        let q =
            serde_json::json!({"recommendation":{"default":"keep it","one_way":false},"due":due});
        fs::write(control.join("question"), q.to_string()).unwrap();
        let waits = crate::record::derive(&job).wait;
        assert!(
            waits
                .iter()
                .any(|w| matches!(w, Wait::Answer(Question { owner: false, .. }))),
            "{waits:?}"
        );
        crate::watch::look(&r.cfg, "").unwrap();
        job.turns().as_deref() == Some("2")
    };
    assert!(!look(now() + 3600));
    assert!(look(now() - 1));
}

/// `proj await` writes what each target looked like as its wait: a change
/// from that is what ends it.
#[test]
fn an_await_records_each_target_as_it_was_seen() {
    let r = rig();
    let found = [("sam/box".to_owned(), "5".to_owned())];
    let text = crate::cmd::baselines(&r.cfg, &found, &["sam/box#5".into()], None).unwrap();
    let waits: Vec<Wait> = crate::job::awaits(&text)
        .iter()
        .map(|a| Wait::awaited(a, "claude"))
        .collect();
    assert_eq!(
        waits,
        [Wait::Changed(
            "sam/box#5".into(),
            r#"{"comments":0,"state":"open"}"#.into()
        )]
    );
}

/// A turn started on a job the settings deny parks on the rule that denies
/// it, and goes on once that rule no longer does.
#[test]
fn a_turn_started_while_denied_parks_on_the_rule_that_denies_it() {
    let r = rig();
    r.settings("pause sam/box");
    let job = r.job("j1", Some("sam/box"));
    crate::turn::start(&r.cfg, "j1", "go on", false).unwrap();
    assert_eq!(
        crate::policy::waits_for(&job),
        Some(Wait::Policy(Rule::Paused))
    );
    crate::policy::reconcile(&r.cfg).unwrap();
    assert!(parked(&job));
    r.settings("allow sam/box");
    crate::policy::reconcile(&r.cfg).unwrap();
    assert!(!parked(&job), "the lifted pause didn't let it go");
}

/// A park holds only what the policy's pass reads: the inbox's slots, by
/// its admission, but never GitHub's facts (awaited instead) or the line's
/// own slots, which the one holding them lets go to the one in line.
#[test]
fn a_park_holds_only_a_wait_the_policy_can_read() {
    let r = rig();
    let job = r.job("j1", None);
    for wait in [
        Wait::Changed("sam/box#5".into(), "{}".into()),
        Wait::Plan("sam/box#9".into()),
        Wait::Slot(Kind::Turn),
        Wait::Slot(Kind::Unstick),
        Wait::Slot(Kind::Transfer),
        Wait::Slot(Kind::Heavy("the nix store lock".into())),
    ] {
        let refused = crate::policy::mark(&job, "done", false, wait);
        assert!(refused.is_err());
        assert!(!parked(&job));
    }
    crate::policy::mark(&job, "done", false, Wait::Slot(Kind::Inbox)).unwrap();
    assert_eq!(
        crate::policy::waits_for(&job),
        Some(Wait::Slot(Kind::Inbox))
    );
}

/// A look lists the job folders first, and a prune can take one of them
/// before the look gets to its lock. That job is simply gone: the look goes
/// on to the jobs after it, instead of failing on the lock file.
#[test]
fn a_look_passes_over_a_job_pruned_after_it_was_listed() {
    let r = rig();
    let wait = Wait::Changed(
        "sam/box#5".into(),
        r#"{"comments":0,"state":"open"}"#.into(),
    );
    let a = r.job("a", None);
    fs::write(a.turn("1", "end"), "await\n").unwrap();
    fs::write(a.path("await"), wait.await_line(now() - 5).unwrap()).unwrap();
    let z = r.job("z", None);
    // Asking GitHub about `a`, the look's work before it reaches `z`, takes
    // `z`'s folder away: the prune that runs alongside it.
    burrow_test::executable(
        &r.cfg.tools.gh,
        format!(
            "#!/bin/sh\nrm -rf '{}'\ncase \"$*\" in\n*comments*) printf 'HTTP/2.0 200 OK\\n\\n[]' ;;\n*) printf 'HTTP/2.0 200 OK\\n\\n{{\"state\":\"open\"}}' ;;\nesac\n",
            z.dir.display()
        ),
    );
    crate::watch::look(&r.cfg, "").expect("a job pruned mid-look failed the whole look");
    assert!(
        !z.dir.exists(),
        "GitHub was never asked, so z was never pruned under the look"
    );
    assert!(
        read(&a.path("await")).is_some(),
        "the look dropped a's await"
    );
}
