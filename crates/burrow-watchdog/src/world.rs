//! What a pass acts through: proj, burrow-events' kick port and notify, and
//! what it reads of a held stall's condition.

use std::process::{Command, Stdio};
use std::time::Duration;

use crate::config::Config;
use crate::hold::Condition;
use crate::rule::github;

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
}

/// The machine's own.
pub struct Real<'a>(pub &'a Config);

impl World for Real<'_> {
    fn proj(&self, args: &[&str]) -> (bool, String) {
        match Command::new(&self.0.proj)
            .args(args)
            .stderr(Stdio::inherit())
            .output()
        {
            Ok(out) => (
                out.status.success(),
                String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            ),
            Err(e) => {
                println!("couldn't run {}: {e}", self.0.proj.display());
                (false, String::new())
            }
        }
    }

    fn kick(&self, path: &str) {
        let url = format!("{}/{path}", self.0.kick);
        if let Err(e) = burrow_events::kick::kick(&url, Duration::from_secs(5)) {
            println!("couldn't kick {path}: {e}");
        }
    }

    fn notify(&self, args: &[&str]) -> Option<i32> {
        match Command::new(&self.0.notify).args(args).status() {
            Ok(s) => s.code(),
            Err(e) => {
                println!("couldn't run {}: {e}", self.0.notify);
                None
            }
        }
    }

    fn reading(&self, on: &Condition) -> Option<String> {
        // What GitHub has of a PR or an issue: None when it couldn't be
        // asked, Some(None) when there's no such thing (a 404, never asked
        // again).
        let gh = |kind: &str, at: &str| {
            let (repo, n) = github(at)?;
            let got = burrow_github::call_allowing(
                &mut burrow_github::Gh::default(),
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
                        println!("couldn't read {at}: {e}");
                        None
                    }
                },
                Err(e) => {
                    println!("couldn't read {at}: {e}");
                    None
                }
            }
        };
        let missing = || Some("missing".to_owned());
        let out = |cmd: &mut Command| {
            let o = cmd.stderr(Stdio::null()).output().ok()?;
            o.status
                .success()
                .then(|| String::from_utf8_lossy(&o.stdout).trim().to_owned())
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
                let said = out(Command::new("systemctl").args([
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
                out(Command::new("/run/current-system/sw/bin/nixos-version")
                    .arg("--configuration-revision"))
            }
        }
    }
}
