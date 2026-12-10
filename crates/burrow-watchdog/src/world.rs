//! What a pass acts through: proj, burrow-events' kick port and notify, what
//! it reads of a held stall's condition, and the read-only looks a stall's
//! preflight takes ([`crate::preflight`]).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::hold::Condition;
use crate::preflight::{Look, Reader};
use crate::rule::github;

/// The most a look may print: past it, it's unread rather than cut, and
/// the preflight caps what it shows of the rest far below this.
const LOOK_MAX: usize = 1 << 20;

pub trait World {
    /// proj with these arguments: whether it succeeded, and what it printed.
    fn proj(&self, args: &[&str]) -> (bool, String);
    /// Start a burrow-events pass now (HANDLER[/OWNER/REPO]). Best effort: a
    /// kick that doesn't get through leaves a stall that goes on to its job.
    fn kick(&self, path: &str);
    /// notify with these arguments: its exit status, None if it didn't run.
    fn notify(&self, args: &[&str]) -> Option<i32>;
    /// What a held stall's condition reads now, as [`Condition::holds`]
    /// takes it; None when it can't be read, which holds.
    fn reading(&self, on: &Condition) -> Option<String>;
    /// What a read-only look prints ([`Look`]): None when it can't be read
    /// in its time, fails, or there's nothing to look with, which leaves
    /// the stall to its job as it was and the job's task without it.
    fn look(&self, at: &Look) -> Option<String> {
        let _ = at;
        None
    }
}

/// What reads a held stall's condition, and how long that may take. A read
/// that can't finish in its time is unread, which holds (and at a hold's
/// deadline goes up the ladder), so a gh or systemctl that hangs can't keep
/// a pass past the service's TimeoutStartSec with nothing saved.
#[derive(Clone, Debug)]
pub struct Readers {
    pub gh: PathBuf,
    pub systemctl: PathBuf,
    /// What reads a unit's journal, for a stall's preflight.
    pub journalctl: PathBuf,
    /// What says the revision the machine runs.
    pub nixos_version: PathBuf,
    /// The most one read may take, retries and all.
    pub read_for: Duration,
    /// The most a run's reads may take together: a pass's, or a hold's one.
    pub reads_for: Duration,
}

impl Default for Readers {
    /// The machine's own, gh, systemctl and journalctl on its PATH: 20
    /// seconds a read, a minute a run, well inside the service's five.
    fn default() -> Self {
        Readers {
            gh: "gh".into(),
            systemctl: "systemctl".into(),
            journalctl: "journalctl".into(),
            nixos_version: "/run/current-system/sw/bin/nixos-version".into(),
            read_for: Duration::from_secs(20),
            reads_for: Duration::from_secs(60),
        }
    }
}

/// The machine's own, for one run: a pass, or a hold.
pub struct Real<'a> {
    cfg: &'a Config,
    readers: Readers,
    /// When this run's reads have to be done by.
    reads_until: Instant,
}

impl<'a> Real<'a> {
    /// With the machine's readers.
    pub fn new(cfg: &'a Config) -> Self {
        Real::with(cfg, Readers::default())
    }

    /// With these readers, the run's time for them starting now.
    pub fn with(cfg: &'a Config, readers: Readers) -> Self {
        let reads_until = Instant::now() + readers.reads_for;
        Real {
            cfg,
            readers,
            reads_until,
        }
    }

    /// When a read starting now has to be done by: None once the run's
    /// reads have had their time.
    fn until(&self) -> Option<Instant> {
        let now = Instant::now();
        (now < self.reads_until).then(|| (now + self.readers.read_for).min(self.reads_until))
    }
}

impl World for Real<'_> {
    fn proj(&self, args: &[&str]) -> (bool, String) {
        match Command::new(&self.cfg.proj)
            .args(args)
            .stderr(Stdio::inherit())
            .output()
        {
            Ok(out) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            ),
            Err(e) => {
                crate::say!("couldn't run {}: {e}", self.cfg.proj.display());
                (false, String::new())
            }
        }
    }

    fn kick(&self, path: &str) {
        let url = format!("{}/{path}", self.cfg.kick);
        if let Err(e) = burrow_events::kick::kick(&url, Duration::from_secs(5)) {
            crate::say!("couldn't kick {path}: {e}");
        }
    }

    fn notify(&self, args: &[&str]) -> Option<i32> {
        match Command::new(&self.cfg.notify).args(args).status() {
            Ok(s) => s.code(),
            Err(e) => {
                crate::say!("couldn't run {}: {e}", self.cfg.notify);
                None
            }
        }
    }

    fn reading(&self, on: &Condition) -> Option<String> {
        let Some(until) = self.until() else {
            crate::say!("no time left to read whether {}", on.says());
            return None;
        };
        // What GitHub has of a PR or an issue: None when it couldn't be
        // asked, Some(None) when there's no such thing (a 404, never asked
        // again). Its deadline bounds every try and wait between.
        let gh = |kind: &str, at: &str| {
            let (repo, n) = github(at)?;
            let mut api = burrow_github::Gh {
                program: Some(self.readers.gh.clone().into_os_string()),
                until: Some(until),
                ..Default::default()
            };
            let got = burrow_github::call_allowing(
                &mut api,
                "GET",
                &format!("repos/{repo}/{kind}/{n}"),
                None,
                None,
                &[404],
            );
            match got {
                Ok(r) if r.status == 404 => Some(None),
                Ok(r) => match r.json() {
                    Ok(v) => Some(Some(v)),
                    Err(e) => {
                        crate::say!("couldn't read {at}: {e}");
                        None
                    }
                },
                Err(e) => {
                    crate::say!("couldn't read {at}: {e}");
                    None
                }
            }
        };
        let missing = || Some("missing".to_owned());
        let out = |cmd: &mut Command| match burrow_process::output(cmd, None, until, 1 << 16) {
            Ok(o) => o
                .status
                .success()
                .then(|| String::from_utf8_lossy(&o.stdout).trim().to_owned()),
            Err(e) => {
                crate::say!("couldn't read whether {}: {e}", on.says());
                None
            }
        };
        match on {
            Condition::Pr { pr, .. } => {
                let Some(v) = gh("pulls", pr)? else {
                    return missing();
                };
                if v["merged"].as_bool() == Some(true) {
                    Some("merged".into())
                } else {
                    v["state"].as_str().map(str::to_owned)
                }
            }
            Condition::Label { issue, label } => {
                let Some(v) = gh("issues", issue)? else {
                    return missing();
                };
                let on = v["labels"]
                    .as_array()?
                    .iter()
                    .any(|l| l["name"].as_str() == Some(label));
                Some(if on { "on" } else { "off" }.into())
            }
            // A unit systemd has no file for is missing, not inactive.
            Condition::Unit { unit, .. } => {
                let said = out(Command::new(&self.readers.systemctl).args([
                    "show",
                    "--property=LoadState",
                    "--property=ActiveState",
                    "--",
                    unit,
                ]))?;
                let property = |name: &str| {
                    said.lines()
                        .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
                        .map(str::to_owned)
                };
                if property("LoadState")? == "not-found" {
                    return missing();
                }
                property("ActiveState")
            }
            Condition::Deployed { .. } => {
                out(Command::new(&self.readers.nixos_version).arg("--configuration-revision"))
            }
        }
    }

    // Within the run's time for reads, as a condition's are: a reader that
    // hangs or prints past LOOK_MAX is unread, never a pass held up.
    fn look(&self, at: &Look) -> Option<String> {
        let Some(until) = self.until() else {
            crate::say!("no time left to look: {}", at.says());
            return None;
        };
        let program = match at.reader() {
            Reader::Systemctl => &self.readers.systemctl,
            Reader::Journalctl => &self.readers.journalctl,
            Reader::Proj => &self.cfg.proj,
        };
        match burrow_process::output(Command::new(program).args(at.args()), None, until, LOOK_MAX) {
            Ok(o) if o.status.success() => Some(String::from_utf8_lossy(&o.stdout).into_owned()),
            Ok(o) => {
                crate::say!("couldn't look ({}): {}", at.says(), o.status);
                None
            }
            Err(e) => {
                crate::say!("couldn't look ({}): {e}", at.says());
                None
            }
        }
    }
}
