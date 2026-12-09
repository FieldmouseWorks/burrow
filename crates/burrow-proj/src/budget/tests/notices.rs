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

/// A standalone job in role `role` (linked to `link`, if given) stopped at
/// its lifetime cost cap, after a turn past half its turn ceiling.
fn capped<'a>(cfg: &'a Config, id: &'a str, role: Option<&str>, link: Option<&str>) -> Job<'a> {
    let job = Job::new(cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    let project = cfg.projects.join("web");
    crate::job::Request {
        project: project.to_string_lossy().into_owned(),
        role: role.map(str::to_owned),
        ..Default::default()
    }
    .save(&job)
    .unwrap();
    crate::job::Schedule {
        unstick: false,
        pipeline: false,
        timeout: None,
        idle: None,
        kick: vec![],
        link: link.map(str::to_owned),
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
    record_cap(
        &job,
        "1",
        &snap,
        BudgetBreach {
            dimensions: vec![BudgetDimension::JobCost],
            summary: "lifetime job cost $25.1000 (measured) >= ceiling $25.00".into(),
        },
    )
    .unwrap();
    job
}

fn gh_count(gh_state: &Path, file: &str) -> usize {
    serde_json::from_slice::<Vec<Value>>(&fs::read(gh_state.join(file)).unwrap())
        .unwrap()
        .len()
}

#[test]
fn standalone_warning_and_cap_notices_are_handled() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let log = logging_notify(&mut cfg, tmp.path());
    // Nowhere to file a planning bug: the report goes to the notifier.
    let job = capped(&cfg, "solo", None, None);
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
fn a_machinery_cap_files_no_planning_bug_but_a_standalone_task_still_does() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_cfg(tmp.path());
    let (gh, gh_state) = write_fake_gh_server(tmp.path());
    cfg.tools.gh = gh;
    cfg.budgets.report_repo = Some("sam/web".into());
    let log = logging_notify(&mut cfg, tmp.path());

    // A real standalone task stopped at its cap: one planning bug, filed once.
    let task = capped(&cfg, "task", None, None);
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
    let before = logged(&log);
    assert_eq!(
        before,
        ["open|--handled|proj-budget-warn-task|proj job task crossed half its budget ceiling"],
    );

    // Each machinery role, standalone or linked to an issue: a handled notice
    // to the owner, never an issue or comment in the repo, delivered once.
    let ids: Vec<String> = report::MACHINERY_ROLES
        .iter()
        .flat_map(|r| [format!("{r}-run"), format!("{r}-linked")])
        .collect();
    for (i, role) in report::MACHINERY_ROLES.iter().enumerate() {
        for (id, link) in [
            (&ids[2 * i], None),
            (
                &ids[2 * i + 1],
                Some("https://github.com/sam/web/issues/42"),
            ),
        ] {
            let job = capped(&cfg, id, Some(role), link);
            assert!(report::machinery_role(
                load_cap(&job).unwrap().preserved.role.as_deref()
            ));
            assert!(report::deliver_standalone(&cfg, &job).unwrap(), "{id}");
            assert!(report::deliver_standalone(&cfg, &job).unwrap(), "{id}");
            assert!(!report::has_pending_reports(&job), "{id}");
            assert_eq!(
                (
                    gh_count(&gh_state, "issues.json"),
                    gh_count(&gh_state, "comments.json")
                ),
                (1, 0),
                "{id} must not write to the repo"
            );
            let lines = logged(&log);
            let new = &lines[lines.len() - 2..];
            assert_eq!(
                new,
                [
                    format!(
                        "open|--handled|proj-budget-warn-{id}|proj job {id} crossed half its budget ceiling"
                    ),
                    format!(
                        "open|--handled|proj-budget-cap-{id}|proj job {id} ({role}) stopped at its budget cap"
                    ),
                ],
            );
        }
    }
    assert_eq!(
        logged(&log).len(),
        before.len() + 2 * ids.len(),
        "each delivered once"
    );
}

#[test]
fn only_the_machinery_roles_are_machinery() {
    for role in report::MACHINERY_ROLES {
        assert!(report::machinery_role(Some(role)));
    }
    for role in [
        None,
        Some(""),
        Some("work"),
        Some("backup"),
        Some("Fix"),
        Some("fixer"),
    ] {
        assert!(!report::machinery_role(role), "{role:?}");
    }
}
