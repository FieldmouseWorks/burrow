use super::*;
use crate::config::tests::example;
use serde_json::json;

struct Rig {
    tmp: tempfile::TempDir,
    cfg: Config,
}

/// proj's folders in a temporary one, and a systemctl that says a unit is
/// up when `up` lists it.
fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let systemctl = root.join("systemctl");
    burrow_test::executable(
        &systemctl,
        format!(
            r#"#!/bin/sh
up='{up}'
for a in "$@"; do last=$a; done
for a in "$@"; do case "$a" in
 list-units) [ -f "$up" ] && sed 's/$/ loaded active running x/' "$up"; exit 0 ;;
 is-active) [ -f "$up" ] && grep -qxF "$last" "$up"; exit $? ;;
 show) exit 0 ;;
esac; done
exit 0
"#,
            up = root.join("up").display()
        ),
    );
    let mut value = example();
    value["jobs"] = json!(root.join("jobs"));
    value["hostState"] = json!(root.join("control"));
    value["scratch"] = json!(root.join("scratch"));
    value["inbox"]["state"] = json!(root.join("inbox"));
    value["settings"]["overlay"] = json!(root.join("overlay.json"));
    value["tools"]["systemctl"] = json!(systemctl);
    for d in ["jobs", "control", "inbox"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    Rig {
        cfg: serde_json::from_value(value).unwrap(),
        tmp,
    }
}

static TAGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A job started `started` days ago whose one turn ended `done`, its
/// history saying so, `ended` days ago.
fn ended(r: &Rig, started: i64, ended: i64) -> String {
    let at = now() - started * DAY;
    let when = jiff::Timestamp::from_second(at)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y%m%d-%H%M%S")
        .to_string();
    let n = TAGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("web-{when}-T{n:03}");
    let job = Job::new(&r.cfg, &id);
    fs::create_dir_all(&job.dir).unwrap();
    fs::write(job.dir.join("turns"), "1\n").unwrap();
    fs::write(job.dir.join("1.outcome"), "done\n").unwrap();
    fs::write(job.dir.join("1.jsonl"), "{}\n").unwrap();
    fs::write(job.dir.join("project"), "web\n").unwrap();
    fs::write(
        job.dir.join("link"),
        "https://github.com/sam/web/issues/7\n",
    )
    .unwrap();
    fs::create_dir_all(job.dir.join("engine-home/deep")).unwrap();
    // Kept for a next turn, as a job that ended without being over keeps it.
    fs::create_dir_all(crate::scratch::dir(&r.cfg, &id).join("wt")).unwrap();
    fs::write(job.dir.join("engine-home/deep/big"), "bytes").unwrap();
    crate::ask::ensure(&job).unwrap();
    let end = now() - ended * DAY;
    fs::File::options()
        .write(true)
        .open(job.dir.join("1.outcome"))
        .unwrap()
        .set_modified(
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(u64::try_from(end).unwrap()),
        )
        .unwrap();
    fs::write(
        crate::ask::host_path(&job, "history"),
        format!(
            "{}\t\tqueued\tturn 1 started\n{end}\tqueued\tdone\tits turn ended\n",
            at
        ),
    )
    .unwrap();
    id
}

fn control(r: &Rig, id: &str) -> PathBuf {
    crate::ask::control_root(&r.cfg).join(id)
}

fn pass_now(r: &Rig) -> Report {
    let report = pass(&r.cfg, false).unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    report
}

#[test]
fn an_ended_job_past_the_age_is_pruned_and_one_inside_it_kept() {
    let r = rig();
    let old = ended(&r, 20, 19);
    let recent = ended(&r, 20, 5);
    let young = ended(&r, 2, 1);
    let report = pass_now(&r);
    assert_eq!(report.pruned, 1);
    assert!(!r.cfg.jobs.join(&old).exists());
    assert!(!control(&r, &old).exists(), "the control folder follows");
    assert_eq!(fs::read_dir(r.cfg.jobs.join(ASIDE)).unwrap().count(), 0);
    let line = kept(&r.cfg, &old).unwrap();
    assert_eq!(line.outcome, "done");
    assert_eq!(
        line.link.as_deref(),
        Some("https://github.com/sam/web/issues/7")
    );
    assert_eq!(line.by, PASS);
    assert!(
        !crate::scratch::dir(&r.cfg, &old).exists(),
        "its scratch is set aside"
    );
    let set_aside: Vec<_> = fs::read_dir(r.cfg.scratch.join("jobs"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        set_aside
            .iter()
            .any(|n| n.contains(&old) && n.starts_with('.')),
        "{set_aside:?}"
    );
    for id in [&recent, &young] {
        assert!(
            crate::scratch::dir(&r.cfg, id).is_dir(),
            "{id}'s scratch went"
        );
        assert!(r.cfg.jobs.join(id).is_dir());
        assert!(control(&r, id).is_dir());
    }
    assert_eq!(report.kept.get(&Why::Recent), Some(&1));
}

#[test]
fn a_job_at_work_or_held_is_kept_whatever_its_age() {
    let mut r = rig();
    let running = ended(&r, 40, 30);
    fs::write(
        r.tmp.path().join("up"),
        format!("{}\n", Job::new(&r.cfg, &running).unit()),
    )
    .unwrap();
    let awaiting = ended(&r, 40, 30);
    fs::write(
        Job::new(&r.cfg, &awaiting).dir.join("await"),
        "sam/web#8\t100\t\n",
    )
    .unwrap();
    let parked = ended(&r, 40, 30);
    fs::write(
        crate::policy::path(&Job::new(&r.cfg, &parked), "park"),
        "{}",
    )
    .unwrap();
    let watched = ended(&r, 40, 30);
    let file = r.tmp.path().join("waits.json");
    r.cfg.waits = Some(file.clone());
    fs::write(
        &file,
        serde_json::json!({"at": 1, "items": {&watched: {}}}).to_string(),
    )
    .unwrap();
    let named = ended(&r, 40, 30);
    fs::create_dir_all(r.tmp.path().join("inbox/sam_web-7")).unwrap();
    fs::write(
        r.tmp.path().join("inbox/sam_web-7/job"),
        format!("{named}\n"),
    )
    .unwrap();
    let report = pass_now(&r);
    assert_eq!(report.pruned, 0, "{report:?}");
    for id in [&running, &awaiting, &parked, &watched, &named] {
        assert!(r.cfg.jobs.join(id).is_dir(), "{id} went");
        assert!(kept(&r.cfg, id).is_none());
    }
}

#[test]
fn a_kept_back_job_is_not_read_again_until_it_is_due() {
    let r = rig();
    let awaiting = ended(&r, 40, 30);
    fs::write(
        Job::new(&r.cfg, &awaiting).dir.join("await"),
        "sam/web#8\t100\t\n",
    )
    .unwrap();
    ended(&r, 40, 3);
    let first = pass_now(&r);
    assert_eq!(first.kept.values().sum::<usize>(), 2);
    let again = pass_now(&r);
    assert_eq!((again.not_due, again.kept.len()), (2, 0), "{again:?}");
}

#[test]
fn a_pruned_job_reads_as_the_ended_job_it_was_by_id_and_by_key() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let job = Job::new(&r.cfg, &id);
    fs::create_dir_all(r.cfg.jobs.join(".keys")).unwrap();
    std::os::unix::fs::symlink(&id, r.cfg.jobs.join(".keys").join("fix+sam+web+7")).unwrap();
    let before = (
        job.lifecycle().unwrap(),
        job.state(),
        job.at_work().unwrap(),
    );
    let stage = crate::record::derive(&job).json(&id)["stage"].clone();
    pass_now(&r);
    assert!(!job.dir.exists());
    let after = (
        job.lifecycle().unwrap(),
        gone(&r.cfg, &id).unwrap().outcome,
        job.at_work().unwrap(),
    );
    assert_eq!(before, after);
    assert_eq!(gone(&r.cfg, &id).unwrap().why_json()["stage"], stage);
    assert_eq!(
        crate::cmd::find(&r.cfg, "fix/sam/web/7")
            .unwrap()
            .as_deref(),
        Some(id.as_str())
    );
    assert!(
        r.cfg
            .jobs
            .join(".keys/fix+sam+web+7")
            .symlink_metadata()
            .is_ok(),
        "its key stays"
    );
}

#[test]
fn a_reply_to_a_pruned_job_refuses_and_puts_back_nothing() {
    let r = rig();
    let id = ended(&r, 20, 19);
    pass_now(&r);
    let said = crate::cmd::reply(&r.cfg, &id, "one more thing", false, None).unwrap_err();
    let said = said.say.unwrap_or_default();
    assert!(
        said.contains("pruned on") && said.contains("issues/7"),
        "{said}"
    );
    for stop in ["stop", "withdraw"] {
        let _ = crate::cmd::dispatch(&r.cfg, &[stop.into(), id.clone()]);
    }
    assert!(!r.cfg.jobs.join(&id).exists());
    assert!(!control(&r, &id).exists());
}

#[test]
fn a_waiter_on_the_lock_finds_the_job_pruned() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let job = Job::new(&r.cfg, &id);
    let held = job.lock().unwrap();
    let waiter = std::thread::spawn({
        let cfg = r.cfg.clone();
        let id = id.clone();
        move || Job::new(&cfg, &id).lock().map(drop)
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    fs::rename(&job.dir, r.tmp.path().join("elsewhere")).unwrap();
    drop(held);
    let err = waiter.join().unwrap().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(!job.dir.exists(), "nothing put it back");
}

#[test]
fn a_busy_job_is_left_for_the_next_pass_without_waiting() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let held = Job::new(&r.cfg, &id).lock().unwrap();
    let report = pass_now(&r);
    assert_eq!((report.busy, report.pruned), (1, 0));
    drop(held);
    assert_eq!(pass_now(&r).pruned, 1);
}

#[test]
fn a_crash_after_the_line_leaves_the_folder_read_and_writes_no_second_line() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let job = Job::new(&r.cfg, &id);
    let record = crate::record::derive(&job);
    let line = Pruned::of(&job, &record, now() - 19 * DAY, now());
    let store = Store::new(&r.cfg);
    store.append(&line, &store.lock().unwrap()).unwrap();
    // The folder is there, so it's what's read.
    assert!(gone(&r.cfg, &id).is_none());
    assert_eq!(job.lifecycle().unwrap().0, "done");
    assert_eq!(pass_now(&r).pruned, 1);
    let lines = fs::read_to_string(
        r.cfg
            .jobs
            .join(DIR)
            .join(format!("pruned-{}.jsonl", started(&id).unwrap().1)),
    )
    .unwrap();
    assert_eq!(lines.lines().filter(|l| l.contains(&id)).count(), 1);
}

#[test]
fn what_was_set_aside_is_removed_by_the_next_pass() {
    let r = rig();
    let aside = r.cfg.jobs.join(ASIDE).join("web-20250101-000000-left");
    fs::create_dir_all(aside.join("engine-home")).unwrap();
    let control_aside = control(&r, ASIDE).join("web-20250101-000000-left");
    fs::create_dir_all(&control_aside).unwrap();
    pass_now(&r);
    assert!(!aside.exists() && !control_aside.exists());
}

#[test]
fn a_correction_is_a_line_of_its_own_that_supersedes() {
    let r = rig();
    let id = ended(&r, 20, 19);
    pass_now(&r);
    let said = command(
        &r.cfg,
        &[
            id.clone(),
            "--outcome".into(),
            "failed".into(),
            "--note".into(),
            "Its PR was reverted.".into(),
        ],
    )
    .unwrap();
    assert!(said.contains("\"by\":\"proj pruned\""), "{said}");
    let line = kept(&r.cfg, &id).unwrap();
    assert_eq!(
        (line.outcome.as_str(), line.by.as_str()),
        ("failed", CORRECTION)
    );
    assert_eq!(Job::new(&r.cfg, &id).lifecycle().unwrap().0, "failed");
    assert!(
        command(
            &r.cfg,
            &[
                "web-20250101-000000-none".into(),
                "--note".into(),
                "x".into()
            ]
        )
        .is_err()
    );
}

#[test]
fn a_job_with_a_turn_in_the_credit_cycle_is_kept() {
    let r = rig();
    let day = |ago: i64| {
        jiff::Timestamp::from_second(now() - ago * DAY)
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%d")
            .to_string()
    };
    fs::write(
        r.tmp.path().join("overlay.credit.json"),
        format!(
            r#"{{"credit":{{"budgetUsd":100,"renews":"{}","monthlyUsd":100,"reserveUsd":0,"since":{}}}}}"#,
            day(25),
            now() - 30 * DAY
        ),
    )
    .unwrap();
    let in_cycle = ended(&r, 22, 20);
    let before = ended(&r, 40, 27);
    let report = pass_now(&r);
    assert!(r.cfg.jobs.join(&in_cycle).is_dir(), "{report:?}");
    assert!(!r.cfg.jobs.join(&before).exists());
}

#[test]
fn a_dry_run_writes_nothing() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let report = pass(&r.cfg, true).unwrap();
    assert_eq!(report.pruned, 1);
    assert!(r.cfg.jobs.join(&id).is_dir());
    assert!(!r.cfg.jobs.join(DIR).exists());
}

#[test]
fn an_empty_jobs_folder_with_no_record_yet_is_a_pass() {
    let r = rig();
    assert_eq!(pass_now(&r).pruned, 0);
}

#[test]
fn an_id_says_when_its_job_started() {
    assert!(started("web-20261101-015927-K1Wt").is_some_and(|(_, m)| m == "2026-11"));
    assert!(started("my-app-20261101-015927-K1Wt").is_some());
    for bad in [
        "20261101-015927-K1Wt",
        "web-2026110-015927-K1Wt",
        "web-20261101-015927-K1",
        "web",
    ] {
        assert!(started(bad).is_none(), "{bad}");
    }
}

/// Job `id`'s line written and its folder set aside: a pass stopped there.
fn stopped_after_setting_aside(r: &Rig, id: &str) {
    let job = Job::new(&r.cfg, id);
    let record = crate::record::derive(&job);
    let line = Pruned::of(&job, &record, now() - 19 * DAY, now());
    let store = Store::new(&r.cfg);
    store.append(&line, &store.lock().unwrap()).unwrap();
    fs::create_dir_all(r.cfg.jobs.join(ASIDE)).unwrap();
    fs::rename(&job.dir, r.cfg.jobs.join(ASIDE).join(id)).unwrap();
}

#[test]
fn a_pass_stopped_after_setting_a_folder_aside_is_finished_whole() {
    let r = rig();
    let id = ended(&r, 20, 19);
    stopped_after_setting_aside(&r, &id);
    pass_now(&r);
    assert!(!r.cfg.jobs.join(ASIDE).join(&id).exists());
    assert!(!control(&r, &id).exists(), "its control folder is left");
    assert!(
        !crate::scratch::dir(&r.cfg, &id).exists(),
        "its scratch is left"
    );
    assert_eq!(kept(&r.cfg, &id).unwrap().outcome, "done");
}

#[test]
fn an_inbox_that_cannot_be_read_prunes_nothing() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let record = r.tmp.path().join("inbox/sam_web-9");
    fs::create_dir_all(&record).unwrap();
    burrow_test::permissions(&record, 0o000);
    let failed = pass(&r.cfg, false);
    burrow_test::permissions(&record, 0o700);
    assert!(failed.unwrap_err().contains("sam_web-9"));
    assert!(r.cfg.jobs.join(&id).is_dir());
}

#[test]
fn a_read_that_overlaps_a_prune_takes_the_kept_line() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let job = Job::new(&r.cfg, &id);
    let record = crate::record::derive(&job);
    let store = Store::new(&r.cfg);
    store
        .append(
            &Pruned::of(&job, &record, now() - 19 * DAY, now()),
            &store.lock().unwrap(),
        )
        .unwrap();
    // The folder goes while the read is at it: what it read is half gone.
    let said = read_job(
        &r.cfg,
        &id,
        || {
            fs::rename(&job.dir, r.tmp.path().join("elsewhere")).unwrap();
            job.state()
        },
        |line| line.outcome,
    );
    assert_eq!(said, "done");
}

#[test]
fn a_lifecycle_waiting_on_a_job_pruned_meanwhile_answers_from_its_line() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let job = Job::new(&r.cfg, &id);
    let held = job.lock().unwrap();
    let asking = std::thread::spawn({
        let cfg = r.cfg.clone();
        let id = id.clone();
        move || {
            let job = Job::new(&cfg, &id);
            (job.lifecycle(), job.at_work())
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    let record = crate::record::derive(&job);
    let store = Store::new(&r.cfg);
    store
        .append(
            &Pruned::of(&job, &record, now() - 19 * DAY, now()),
            &store.lock().unwrap(),
        )
        .unwrap();
    fs::create_dir_all(r.cfg.jobs.join(ASIDE)).unwrap();
    fs::rename(&job.dir, r.cfg.jobs.join(ASIDE).join(&id)).unwrap();
    drop(held);
    let (lifecycle, at_work) = asking.join().unwrap();
    assert_eq!(lifecycle.unwrap(), ("done".to_owned(), vec![]));
    assert!(!at_work.unwrap());
}

#[test]
fn a_find_waiting_on_a_job_pruned_meanwhile_answers_its_id() {
    let r = rig();
    let id = ended(&r, 20, 19);
    fs::create_dir_all(r.cfg.jobs.join(".keys")).unwrap();
    std::os::unix::fs::symlink(&id, r.cfg.jobs.join(".keys").join("fix+sam+web+8")).unwrap();
    let held = Job::new(&r.cfg, &id).lock().unwrap();
    let finding = std::thread::spawn({
        let cfg = r.cfg.clone();
        move || crate::cmd::find(&cfg, "fix/sam/web/8").map_err(|f| f.say)
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    stopped_after_setting_aside(&r, &id);
    drop(held);
    assert_eq!(
        finding.join().unwrap().unwrap().as_deref(),
        Some(id.as_str())
    );
}

#[test]
fn a_pass_reads_a_months_lines_once() {
    let r = rig();
    let (one, two) = (ended(&r, 20, 19), ended(&r, 20, 19));
    let store = Store::new(&r.cfg);
    let mut seen = BTreeMap::new();
    assert!(!store.passed(&one, &mut seen).unwrap());
    // Written behind its back: what it read stands for the rest of the pass.
    let job = Job::new(&r.cfg, &two);
    let line = Pruned::of(&job, &crate::record::derive(&job), now() - 19 * DAY, now());
    store.append(&line, &store.lock().unwrap()).unwrap();
    assert!(!store.passed(&two, &mut seen).unwrap());
    assert!(store.passed(&two, &mut BTreeMap::new()).unwrap());
}

#[test]
fn lowering_prune_after_days_invalidates_kept_back_deadlines() {
    let mut r = rig();
    let id = ended(&r, 20, 10);
    let first = pass_now(&r);
    assert_eq!(first.pruned, 0);
    assert_eq!(first.kept.get(&Why::Recent), Some(&1));
    assert!(r.cfg.jobs.join(&id).is_dir());

    // Previously kept back under 14 days; shortening retention must re-evaluate immediately.
    r.cfg.prune_after_days = 7;
    let second = pass_now(&r);
    assert_eq!(second.pruned, 1);
    assert_eq!(second.not_due, 0);
    assert!(!r.cfg.jobs.join(&id).exists());
}

#[test]
fn read_log_returns_kept_summary_when_pruned() {
    use std::io::Read;

    let r = rig();
    let id = ended(&r, 20, 19);
    let mut live_stream =
        match crate::cmd::read_log(&r.cfg, &id, None, true, crate::host_jobs::View::Owner) {
            crate::cmd::LogOut::Stream(file) => file,
            crate::cmd::LogOut::Bytes(_) => panic!("expected raw live log stream"),
            crate::cmd::LogOut::QuietErr(e) => panic!("unexpected quiet err: {e}"),
            crate::cmd::LogOut::Fail(f) => panic!("unexpected fail: {:?}", f.say),
        };
    pass_now(&r);
    let mut live_bytes = Vec::new();
    live_stream.read_to_end(&mut live_bytes).unwrap();
    assert_eq!(live_bytes, b"{}\n");

    for raw in [false, true] {
        match crate::cmd::read_log(&r.cfg, &id, None, raw, crate::host_jobs::View::Owner) {
            crate::cmd::LogOut::Bytes(bytes) => {
                let text = String::from_utf8(bytes).unwrap();
                assert!(text.contains(&id), "{text}");
                assert!(text.contains("was pruned on"), "{text}");
            }
            crate::cmd::LogOut::Stream(_) => panic!("expected kept summary after prune"),
            crate::cmd::LogOut::QuietErr(e) => panic!("unexpected quiet err: {e}"),
            crate::cmd::LogOut::Fail(f) => panic!("unexpected fail: {:?}", f.say),
        }
    }
}

#[test]
fn unreadable_control_aside_preserves_prune_marker_for_retry() {
    let r = rig();
    let id = ended(&r, 20, 19);
    stopped_after_setting_aside(&r, &id);
    let control_aside = control(&r, ASIDE);
    fs::create_dir_all(&control_aside).unwrap();
    fs::rename(control(&r, &id), control_aside.join(&id)).unwrap();
    burrow_test::permissions(&control_aside, 0o000);

    let first = pass(&r.cfg, false).unwrap();
    burrow_test::permissions(&control_aside, 0o700);

    assert!(!first.failed.is_empty());
    assert!(r.cfg.jobs.join(ASIDE).join(&id).is_dir());
    assert!(control_aside.join(&id).is_dir());

    pass_now(&r);
    assert!(!r.cfg.jobs.join(ASIDE).join(&id).exists());
    assert!(!control_aside.join(&id).exists());
}

#[test]
fn newer_turn_marker_beats_stale_history_end() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let job = Job::new(&r.cfg, &id);
    fs::write(job.dir.join("turns"), "2\n").unwrap();
    fs::write(job.dir.join("2.outcome"), "done\n").unwrap();

    let report = pass_now(&r);
    assert_eq!(report.pruned, 0);
    assert_eq!(report.kept.get(&Why::Recent), Some(&1));
    assert!(r.cfg.jobs.join(&id).is_dir());
}

#[test]
fn append_repairs_incomplete_jsonl_tail() {
    let r = rig();
    let id = ended(&r, 20, 19);
    let month = started(&id).unwrap().1;
    let store_dir = r.cfg.jobs.join(DIR);
    fs::create_dir_all(&store_dir).unwrap();
    let path = store_dir.join(format!("pruned-{month}.jsonl"));
    fs::write(&path, r#"{"id":"broken"#).unwrap();

    pass_now(&r);

    let line = kept(&r.cfg, &id).expect("kept record readable after repairing partial tail");
    assert_eq!(line.id, id);
    assert_eq!(line.outcome, "done");
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.is_empty());
    for l in raw.lines() {
        serde_json::from_str::<Pruned>(l).unwrap();
    }
}

#[test]
fn active_end_hook_keeps_job_from_pruning() {
    let r = rig();
    let id = ended(&r, 20, 19);
    fs::write(
        r.tmp.path().join("up"),
        format!("{}\n", Job::new(&r.cfg, &id).end_unit()),
    )
    .unwrap();

    let report = pass_now(&r);
    assert_eq!(report.pruned, 0);
    assert_eq!(report.kept.get(&Why::Up), Some(&1));
    assert!(r.cfg.jobs.join(&id).is_dir());
}

#[test]
fn pruned_archive_and_records_use_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let r = rig();
    let id = ended(&r, 20, 19);
    let month = started(&id).unwrap().1;
    pass_now(&r);

    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let store_dir = r.cfg.jobs.join(DIR);
    assert_eq!(mode(&store_dir), 0o700);
    assert_eq!(mode(&r.cfg.jobs.join(ASIDE)), 0o700);
    assert_eq!(
        mode(&store_dir.join(format!("pruned-{month}.jsonl"))),
        0o600
    );
    assert_eq!(mode(&store_dir.join(".lock")), 0o600);
    assert_eq!(mode(&store_dir.join(KEPT_BACK)), 0o600);
}

#[test]
fn unreadable_watchdog_markers_keep_job_from_pruning() {
    // The watch file configured isn't there (lost, or none written yet), or
    // can't be read as one, though it may be JSON: no job is the
    // watchdog's to lose.
    for text in [
        None,
        Some("{ not json"),
        Some("[]"),
        Some("null"),
        Some("\"str\""),
        Some("{}"),
        Some(r#"{"items": []}"#),
        Some(r#"{"items": null}"#),
    ] {
        let mut r = rig();
        let id = ended(&r, 20, 19);
        let file = r.tmp.path().join("waits.json");
        r.cfg.waits = Some(file.clone());
        if let Some(text) = text {
            fs::write(&file, text).unwrap();
        }
        let report = pass_now(&r);
        assert_eq!(report.pruned, 0, "{text:?}");
        assert_eq!(report.kept.get(&Why::Unread), Some(&1), "{text:?}");
        assert!(r.cfg.jobs.join(&id).is_dir(), "{text:?}");
    }

    // Nor what a proj from before kept per job.
    let r = rig();
    let id = ended(&r, 20, 19);
    let waits = r.cfg.jobs.join(".waits");
    fs::write(&waits, "not a directory").unwrap();
    let report = pass_now(&r);
    assert_eq!(report.pruned, 0);
    assert_eq!(report.kept.get(&Why::Unread), Some(&1));
    assert!(r.cfg.jobs.join(&id).is_dir());

    let r2 = rig();
    let id2 = ended(&r2, 20, 19);
    let waits_held = r2.cfg.jobs.join(".waits-held");
    fs::create_dir_all(&waits_held).unwrap();
    burrow_test::permissions(&waits_held, 0o000);
    if matches!(
        fs::symlink_metadata(waits_held.join(&id2)),
        Err(ref e) if e.kind() != io::ErrorKind::NotFound
    ) {
        let report2 = pass_now(&r2);
        assert_eq!(report2.pruned, 0);
        assert_eq!(report2.kept.get(&Why::Unread), Some(&1));
        assert!(r2.cfg.jobs.join(&id2).is_dir());
    }
    burrow_test::permissions(&waits_held, 0o700);
}
