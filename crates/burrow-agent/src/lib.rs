//! `agent`: one disposable microVM per task, on its own ZFS clone of the data
//! dataset (burrow.agents.dataDataset, mounted at `data`).
//!
//! ```text
//! agent new PROJECT [--with DATA/PATH]... [--open] [--engine NAME]
//!                             a fresh sandbox for PROJECT; prints its id
//! agent claude ID [ARGS...]   Claude inside it, in the project, no prompts
//! agent sh ID [COMMAND...]    a shell inside it (or run one command); starts
//!                             it first if it was stopped
//! agent ls                    sandboxes: state, project, disk used, expiry
//! agent fetch ID              its branches and its uncommitted work, into the
//!                             project on the host under refs/agents/ID/
//! agent path ID               its copy of the project, as seen from the host
//! agent stop ID / start ID    power it off (the clone stays) / back on
//! agent rm ID                 stop it, save its work, delete it in a day
//! agent keep ID [DAYS]        undo an rm; keep it DAYS (default 7) from now
//! agent gc                    what the hourly timer runs
//! agent plugin ENGINE         the engine's plugin, on stdio, in a VM of its own
//!                             (plugin.rs; installed as agent-plugin-ENGINE)
//! ```
//!
//! The VM sees the project (a clone, so nothing it does touches the real
//! one), its own home, and any --with paths under `data` (also from the
//! clone). It's started for one engine (burrow.agents.engines; --engine, or
//! the default): it boots that engine's image, gets that engine's login and
//! no other's, and inside, the engine runs with nothing to ask and the user
//! has sudo: the VM is the boundary. It reaches the network only through its
//! engine's egress proxy, which allows the package registries, GitHub and
//! that engine's own hosts (burrow.agents.allowlist and the engine's hosts);
//! --open lifts the allowlist for that VM. It
//! holds no GitHub token: its work comes back with `agent fetch`, and you
//! push from the host.
//!
//! A sandbox nobody has used for 7 days is saved (agent fetch) and deleted by
//! `agent gc`; one left running unused for a day is stopped first. gc also
//! lists ZFS itself, and destroys what a make or a delete that died halfway
//! left there, once nothing has claimed it for an hour and no VM runs on it
//! (zfs.rs).

pub mod admission;
pub mod confine;
pub mod git_config;
pub mod list;
pub mod new;
pub mod path;
pub mod plugin;
pub mod sandbox;
pub mod save;
pub mod ssh;
pub mod zfs;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, SystemTime};

use burrow_settings::grants::{Approved, Grants, mcp};
use conary_core::plugin as contract;
use serde::Deserialize;

/// A day, the unit of a sandbox's time to live.
pub const DAY: u64 = 86_400;

/// What modules/agents.nix builds in.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    /// What a sandbox can be started for, by name.
    pub engines: BTreeMap<String, Engine>,
    /// The machine's MCP servers (burrow.mcpServers), which only a plugin's
    /// grants read.
    pub mcp_servers: mcp::Registry,
    /// The engine `agent new` takes when it's given none.
    pub default_engine: Option<String>,
    /// What QEMU runs for each connection to the proxy address with
    /// `--open`; an engine's allowlist has its own.
    pub forward_open: PathBuf,
    /// Where burrow.agents.dataset is mounted: a directory per sandbox.
    pub root: PathBuf,
    /// The projects folder, on the data dataset.
    pub src: PathBuf,
    /// Where the data dataset is mounted.
    pub data: PathBuf,
    pub data_dataset: String,
    pub dataset: String,
    /// The one user the sandboxes are for, its uid, group and home.
    pub user: String,
    pub uid: u32,
    pub group: String,
    pub gid: u32,
    pub home: PathBuf,
    pub sudo: PathBuf,
    /// What running an engine's plugin takes of the machine.
    pub plugins: PluginHost,
    /// MiB of RAM each microVM is configured with (`burrow.agents.memory`).
    #[serde(default = "default_memory")]
    pub memory: u64,
    /// Optional total MiB budget across all concurrent microVMs
    /// (`burrow.agents.maxMemory`).
    #[serde(default)]
    pub max_memory: Option<u64>,
    /// Optional maximum concurrent microVMs (`burrow.agents.maxVms`).
    #[serde(default)]
    pub max_vms: Option<usize>,
    /// Trusted machine-wide evaluation reservation coordinator socket when
    /// `burrow.evalReserve.enable` is on (`/run/burrow-eval/reserve.sock`).
    #[serde(default)]
    pub eval_reserve_socket: Option<PathBuf>,
    /// Root-owned runtime directory (`0700`, outside the `kvm`-writable `root`)
    /// holding `.vm-lock` and `.vm-leases.json` (`/run/burrow-agent`).
    #[serde(default)]
    pub admission_dir: Option<PathBuf>,
    /// Where the programs it runs by name are: zfs, git, ssh, ssh-keygen,
    /// socat, systemctl, runuser, setpriv, bwrap, timeout, install and
    /// chown. Ahead of the PATH it was given.
    pub path: String,
}

/// One engine's part of the sandboxes (burrow.agents.engines.NAME).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Engine {
    /// Its guest's microvm runner, linked into each of its sandboxes as
    /// `current`.
    pub runner: PathBuf,
    /// What QEMU runs for each connection to the proxy address: the forward
    /// to its own allowlist's proxy.
    pub forward: PathBuf,
    /// Its login for the sandboxes, when the machine gives them one.
    pub credential_file: Option<PathBuf>,
    /// What the owner approved its plugin's runs may be granted.
    pub capabilities: Vec<String>,
    /// The MCP servers the owner approved for its plugin, by name.
    pub mcp_servers: Vec<String>,
    /// Its plugin, when the machine configures one.
    pub plugin: Option<Plugin>,
}

/// An engine's configured plugin. Its executable is inside the image, so
/// nothing a plugin says or writes chooses what runs.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Plugin {
    /// The plugin guest's microvm runner.
    pub runner: PathBuf,
    /// The list of that guest's store paths: all its store holds ungranted.
    pub closure: PathBuf,
    /// Where its service listens, for the user alone.
    pub socket: PathBuf,
}

/// Programs a grant or the runner brings, and the list of their store paths.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Tools {
    pub root: PathBuf,
    pub closure: PathBuf,
}

/// The machine's values that running a plugin reads, all modules/agents'.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PluginHost {
    pub system: Tools,
    pub toolchains: Tools,
    pub nix: Tools,
    pub virtiofsd: Tools,
    /// What QEMU runs for a connection to a service.
    pub forward: PathBuf,
    /// socat, as the guest has it.
    pub socat: PathBuf,
    pub heavy: Option<PathBuf>,
    pub units_clear: Option<PathBuf>,
    /// Where proj makes each job's sockets: a directory per job.
    pub job_sockets: PathBuf,
}

impl Config {
    /// What a plugin run as `engine` is granted: what it declares, of what
    /// the owner approved for that engine.
    pub fn grants(
        &self,
        engine: &str,
        kinds: &[contract::Kind],
        offered: &contract::Capabilities,
    ) -> Result<Grants, String> {
        let engine = self.engine(engine)?;
        let approved = Approved {
            capabilities: &engine.capabilities,
            mcp_servers: &engine.mcp_servers,
            registry: &self.mcp_servers,
        };
        Ok(Grants::new(kinds, offered, &approved))
    }

    /// The engine called `name`.
    pub fn engine(&self, name: &str) -> Result<&Engine, String> {
        self.engines.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.engines.keys().map(String::as_str).collect();
            format!(
                "no such engine: {name} (burrow.agents.engines has {})",
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            )
        })
    }

    pub fn read(path: &Path) -> Result<Config, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The projects folder, from the data dataset's root: the same path in
    /// every clone.
    pub fn rel(&self) -> Result<&Path, String> {
        self.src.strip_prefix(&self.data).map_err(|_| {
            format!(
                "the projects folder {} isn't under {}",
                self.src.display(),
                self.data.display()
            )
        })
    }

    /// The key the user reaches the sandboxes with.
    pub fn key(&self) -> PathBuf {
        self.home.join(".ssh/agent_ed25519")
    }
}

/// One run of `agent`: its config, and how to start itself again.
pub struct Agent<'a> {
    pub cfg: &'a Config,
    exe: PathBuf,
    config: PathBuf,
    path: OsString,
    #[cfg(test)]
    pub(crate) meminfo_override: Option<PathBuf>,
}

impl<'a> Agent<'a> {
    pub fn new(cfg: &'a Config, config: &Path) -> Result<Agent<'a>, String> {
        let exe = std::env::current_exe().map_err(|e| format!("its own path: {e}"))?;
        let mut path = OsString::from(&cfg.path);
        if let Some(given) = std::env::var_os("PATH").filter(|p| !p.is_empty()) {
            path.push(":");
            path.push(given);
        }
        Ok(Agent {
            cfg,
            exe,
            config: config.to_owned(),
            path,
            #[cfg(test)]
            meminfo_override: None,
        })
    }

    /// `prog`, found on the config's path.
    pub fn command(&self, prog: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(prog);
        c.env("PATH", &self.path);
        c
    }

    /// This program again, with `args`.
    pub fn again<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut c = self.command(&self.exe);
        c.arg(&self.config).args(args);
        c
    }

    /// The same, through sudo: what only root may do.
    pub fn as_root_command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut c = self.command(&self.cfg.sudo);
        c.arg("-n").arg(&self.exe).arg(&self.config).args(args);
        c
    }

    /// The same, as the user: runuser sets HOME from its entry.
    pub fn as_user_command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let runuser = burrow_process::as_user("runuser", &self.cfg.user, &[]);
        let mut c = burrow_process::prefixed(&runuser, &self.exe);
        c.env("PATH", &self.path).arg(&self.config).args(args);
        c
    }

    /// Carries on as root: started as anyone else, it starts again through
    /// sudo.
    pub fn as_root<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<(), String> {
        if rustix::process::geteuid().is_root() {
            return Ok(());
        }
        let e = self.as_root_command(args).exec();
        Err(format!("{}: {e}", self.cfg.sudo.display()))
    }

    /// Carries on as the user: started as anyone else (root), it starts
    /// again through runuser.
    pub fn as_user<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<(), String> {
        if rustix::process::geteuid().as_raw() == self.cfg.uid {
            return Ok(());
        }
        let e = self.as_user_command(args).exec();
        Err(format!("runuser: {e}"))
    }

    /// Runs `prog` with `args`, its output to stderr (stdout is for what
    /// `agent` says, an id or a listing): an error when it fails.
    pub fn run<S: AsRef<OsStr>>(&self, prog: &str, args: &[S]) -> Result<(), String> {
        let status = self
            .command(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(io::stderr())
            .status()
            .map_err(|e| format!("{prog}: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("{} failed ({status})", shown(prog, args)))
        }
    }

    /// Whether `prog` with `args` succeeds, saying nothing.
    pub fn quietly<S: AsRef<OsStr>>(&self, prog: &str, args: &[S]) -> bool {
        self.command(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// A command as `user` and `group` alone, with nothing of the caller's
/// environment and no way to more privilege (no sudo).
pub(crate) fn account_command(path: &OsStr, user: &str, group: &str) -> Command {
    let mut c = Command::new("setpriv");
    c.env_clear()
        .env("PATH", path)
        .arg(format!("--reuid={user}"))
        .arg(format!("--regid={group}"))
        .args(["--clear-groups", "--no-new-privs", "--"]);
    c
}

pub(crate) fn as_account(agent: &Agent, user: &str, group: &str) -> Command {
    account_command(&agent.path, user, group)
}

/// This process's stderr, for a child's output: stdout is the answer's.
pub(crate) fn stderr() -> Result<Stdio, String> {
    use std::os::fd::AsFd;
    io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .map(Stdio::from)
        .map_err(|e| format!("stderr: {e}"))
}

pub(crate) fn shown<S: AsRef<OsStr>>(prog: &str, args: &[S]) -> String {
    let mut out = prog.to_owned();
    for a in args {
        out.push(' ');
        out.push_str(&a.as_ref().to_string_lossy());
    }
    out
}

/// An exit status as a shell gives it: a signal is 128 and its number.
pub fn exit_code(s: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    s.code()
        .or_else(|| s.signal().map(|n| 128 + n))
        .unwrap_or(1)
}

/// A file's contents, its trailing newlines gone, as `$(cat FILE)` read it.
pub fn read(path: &Path) -> Result<String, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(text.trim_end_matches('\n').to_owned())
}

/// Default per-sandbox RAM in MiB, matching `burrow.agents.memory`.
fn default_memory() -> u64 {
    8192
}

/// Writes `text` and a newline, as `echo TEXT >FILE` did, but whole or not
/// at all ([`durable_write`]): a kill never leaves it empty or half written.
pub fn write_line(path: &Path, text: &str) -> Result<(), String> {
    durable_write(path, format!("{text}\n").as_bytes())
}

/// [`write_line`], its file made `owner`'s (`chown`'s USER:GROUP) before
/// it's there, so it's never there as anyone else's.
pub(crate) fn write_line_owned(
    agent: &Agent,
    owner: &str,
    path: &Path,
    text: &str,
) -> Result<(), String> {
    staged_write(path, format!("{text}\n").as_bytes(), |staged| {
        agent.run("chown", &[OsStr::new(owner), staged.as_os_str()])
    })
}

/// Atomically and durably replaces `path` with `bytes` (mode 0644), syncing
/// both the staged file and its parent directory so a crash never leaves a
/// half-written record.
pub(crate) fn durable_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    staged_write(path, bytes, |_| Ok(()))
}

/// [`durable_write`], with `ready` done to the staged file, by its path,
/// before it's renamed over `path`. If `ready` fails, nothing is replaced.
fn staged_write(
    path: &Path,
    bytes: &[u8],
    ready: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut staged = tempfile::Builder::new()
        .prefix(".state-")
        .tempfile_in(dir)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o644))
        .and_then(|()| staged.write_all(bytes))
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    ready(staged.path())?;
    staged
        .persist(path)
        .map_err(|e| format!("{}: {}", path.display(), e.error))?;
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| format!("{}: {e}", dir.display()))
}

/// `touch FILE`: there, and modified now.
pub fn touch(path: &Path) -> Result<(), String> {
    let io = |e: io::Error| format!("{}: {e}", path.display());
    let f = File::options()
        .create(true)
        .append(true)
        .open(path)
        .map_err(io)?;
    f.set_modified(SystemTime::now()).map_err(io)
}

/// Seconds since the epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// When a file was last modified, in seconds since the epoch, as
/// `stat -c %Y` said it.
pub fn mtime(path: &Path) -> Result<u64, String> {
    let t = fs::metadata(path)
        .and_then(|m| m.modified())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(t.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs())
}

/// The machine's name, as `uname -n` gives it.
pub fn hostname() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Now, as `date -Is` writes it, in the machine's time zone.
pub fn stamp() -> String {
    jiff::ZonedDateTime::now()
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use burrow_settings::grants::Capability;
    use conary_core::plugin;
    use std::os::unix::fs::MetadataExt;

    /// What's in `dir` that a write left staged.
    fn staged(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with(".state-"))
            .collect()
    }

    #[test]
    fn a_line_is_there_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("ttl-days");
        write_line(&at, "7").unwrap();
        assert_eq!(fs::read_to_string(&at).unwrap(), "7\n");
        let before = fs::metadata(&at).unwrap().ino();
        // Rewritten, it's a new file renamed over the old: never the old
        // one cut to nothing and written again.
        write_line(&at, "30").unwrap();
        assert_eq!(fs::read_to_string(&at).unwrap(), "30\n");
        assert_ne!(fs::metadata(&at).unwrap().ino(), before);
        assert_eq!(staged(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn an_owned_line_is_its_owners_before_its_there() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let sandbox = dir.path().join("web-1");
        fs::create_dir_all(&sandbox).unwrap();
        let at = sandbox.join("project");
        let said = dir.path().join("chown.said");
        // chown says what it was given, and whether the file was there yet.
        burrow_test::executable(
            bin.join("chown"),
            format!(
                "#!/bin/sh\n[ -e '{}' ] && t=there || t=absent\n\
                 printf '%s %s %s\\n' \"$1\" \"$(basename \"$2\")\" $t >> '{}'\n\
                 [ ! -e '{}' ]\n",
                at.display(),
                said.display(),
                dir.path().join("refuse").display()
            ),
        );
        let mut cfg = crate::new::tests::config(dir.path());
        cfg.path = bin.display().to_string();
        let agent = Agent::new(&cfg, Path::new("/nonexistent.json")).unwrap();
        write_line_owned(&agent, "dev:kvm", &at, "web").unwrap();
        assert_eq!(fs::read_to_string(&at).unwrap(), "web\n");
        let said_then = fs::read_to_string(&said).unwrap();
        let [owner, name, then] = said_then.split_whitespace().collect::<Vec<_>>()[..] else {
            panic!("{said_then}");
        };
        assert_eq!((owner, then), ("dev:kvm", "absent"), "{said_then}");
        assert!(name.starts_with(".state-"), "{name}");

        // A chown that fails publishes nothing, and leaves nothing staged.
        fs::write(dir.path().join("refuse"), "").unwrap();
        let other = sandbox.join("plugin");
        assert!(write_line_owned(&agent, "dev:kvm", &other, "x").is_err());
        assert!(!other.exists());
        assert_eq!(staged(&sandbox), Vec::<String>::new());
    }

    #[test]
    fn a_plugin_is_granted_from_its_own_engines_list() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::new::tests::config(dir.path());
        let offered = plugin::Capabilities {
            sandbox: plugin::Sandbox::Needs,
            network: true,
            devices: vec![],
            mcp: true,
        };
        let granted = |engine: &str| cfg.grants(engine, &[plugin::Kind::Job], &offered).unwrap();
        let claude = granted("claude");
        assert_eq!(claude.items(), [Capability::Workspace, Capability::Mcp]);
        assert_eq!(claude.servers().keys().collect::<Vec<_>>(), ["ledger"]);
        // The same machine's other engine has mcp, and none of its servers.
        let other = granted("other");
        assert_eq!(other.items(), [Capability::Mcp, Capability::Network]);
        assert!(other.servers().is_empty());
    }
}
