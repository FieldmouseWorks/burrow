use std::fs;

use std::env;

use super::{baselines, left_be};
use crate::config::Config;
use crate::job::Job;

// proj withdraw stops only a turn that says it may be, and has no slot: one
// that has started or ended it leaves be, saying so, and one from an older
// proj, or one systemd can't say about, it fails on, to be asked about again.
#[test]
fn what_withdraw_leaves_be() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut v = crate::config::tests::example();
    v["jobs"] = tmp.path().to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    fs::create_dir(tmp.path().join("j")).unwrap();
    fs::write(tmp.path().join("j/turns"), "1\n").unwrap();
    let job = Job::new(&cfg, "j");
    let said = |active| left_be(&job, "1", active).map_err(|f| f.code);

    for active in ["inactive", "failed"] {
        assert_eq!(said(active), Ok(Some("over")), "{active}");
    }
    for active in ["", "deactivating", "maintenance"] {
        assert_eq!(said(active), Err(1), "{active:?}");
    }
    assert_eq!(
        said("active"),
        Err(1),
        "unsaid: it isn't known to take its slot locked"
    );
    fs::write(job.turn("1", "withdrawable"), "").unwrap();
    for active in ["active", "activating", "reloading"] {
        assert_eq!(said(active), Ok(None), "{active}");
    }
    fs::write(job.turn("1", "slot"), "2\n").unwrap();
    assert_eq!(said("active"), Ok(Some("running")));
}

// A baseline GitHub can't give fails the whole await, and writes nothing.
#[test]
fn an_await_needs_every_baseline() {
    let mut v = crate::config::tests::example();
    v["tools"]["gh"] = "/nowhere/gh".into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let found = [("o/r".to_owned(), "5".to_owned())];
    let fail = baselines(&cfg, &found, &["o/r#5".to_owned()], None).unwrap_err();
    assert_eq!(fail.code, 1);
    assert!(
        fail.say
            .unwrap()
            .contains("couldn't read o/r#5 from GitHub")
    );
}

// An await on a PR that's merged, or one or an issue that's closed, fails
// the whole await and writes nothing: its baseline says what it will say
// until awaitHours runs out, so the job would sit until then for nothing.
// The stand-in gh is written and run where nothing else forks, as
// slot::tests' stand-in git is.
#[test]
fn an_await_on_what_is_over_is_refused() {
    let status = burrow_test::command(env::current_exe().unwrap())
        .args([
            "--exact",
            "cmd::tests::awaits_against_a_stand_in_gh",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("BURROW_PROJ_TEST_AWAIT", "1")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&status.stdout);
    assert!(status.status.success(), "{out}");
    assert!(out.contains("1 passed"), "{out}");
}

#[test]
fn awaits_against_a_stand_in_gh() {
    if env::var_os("BURROW_PROJ_TEST_AWAIT").is_none() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let gh = tmp.path().join("gh");
    // #5 a merged PR, #6 a PR closed without merging, #7 a closed
    // issue, #8 an open PR.
    burrow_test::executable(
        &gh,
        r#"#!/bin/sh
for a; do ep=${a%%\?*}; done
printf 'HTTP/2.0 200 OK\n\n'
case $ep in
  */comments | */reviews) echo '[]' ;;
  */status) echo '{"total_count": 0, "state": "pending"}' ;;
  */check-runs) echo '{"check_runs": []}' ;;
  repos/o/r/issues/7) echo '{"state": "closed"}' ;;
  repos/o/r/issues/8) echo '{"pull_request": {}, "state": "open"}' ;;
  repos/o/r/issues/*) echo '{"pull_request": {}, "state": "closed"}' ;;
  repos/o/r/pulls/5) echo '{"state": "closed", "merged": true, "head": {"sha": "abc"}, "review_comments": 0}' ;;
  repos/o/r/pulls/6) echo '{"state": "closed", "merged": false, "head": {"sha": "abc"}, "review_comments": 0}' ;;
  repos/o/r/pulls/8) echo '{"state": "open", "merged": false, "head": {"sha": "abc"}, "review_comments": 0}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let mut v = crate::config::tests::example();
    v["tools"]["gh"] = gh.to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let await_on = |ns: &[&str]| {
        let found: Vec<(String, String)> = ns
            .iter()
            .map(|n| ("o/r".to_owned(), (*n).to_owned()))
            .collect();
        let targets: Vec<String> = ns.iter().map(|n| format!("o/r#{n}")).collect();
        baselines(&cfg, &found, &targets, None).map_err(|f| (f.code, f.say.unwrap_or_default()))
    };

    let open = await_on(&["8"]).unwrap();
    assert!(open.starts_with("o/r#8\t"), "{open}");
    assert!(open.contains(r#""merged":false"#), "{open}");
    for (n, how) in [("5", "merged"), ("6", "closed"), ("7", "closed")] {
        let (code, say) = await_on(&[n]).unwrap_err();
        assert_eq!(code, 1, "o/r#{n}");
        assert!(
            say.contains(&format!("o/r#{n} is {how} already, so nothing is awaited")),
            "o/r#{n}: {say}"
        );
    }
    // One that's over fails the lot, open ones with it.
    let (_, say) = await_on(&["8", "5"]).unwrap_err();
    assert!(say.contains("o/r#5 is merged already"), "{say}");
}

#[test]
fn usage_is_one_json_value_with_zero_one_or_multiple_github_readings() {
    if let Ok(kind) = env::var("PROJ_TEST_USAGE_JSON") {
        let d = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_json::from_value(crate::config::tests::example()).unwrap();
        cfg.jobs = d.path().join("jobs");
        cfg.github_meters = Some(d.path().join("host-meters"));
        fs::create_dir_all(cfg.github_meters.as_ref().unwrap()).unwrap();
        cfg.notify = None;
        fs::create_dir_all(&cfg.jobs).unwrap();
        let count: usize = kind.split('-').next().unwrap().parse().unwrap();
        if !kind.ends_with("none") {
            let now = crate::now();
            let until = if kind.ends_with("expired") {
                now - 1
            } else {
                now + 3600
            };
            fs::write(
                cfg.jobs.join(".usage.json"),
                serde_json::json!({"until":until,"said":"held","job":"fixture","at":now-10})
                    .to_string(),
            )
            .unwrap();
        }
        for n in 0..count {
            let id = format!("j{n}");
            let job = Job::new(&cfg, &id);
            fs::create_dir_all(&job.dir).unwrap();
            burrow_github::quota::Meter::new("workers", &format!("owner{n}"), crate::now() as u64)
                .record(cfg.github_meters.as_ref().unwrap())
                .unwrap();
        }
        super::dispatch(&cfg, &["usage".into()]).unwrap();
        return;
    }
    for kind in ["0-held", "1-held", "2-held", "2-none", "2-expired"] {
        let out = burrow_test::command(env::current_exe().unwrap())
            .args([
                "--exact",
                "cmd::tests::usage_is_one_json_value_with_zero_one_or_multiple_github_readings",
                "--nocapture",
            ])
            .env("PROJ_TEST_USAGE_JSON", kind)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The libtest harness surrounds the command's stdout; the JSON
        // line itself must be a single value, not an appended JSON stream.
        let stdout = String::from_utf8(out.stdout).unwrap();
        let lines: Vec<_> = stdout
            .lines()
            .filter_map(|line| line.find('{').map(|start| &line[start..]))
            .collect();
        assert_eq!(lines.len(), 1, "{stdout}");
        let value: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let active = kind.ends_with("held");
        assert_eq!(
            value["engines"]["claude"]["until"]
                .as_i64()
                .is_some_and(|t| t > crate::now()),
            active,
            "{stdout}"
        );
        let count = kind[..1].parse::<usize>().unwrap();
        assert_eq!(value["github"].as_array().map_or(0, Vec::len), count);
    }
}

// A job's id holds its project's name verbatim, `#` and all: `proj why`
// still reads such a job's record, and only OWNER/REPO#N is an issue.
#[test]
fn why_reads_a_job_whose_id_holds_a_hash() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ctl = tmp.path().join("systemctl");
    burrow_test::executable(&ctl, "#!/bin/sh\necho inactive\nexit 3\n");
    let mut v = crate::config::tests::example();
    v["jobs"] = tmp.path().to_str().unwrap().into();
    v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
    let cfg: Config = serde_json::from_value(v).unwrap();
    let id = "api#2-20261118-151628-kcdb";
    fs::create_dir(tmp.path().join(id)).unwrap();
    let why = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        super::dispatch_as(&cfg, &args, crate::host_jobs::View::Owner).map_err(|f| f.code)
    };
    assert_eq!(why(&["why", id]), Ok(()));
    assert_eq!(why(&["why", id, "--json"]), Ok(()));
    assert_eq!(
        why(&["why", "api#3-20261118-151628-none"]),
        Err(1),
        "no such job"
    );
    for issue in ["sam/box#7", "Sam/Box#12"] {
        assert_eq!(
            crate::inbox::record::issue_target(issue).map(|(r, n)| (r.to_owned(), n.to_owned())),
            issue
                .rsplit_once('#')
                .map(|(r, n)| (r.to_owned(), n.to_owned())),
            "{issue}"
        );
    }
    for not in [
        id,
        "api#2",
        "sam/box#",
        "sam/box#x",
        "/box#7",
        "sam/#7",
        "a/b/c#7",
    ] {
        assert_eq!(crate::inbox::record::issue_target(not), None, "{not}");
    }
}

fn why_cfg(dir: &std::path::Path, systemctl_script: &str) -> Config {
    let ctl = dir.join("systemctl");
    burrow_test::executable(&ctl, systemctl_script);
    let mut v = crate::config::tests::example();
    v["jobs"] = dir.join("jobs").to_str().unwrap().into();
    v["hostState"] = dir.join("control").to_str().unwrap().into();
    v["scratch"] = dir.join("scratch").to_str().unwrap().into();
    v["tools"]["systemctl"] = ctl.to_str().unwrap().into();
    fs::create_dir_all(dir.join("jobs")).unwrap();
    serde_json::from_value(v).unwrap()
}

#[test]
fn proj_stop_succeeds_for_pruned_job_while_withdraw_refuses() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = why_cfg(tmp.path(), "#!/bin/sh\necho inactive\nexit 3\n");
    let id = "web-20261101-120000-ABCD";
    let pruned_dir = cfg.jobs.join(".pruned");
    fs::create_dir_all(&pruned_dir).unwrap();
    fs::write(
        pruned_dir.join("pruned-2026-11.jsonl"),
        serde_json::json!({
            "id": id,
            "project": "web",
            "role": "fix",
            "link": null,
            "turn": "1",
            "outcome": "failed",
            "started": 1_793_534_400,
            "ended": 1_793_534_500,
            "pruned": 1_794_800_000,
            "engine": "claude",
            "model": null,
            "effort": null,
            "session": null,
            "by": "proj _prune",
            "at": 1_794_800_000,
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    assert_eq!(super::stop(&cfg, id, false).map_err(|f| f.code), Ok(()));
    assert!(!cfg.jobs.join(id).exists());
    assert_eq!(super::stop(&cfg, id, true).map_err(|f| f.code), Err(1));
}

#[test]
fn why_treats_activating_deactivating_and_restoring_as_live() {
    for (label, state_out, exit_code, restoring, slotted, want) in [
        ("activating", "activating", 3, false, false, "queued"),
        ("deactivating", "deactivating", 3, false, true, "running"),
        ("restoring", "inactive", 3, true, false, "queued"),
    ] {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = why_cfg(
            tmp.path(),
            &format!("#!/bin/sh\necho {state_out}\nexit {exit_code}\n"),
        );
        let id = "web-20261101-120000-LIVE";
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("prompt.1"), "go").unwrap();
        if slotted {
            fs::write(job.turn("1", "slot"), "1\n").unwrap();
        }
        if restoring {
            fs::write(crate::policy::path(&job, "restoring"), "{}").unwrap();
        }
        let stage = crate::record::stage_checked(&job).unwrap();
        assert_eq!(stage.to_string(), want, "{label}");
        assert_eq!(
            super::dispatch(&cfg, &["why".into(), id.into(), "--json".into()]).map_err(|f| f.code),
            Ok(()),
            "{label}"
        );
    }
}

#[test]
fn why_retries_transient_bus_errors_and_fails_when_unobserved_without_outcome() {
    // Transient bus error that recovers within retries succeeds as live.
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let count_file = tmp.path().join("count");
        let cfg = why_cfg(
            tmp.path(),
            &format!(
                r#"#!/bin/sh
c=$(cat '{count}' 2>/dev/null || echo 0)
c=$((c + 1))
echo "$c" >'{count}'
if [ "$c" -lt 3 ]; then
  echo "Failed to connect to user scope bus via local transport: Connection refused" >&2
  exit 1
fi
echo active
exit 0
"#,
                count = count_file.display()
            ),
        );
        let id = "web-20261101-120000-BUS1";
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("prompt.1"), "go").unwrap();
        assert_eq!(
            crate::record::stage_checked(&job).unwrap().to_string(),
            "queued"
        );
    }

    // Persistent bus error without outcome fails `proj why`, preserving live jobs in reconcile.
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg = why_cfg(
            tmp.path(),
            "#!/bin/sh\necho 'Failed to connect to user scope bus' >&2\nexit 1\n",
        );
        let id = "web-20261101-120000-BUS2";
        let job = Job::new(&cfg, id);
        fs::create_dir_all(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.path("prompt.1"), "go").unwrap();
        let err = super::dispatch(&cfg, &["why".into(), id.into(), "--json".into()]).unwrap_err();
        assert_eq!(err.code, 1);

        // Once an outcome file exists, `proj why` reports that outcome even if systemd is down.
        fs::write(job.turn("1", "outcome"), "done\n").unwrap();
        assert_eq!(
            super::dispatch(&cfg, &["why".into(), id.into(), "--json".into()]).map_err(|f| f.code),
            Ok(())
        );
    }
}

#[test]
fn why_synchronizes_with_job_read_lock_during_policy_transition() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = why_cfg(tmp.path(), "#!/bin/sh\necho inactive\nexit 3\n");
    let id = "web-20261101-120000-LOCK";
    let job = Job::new(&cfg, id);
    fs::create_dir_all(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.path("prompt.1"), "go").unwrap();
    fs::write(
        crate::policy::path(&job, "park"),
        r#"{"state":"queued","turn":"1","first":false,"at":1}"#,
    )
    .unwrap();

    // Hold the exclusive job lock (as `proj _policy` does across park -> restoring -> turn launch)
    // and ensure `proj why` waits until the transition commits before reading state.
    let held = job.lock().unwrap();
    let cfg_wait = cfg.clone();
    let t = std::thread::spawn(move || {
        super::dispatch(&cfg_wait, &["why".into(), id.into(), "--json".into()])
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!t.is_finished(), "proj why must wait for job.read_lock()");
    fs::rename(
        crate::policy::path(&job, "park"),
        crate::policy::path(&job, "restoring"),
    )
    .unwrap();
    drop(held);
    t.join().unwrap().unwrap();
}
