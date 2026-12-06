//! The fix jobs, with the stand-ins for runuser and proj (testing_tests.rs): pipeline
//! work, one job for a problem and its inputs while it's at work, and none
//! again while a run handed it on recently.

use std::fs::File;
use std::time::{Duration, SystemTime};

use super::*;
use crate::testing::Machine;

impl Machine {
    fn job(&self, key: &str) -> Option<String> {
        self.recorded(&format!("jobs/{key}"))
    }

    /// Its job, at work under `key`, ends.
    fn job_ends(&self, key: &str) {
        fs::remove_file(self.home(&format!("keys/{}", key.replace('/', "+")))).unwrap();
    }

    /// The key `key`'s problem is held under, said in `prompt`, by the job
    /// a run starts for it.
    fn key(&self, key: &str, prompt: &str) -> String {
        let mut start = vec!["--pipeline", "--role", "update"];
        if let Some(app) = &self.cfg.app {
            start.extend(["--app", app]);
        }
        start.extend([self.cfg.project.as_str(), prompt]);
        job_key(&self.cfg, key, &[], &start)
    }

    fn job_made(&self, key: &str, when: SystemTime) {
        File::options()
            .write(true)
            .open(self.cfg.state.join("jobs").join(key))
            .unwrap()
            .set_modified(when)
            .unwrap();
    }
}

#[test]
fn a_problem_gets_one_pipeline_job_while_its_at_work() {
    // A fix to what deploys everything goes ahead of everyone's jobs, in
    // the slot kept for it, never behind a project's long ones, under the
    // problem's key.
    let mut m = Machine::new();
    assert_eq!(
        dispatch(&m.cfg, "build-main", &[], "main doesn't build"),
        Some("homelab-1".into())
    );
    let held = m.key("build-main", "main doesn't build");
    assert!(held.starts_with("box-update/build-main/"), "{held}");
    assert_eq!(
        m.kept("proj.log"),
        format!("run --pipeline --role update --key {held} --join homelab main doesn't build\n")
    );
    assert_eq!(m.job("build-main"), Some("homelab-1".into()));

    // The same problem again while a run handed it on recently: no job.
    assert_eq!(
        dispatch(&m.cfg, "build-main", &[], "main doesn't build"),
        None
    );
    assert_eq!(m.kept("proj.log").lines().count(), 1);

    // 6 hours on, its job still waiting for a slot (a usage hold): it
    // keeps the problem, never a second job beside it (#1211), however the
    // run says it now (main has moved): nor is it joined, told otherwise.
    m.job_made(
        "build-main",
        SystemTime::now() - Duration::from_secs(7 * 3600),
    );
    assert_eq!(
        dispatch(&m.cfg, "build-main", &[], "main (moved) doesn't build"),
        Some("homelab-1".into())
    );
    assert_eq!(m.kept("proj.log").lines().count(), 1);
    assert_eq!(m.job("build-main"), Some("homelab-1".into()));
    // Its record lost, a run that starts it the same joins it.
    fs::remove_file(m.cfg.state.join("jobs/build-main")).unwrap();
    assert_eq!(
        dispatch(&m.cfg, "build-main", &[], "main doesn't build"),
        Some("homelab-1".into())
    );
    assert_eq!(m.kept("proj.log").lines().count(), 2);

    // Once its job has ended, and 6 hours on, the problem gets another,
    // told it as it is now, under the key that says so.
    m.job_ends(&held);
    m.job_made(
        "build-main",
        SystemTime::now() - Duration::from_secs(7 * 3600),
    );
    assert_eq!(
        dispatch(&m.cfg, "build-main", &[], "main (moved) doesn't build"),
        Some("homelab-3".into())
    );
    assert_eq!(m.job("build-main"), Some("homelab-3".into()));
    let now = m.key("build-main", "main (moved) doesn't build");
    assert_ne!(now, held);
    assert!(m.kept("proj.log").lines().last().unwrap().contains(&now));

    // With a machine App, the job acts as it.
    m.cfg.app = Some("workers".into());
    dispatch(&m.cfg, "switch", &[], "the switch failed");
    let held = m.key("switch", "the switch failed");
    assert_eq!(
        m.kept("proj.log").lines().last(),
        Some(
            format!("run --pipeline --role update --app workers --key {held} --join homelab the switch failed")
                .as_str()
        )
    );
}

// A problem whose job proj can't say has ended stays its: the job may be
// at work, so no run starts another beside it, whatever it says now, and
// its record stays as it was. One proj says has ended, or is none (removed
// by hand), goes to a fresh job.
#[test]
fn a_problem_stays_with_its_job_while_proj_cant_say_it_ended() {
    let m = Machine::new();
    let run = |prompt: &str| dispatch(&m.cfg, "build-main", &[], prompt);
    assert_eq!(run("main doesn't build"), Some("homelab-1".into()));
    let says = |rc: &str, said: Option<&str>| {
        m.job_made(
            "build-main",
            SystemTime::now() - Duration::from_secs(7 * 3600),
        );
        fs::write(m.home("lifecycle-rc"), rc).unwrap();
        match said {
            Some(said) => fs::write(m.home("lifecycle-said"), said).unwrap(),
            None => {
                let _ = fs::remove_file(m.home("lifecycle-said"));
            }
        }
    };
    // It can't read the job (1), isn't asked right (2), can't run (126,
    // 127), or says nothing.
    for (rc, said) in [
        ("1", None),
        ("2", None),
        ("126", None),
        ("127", None),
        ("0", None),
        ("0", Some("\n")),
    ] {
        says(rc, said);
        assert_eq!(run("main (moved) doesn't build"), None, "{rc} {said:?}");
        assert_eq!(m.kept("proj.log").lines().count(), 1, "{rc} {said:?}");
        assert_eq!(m.job("build-main"), Some("homelab-1".into()));
    }
    // Ended: the next is a fresh job, told the problem as it is now.
    says("0", Some("done\n"));
    assert_eq!(run("main (moved) doesn't build"), Some("homelab-2".into()));
    // None, as proj says of a job removed by hand: likewise.
    says(&NONE.to_string(), None);
    assert_eq!(
        run("main (moved again) doesn't build"),
        Some("homelab-3".into())
    );
    assert_eq!(m.job("build-main"), Some("homelab-3".into()));
}

#[test]
fn inputs_that_dont_build_are_one_job_a_set() {
    let m = Machine::new();
    let of = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Sorted, so the same set is the same key in whatever order a run
    // tried them.
    assert_eq!(
        problem(&m.cfg, "build-inputs", &of(&["nixpkgs-unstable", "burrow"])),
        "box-update/build-inputs/burrow:nixpkgs-unstable"
    );
    assert_eq!(
        problem(&m.cfg, "build-inputs", &of(&["burrow", "nixpkgs-unstable"])),
        "box-update/build-inputs/burrow:nixpkgs-unstable"
    );
    // Too many for a key, or a name a key can't take: their hash, the same
    // every run, with room for the start's digest after it.
    let many: Vec<String> = (0..40).map(|i| format!("input-number-{i}")).collect();
    let start = ["--pipeline", "homelab", "the prompt"];
    let k = job_key(&m.cfg, "build-inputs", &many, &start);
    assert!(
        burrow_process::job_key::valid(&k) && k.starts_with("box-update/build-inputs/"),
        "{k}"
    );
    assert_eq!(k, job_key(&m.cfg, "build-inputs", &many, &start));
    assert_ne!(k, job_key(&m.cfg, "build-inputs", &many[1..], &start));
    // The start is part of it: the prompt, and each flag.
    let reworded = ["--pipeline", "homelab", "the prompt, reworded"];
    assert_ne!(k, job_key(&m.cfg, "build-inputs", &many, &reworded));
    let flagged = ["--first", "homelab", "the prompt"];
    assert_ne!(k, job_key(&m.cfg, "build-inputs", &many, &flagged));
    let odd = problem(&m.cfg, "build-inputs", &of(&["a b"]));
    assert_eq!(odd.len(), "box-update/build-inputs/".len() + 16, "{odd}");
    // An input set's name that fills a key all but the start's room.
    let room = burrow_process::job_key::MAX - burrow_process::job_key::START;
    let long = "i".repeat(room - "box-update/build-inputs/".len());
    assert_eq!(problem(&m.cfg, "build-inputs", &of(&[&long])).len(), room);
    assert!(burrow_process::job_key::valid(&job_key(
        &m.cfg,
        "build-inputs",
        &of(&[&long]),
        &start
    )));
    let longer = format!("{long}i");
    assert!(burrow_process::job_key::valid(&job_key(
        &m.cfg,
        "build-inputs",
        &of(&[&longer]),
        &start
    )));
}

#[test]
fn a_job_proj_doesnt_take_is_no_job() {
    let m = Machine::new();
    fs::write(m.home("proj-down"), "").unwrap();
    assert_eq!(dispatch(&m.cfg, "health", &[], "it broke"), None);
    assert_eq!(m.job("health"), None);
    // So the next run hands it over.
    fs::remove_file(m.home("proj-down")).unwrap();
    assert_eq!(
        dispatch(&m.cfg, "health", &[], "it broke"),
        Some("homelab-2".into())
    );

    // An empty record is no job; one from a clock set back is recent.
    fs::write(m.cfg.state.join("jobs/activation"), "").unwrap();
    assert!(dispatch(&m.cfg, "activation", &[], "it failed").is_some());
    m.job_made("activation", SystemTime::now() + Duration::from_secs(3600));
    assert_eq!(dispatch(&m.cfg, "activation", &[], "it failed"), None);
}
