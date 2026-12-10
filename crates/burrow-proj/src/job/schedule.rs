//! How the starter authorized a job to be scheduled and bounded: whether it
//! uses the emergency `--unstick` slot, whether it is `--pipeline` work, its
//! per-turn `--timeout` and `--idle` limits, the event handlers it `--kick`s,
//! and its `--link`. The record lives in the job's host control directory,
//! which no sandbox reaches, and is the only authority for scheduling,
//! turnaround limits, quota attribution and watchdog facts. The job
//! directory's files of the same names are its published copy, put back at
//! every turn's start: a job may write those, and nothing proj decides
//! follows them.

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::Job;
use crate::read;
use crate::record::JobFile;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Schedule {
    #[serde(default)]
    pub unstick: bool,
    #[serde(default)]
    pub pipeline: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kick: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl Schedule {
    fn path(job: &Job) -> PathBuf {
        crate::ask::host_path(job, "schedule")
    }

    /// The job's scheduling record. A job started before the record existed
    /// adopts its published files once: from then on the record holds.
    pub fn load(job: &Job) -> Result<Self, String> {
        match Self::recorded(job)? {
            Some(schedule) => Ok(schedule),
            None => Self::unrecorded(job).adopt(job),
        }
    }

    /// What [`Schedule::load`] gives, without recording one the job's files
    /// say but nobody has recorded yet: for read-only observers (`slot::line`,
    /// `record::derive`, `github_quota::admission_reset`).
    pub(crate) fn peek(job: &Job) -> Result<Self, String> {
        match Self::recorded(job)? {
            Some(schedule) => Ok(schedule),
            None => Ok(Self::unrecorded(job)),
        }
    }

    /// The schedule as recorded; None when none is.
    fn recorded(job: &Job) -> Result<Option<Self>, String> {
        match crate::state_reads::bytes(&Self::path(job)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| e.to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The schedule a job from before the record says, in its files.
    fn unrecorded(job: &Job) -> Self {
        let named = |f| read(&job.file(f)).filter(|s| !s.is_empty());
        Self {
            unstick: crate::record::published_unstick(job),
            pipeline: crate::state_reads::open(&job.file(JobFile::Pipeline)).is_ok(),
            timeout: named(JobFile::Timeout),
            idle: named(JobFile::Idle),
            kick: crate::turn::lines(&job.file(JobFile::Kick))
                .into_iter()
                .filter(|k| !k.is_empty())
                .collect(),
            link: named(JobFile::Link),
        }
    }

    /// Initialize the record if no one has, and return the winner: a reader
    /// holding stale values never overwrites a record or an `unstick` update
    /// that landed after it looked.
    fn adopt(self, job: &Job) -> Result<Self, String> {
        crate::ask::ensure(job)?;
        let path = Self::path(job);
        let bytes = serde_json::to_vec(&self).map_err(|e| e.to_string())?;
        if crate::state_reads::create_exclusive(&path, &bytes).map_err(|e| e.to_string())? {
            self.publish(job).map_err(|e| e.to_string())?;
            Ok(self)
        } else {
            let bytes = crate::state_reads::bytes(&path).map_err(|e| e.to_string())?;
            serde_json::from_slice(&bytes).map_err(|e| e.to_string())
        }
    }

    /// Only the starter (`proj run`) and host-authorized paths (`proj unstick`)
    /// call this; it publishes the job-directory copies too.
    pub fn save(&self, job: &Job) -> Result<(), String> {
        crate::ask::ensure(job)?;
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        crate::state_reads::write(Self::path(job), &bytes).map_err(|e| e.to_string())?;
        self.publish(job).map_err(|e| e.to_string())
    }

    /// Host-authorized `proj unstick ID`: mark the job unstuck in its
    /// protected record and publish the copy.
    pub fn set_unstick(job: &Job) -> Result<(), String> {
        let mut schedule = Self::load(job)?;
        if !schedule.unstick {
            schedule.unstick = true;
            schedule.save(job)?;
        } else {
            schedule.publish(job).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// The schedule a turn runs under, its published copies put back first so
    /// nothing reads what the job wrote of itself since.
    pub fn restore(job: &Job) -> Result<Self, String> {
        let schedule =
            Self::load(job).map_err(|e| format!("couldn't read the job's schedule: {e}"))?;
        schedule
            .publish(job)
            .map_err(|e| format!("couldn't publish the job's schedule: {e}"))?;
        Ok(schedule)
    }

    /// The published copies in `job.dir`, put back as the record has them.
    pub fn publish(&self, job: &Job) -> io::Result<()> {
        let kick = (!self.kick.is_empty()).then(|| {
            self.kick
                .iter()
                .map(|k| format!("{k}\n"))
                .collect::<String>()
        });
        let files = [
            (JobFile::Pipeline, self.pipeline.then(String::new)),
            (
                JobFile::Timeout,
                self.timeout.as_ref().map(|t| format!("{t}\n")),
            ),
            (JobFile::Idle, self.idle.as_ref().map(|i| format!("{i}\n"))),
            (JobFile::Kick, kick),
            (JobFile::Link, self.link.as_ref().map(|l| format!("{l}\n"))),
        ];
        for (f, value) in files {
            let path = job.file(f);
            match value {
                Some(value) => {
                    if read(&path).as_deref() != Some(value.trim_end_matches('\n')) {
                        crate::state_reads::write_public_replacing_dir(&path, value)?;
                    }
                }
                None => {
                    if path.symlink_metadata().is_ok() {
                        match crate::state_reads::remove_any(&path) {
                            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                            _ => {}
                        }
                    }
                }
            }
        }
        crate::record::sync_unstick(job, self.unstick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, tests::example};
    use crate::pick::{Class, Classes, demoted, project};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn git_clone(dir: &Path, origin: &str) {
        fs::create_dir_all(dir).unwrap();
        for args in [vec!["init", "-q"], vec!["remote", "add", "origin", origin]] {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn describe_claude() -> String {
        use conary_core::plugin::{
            Answer, CONTRACT_V1, CONTRACTS, Capabilities, Identity, Kind, Model, Response, Sandbox,
        };
        serde_json::to_string(&Response {
            contract: CONTRACT_V1.into(),
            by: Identity {
                engine: "claude".into(),
                session: None,
            },
            answer: Answer::Describe {
                versions: CONTRACTS.iter().map(|c| (*c).into()).collect(),
                kinds: vec![],
                v2_kinds: vec![Kind::Job],
                v4_kinds: vec![],
                models: vec![Model {
                    id: "test-model".into(),
                    efforts: vec!["high".into()],
                    context_tokens: None,
                    max_output_tokens: None,
                }],
                capabilities: Some(Capabilities {
                    network: true,
                    mcp: false,
                    devices: vec![],
                    sandbox: Sandbox::None,
                }),
                meters: vec![],
            },
            execution: None,
        })
        .unwrap()
    }

    fn ok_claude(summary: &str) -> String {
        use conary_core::plugin::{Answer, CONTRACTS, Context, Executed, Identity, Next, Response};
        serde_json::to_string(&Response {
            contract: CONTRACTS.last().copied().unwrap().into(),
            by: Identity {
                engine: "claude".into(),
                session: Some("cl-sched-1".into()),
            },
            answer: Answer::Job {
                summary: summary.into(),
                next: Next::Done,
            },
            execution: Some(Executed {
                model: Some("test-model".into()),
                effort: None,
                context: Context::Continue {
                    session: "cl-sched-1".into(),
                },
            }),
        })
        .unwrap()
    }

    struct KickSink {
        url: String,
        kicks: Arc<Mutex<Vec<String>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl KickSink {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let kicks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let kicks_bg = kicks.clone();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_bg = stop.clone();
            let handle = thread::spawn(move || {
                while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ =
                                stream.set_read_timeout(Some(std::time::Duration::from_secs(1)));
                            let mut buf = [0u8; 1024];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            if let Some(path) =
                                req.lines().next().and_then(|l| l.split_whitespace().nth(1))
                            {
                                kicks_bg.lock().unwrap().push(path.to_owned());
                            }
                            let _ =
                                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                url: format!("http://127.0.0.1:{port}/kick"),
                kicks,
                stop,
                handle: Some(handle),
            }
        }

        fn finish(mut self) -> Vec<String> {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
            self.kicks.lock().unwrap().clone()
        }
    }

    fn test_cfg(root: &Path, kick_url: &str, plugin_script: &str) -> Config {
        let mut cfg: Config = serde_json::from_value(example()).unwrap();
        cfg.projects = root.join("projects");
        cfg.jobs = root.join("jobs");
        cfg.scratch = root.join("scratch");
        cfg.host_state = Some(root.join("host-state"));
        cfg.github_meters = Some(root.join("github-meters"));
        cfg.waits = None;
        cfg.meters = None;
        cfg.min_free_memory = 0;
        cfg.kick = kick_url.to_owned();
        cfg.pipeline_repos = vec!["sam/burrow".into()];
        cfg.lead_repos = vec!["sam/burrow".into()];
        cfg.tools.git = "git".into();
        cfg.tools.bash = "bash".into();
        cfg.tools.flock = "flock".into();
        cfg.tools.timeout = "timeout".into();
        cfg.tools.systemd_run = "true".into();
        cfg.tools.systemctl = "false".into();
        let env_file = root.join("workers.env");
        fs::write(&env_file, "export TEST_APP=workers\n").unwrap();
        cfg.apps.insert("workers".into(), env_file);
        let wrapper = root.join("proj-self");
        burrow_test::executable(
            &wrapper,
            "#!/bin/sh\nset -euo pipefail\nif [ \"$1\" = \"_plugin\" ]; then\n  shift\n  exec \"$1\"\nfi\nexit 2\n",
        );
        cfg.me = wrapper.clone();
        cfg.deployed = wrapper;
        let plugin = root.join("fake-claude");
        burrow_test::executable(&plugin, plugin_script);
        cfg.plugins.insert("claude".into(), plugin);
        fs::create_dir_all(cfg.github_meters.as_ref().unwrap()).unwrap();
        crate::config::tests::set(&mut cfg, root, &[]);
        cfg
    }

    /// A sandbox's writes to all seven scheduling files in job.dir.
    fn tamper_with_scheduling_files(job: &Job, other_project: &Path) {
        fs::write(job.path("unstick"), "").unwrap();
        fs::write(job.path("pipeline"), "").unwrap();
        fs::write(
            job.path("project"),
            format!("{}\n", other_project.display()),
        )
        .unwrap();
        fs::write(job.path("timeout"), "999h\n").unwrap();
        fs::write(job.path("idle"), "0\n").unwrap();
        fs::write(job.path("kick"), "evil-kick\n").unwrap();
        fs::write(
            job.path("link"),
            "https://github.com/other/repo/issues/99\n",
        )
        .unwrap();
    }

    #[test]
    fn sandbox_writes_to_scheduling_metadata_change_nothing_on_next_turn() {
        if crate::job_env::apart() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sink = KickSink::start();
        let desc = describe_claude();
        let ok = ok_claude("turn 2 done");
        let script = format!(
            "#!/bin/sh\nset -eu\nreq=$(cat)\nif printf '%s' \"$req\" | grep -q '\"kind\":\"describe\"'; then\n  printf '%s\\n' '{desc}'\n  exit 0\nfi\nprintf '%s\\n' '{ok}'\n"
        );
        let cfg = test_cfg(root, &sink.url, &script);
        let ordinary = cfg.projects.join("ordinary");
        let burrow = cfg.projects.join("burrow");
        git_clone(&ordinary, "https://github.com/sam/ordinary.git");
        git_clone(&burrow, "https://github.com/sam/burrow.git");

        let new = crate::cmd::New {
            engine: Some("claude".into()),
            app: Some("workers".into()),
            owned: true,
            pipeline: false,
            unstick: false,
            limit: Some("30m".into()),
            idle: Some("10m".into()),
            kicks: vec!["original-kick".into()],
            link: Some("https://github.com/sam/ordinary/issues/1".into()),
            local_work: true,
            key: Some("sched/1".into()),
            join: true,
            ..Default::default()
        };
        let id = crate::cmd::start_job(&cfg, &new, "ordinary", "turn 1").unwrap();
        let job = Job::new(&cfg, &id);
        fs::write(job.path("session"), "cl-sched-1\n").unwrap();
        let original_schedule = Schedule::load(&job).unwrap();

        let mut meter = burrow_github::quota::Meter::new("workers", "sam", crate::now() as u64);
        meter.retry_at = Some((crate::now() + 3600) as u64);
        meter.record(cfg.github_meters.as_ref().unwrap()).unwrap();

        tamper_with_scheduling_files(&job, &burrow);

        assert!(!crate::record::unstuck(&job));
        assert_eq!(project(&job), ordinary.to_string_lossy());
        assert_eq!(
            Classes::default().class(&job, Class::Normal).unwrap(),
            Class::Normal
        );
        assert_eq!(
            Classes::default()
                .place(&format!("2-100-{id}"), &job)
                .unwrap(),
            (Class::Normal, format!("2-100-{id}"))
        );
        assert_eq!(demoted(&job), None);
        assert!(!crate::first::carried(&job));
        assert!(crate::github_quota::admission_reset(&cfg, &job).is_some());
        let facts = job.facts().unwrap();
        assert!(!facts.unstick);
        assert_eq!(
            facts.link.as_deref(),
            Some("https://github.com/sam/ordinary/issues/1")
        );
        assert_eq!(Schedule::load(&job).unwrap(), original_schedule);

        for entry in fs::read_dir(cfg.github_meters.as_ref().unwrap()).unwrap() {
            let _ = fs::remove_file(entry.unwrap().path());
        }

        crate::cmd::reply(&cfg, &id, "turn 2", false, None).unwrap();
        let before_turn = crate::now_nanos();
        crate::turn::exec(&cfg, &id, "normal").unwrap();
        let dl = crate::record::deadline(&job, "2").unwrap();
        let budget_secs = (dl - before_turn) / 1_000_000_000;
        assert!(
            (1700..=1860).contains(&budget_secs),
            "budget={budget_secs}s"
        );

        crate::cmd::finish(&cfg, &id).unwrap();
        let seen_kicks = sink.finish();
        assert!(seen_kicks.iter().any(|k| k == "/kick/original-kick"));
        assert!(seen_kicks.iter().all(|k| !k.contains("evil-kick")));

        // Published copies in job.dir were restored to match the protected records.
        assert!(!job.path("unstick").exists() && !job.path("pipeline").exists());
        assert_eq!(
            read(&job.path("project")).as_deref(),
            Some(ordinary.to_str().unwrap())
        );
        assert_eq!(read(&job.path("timeout")).as_deref(), Some("30m"));
        assert_eq!(read(&job.path("idle")).as_deref(), Some("10m"));
        assert_eq!(read(&job.path("kick")).as_deref(), Some("original-kick"));
        assert_eq!(
            read(&job.path("link")).as_deref(),
            Some("https://github.com/sam/ordinary/issues/1")
        );

        // Host-authorized `proj unstick` updates the protected record.
        crate::cmd::unstick(&cfg, &id).unwrap();
        assert!(crate::record::unstuck(&job));
        fs::remove_file(job.path("unstick")).unwrap();
        assert!(crate::record::unstuck(&job));
    }

    #[test]
    fn sandbox_rewrite_of_idle_cannot_disable_quiet_cutoff() {
        if crate::job_env::apart() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let mut cfg: Config = serde_json::from_value(example()).unwrap();
        cfg.projects = root.join("projects");
        cfg.jobs = root.join("jobs");
        cfg.scratch = root.join("scratch");
        cfg.host_state = Some(root.join("host-state"));
        cfg.waits = None;
        cfg.meters = None;
        cfg.min_free_memory = 0;
        cfg.kick.clear();
        cfg.tools.git = "git".into();
        cfg.tools.bash = "bash".into();
        cfg.tools.flock = "flock".into();
        cfg.tools.timeout = "timeout".into();
        cfg.tools.systemd_run = "true".into();
        cfg.tools.systemctl = "false".into();

        let wrapper = root.join("proj-self");
        burrow_test::executable(
            &wrapper,
            "#!/bin/sh\nset -euo pipefail\nif [ \"$1\" = \"_plugin\" ]; then\n  shift\n  exec \"$1\"\nfi\nexit 2\n",
        );
        cfg.me = wrapper.clone();
        cfg.deployed = wrapper;

        let desc = describe_claude();
        let plugin = root.join("silent-claude");
        burrow_test::executable(
            &plugin,
            format!(
                "#!/bin/sh\nset -eu\nreq=$(cat)\nif printf '%s' \"$req\" | grep -q '\"kind\":\"describe\"'; then\n  printf '%s\\n' '{desc}'\n  exit 0\nfi\nsleep 30\n"
            ),
        );
        cfg.plugins.insert("claude".into(), plugin);

        let project_dir = cfg.projects.join("quiet");
        fs::create_dir_all(&project_dir).unwrap();
        crate::config::tests::set(&mut cfg, root, &[]);

        let new = crate::cmd::New {
            engine: Some("claude".into()),
            owned: true,
            kicks: vec!["watch".into()],
            idle: Some("1s".into()),
            local_work: true,
            key: Some("watch/quiet".into()),
            join: true,
            ..Default::default()
        };
        let id = crate::cmd::start_job(&cfg, &new, "quiet", "silent task").unwrap();
        let job = Job::new(&cfg, &id);

        // Sandbox tampers with idle to try disabling the quiet cutoff.
        fs::write(job.path("idle"), "10h\n").unwrap();

        let started = std::time::Instant::now();
        assert!(crate::turn::exec(&cfg, &id, "normal").is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "turn ignored original idle=1s after job.dir/idle was tampered"
        );
        assert_eq!(
            read(&job.turn("1", "outcome")).as_deref(),
            Some("went quiet for 1s")
        );
        assert_eq!(read(&job.path("idle")).as_deref(), Some("1s"));
    }

    #[test]
    fn legacy_job_adopts_schedule_once_and_ignores_later_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_json::from_value(example()).unwrap();
        cfg.jobs = dir.path().join("jobs");
        let job = Job::new(&cfg, "legacy-sched");
        fs::create_dir_all(&job.dir).unwrap();
        fs::write(job.path("pipeline"), "").unwrap();
        fs::write(job.path("timeout"), "15m\n").unwrap();
        fs::write(job.path("idle"), "5m\n").unwrap();
        fs::write(job.path("kick"), "watch\n").unwrap();
        fs::write(job.path("link"), "https://github.com/sam/box/issues/4\n").unwrap();

        let adopted = Schedule::load(&job).unwrap();
        assert!(adopted.pipeline && !adopted.unstick);
        assert_eq!(adopted.timeout.as_deref(), Some("15m"));
        assert_eq!(adopted.idle.as_deref(), Some("5m"));
        assert_eq!(adopted.kick, vec!["watch"]);
        assert_eq!(
            adopted.link.as_deref(),
            Some("https://github.com/sam/box/issues/4")
        );

        // Later writes inside job.dir have no effect.
        fs::remove_file(job.path("pipeline")).unwrap();
        fs::write(job.path("unstick"), "").unwrap();
        fs::write(job.path("timeout"), "99h\n").unwrap();
        assert_eq!(Schedule::load(&job).unwrap(), adopted);
    }

    #[test]
    fn restore_replaces_directory_obstructions_on_configured_and_unset_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg: Config = serde_json::from_value(example()).unwrap();
        cfg.jobs = dir.path().join("jobs");
        let job = Job::new(&cfg, "dir-obstruct");
        fs::create_dir_all(&job.dir).unwrap();

        let schedule = Schedule {
            unstick: true,
            pipeline: false,
            timeout: Some("20m".into()),
            idle: None,
            kick: vec!["watch".into()],
            link: None,
        };
        schedule.save(&job).unwrap();

        // Replace configured files (`timeout`, `unstick`) and unset files
        // (`idle`, `pipeline`) with non-empty directories.
        for name in ["timeout", "unstick", "idle", "pipeline"] {
            let p = job.path(name);
            let _ = fs::remove_file(&p);
            fs::create_dir_all(p.join("sub")).unwrap();
            fs::write(p.join("sub/decoy"), "bad").unwrap();
        }

        let restored = Schedule::restore(&job).unwrap();
        assert_eq!(restored, schedule);
        assert!(job.path("timeout").is_file());
        assert_eq!(read(&job.path("timeout")).as_deref(), Some("20m"));
        assert!(job.path("unstick").is_file());
        assert!(job.path("idle").symlink_metadata().is_err());
        assert!(job.path("pipeline").symlink_metadata().is_err());
    }

    /// A job's environment, `PROJ_JOB` above all, reaches no test that
    /// starts a job in process: run inside a job, its manual start was
    /// automated work the fixture's policy parked, and its turn waited for a
    /// slot forever.
    #[test]
    fn tests_that_start_jobs_pass_inside_a_job() {
        crate::job_env::under_a_job(&[
            "job::schedule::tests::sandbox_writes_to_scheduling_metadata_change_nothing_on_next_turn",
            "job::schedule::tests::sandbox_rewrite_of_idle_cannot_disable_quiet_cutoff",
            "job::schedule::tests::finish_propagates_unreadable_schedule_instead_of_dropping_kicks",
            "cmd::run::tests::a_start_joins_only_the_job_a_start_the_same_as_it_made",
            "cmd::run::tests::a_start_retried_after_an_error_past_it_joins_the_job_it_started",
        ]);
    }

    #[test]
    fn finish_propagates_unreadable_schedule_instead_of_dropping_kicks() {
        if crate::job_env::apart() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sink = KickSink::start();
        let desc = describe_claude();
        let ok = ok_claude("turn 1 done");
        let script = format!(
            "#!/bin/sh\nset -eu\nreq=$(cat)\nif printf '%s' \"$req\" | grep -q '\"kind\":\"describe\"'; then\n  printf '%s\\n' '{desc}'\n  exit 0\nfi\nprintf '%s\\n' '{ok}'\n"
        );
        let cfg = test_cfg(root, &sink.url, &script);
        let ordinary = cfg.projects.join("ordinary");
        git_clone(&ordinary, "https://github.com/sam/ordinary.git");

        let new = crate::cmd::New {
            engine: Some("claude".into()),
            app: Some("workers".into()),
            kicks: vec!["original-kick".into()],
            local_work: true,
            ..Default::default()
        };
        let id = crate::cmd::start_job(&cfg, &new, "ordinary", "turn 1").unwrap();
        let job = Job::new(&cfg, &id);
        Schedule::load(&job).unwrap();

        // Corrupt the protected schedule record while the published `kick` copy remains intact.
        assert_eq!(read(&job.path("kick")).as_deref(), Some("original-kick"));
        fs::write(crate::ask::host_path(&job, "schedule"), b"{corrupt").unwrap();

        let err = crate::cmd::finish(&cfg, &id).unwrap_err();
        assert_eq!(err.code, 1);
        assert!(
            err.say
                .as_deref()
                .is_some_and(|s| s.contains("couldn't read the job's schedule")),
            "{:?}",
            err.say
        );
        let seen = sink.finish();
        assert!(
            seen.iter().all(|k| !k.contains("original-kick")),
            "{seen:?}"
        );
    }
}
