//! `proj run --if-admitted` refused after its precheck let the start
//! through: the policy turns while the start is under way (in `agent new`,
//! or as the turn's start waits out its unit), and the refused start leaves
//! no job, host state, key or sandbox behind. One whose turn reached
//! `launch` keeps its job.

use super::super::{held_keys, start_job_with};
use super::*;
use burrow_settings::pipeline::{Level, seed};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// How the policy turns against the job's repo, sam/box.
#[derive(Clone, Copy, Debug)]
enum Turned {
    /// The pipeline goes below `jobs`.
    Level,
    /// The repo is paused.
    Paused,
    /// The repo is no longer allowed.
    Disallowed,
}

/// proj in a folder of its own, sam/box admitted by the settings' overlay
/// alone (no allowlist under it), every unit not found and each launch a
/// line in `launches`. Armed, `agent new` or the turn's start asking
/// systemd after its unit turns the policy.
struct Race {
    tmp: tempfile::TempDir,
    cfg: crate::config::Config,
    agent: PathBuf,
    overlay: String,
}

impl Race {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        let mut cfg: crate::config::Config =
            serde_json::from_value(crate::config::tests::example()).unwrap();
        cfg.jobs = t.join("jobs");
        cfg.projects = t.join("projects");
        cfg.host_state = Some(t.join("host"));
        cfg.inbox = None;
        fs::create_dir_all(t.join("projects/p")).unwrap();
        let pipeline = t.join("pipeline.json");
        seed(&pipeline, Level::Jobs).unwrap();
        cfg.settings = Some(burrow_settings::Config {
            overlay: t.join("overlay.json"),
            pipeline,
            host_roles: crate::config::tests::HOST_ROLES.map(String::from).into(),
            ..Default::default()
        });
        crate::config::tests::set(&mut cfg, t, &["role sweeper claude-api"]);
        let mut overlay: Value = fs::read(t.join("overlay.json"))
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or_else(|_| serde_json::json!({}));
        overlay["repos"]["sam/box"] = Value::Bool(true);
        let overlay = overlay.to_string();
        fs::write(t.join("overlay.json"), &overlay).unwrap();
        let turn = |hook: &str| {
            format!(
                "test \"$(cat '{armed}' 2>/dev/null)\" = {hook} && sh '{turn}'",
                armed = t.join("armed").display(),
                turn = t.join("turn.sh").display()
            )
        };
        let ctl = t.join("systemctl");
        burrow_test::executable(
            &ctl,
            format!(
                "#!/bin/sh\ncase \"$*\" in *LoadState*) {}; echo not-found ;; *is-active*) exit 3 ;; *ActiveState*) echo inactive ;; esac\n",
                turn("systemctl")
            ),
        );
        let run = t.join("systemd-run");
        burrow_test::executable(
            &run,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n",
                t.join("launches").display()
            ),
        );
        let agent = t.join("agent");
        burrow_test::executable(
            &agent,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\ncase \"$1\" in new) {turn}; echo web-7 ;; esac\n",
                calls = t.join("agent-calls").display(),
                turn = turn("agent")
            ),
        );
        cfg.tools.systemctl = ctl;
        cfg.tools.systemd_run = run;
        Self {
            tmp,
            cfg,
            agent,
            overlay,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    /// The policy turns as `hook` (`agent` or `systemctl`) is next run.
    fn arm(&self, turned: Turned, hook: &str) {
        let to = match turned {
            Turned::Level => {
                seed(&self.path("turned"), Level::Review).unwrap();
                self.path("pipeline.json")
            }
            Turned::Paused | Turned::Disallowed => {
                let mut overlay: Value = serde_json::from_str(&self.overlay).unwrap();
                let repos = overlay["repos"].as_object_mut().unwrap();
                if matches!(turned, Turned::Paused) {
                    repos.insert("sam/box".into(), Value::Bool(false));
                } else {
                    repos.remove("sam/box");
                }
                fs::write(self.path("turned"), overlay.to_string()).unwrap();
                self.path("overlay.json")
            }
        };
        fs::write(
            self.path("turn.sh"),
            format!(
                "cp '{}' '{}'\n",
                self.path("turned").display(),
                to.display()
            ),
        )
        .unwrap();
        fs::write(self.path("armed"), hook).unwrap();
    }

    /// The policy as it was, nothing armed.
    fn restore(&self) {
        fs::remove_file(self.path("armed")).unwrap();
        seed(&self.path("pipeline.json"), Level::Jobs).unwrap();
        fs::write(self.path("overlay.json"), &self.overlay).unwrap();
    }

    fn start(&self, new: &New) -> Result<String, Fail> {
        start_job_with(&self.cfg, new, "p", "task", self.agent.to_str().unwrap())
    }

    /// What `dir` holds but its dotfiles (the jobs folder's own state).
    fn named(&self, dir: &Path) -> Vec<String> {
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        names
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name)).unwrap_or_default()
    }

    fn key(&self, key: &str) -> PathBuf {
        self.cfg.jobs.join(".keys").join(key.replace('/', "+"))
    }

    fn key_start(&self, key: &str) -> PathBuf {
        self.cfg
            .jobs
            .join(".keys/.starts")
            .join(key.replace('/', "+"))
    }
}

fn sweep(key: Option<&str>, join: bool, vm: bool) -> New {
    New {
        role: Some("sweeper".into()),
        admission: Some(crate::policy::Identity::Repository("sam/box".into())),
        key: key.map(str::to_owned),
        join,
        vm,
        if_admitted: true,
        ..New::default()
    }
}

#[test]
fn a_start_refused_after_its_precheck_leaves_nothing_behind() {
    for turned in [Turned::Level, Turned::Paused, Turned::Disallowed] {
        for vm in [false, true] {
            for (key, join) in [
                (None, false),
                (Some("sweep/box"), false),
                (Some("sweep/box"), true),
            ] {
                let case = format!("{turned:?}, vm {vm}, key {key:?}, join {join}");
                let race = Race::new();
                let new = sweep(key, join, vm);
                race.arm(turned, if vm { "agent" } else { "systemctl" });
                let fail = race.start(&new).unwrap_err();
                let said = fail.say.clone().unwrap_or_default();
                assert_eq!(fail.code, 1, "{case}: {said}");
                // Refused by the turn's start, past the precheck (`proj run:
                // admission denied`, which makes no jobs folder).
                assert!(said.starts_with("proj: admission denied"), "{case}: {said}");
                assert!(race.cfg.jobs.is_dir(), "{case}: refused by the precheck");
                assert!(!said.contains("is left of"), "{case}: {said}");
                assert_eq!(race.named(&race.cfg.jobs), [""; 0], "{case}: its folder");
                assert_eq!(
                    race.named(&race.path("host")),
                    [""; 0],
                    "{case}: host state"
                );
                if let Some(key) = key {
                    assert!(
                        fs::symlink_metadata(race.key(key)).is_err(),
                        "{case}: its key"
                    );
                    assert!(!race.key_start(key).exists(), "{case}: its key's start");
                }
                let agent = if vm {
                    "new p --engine claude-api\nrm web-7\n"
                } else {
                    ""
                };
                assert_eq!(race.read("agent-calls"), agent, "{case}: its sandbox");
                assert_eq!(race.read("launches"), "", "{case}: launched");

                // Admitted again, the same start makes a job of its own.
                race.restore();
                let id = race.start(&new).unwrap();
                assert_eq!(race.named(&race.cfg.jobs), [id.as_str()], "{case}");
                assert_eq!(race.read("launches").lines().count(), 1, "{case}");
                if let Some(key) = key {
                    assert_eq!(
                        fs::read_link(race.key(key)).unwrap(),
                        Path::new(&id),
                        "{case}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_start_whose_launch_failed_keeps_its_job() {
    let mut race = Race::new();
    race.cfg.tools.systemd_run = "false".into();
    let fail = race
        .start(&sweep(Some("sweep/box"), true, false))
        .unwrap_err();
    let said = fail.say.unwrap_or_default();
    assert!(said.contains("couldn't start"), "{said}");
    let jobs = race.named(&race.cfg.jobs);
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    assert_eq!(race.named(&race.path("host")), jobs);
    assert_eq!(
        fs::read_link(race.key("sweep/box")).unwrap(),
        Path::new(&jobs[0])
    );
}

#[test]
fn a_refused_start_lets_go_only_of_a_key_its_job_still_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = keyed(tmp.path(), "not-found");
    let link = tmp.path().join("jobs/.keys/sweep+box");
    let start = tmp.path().join("jobs/.keys/.starts/sweep+box");
    hold(tmp.path(), "sweep/box", "other", false);
    // Taken since by another job: left as it stands, its start with it.
    held_keys::release(&cfg, "sweep/box", "refused").unwrap();
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("other"));
    assert!(start.exists());
    // Let go by a waiter: its start is the next taker's to write.
    fs::remove_file(&link).unwrap();
    held_keys::release(&cfg, "sweep/box", "refused").unwrap();
    assert!(start.exists());
    // Still the refused job's: let go, with its start.
    std::os::unix::fs::symlink("refused", &link).unwrap();
    held_keys::release(&cfg, "sweep/box", "refused").unwrap();
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(!start.exists());
}
