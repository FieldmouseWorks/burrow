//! `agent new`: a fresh sandbox for a project, on a clone of the data
//! dataset as of now, for free until something changes.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::path::{project_name, resolve, slug};
use crate::sandbox::{self, Sandbox};
use crate::{Agent, Config, durable_write, hostname, ssh, touch, write_line};

/// The new sandbox's project, the paths it also gets, whether it skips the
/// allowlist, and the engine it's for.
#[derive(Debug, PartialEq, Eq)]
pub struct Ask {
    pub project: String,
    pub withs: Vec<PathBuf>,
    pub open: bool,
    pub engine: String,
}

pub fn usage(cfg: &Config) -> String {
    format!(
        "usage: agent new PROJECT [--with {}/PATH]... [--open] [--engine NAME]",
        cfg.data.display()
    )
}

/// What `agent new` was asked, the project checked to be a folder directly
/// in the projects folder, and each --with path a path under the data
/// dataset's mountpoint, both there, and the engine one the machine has.
pub fn ask(cfg: &Config, args: &[String], cwd: &Path) -> Result<Ask, String> {
    let Some((p, rest)) = args.split_first() else {
        return Err(usage(cfg));
    };
    if !project_name(p) {
        return Err(format!("not a project name: {p}"));
    }
    let at = cfg.src.join(p);
    if at.is_symlink() {
        return Err(format!("a symlink, not a project folder: {}", at.display()));
    }
    if !at.is_dir() {
        return Err(format!("no such project: {}", at.display()));
    }
    let mut ask = Ask {
        project: p.clone(),
        withs: Vec::new(),
        open: false,
        engine: String::new(),
    };
    let mut engine = None;
    let mut rest = rest.iter();
    while let Some(o) = rest.next() {
        match o.as_str() {
            "--open" => ask.open = true,
            "--engine" => {
                let Some(e) = rest.next().filter(|e| !e.is_empty()) else {
                    return Err("--engine needs an engine's name".to_owned());
                };
                engine = Some(e.clone());
            }
            "--with" => {
                let Some(w) = rest.next().filter(|w| !w.is_empty()) else {
                    return Err(format!("--with needs a path under {}", cfg.data.display()));
                };
                let path = resolve(Path::new(w), cwd).map_err(|e| format!("--with {w}: {e}"))?;
                let under = path
                    .strip_prefix(&cfg.data)
                    .is_ok_and(|r| !r.as_os_str().is_empty());
                if !under {
                    return Err(format!(
                        "--with takes a path under {}, not {w}",
                        cfg.data.display()
                    ));
                }
                if !path.exists() {
                    return Err(format!("no such path: {}", path.display()));
                }
                ask.withs.push(path);
            }
            _ => return Err(format!("unknown option: {o}")),
        }
    }
    let Some(engine) = engine.or_else(|| cfg.default_engine.clone()) else {
        return Err(
            "no default engine (burrow.agents.defaultEngine): say which with --engine".to_owned(),
        );
    };
    cfg.engine(&engine)?;
    ask.engine = engine;
    Ok(ask)
}

/// The user's side: their key to the sandboxes, then the sandbox (made as
/// root), then the wait for it to come up. Prints its id.
pub fn new(agent: &Agent, args: &[String]) -> Result<String, String> {
    let cfg = agent.cfg;
    let key = cfg.key();
    let keys = key.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(keys).map_err(|e| format!("{}: {e}", keys.display()))?;
    fs::set_permissions(keys, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", keys.display()))?;
    if !key.is_file() {
        let comment = format!("agent@{}", hostname());
        let key = key.to_string_lossy();
        agent.run(
            "ssh-keygen",
            &["-q", "-t", "ed25519", "-N", "", "-C", &comment, "-f", &key],
        )?;
    }
    let mut words = vec!["_new".to_owned()];
    words.extend(args.iter().cloned());
    let made = agent
        .as_root_command(&words)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("{}: {e}", cfg.sudo.display()))?;
    if !made.status.success() {
        return Err(String::new());
    }
    let said = String::from_utf8_lossy(&made.stdout);
    let id = said.lines().last().unwrap_or("").trim().to_owned();
    let sb = Sandbox::find(cfg, &id)?;
    ssh::wait_ready(agent, &sb)?;
    Ok(id)
}

/// Root's side: the clone, the sandbox's directory and what's in it, then
/// its VM started. Returns its id. Any failure after clone creation rolls
/// back the newly created ZFS dataset and snapshot.
pub fn make(agent: &Agent, ask: &Ask) -> Result<String, String> {
    let cfg = agent.cfg;
    let settings = claude_settings(&cfg.home)?;
    crate::admission::check(agent, None)?;
    let mut created = clone_guarded(agent, &ask.project)?;
    let (n, id, d) = (created.n, created.id.clone(), created.dir.clone());
    let owned = format!("{}:kvm", cfg.user);
    let dir = d.to_string_lossy().into_owned();
    agent.run("chown", &[&owned, &dir])?;
    fs::set_permissions(&d, fs::Permissions::from_mode(0o770))
        .map_err(|e| format!("{dir}: {e}"))?;

    let home = d.join("home");
    let (home_s, ssh_s) = (
        home.to_string_lossy().into_owned(),
        home.join(".ssh").to_string_lossy().into_owned(),
    );
    let (user, group) = (cfg.user.as_str(), cfg.group.as_str());
    agent.run(
        "install",
        &["-d", "-m", "0700", "-o", user, "-g", group, &home_s, &ssh_s],
    )?;
    let public = format!("{}.pub", cfg.key().display());
    let authorized = home
        .join(".ssh/authorized_keys")
        .to_string_lossy()
        .into_owned();
    agent.run(
        "install",
        &["-m", "0600", "-o", user, "-g", group, &public, &authorized],
    )?;
    // Claude inside starts straight into work: no onboarding, folder trusted.
    let claude = home.join(".claude.json");
    let project = cfg.src.join(&ask.project);
    let trusted = serde_json::json!({
        "hasCompletedOnboarding": true,
        "projects": { project.to_string_lossy(): { "hasTrustDialogAccepted": true } },
    });
    let text = serde_json::to_string_pretty(&trusted).map_err(|e| e.to_string())? + "\n";
    fs::write(&claude, text).map_err(|e| format!("{}: {e}", claude.display()))?;
    let owner = format!("{user}:{group}");
    agent.run("chown", &[&owner, &claude.to_string_lossy().into_owned()])?;

    let settings_dir = home.join(".claude");
    agent.run(
        "install",
        &[
            "-d",
            "-m",
            "0700",
            "-o",
            user,
            "-g",
            group,
            &settings_dir.to_string_lossy(),
        ],
    )?;
    let settings_path = settings_dir.join("settings.json");
    fs::write(&settings_path, settings.to_string())
        .map_err(|e| format!("{}: {e}", settings_path.display()))?;
    agent.run("chown", &[owner.as_str(), &settings_path.to_string_lossy()])?;

    // Its record, and its project last: what a make killed before then
    // leaves is no sandbox, and its ZFS the sweep's (zfs.rs).
    let at = |name: &str| d.join(name);
    write_line(&at(sandbox::CID), &(1000 + n).to_string())?;
    write_line(
        &at(sandbox::NET),
        if ask.open { "open" } else { "filtered" },
    )?;
    write_line(&at(sandbox::ENGINE), &ask.engine)?;
    write_line(&at(sandbox::TTL_DAYS), "7")?;
    touch(&at(sandbox::LAST_USED))?;
    let (shares, mounts) = shares(cfg, &d, &ask.project, &ask.withs)?;
    fs::write(at(sandbox::SHARES), shares).map_err(|e| format!("{dir}/shares: {e}"))?;
    fs::write(at(sandbox::MOUNTS), mounts).map_err(|e| format!("{dir}/mounts: {e}"))?;
    let mut chown = vec![owned.clone()];
    for f in [
        sandbox::CID,
        sandbox::NET,
        sandbox::ENGINE,
        sandbox::TTL_DAYS,
        sandbox::LAST_USED,
        sandbox::SHARES,
        sandbox::MOUNTS,
    ] {
        chown.push(at(f).to_string_lossy().into_owned());
    }
    agent.run("chown", &chown)?;
    symlink(&cfg.engine(&ask.engine)?.runner, at("current"))
        .map_err(|e| format!("{dir}/current: {e}"))?;
    Sandbox {
        id: id.clone(),
        dir: d.clone(),
    }
    .write_args(agent)?;
    let claim = at(sandbox::PROJECT).to_string_lossy().into_owned();
    write_line(Path::new(&claim), &ask.project)?;
    agent.run("chown", &[&owned, &claim])?;
    let sb = Sandbox::find(cfg, &id)?;
    let _vm_lease = crate::admission::acquire(agent, Some(&sb.unit()))?;
    created.mark_units_started();
    agent.run("systemctl", &["start", &sb.unit()])?;
    created.disarm();
    Ok(id)
}

/// RAII rollback guard for a newly created ZFS sandbox clone and snapshot.
/// Unless [`disarm`](Self::disarm) is called, dropping it stops any units
/// started for the sandbox, un-claims it (its project) and destroys the
/// newly created ZFS dataset and snapshot ([`crate::zfs::teardown`]). What a
/// rollback that fails, or a make that's killed, leaves, `agent gc` finds
/// in ZFS and destroys (`zfs::sweep`).
pub(crate) struct CreatedClone<'a> {
    agent: &'a Agent<'a>,
    pub n: u32,
    pub id: String,
    pub dir: PathBuf,
    snapshot_created: bool,
    dataset_created: bool,
    units_started: bool,
    armed: bool,
}

impl CreatedClone<'_> {
    pub(crate) fn mark_units_started(&mut self) {
        self.units_started = true;
    }

    pub(crate) fn disarm(mut self) -> (u32, String, PathBuf) {
        self.armed = false;
        (self.n, self.id.clone(), self.dir.clone())
    }
}

impl Drop for CreatedClone<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.units_started {
            let _ = self.agent.quietly(
                "systemctl",
                &[
                    "stop",
                    &sandbox::unit(&self.id),
                    &format!("microvm-virtiofsd@{}.service", self.id),
                    &format!("agent-shares@{}.service", self.id),
                ],
            );
        }
        if let Err(e) = crate::zfs::teardown(
            self.agent,
            &self.id,
            self.dataset_created,
            self.snapshot_created,
        ) {
            eprintln!(
                "agent: rollback of {} failed, so `agent gc` destroys what's left: {e}",
                self.id
            );
        }
    }
}

/// A new sandbox's number, id and directory, guarded so any failure during
/// ZFS creation or subsequent setup rolls back the dataset and snapshot.
pub(crate) fn clone_guarded<'a>(
    agent: &'a Agent<'a>,
    project: &str,
) -> Result<CreatedClone<'a>, String> {
    let cfg = agent.cfg;
    let n = next_number(&cfg.root)?;
    let id = format!("{}-{n}", slug(project));
    let snapshot = crate::zfs::snapshot_name(cfg, &id);
    let mine = crate::zfs::dataset_name(cfg, &id);
    let dir = cfg.root.join(&id);
    let mut guard = CreatedClone {
        agent,
        n,
        id,
        dir,
        snapshot_created: false,
        dataset_created: false,
        units_started: false,
        armed: true,
    };
    agent.run("zfs", &["snapshot", &snapshot])?;
    guard.snapshot_created = true;
    agent.run("zfs", &["create", &mine])?;
    guard.dataset_created = true;
    agent.run("zfs", &["clone", &snapshot, &format!("{mine}/data")])?;
    Ok(guard)
}

/// Only the host's model choices belong in the guest: its `model`, and the
/// model its subagents run on. Never its other environment, permissions or
/// hooks.
fn claude_settings(host_home: &Path) -> Result<serde_json::Value, String> {
    let path = host_home.join(".claude/settings.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::json!({})),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let settings: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut guest = serde_json::json!({});
    if let Some(model) = settings
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        guest["model"] = model.into();
    }
    // Explore names `inherit`, so it moves only with the FORCE switch too.
    let mut env = serde_json::Map::new();
    for key in [
        "CLAUDE_CODE_SUBAGENT_MODEL",
        "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    ] {
        if let Some(v) = settings
            .pointer(&format!("/env/{key}"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            env.insert(key.into(), v.into());
        }
    }
    if !env.is_empty() {
        guest["env"] = env.into();
    }
    Ok(guest)
}

/// The next sandbox's number, one past the last one made, updated durably and
/// atomically under an exclusive flock so a crash never corrupts `.counter`.
fn next_number(root: &Path) -> Result<u32, String> {
    let lock = root.join(".lock");
    let _held = burrow_process::lock::open_exclusive(&lock, std::time::Duration::from_secs(30))
        .map_err(|e| format!("{}: {e}", lock.display()))?;
    let counter = root.join(".counter");
    let last = match fs::read_to_string(&counter) {
        Ok(text) => {
            let n = text.trim_end_matches('\n');
            n.parse::<u32>()
                .map_err(|_| format!("{}: not a number: {n}", counter.display()))?
        }
        Err(e) if e.kind() == ErrorKind::NotFound => 0,
        Err(e) => return Err(format!("{}: {e}", counter.display())),
    };
    let next = last
        .checked_add(1)
        .ok_or_else(|| format!("{}: counter overflow", counter.display()))?;
    durable_write(&counter, format!("{next}\n").as_bytes())?;
    Ok(next)
}

/// The sandbox's shares, one a line (tag, path on the host, path in the
/// VM), and its mounts, what the VM sees (tag, path in the VM): the
/// project's clone, its home, then each --with path's clone.
pub fn shares(
    cfg: &Config,
    d: &Path,
    project: &str,
    withs: &[PathBuf],
) -> Result<(String, String), String> {
    let clone = d.join("data");
    let mut rows = vec![
        (clone.join(cfg.rel()?).join(project), cfg.src.join(project)),
        (d.join("home"), cfg.home.clone()),
    ];
    for w in withs {
        let inside = w
            .strip_prefix(&cfg.data)
            .map_err(|_| format!("{} isn't under {}", w.display(), cfg.data.display()))?;
        rows.push((clone.join(inside), w.clone()));
    }
    let (mut shares, mut mounts) = (String::new(), String::new());
    for (i, (host, vm)) in rows.iter().enumerate() {
        shares += &format!("share{i}\t{}\t{}\n", host.display(), vm.display());
        mounts += &format!("share{i}\t{}\n", vm.display());
    }
    Ok((shares, mounts))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn config(dir: &Path) -> Config {
        serde_json::from_value(serde_json::json!({
            "engines": {
                "claude": {
                    "runner": "/nix/store/x-runner",
                    "forward": "/nix/store/x-proxy-3128",
                    "credentialFile": null,
                    "capabilities": ["workspace", "mcp"],
                    "mcpServers": ["ledger", "signed-in"],
                    "plugin": null
                },
                "other": {
                    "runner": "/nix/store/x-other-runner",
                    "forward": "/nix/store/x-proxy-3130",
                    "credentialFile": null,
                    "capabilities": ["mcp", "network"],
                    "mcpServers": [],
                    "plugin": null
                }
            },
            "mcpServers": {
                "ledger": {"command": "/bin/ledger", "args": [], "env": {}, "actsAsOwner": false},
                "signed-in": {"command": "/bin/signed-in", "args": [], "env": {}, "actsAsOwner": true}
            },
            "defaultEngine": "claude",
            "forwardOpen": "/nix/store/x-proxy-3129",
            "root": dir.join("agents"),
            "admissionDir": dir.join("admission"),
            "src": dir.join("data/dev/src"),
            "data": dir.join("data"),
            "dataDataset": "rpool/safe/data",
            "dataset": "rpool/agents",
            "user": "dev",
            "uid": 1000,
            "group": "users",
            "gid": 100,
            "plugins": {
                "system": {"root": "/nix/store/x-system", "closure": "/nix/store/x-system-paths"},
                "toolchains": {"root": "/nix/store/x-toolchains", "closure": "/nix/store/x-toolchains-paths"},
                "nix": {"root": "/nix/store/x-nix", "closure": "/nix/store/x-nix-paths"},
                "virtiofsd": {"root": "/nix/store/x-virtiofsd", "closure": "/nix/store/x-virtiofsd-paths"},
                "forward": "/nix/store/x-service",
                "socat": "/nix/store/x-socat/bin/socat",
                "heavy": "/nix/store/x-heavy/bin/heavy",
                "unitsClear": "/run/burrow-units/clear.sock",
                "jobSockets": dir.join("scratch/jobs"),
            },
            "home": "/home/dev",
            "sudo": "/run/wrappers/bin/sudo",
            "path": "/nix/store/x/bin"
        }))
        .unwrap()
    }

    #[test]
    fn guest_inherits_only_the_models_at_creation() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(claude_settings(home.path()).unwrap(), serde_json::json!({}));
        fs::create_dir(home.path().join(".claude")).unwrap();
        let settings = home.path().join(".claude/settings.json");
        fs::write(
            &settings,
            r#"{"model":"sandbox-test-id","hooks":{"unsafe":true}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_settings(home.path()).unwrap(),
            serde_json::json!({"model":"sandbox-test-id"})
        );
        fs::write(
            &settings,
            r#"{"env":{"CLAUDE_CODE_SUBAGENT_MODEL":"small-id","CLAUDE_CODE_SUBAGENT_MODEL_FORCE":"1","GH_TOKEN":"secret"}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_settings(home.path()).unwrap(),
            serde_json::json!({"env":{"CLAUDE_CODE_SUBAGENT_MODEL":"small-id","CLAUDE_CODE_SUBAGENT_MODEL_FORCE":"1"}})
        );
        fs::write(&settings, r#"{"effortLevel":"high","env":{"OTHER":"x"}}"#).unwrap();
        assert_eq!(claude_settings(home.path()).unwrap(), serde_json::json!({}));
    }

    #[test]
    fn what_new_is_asked_is_checked() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let cfg = config(&root);
        fs::create_dir_all(cfg.src.join("web")).unwrap();
        fs::create_dir_all(root.join("data/lab")).unwrap();
        symlink(root.join("data/lab"), cfg.src.join("link")).unwrap();
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let ask = |a: &[&str]| super::ask(&cfg, &args(a), &root);
        assert_eq!(
            ask(&["web", "--with", "data/lab", "--open"]),
            Ok(Ask {
                project: "web".to_owned(),
                withs: vec![root.join("data/lab")],
                open: true,
                engine: "claude".to_owned(),
            })
        );
        assert_eq!(
            ask(&["web", "--engine", "other"]).map(|a| a.engine),
            Ok("other".to_owned())
        );
        assert_eq!(
            ask(&["web", "--engine", "gone"]),
            Err("no such engine: gone (burrow.agents.engines has claude, other)".to_owned())
        );
        assert_eq!(
            ask(&["web", "--engine"]),
            Err("--engine needs an engine's name".to_owned())
        );
        let mut bare = config(&root);
        bare.default_engine = None;
        assert_eq!(
            super::ask(&bare, &args(&["web"]), &root),
            Err(
                "no default engine (burrow.agents.defaultEngine): say which with --engine"
                    .to_owned()
            )
        );
        assert_eq!(ask(&[]), Err(usage(&cfg)));
        assert_eq!(ask(&["a/b"]), Err("not a project name: a/b".to_owned()));
        assert_eq!(ask(&[".."]), Err("not a project name: ..".to_owned()));
        assert_eq!(
            ask(&["link"]),
            Err(format!(
                "a symlink, not a project folder: {}",
                cfg.src.join("link").display()
            ))
        );
        assert_eq!(
            ask(&["gone"]),
            Err(format!(
                "no such project: {}",
                cfg.src.join("gone").display()
            ))
        );
        assert_eq!(
            ask(&["web", "--with"]),
            Err(format!("--with needs a path under {}", cfg.data.display()))
        );
        for outside in ["/etc", "data", "data/lab/../.."] {
            assert_eq!(
                ask(&["web", "--with", outside]),
                Err(format!(
                    "--with takes a path under {}, not {outside}",
                    cfg.data.display()
                ))
            );
        }
        // Through a symlink out of it, it's where the link goes.
        symlink("/etc", root.join("data/out")).unwrap();
        assert_eq!(
            ask(&["web", "--with", "data/out"]),
            Err(format!(
                "--with takes a path under {}, not data/out",
                cfg.data.display()
            ))
        );
        assert_eq!(
            ask(&["web", "--with", "data/none"]),
            Err(format!(
                "no such path: {}",
                root.join("data/none").display()
            ))
        );
        // Even where the empty path would name a folder under it.
        assert_eq!(
            super::ask(&cfg, &args(&["web", "--with", ""]), &root.join("data/lab")),
            Err(format!("--with needs a path under {}", cfg.data.display()))
        );
        symlink("grow/grow", root.join("data/grow")).unwrap();
        assert_eq!(
            ask(&["web", "--with", "data/grow/x"]),
            Err("--with data/grow/x: too many levels of symbolic links".to_owned())
        );
        assert_eq!(
            ask(&["web", "--wide"]),
            Err("unknown option: --wide".to_owned())
        );
    }

    #[test]
    fn the_shares_are_the_project_the_home_and_each_with() {
        let cfg = config(Path::new("/x"));
        let (shares, mounts) = shares(
            &cfg,
            Path::new("/x/agents/web-3"),
            "web",
            &[PathBuf::from("/x/data/lab/vm images")],
        )
        .unwrap();
        assert_eq!(
            shares,
            "share0\t/x/agents/web-3/data/dev/src/web\t/x/data/dev/src/web\n\
             share1\t/x/agents/web-3/home\t/home/dev\n\
             share2\t/x/agents/web-3/data/lab/vm images\t/x/data/lab/vm images\n"
        );
        assert_eq!(
            mounts,
            "share0\t/x/data/dev/src/web\nshare1\t/home/dev\nshare2\t/x/data/lab/vm images\n"
        );
    }

    #[test]
    fn each_sandbox_gets_the_next_number() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(next_number(d.path()), Ok(1));
        assert_eq!(next_number(d.path()), Ok(2));
        assert_eq!(crate::read(&d.path().join(".counter")).unwrap(), "2");
        // Atomic durable write leaves no staging files behind.
        let names: Vec<_> = fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".state-"))
            .collect();
        assert!(names.is_empty(), "leftover staging files: {names:?}");
        fs::write(d.path().join(".counter"), "x\n").unwrap();
        assert!(next_number(d.path()).is_err());
    }

    #[test]
    fn concurrent_counter_updates_under_flock_never_collide_or_corrupt() {
        let d = tempfile::tempdir().unwrap();
        let got: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..8 {
                let path = d.path();
                let got = &got;
                s.spawn(move || {
                    for _ in 0..15 {
                        let n = next_number(path).unwrap();
                        got.lock().unwrap().push(n);
                    }
                });
            }
        });
        let mut nums = got.into_inner().unwrap();
        nums.sort_unstable();
        assert_eq!(nums, (1..=120).collect::<Vec<_>>());
        assert_eq!(crate::read(&d.path().join(".counter")).unwrap(), "120");
    }

    #[test]
    fn zfs_clone_rolls_back_snapshot_and_dataset_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let zfs_log = dir.path().join("zfs.log");
        burrow_test::executable(
            bin.join("zfs"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = \"$FAIL_ON\" ]; then exit 1; fi\n\
                 if [ \"$1\" = create ]; then mkdir -p \"{}\"; fi\n",
                zfs_log.display(),
                dir.path().join("agents/${2#*/}").display()
            ),
        );
        let mut c_cfg = config(dir.path());
        fs::create_dir_all(&c_cfg.root).unwrap();
        let create_bin = dir.path().join("bin-create");
        fs::create_dir_all(&create_bin).unwrap();
        let create_log = dir.path().join("zfs-create.log");
        burrow_test::executable(
            create_bin.join("zfs"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 [ \"$1\" != create ] || exit 1\n",
                create_log.display()
            ),
        );
        c_cfg.path = create_bin.display().to_string();
        let create_agent = Agent::new(&c_cfg, Path::new("/nonexistent.json")).unwrap();
        assert!(clone_guarded(&create_agent, "web").is_err());
        let logged = fs::read_to_string(&create_log).unwrap();
        assert_eq!(
            logged.lines().collect::<Vec<_>>(),
            [
                "snapshot rpool/safe/data@agent-web-1",
                "create rpool/agents/web-1",
                "destroy rpool/safe/data@agent-web-1",
            ]
        );

        // Failure on `zfs clone` destroys both the new dataset and snapshot.
        let clone_bin = dir.path().join("bin-clone");
        fs::create_dir_all(&clone_bin).unwrap();
        let clone_log = dir.path().join("zfs-clone.log");
        burrow_test::executable(
            clone_bin.join("zfs"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 [ \"$1\" != clone ] || exit 1\n",
                clone_log.display()
            ),
        );
        c_cfg.path = clone_bin.display().to_string();
        let clone_agent = Agent::new(&c_cfg, Path::new("/nonexistent.json")).unwrap();
        assert!(clone_guarded(&clone_agent, "web").is_err());
        let logged = fs::read_to_string(&clone_log).unwrap();
        assert_eq!(
            logged.lines().collect::<Vec<_>>(),
            [
                "snapshot rpool/safe/data@agent-web-2",
                "create rpool/agents/web-2",
                "clone rpool/safe/data@agent-web-2 rpool/agents/web-2/data",
                "destroy -r rpool/agents/web-2",
                "destroy rpool/safe/data@agent-web-2",
            ]
        );

        // Failure after clone (e.g. `chown` fails in `new::make`) rolls back ZFS too.
        burrow_test::executable(bin.join("chown"), "#!/bin/sh\nexit 1\n");
        let mut make_cfg = config(dir.path());
        make_cfg.path = bin.display().to_string();
        make_cfg.max_memory = Some(16_384);
        make_cfg.home = dir.path().join("home");
        fs::create_dir_all(&make_cfg.home).unwrap();
        let meminfo = dir.path().join("meminfo");
        fs::write(
            &meminfo,
            "MemTotal: 67108864 kB\nMemAvailable: 58720256 kB\n",
        )
        .unwrap();
        let mut make_agent = Agent::new(&make_cfg, Path::new("/nonexistent.json")).unwrap();
        make_agent.meminfo_override = Some(meminfo);
        let ask = Ask {
            project: "web".into(),
            withs: Vec::new(),
            open: false,
            engine: "claude".into(),
        };
        assert!(make(&make_agent, &ask).is_err());
        let logged = fs::read_to_string(&zfs_log).unwrap();
        assert_eq!(
            logged.lines().collect::<Vec<_>>(),
            [
                "snapshot rpool/safe/data@agent-web-3",
                "create rpool/agents/web-3",
                "clone rpool/safe/data@agent-web-3 rpool/agents/web-3/data",
                "destroy -r rpool/agents/web-3",
                "destroy rpool/safe/data@agent-web-3",
            ]
        );
    }
}
