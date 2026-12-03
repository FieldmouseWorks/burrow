use super::*;
use crate::pipeline::{State, write};

struct Box {
    dir: tempfile::TempDir,
    cfg: Config,
}

impl Box {
    fn new(cn: &str) -> Box {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        let log = p("log");
        burrow_test::executable(
            p("systemctl"),
            format!("#!/bin/sh\necho \"systemctl $*\" >> {}\n", log.display()),
        );
        // runuser -u USER -- CN ARGS: the fake drops what runuser takes.
        burrow_test::executable(
            p("runuser"),
            format!(
                "#!/bin/sh\nshift 3\necho \"$CONARY_EVENTS_CONFIG $*\" >> {}\nexec \"$@\"\n",
                log.display()
            ),
        );
        burrow_test::executable(p("cn"), format!("#!/bin/sh\n{cn}\n"));
        std::fs::write(p("procs"), "1\n").unwrap();
        let cfg = Config {
            pipeline: p("pipeline.json"),
            run: p("run"),
            systemctl: p("systemctl"),
            flow: Some(Flow {
                runuser: p("runuser"),
                cn: p("cn"),
                user: "conary".into(),
                env: [("CONARY_EVENTS_CONFIG".into(), "events.json".into())].into(),
                procs: p("procs"),
                marker: p("flow-paused"),
                pause_seconds: 1,
                drain_seconds: 1,
            }),
        };
        Box { dir, cfg }
    }

    fn set(&self, layer: Level) {
        write(
            &self.cfg.pipeline,
            &State {
                layer,
                updated_at: 1,
                actor: "host".into(),
                reason: "a test".into(),
                drain: true,
                receipt: None,
            },
        )
        .unwrap();
    }

    /// What was run since the last look.
    fn ran(&self) -> Vec<String> {
        let log = self.dir.path().join("log");
        let said = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        said.lines()
            .map(|l| l.replace(&*self.cfg.cn(), "cn"))
            .collect()
    }

    fn flags(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.cfg.run)
            .map(|d| {
                d.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }
}

impl Config {
    fn cn(&self) -> String {
        self.flow.as_ref().unwrap().cn.display().to_string()
    }
}

#[test]
fn raising_sets_the_flags_then_starts_the_target() {
    let b = Box::new("exit 0");
    b.set(Level::Proofs);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags(), ["layer-proofs", "layer-train"]);
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-review.target pipeline-jobs.target",
            "systemctl stop pipeline-review.target",
            "systemctl start --no-block pipeline-proofs.target"
        ]
    );
    assert!(!b.cfg.flow.as_ref().unwrap().marker.exists());
}

#[test]
fn off_pauses_the_flow_then_stops_every_layer_and_jobs_lifts_its_own_pause() {
    let b = Box::new("exit 0");
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags().len(), 4);
    b.ran();
    b.set(Level::Off);
    let said = apply(&b.cfg).unwrap();
    assert!(b.flags().is_empty());
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target",
            "events.json cn flow pause --all --reason burrow pipeline: off, set by host: a test",
            "systemctl stop pipeline-train.target"
        ]
    );
    assert!(said.contains("the flow drained"), "{said}");
    let marker = &b.cfg.flow.as_ref().unwrap().marker;
    assert!(marker.exists());
    b.set(Level::Train);
    apply(&b.cfg).unwrap();
    assert!(
        b.ran()
            .contains(&"events.json cn flow resume --all".to_string())
    );
    assert!(!marker.exists());
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    assert!(
        !b.ran().iter().any(|l| l.contains("resume")),
        "a pause the switch didn't write is never lifted"
    );
}

#[test]
fn an_unreadable_level_is_off() {
    let b = Box::new("exit 0");
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    b.ran();
    std::fs::write(&b.cfg.pipeline, "{").unwrap();
    let said = apply(&b.cfg).unwrap();
    assert!(said.contains("can't be read"), "{said}");
    assert!(b.flags().is_empty());
    let ran = b.ran();
    assert_eq!(
        ran[0],
        "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target"
    );
    assert!(ran[1].contains("its level unreadable"), "{ran:?}");
    assert_eq!(ran[2], "systemctl stop pipeline-train.target");
}

#[test]
fn a_flow_that_refuses_its_pause_still_stops() {
    let b = Box::new("echo no such flag >&2; exit 2");
    b.set(Level::Off);
    let why = apply(&b.cfg).unwrap_err();
    assert!(why.contains("the flow's machine pause"), "{why}");
    assert!(
        b.ran()
            .contains(&"systemctl stop pipeline-train.target".to_string())
    );
    let marker = &b.cfg.flow.as_ref().unwrap().marker;
    assert!(!marker.exists());

    std::fs::write(marker, "prior pause").unwrap();
    assert!(apply(&b.cfg).is_err());
    assert!(marker.exists(), "a pre-existing marker is preserved");
}

#[test]
fn the_drain_is_bounded() {
    let b = Box::new("exit 0");
    std::fs::write(&b.cfg.flow.as_ref().unwrap().procs, "1\n2\n3\n").unwrap();
    b.set(Level::Off);
    let at = Instant::now();
    let said = apply(&b.cfg).unwrap();
    assert!(at.elapsed() < Duration::from_secs(5));
    assert!(said.contains("still had 2 worker(s)"), "{said}");
}

#[test]
fn a_stalled_flow_pause_times_out_and_still_stops() {
    let b = Box::new("exec sleep 30");
    b.set(Level::Off);
    let at = Instant::now();
    let why = apply(&b.cfg).unwrap_err();
    assert!(at.elapsed() < Duration::from_secs(5));
    assert!(why.contains("the flow's machine pause"), "{why}");
    assert!(why.contains("time limit"), "{why}");
    assert!(
        b.ran()
            .contains(&"systemctl stop pipeline-train.target".to_string())
    );
    let marker = &b.cfg.flow.as_ref().unwrap().marker;
    assert!(
        marker.exists(),
        "ambiguous pause timeout keeps marker for subsequent resume"
    );

    burrow_test::executable(&b.cfg.flow.as_ref().unwrap().cn, "#!/bin/sh\nexit 0\n");
    b.set(Level::Train);
    apply(&b.cfg).unwrap();
    assert!(
        b.ran()
            .contains(&"events.json cn flow resume --all".to_string())
    );
    assert!(!marker.exists());
}

#[test]
fn a_failed_apply_is_retried_without_a_file_change() {
    let mut b = Box::new("exit 0");
    let marker = b.dir.path().join("failed-once");
    let log = b.dir.path().join("log");
    let flaky_systemctl = b.dir.path().join("systemctl-flaky");
    burrow_test::executable(
        &flaky_systemctl,
        format!(
            "#!/bin/sh\necho \"systemctl $*\" >> {}\nif [ ! -e {} ]; then\n  touch {}\n  echo 'transient error' >&2\n  exit 1\nfi\n",
            log.display(),
            marker.display(),
            marker.display()
        ),
    );
    b.cfg.systemctl = flaky_systemctl;
    b.set(Level::Jobs);

    let said = watch_with(&b.cfg, Duration::from_millis(50), |_| true).unwrap();
    assert!(said.contains("pipeline-jobs.target started"), "{said}");
    assert_eq!(
        b.flags(),
        ["layer-jobs", "layer-proofs", "layer-review", "layer-train"]
    );
    assert_eq!(
        b.ran(),
        [
            "systemctl start --no-block pipeline-jobs.target",
            "systemctl start --no-block pipeline-jobs.target"
        ]
    );
}

#[test]
fn pause_and_resume_work_under_a_symlinked_state_dir() {
    let mut b = Box::new("exit 0");
    let real = b.dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let state = b.dir.path().join("state");
    std::os::unix::fs::symlink(&real, &state).unwrap();
    b.cfg.pipeline = state.join("pipeline.json");
    b.cfg.flow.as_mut().unwrap().marker = state.join("flow-paused");

    b.set(Level::Off);
    apply(&b.cfg).unwrap();
    assert!(real.join("flow-paused").exists());

    b.set(Level::Train);
    apply(&b.cfg).unwrap();
    assert!(
        b.ran()
            .contains(&"events.json cn flow resume --all".to_string())
    );
    assert!(!real.join("flow-paused").exists());
}

#[test]
fn lowering_stops_triggers_before_flags_and_pause_and_stops_member_services() {
    let mut b = Box::new("exit 0");
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags().len(), 4);
    b.ran();

    let log = b.dir.path().join("log");
    let systemctl = b.dir.path().join("systemctl-members");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\necho \"systemctl $*\" >> {}\nif [ \"$1\" = show ]; then\n  echo \"conary-gate-reuse.path conary-gate-reuse.service burrow-events-deliveries-8787.socket pipeline-proofs.target conary-gate-reuse.service\"\nfi\n",
            log.display()
        ),
    );
    burrow_test::executable(
        &b.cfg.flow.as_ref().unwrap().cn,
        format!(
            "#!/bin/sh\nif [ -z \"$(ls -A {} 2>/dev/null)\" ]; then echo \"flags-empty\" >> {}; fi\nexit 0\n",
            b.cfg.run.display(),
            log.display()
        ),
    );
    b.cfg.systemctl = systemctl;

    b.set(Level::Off);
    apply(&b.cfg).unwrap();
    assert!(b.flags().is_empty());
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target",
            "systemctl stop -- conary-gate-reuse.path burrow-events-deliveries-8787.socket",
            "events.json cn flow pause --all --reason burrow pipeline: off, set by host: a test",
            "flags-empty",
            "systemctl stop pipeline-train.target conary-gate-reuse.service",
        ]
    );
}

#[test]
fn lowering_unquotes_systemd_escaped_member_units() {
    let mut b = Box::new("exit 0");
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    b.ran();

    let log = b.dir.path().join("log");
    let systemctl = b.dir.path().join("systemctl-quoted");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\nprintf 'systemctl %s\\n' \"$*\" >> {}\nif [ \"$1\" = show ]; then\n  printf '%s\\n' '\"proj-inbox@tusanhomichi-foresight\\\\x2drevival.service\" burrow-events.service'\nfi\n",
            log.display()
        ),
    );
    b.cfg.systemctl = systemctl;

    b.set(Level::Off);
    apply(&b.cfg).unwrap();
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target",
            "events.json cn flow pause --all --reason burrow pipeline: off, set by host: a test",
            "systemctl stop pipeline-train.target proj-inbox@tusanhomichi-foresight\\x2drevival.service burrow-events.service",
        ]
    );
}

#[test]
fn failed_member_query_still_stops_target_and_returns_err() {
    let mut b = Box::new("exit 0");
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    b.ran();

    let log = b.dir.path().join("log");
    let systemctl = b.dir.path().join("systemctl-show-fails");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\necho \"systemctl $*\" >> {}\nif [ \"$1\" = show ]; then\n  echo 'dbus unavailable' >&2\n  exit 1\nfi\n",
            log.display()
        ),
    );
    b.cfg.systemctl = systemctl;

    b.set(Level::Off);
    let err = apply(&b.cfg).unwrap_err();
    assert!(err.contains("dbus unavailable"), "{err}");
    assert!(b.flags().is_empty());
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target",
            "events.json cn flow pause --all --reason burrow pipeline: off, set by host: a test",
            "systemctl stop pipeline-train.target",
        ]
    );
}
