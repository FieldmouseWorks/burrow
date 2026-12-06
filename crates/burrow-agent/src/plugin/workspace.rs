//! A job's workspace: a clone of its project, as `agent new` makes one, so
//! nothing the plugin writes is the host's project. It comes back as
//! `agent fetch` brings any sandbox's work back.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::render::Workspace;
use crate::sandbox::{self, Sandbox};
use crate::{Agent, as_account, confine, new, stderr, touch, write_line};

/// A file of the call's, naming the sandbox it made.
const MADE: &str = "sandbox";
/// A file of the call's: that sandbox's work was brought back.
const SAVED: &str = "saved";

/// The call's clone, ready to share. Any failure before setup completes rolls
/// back the newly created ZFS dataset and snapshot.
pub(crate) fn make(
    agent: &Agent,
    call: &Path,
    engine: &str,
    workspace: &Workspace,
    git_metadata: bool,
) -> Result<(Sandbox, PathBuf), String> {
    let cfg = agent.cfg;
    let created = new::clone_guarded(agent, &workspace.project)?;
    let (id, dir) = (created.id.clone(), created.dir.clone());
    // Its record, and its project last, as `agent new` writes them.
    let at = |name: &str| dir.join(name);
    write_line(&at(sandbox::PLUGIN), engine)?;
    write_line(&at(sandbox::TTL_DAYS), "7")?;
    touch(&at(sandbox::LAST_USED))?;
    let owned = format!("{}:kvm", cfg.user);
    let mut chown = vec![owned.clone(), dir.to_string_lossy().into_owned()];
    for name in [sandbox::PLUGIN, sandbox::TTL_DAYS, sandbox::LAST_USED] {
        chown.push(at(name).to_string_lossy().into_owned());
    }
    agent.run("chown", &chown)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o770))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let claim = at(sandbox::PROJECT).to_string_lossy().into_owned();
    write_line(Path::new(&claim), &workspace.project)?;
    agent.run("chown", &[&owned, &claim])?;

    let sandbox = Sandbox::find(cfg, &id)?;
    let clone = sandbox.clone_path(cfg)?;
    // A link anywhere on the way would share what it points to instead.
    let real = |p: &Path| {
        p.canonicalize()
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    let expected = real(&dir)?
        .join("data")
        .join(cfg.rel()?)
        .join(&workspace.project);
    if real(&clone)? != expected {
        return Err(format!("{} isn't the project's own clone", clone.display()));
    }
    if git_metadata {
        confine::sanitize(agent, &clone.join(".git"))?;
    }
    write_line(&call.join(MADE), &id)?;
    created.disarm();
    Ok((sandbox, clone))
}

/// Brings the work back as the user. Says where it is, or why it's kept.
pub(crate) fn save(agent: &Agent, call: &Path, sandbox: &Sandbox) -> Result<String, String> {
    let cfg = agent.cfg;
    let status = as_account(agent, &cfg.user, &cfg.group)
        .arg(&agent.exe)
        .arg(&agent.config)
        .args(["fetch", &sandbox.id])
        .env("HOME", &cfg.home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr()?)
        .status()
        .map_err(|e| format!("agent fetch: {e}"))?;
    if !status.success() {
        return Err(format!(
            "its work couldn't be saved ({status}), so {} is kept: agent fetch {}",
            sandbox.id, sandbox.id
        ));
    }
    touch(&call.join(SAVED))?;
    Ok(format!("its work is at refs/agents/{}/", sandbox.id))
}

/// After a call, once nothing of it runs: saves its clone's work if the
/// call didn't get to, then deletes it. One it can't save is kept on
/// purpose, as a sandbox `agent ls` shows, and that's no failure of the
/// unit's: the plugin decides what its repository holds, and a failed unit
/// is a job for the machine (burrow-units).
pub fn end(agent: &Agent, call: &Path) -> Result<(), String> {
    let made = call.join(MADE);
    if !made.exists() {
        return Ok(());
    }
    let sandbox = Sandbox::find(agent.cfg, &crate::read(&made)?)?;
    if !call.join(SAVED).exists() {
        match save(agent, call, &sandbox) {
            Ok(saved) => eprintln!("{}: {saved}", sandbox.id),
            Err(kept) => {
                eprintln!("{}: {kept}", sandbox.id);
                return Ok(());
            }
        }
    }
    sandbox.destroy(agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_that_cant_be_saved_is_kept_without_failing_the_unit() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::new::tests::config(dir.path());
        let sandbox = cfg.root.join("web-1");
        fs::create_dir_all(&sandbox).unwrap();
        fs::write(sandbox.join(sandbox::TTL_DAYS), "7\n").unwrap();
        fs::write(sandbox.join(sandbox::LAST_USED), "").unwrap();
        fs::write(sandbox.join(sandbox::PROJECT), "web\n").unwrap();
        let call = dir.path().join("call");
        fs::create_dir(&call).unwrap();
        fs::write(call.join(MADE), "web-1\n").unwrap();
        // No clone and no such account: nothing can be saved here.
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        assert_eq!(end(&agent, &call), Ok(()));
        assert!(sandbox.is_dir() && !call.join(SAVED).exists());
    }

    #[test]
    fn workspace_make_rolls_back_zfs_clone_on_setup_failure() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let zfs_log = dir.path().join("zfs.log");
        burrow_test::executable(
            bin.join("zfs"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = create ]; then mkdir -p \"{}\"; fi\n",
                zfs_log.display(),
                dir.path().join("agents/${2#*/}").display()
            ),
        );
        burrow_test::executable(bin.join("chown"), "#!/bin/sh\nexit 1\n");
        let mut cfg = crate::new::tests::config(dir.path());
        fs::create_dir_all(&cfg.root).unwrap();
        cfg.path = bin.display().to_string();
        let call = dir.path().join("call");
        fs::create_dir(&call).unwrap();
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        let ws = Workspace {
            project: "web".into(),
            mount: "/src/web".into(),
            workdir: "/src/web".into(),
        };
        assert!(make(&agent, &call, "claude", &ws, false).is_err());
        assert!(!call.join(MADE).exists());
        let logged = fs::read_to_string(&zfs_log).unwrap();
        assert_eq!(
            logged.lines().collect::<Vec<_>>(),
            [
                "snapshot rpool/safe/data@agent-web-1",
                "create rpool/agents/web-1",
                "clone rpool/safe/data@agent-web-1 rpool/agents/web-1/data",
                "destroy -r rpool/agents/web-1",
                "destroy rpool/safe/data@agent-web-1",
            ]
        );
    }
}
