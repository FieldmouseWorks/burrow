use super::*;
use crate::pipeline::{State, write};

struct Box {
    dir: tempfile::TempDir,
    cfg: Config,
}

impl Box {
    fn new() -> Box {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        let log = p("log");
        burrow_test::executable(
            p("systemctl"),
            format!("#!/bin/sh\necho \"systemctl $*\" >> {}\n", log.display()),
        );
        let cfg = Config {
            pipeline: p("pipeline.json"),
            run: p("run"),
            systemctl: p("systemctl"),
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
        said.lines().map(String::from).collect()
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

#[test]
fn raising_sets_the_flags_then_starts_the_target() {
    let b = Box::new();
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
}

#[test]
fn off_stops_every_layer_and_jobs_restarts_them() {
    let b = Box::new();
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags().len(), 4);
    b.ran();
    b.set(Level::Off);
    apply(&b.cfg).unwrap();
    assert!(b.flags().is_empty());
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target",
            "systemctl stop pipeline-train.target"
        ]
    );
    b.set(Level::Train);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags(), ["layer-train"]);
}

#[test]
fn an_unreadable_level_is_off() {
    let b = Box::new();
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    b.ran();
    std::fs::write(&b.cfg.pipeline, "{").unwrap();
    let said = apply(&b.cfg).unwrap();
    assert!(said.contains("can't be read"), "{said}");
    assert!(b.flags().is_empty());
    assert_eq!(
        b.ran(),
        [
            "systemctl show -p ConsistsOf --value pipeline-train.target pipeline-proofs.target pipeline-review.target pipeline-jobs.target",
            "systemctl stop pipeline-train.target"
        ]
    );
}

#[test]
fn a_failed_apply_is_retried_without_a_file_change() {
    let mut b = Box::new();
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
fn apply_works_under_a_symlinked_state_dir() {
    let mut b = Box::new();
    let real = b.dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let state = b.dir.path().join("state");
    std::os::unix::fs::symlink(&real, &state).unwrap();
    b.cfg.pipeline = state.join("pipeline.json");

    b.set(Level::Train);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags(), ["layer-train"]);
    b.set(Level::Off);
    apply(&b.cfg).unwrap();
    assert!(b.flags().is_empty());
}

#[test]
fn lowering_stops_triggers_before_flags_and_stops_member_services() {
    let mut b = Box::new();
    b.set(Level::Jobs);
    apply(&b.cfg).unwrap();
    assert_eq!(b.flags().len(), 4);
    b.ran();

    let log = b.dir.path().join("log");
    let systemctl = b.dir.path().join("systemctl-members");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\nif [ \"$1\" = stop ] && [ \"$2\" != -- ] && [ -z \"$(ls -A {} 2>/dev/null)\" ]; then echo \"flags-empty\" >> {}; fi\necho \"systemctl $*\" >> {}\nif [ \"$1\" = show ]; then\n  echo \"conary-gate-reuse.path conary-gate-reuse.service burrow-events-deliveries-8787.socket pipeline-proofs.target conary-gate-reuse.service\"\nfi\n",
            b.cfg.run.display(),
            log.display(),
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
            "flags-empty",
            "systemctl stop pipeline-train.target conary-gate-reuse.service",
        ]
    );
}

#[test]
fn lowering_unquotes_systemd_escaped_member_units() {
    let mut b = Box::new();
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
            "systemctl stop pipeline-train.target proj-inbox@tusanhomichi-foresight\\x2drevival.service burrow-events.service",
        ]
    );
}

#[test]
fn failed_member_query_still_stops_target_and_returns_err() {
    let mut b = Box::new();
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
            "systemctl stop pipeline-train.target",
        ]
    );
}
