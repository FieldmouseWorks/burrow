//! Budget notices go to the owner's notifier `--handled` (proj has them in
//! hand, so the inbox never sorts one into a job of its own), and a
//! machinery job stopped at its cap files no planning-bug issue: only a real
//! standalone task gets one.

use super::*;

/// A notifier that logs each call's first four arguments, one line a call.
fn logging_notify(cfg: &mut Config, dir: &Path) -> PathBuf {
    let log = dir.join("notify.log");
    let notify = dir.join("notify-log");
    burrow_test::executable(
        &notify,
        format!(
            "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$1\" \"$2\" \"$3\" \"$4\" >> '{}'\n",
            log.display()
        ),
    );
    cfg.notify = Some(notify);
    log
}

fn logged(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Copy, Default)]
struct JobSpec<'a> {
    role: Option<&'a str>,
    owned: bool,
    pipeline: bool,
    link: Option<&'a str>,
}

/// Start a standalone job with `spec` whose turn 1 crossed half its turn
/// ceiling (`budget-warning` recorded, no `budget-cap` yet).
fn warned<'a>(cfg: &'a Config, id: &'a str, spec: JobSpec<'a>) -> (Job<'a>, JobSnapshot) {
    let job = Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    let project = cfg.projects.join("web");
    crate::job::Request {
        project: project.to_string_lossy().into_owned(),
        role: spec.role.map(str::to_owned),
        owned: spec.owned,
        ..Default::default()
    }
    .save(&job)
    .unwrap();
    crate::job::Schedule {
        unstick: false,
        pipeline: spec.pipeline,
        timeout: None,
        idle: None,
        kick: vec![],
        link: spec.link.map(str::to_owned),
    }
    .save(&job)
    .unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.prompt("1"), "Standalone task.\n").unwrap();
    let now = crate::now();
    fs::write(job.turn("1", "started"), format!("{now}\n")).unwrap();
    fs::write(
        job.turn("1", "jsonl"),
        format!(
            "{}\n{}\n",
            json!({"type":"burrow.run","at":now,"engine":"claude"}),
            json!({"type":"result","subtype":"success","is_error":false,"session_id":"s1","result":"ok","total_cost_usd":2.0,"usage":{"input_tokens":1000,"output_tokens":100}})
        ),
    )
    .unwrap();
    let snap = snapshot_job(&job);
    assert!(record_warning_if_needed(&job, "1", &snap).unwrap());
    (job, snap)
}

fn cap_job(job: &Job, snap: &JobSnapshot) {
    record_cap(
        job,
        "1",
        snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: "lifetime job cost $25.1000 (measured) >= ceiling $25.00".into(),
        },
    )
    .unwrap();
}

/// A standalone job with `spec` stopped at its lifetime cost cap, after a turn
/// past half its turn ceiling.
fn capped<'a>(cfg: &'a Config, id: &'a str, spec: JobSpec<'a>) -> Job<'a> {
    let (job, snap) = warned(cfg, id, spec);
    cap_job(&job, &snap);
    job
}

fn gh_count(gh_state: &Path, file: &str) -> usize {
    serde_json::from_slice::<Vec<Value>>(&fs::read(gh_state.join(file)).unwrap())
        .unwrap()
        .len()
}

fn assert_machinery_warning_and_cap(
    cfg: &Config,
    gh_state: &Path,
    notify_log: &Path,
    id: &str,
    spec: JobSpec<'_>,
) {
    let expected_role = spec.role.unwrap_or("unknown");
    let before_issues = gh_count(gh_state, "issues.json");
    let before_comments = gh_count(gh_state, "comments.json");
    let before_lines = logged(notify_log).len();

    let (job, snap) = warned(cfg, id, spec);
    assert!(load_cap(&job).is_none());
    assert!(report::is_machinery_job(&job, None), "{id}");
    assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
    assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
    assert_eq!(
        (
            gh_count(gh_state, "issues.json"),
            gh_count(gh_state, "comments.json")
        ),
        (before_issues, before_comments),
        "{id} warning before cap must not write to the repo"
    );

    cap_job(&job, &snap);
    let cap = load_cap(&job).unwrap();
    assert!(report::is_machinery_job(&job, Some(&cap)), "{id}");
    assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
    assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
    assert!(!report::has_pending_reports(&job), "{id}");
    assert_eq!(
        (
            gh_count(gh_state, "issues.json"),
            gh_count(gh_state, "comments.json")
        ),
        (before_issues, before_comments),
        "{id} cap must not write to the repo"
    );

    let lines = logged(notify_log);
    assert_eq!(lines.len(), before_lines + 2, "{id}: {lines:?}");
    let new = &lines[before_lines..];
    assert_eq!(
        new,
        [
            format!(
                "open|--handled|proj-budget-warn-{id}|proj job {id} crossed half its budget ceiling"
            ),
            format!(
                "open|--handled|proj-budget-cap-{id}|proj job {id} ({expected_role}) stopped at its budget cap"
            ),
        ],
        "{id}"
    );
}

#[test]
fn standalone_warning_and_cap_notices_are_handled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let log = logging_notify(&mut cfg, tmp.path());
    // Nowhere to file a planning bug: the report goes to the notifier.
    let job = capped(&cfg, "solo", JobSpec::default());
    assert!(report::planning_bug_repo(&cfg, &job, None).is_none());

    assert!(report::deliver_standalone(&cfg, &job).unwrap());
    assert!(report::deliver_standalone(&cfg, &job).unwrap());
    let lines = logged(&log);
    assert_eq!(
        lines,
        [
            "open|--handled|proj-budget-warn-solo|proj job solo crossed half its budget ceiling",
            "open|--handled|proj-budget-cap-solo|planning: split oversized task from solo (budget cap)",
        ],
    );
    assert!(!report::has_pending_reports(&job));
}

#[test]
fn warning_before_cap_on_linked_sorting_job_never_writes_to_issue() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let (gh, gh_state) = write_fake_gh_server(tmp.path());
    cfg.tools.gh = gh;
    cfg.budgets.report_repo = Some("sam/web".into());
    let log = logging_notify(&mut cfg, tmp.path());

    assert_machinery_warning_and_cap(
        &cfg,
        &gh_state,
        &log,
        "planner-sort",
        JobSpec {
            role: Some("planner"),
            owned: true,
            pipeline: false,
            link: Some("https://github.com/sam/web/issues/42"),
        },
    );
    assert_machinery_warning_and_cap(
        &cfg,
        &gh_state,
        &log,
        "triage-sort",
        JobSpec {
            role: Some("triage"),
            owned: true,
            pipeline: false,
            link: Some("https://github.com/sam/web/issues/42"),
        },
    );
    assert_machinery_warning_and_cap(
        &cfg,
        &gh_state,
        &log,
        "triage-unowned",
        JobSpec {
            role: Some("triage"),
            owned: false,
            pipeline: false,
            link: Some("https://github.com/sam/web/issues/42"),
        },
    );
}

#[test]
fn human_standalone_tasks_file_planning_bugs_and_preserve_cap_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let (gh, gh_state) = write_fake_gh_server(tmp.path());
    cfg.tools.gh = gh;
    cfg.budgets.report_repo = Some("sam/web".into());
    logging_notify(&mut cfg, tmp.path());
    let issue_link = Some("https://github.com/sam/web/issues/42");

    // 1. Unlinked human standalone task: still files one planning bug.
    let task = capped(&cfg, "task", JobSpec::default());
    assert!(!report::is_machinery_job(&task, load_cap(&task).as_ref()));
    assert!(report::deliver_standalone(&cfg, &task).unwrap());
    assert!(report::deliver_standalone(&cfg, &task).unwrap());
    let issues: Vec<Value> =
        serde_json::from_slice(&fs::read(gh_state.join("issues.json")).unwrap()).unwrap();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(
        issues[0]["title"],
        "planning: split oversized task from task (budget cap)"
    );
    assert!(!report::has_pending_reports(&task));

    // 2. Linked human standalone task: still comments warning, files bug, comments cap.
    let (linked_task, linked_snap) = warned(
        &cfg,
        "linked-task",
        JobSpec {
            link: issue_link,
            ..Default::default()
        },
    );
    assert!(!report::is_machinery_job(&linked_task, None));
    assert!(report::deliver_standalone(&cfg, &linked_task).unwrap());
    assert_eq!(gh_count(&gh_state, "comments.json"), 1);
    assert_eq!(gh_count(&gh_state, "issues.json"), 1);
    cap_job(&linked_task, &linked_snap);
    assert!(report::deliver_standalone(&cfg, &linked_task).unwrap());
    assert_eq!(gh_count(&gh_state, "issues.json"), 2);
    assert_eq!(gh_count(&gh_state, "comments.json"), 2);

    // 3. Fallback to cap.preserved.role when Request has role=None and owned=false
    //    and Schedule has pipeline=false.
    let fallback = capped(
        &cfg,
        "fallback-sorting",
        JobSpec {
            role: None,
            owned: false,
            pipeline: false,
            link: issue_link,
        },
    );
    let mut cap = load_cap(&fallback).unwrap();
    cap.preserved.role = Some("triage".into());
    crate::budget::state::save_cap(&fallback, &cap).unwrap();
    assert!(!report::is_machinery_job(&fallback, None));
    assert!(report::is_machinery_job(&fallback, Some(&cap)));
    assert!(report::deliver_standalone(&cfg, &fallback).unwrap());
    assert_eq!(gh_count(&gh_state, "issues.json"), 2);
    assert_eq!(gh_count(&gh_state, "comments.json"), 2);

    // 4. Unowned non-pipeline non-sorting roles stay non-machinery.
    for (i, role) in [
        None,
        Some(""),
        Some("work"),
        Some("backup"),
        Some("Fix"),
        Some("fix"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("check-non-mach-{i}");
        let non_mach = capped(
            &cfg,
            &id,
            JobSpec {
                role,
                owned: false,
                pipeline: false,
                link: None,
            },
        );
        let cap = load_cap(&non_mach);
        assert!(
            !report::is_machinery_job(&non_mach, cap.as_ref()),
            "{role:?}"
        );
    }
}

#[test]
fn pipeline_and_owned_machinery_jobs_never_write_to_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let (gh, gh_state) = write_fake_gh_server(tmp.path());
    cfg.tools.gh = gh;
    cfg.budgets.report_repo = Some("sam/web".into());
    let log = logging_notify(&mut cfg, tmp.path());
    let issue_link = Some("https://github.com/sam/web/issues/42");

    // --pipeline machinery roles (built-in and custom-configured autoland roles).
    for role in [
        "watchdog",
        "update",
        "renovate-sweep",
        "fix",
        "stuck",
        "custom-repair",
    ] {
        for (suffix, link) in [("run", None), ("linked", issue_link)] {
            let id = format!("pipe-{role}-{suffix}");
            assert_machinery_warning_and_cap(
                &cfg,
                &gh_state,
                &log,
                &id,
                JobSpec {
                    role: Some(role),
                    owned: false,
                    pipeline: true,
                    link,
                },
            );
        }
    }

    // --owned machinery jobs (including custom roles or no role).
    for (id, role, link) in [
        ("owned-custom", Some("custom-worker"), None),
        ("owned-linked", Some("custom-worker"), issue_link),
        ("owned-none", None, issue_link),
    ] {
        assert_machinery_warning_and_cap(
            &cfg,
            &gh_state,
            &log,
            id,
            JobSpec {
                role,
                owned: true,
                pipeline: false,
                link,
            },
        );
    }
}

/// A job a stale session-context cap once stopped, its reports delivered,
/// is released, then stopped by a real spend cap: that cap's reports go out
/// afresh, never mistaken for the stale record's.
#[test]
fn a_spend_cap_replacing_a_delivered_stale_context_cap_is_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let log = logging_notify(&mut cfg, tmp.path());
    let (gh, gh_state) = write_fake_gh_server(tmp.path());
    cfg.tools.gh = gh;
    let to_notifier = cfg.clone();
    cfg.budgets.report_repo = Some("sam/web".into());
    for (cfg, id) in [(&to_notifier, "stale-notify"), (&cfg, "stale-repo")] {
        let (job, snap) = warned(cfg, id, JobSpec::default());
        record_cap(
            &job,
            "1",
            &snap,
            BudgetBreach {
                dimensions: vec![BudgetDimension::SessionContext],
                summary: "session context 203344 tokens >= ceiling 200000 tokens".into(),
            },
        )
        .unwrap();
        assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
        assert!(!report::has_pending_reports(&job), "{id}");
        assert!(!is_capped(&job), "{id}: the stale record no longer holds");
        let (lines, issues) = (logged(&log).len(), gh_count(&gh_state, "issues.json"));

        cap_job(&job, &snap);
        let cap = cap_checked(&job).unwrap().expect("the spend cap holds");
        assert_eq!(cap.breach.dimensions, [BudgetDimension::JobCost], "{id}");
        assert_eq!(cap.generation, 1, "{id}");
        let tag = report::cap_tag(id, &cap);
        assert!(
            !report::planning_bug_marker(id).contains(&report::planning_bug_marker(&tag))
                && !report::cap_comment_marker(id).contains(&report::cap_comment_marker(&tag)),
            "{id}: the stale record's markers must not match the new cap's"
        );
        assert!(
            report::has_pending_reports(&job),
            "{id}: the new cap is pending"
        );
        assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
        assert!(report::deliver_standalone(cfg, &job).unwrap(), "{id}");
        assert!(!report::has_pending_reports(&job), "{id}");
        if cfg.budgets.report_repo.is_some() {
            assert_eq!(gh_count(&gh_state, "issues.json"), issues + 1, "{id}");
            assert_eq!(logged(&log).len(), lines, "{id}");
        } else {
            assert_eq!(
                logged(&log)[lines..],
                [format!(
                    "open|--handled|proj-budget-cap-{id}-cap-1|planning: split oversized task from {id} (budget cap)"
                )],
                "{id}"
            );
        }
    }
}
