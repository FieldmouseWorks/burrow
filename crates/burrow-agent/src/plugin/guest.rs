//! The VM's side (`burrow-agent-guest`): starts the plugin and carries its
//! stdio over the virtio port. It's for the plugin's convenience and guards
//! nothing. Whoever is root in there can do all it does.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::net::UdpSocket;
use std::os::unix::fs::chown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use super::{Frame, MOST_TEXT, PORT, SERVICE_IP, SERVICE_PORT, Spec, receive, send};

const LOOK: Duration = Duration::from_millis(50);

/// What the image says: who the plugin runs as, what it runs, and the
/// variable its engine's login becomes.
pub struct Image {
    pub program: PathBuf,
    pub uid: u32,
    pub gid: u32,
    pub credential_env: Option<String>,
}

/// Waits for what `look` finds, or for it to say it never will. No clock
/// of its own: a loaded machine boots a VM ten times slower, and the call's
/// deadline already bounds the wait, as the host ends the VM with the call.
fn until<T>(mut look: impl FnMut() -> Result<Option<T>, String>) -> Result<T, String> {
    loop {
        if let Some(found) = look()? {
            return Ok(found);
        }
        thread::sleep(LOOK);
    }
}

pub fn plugin(image: &Image) -> Result<(), String> {
    let at = Path::new("/dev/virtio-ports").join(PORT);
    let port = until(|| Ok(File::options().read(true).write(true).open(&at).ok()))?;
    let mut to = port.try_clone().map_err(|e| e.to_string())?;
    send(&mut to, &Frame::Ready)?;
    let spec: Spec = receive(&mut BufReader::new(port))?.ok_or("the host sent nothing")?;
    let to = Arc::new(Mutex::new(to));
    let last = match run(image, &spec, &to) {
        Ok(answer) => Frame::Answer(answer),
        Err(why) => Frame::Failed(why),
    };
    // The host kills the VM on the answer: what's written is down first.
    rustix::fs::sync();
    let mut to = to.lock().map_err(|_| "the port's lock")?;
    send(&mut *to, &last)
}

fn prepare_guest(spec: &Spec) -> Result<(PathBuf, Vec<Child>), String> {
    let io = |e: io::Error| e.to_string();
    let mut cwd = PathBuf::from(spec.env.get("HOME").map_or("/", String::as_str));
    if let Some(workspace) = &spec.workspace {
        fs::create_dir_all(&workspace.mount).map_err(io)?;
        let mounted = Command::new("mount")
            .args(["-t", "virtiofs", "workspace"])
            .arg(&workspace.mount)
            .status()
            .map_err(io)?;
        if !mounted.success() {
            return Err("the workspace didn't mount".to_owned());
        }
        cwd = workspace.workdir.clone();
    }
    if spec.nic {
        // A route is all it needs: connect sends nothing.
        until(|| {
            Ok(UdpSocket::bind("0.0.0.0:0")
                .ok()
                .and_then(|socket| socket.connect((SERVICE_IP, SERVICE_PORT)).ok()))
        })?;
    }
    let mut bridges: Vec<Child> = Vec::new();
    for (socket, port) in spec.sockets.iter().zip(SERVICE_PORT..) {
        if let Some(dir) = socket.parent() {
            fs::create_dir_all(dir).map_err(io)?;
        }
        let mut bridge = Command::new("socat")
            .args(["-t", "300"])
            .arg(format!("UNIX-LISTEN:{},fork,mode=666", socket.display()))
            .arg(format!("TCP:{SERVICE_IP}:{port}"))
            .stdin(Stdio::null())
            .spawn()
            .map_err(io)?;
        let listened = until(|| {
            if socket.exists() {
                return Ok(Some(()));
            }
            match bridge.try_wait() {
                Ok(None) => Ok(None),
                Ok(Some(status)) => {
                    Err(format!("{}: its bridge ended ({status})", socket.display()))
                }
                Err(e) => Err(e.to_string()),
            }
        });
        bridges.push(bridge);
        listened?;
    }
    Ok((cwd, bridges))
}

fn run(image: &Image, spec: &Spec, to: &Arc<Mutex<File>>) -> Result<String, String> {
    let io = |e: io::Error| e.to_string();
    let (cwd, mut bridges) = prepare_guest(spec)?;

    // Files, as Conary's runner gives a plugin: a child that never reads,
    // or one it leaves behind holding them, can't hang the run.
    let mut input = tempfile::tempfile().map_err(io)?;
    input.write_all(spec.request.as_bytes()).map_err(io)?;
    input.rewind().map_err(io)?;
    let mut output = tempfile::tempfile().map_err(io)?;
    let mut command = Command::new(&image.program);
    command
        .env_clear()
        .envs(&spec.env)
        .current_dir(cwd)
        .uid(image.uid)
        .gid(image.gid)
        .stdin(input)
        .stdout(output.try_clone().map_err(io)?)
        .stderr(Stdio::piped());
    if let Some(home) = spec.env.get("HOME") {
        let _ = chown(home, Some(image.uid), Some(image.gid));
    }
    if let Some(name) = &image.credential_env
        && let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY")
        && let Ok(login) = fs::read_to_string(Path::new(&dir).join("agent.credential"))
    {
        command.env(name, login.trim_end_matches('\n'));
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{}: {e}", image.program.display()))?;
    let logged = child.stderr.take().map(|from| log(from, to.clone()));
    let status = loop {
        if output.metadata().map_err(io)?.len() > MOST_TEXT {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the plugin's answer is too large".to_owned());
        }
        if let Some(status) = child.try_wait().map_err(io)? {
            break status;
        }
        thread::sleep(LOOK);
    };
    if let Some(logged) = logged {
        // What it printed last, unless something it left holds the pipe.
        let end = Instant::now() + Duration::from_secs(1);
        while !logged.is_finished() && Instant::now() < end {
            thread::sleep(LOOK);
        }
    }
    for bridge in &mut bridges {
        let _ = bridge.kill();
        let _ = bridge.wait();
    }
    if !status.success() {
        return Err(format!("the plugin failed ({status})"));
    }
    output.rewind().map_err(io)?;
    let mut answer = String::new();
    output
        .take(MOST_TEXT + 1)
        .read_to_string(&mut answer)
        .map_err(io)?;
    if answer.len() as u64 > MOST_TEXT {
        return Err("the plugin's answer is too large".to_owned());
    }
    Ok(answer)
}

fn log(from: impl Read + Send + 'static, to: Arc<Mutex<File>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut from = BufReader::new(from);
        loop {
            let mut line = Vec::new();
            match (&mut from).take(65536).read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let Ok(mut to) = to.lock() else { return };
            let text = String::from_utf8_lossy(&line).into_owned();
            if send(&mut *to, &Frame::Log(text)).is_err() {
                return;
            }
        }
    })
}

/// How long a command the guest's heavy stops has to end, after TERM,
/// before its group gets KILL, as burrow-heavy gives one.
const GRACE: Duration = Duration::from_secs(10);

/// What `heavy` does in a plugin's VM.
#[derive(Debug, PartialEq, Eq)]
enum Heavy<'a> {
    /// In a slot already, as what an outer `heavy` runs is: the command
    /// itself, as burrow-heavy does there. The host serves one heavy
    /// connection at a time (vm.rs), so a second would wait on the first,
    /// which waits on it.
    Inside {
        program: &'a OsString,
        args: &'a [OsString],
    },
    /// The host takes a slot and holds it while the connection to `socket`
    /// is open, the command for at most `timeout` seconds (`--timeout`).
    Slot {
        socket: OsString,
        program: &'a OsString,
        args: &'a [OsString],
        timeout: Option<u64>,
    },
}

/// Reads a call, and the environment through `var`; whether it's in a slot
/// is burrow-heavy's test. That decides only whether this heavy asks: the
/// host takes a slot for every connection, its heavy started with an
/// environment of its own (vm.rs), and the plugin starts in none (render.rs
/// gives it no `HEAVY_SLOT`). A plugin that sets it skips only a wait it
/// could skip by not calling heavy. Its words are burrow-heavy's, read as
/// it reads them, so a caller's words work here as on the host; of its
/// options only `--timeout` is this heavy's to keep, as the host's slot is
/// the connection's whatever class, wait or Nix jobs they ask for.
fn plan<'a>(
    args: &'a [OsString],
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Heavy<'a>, String> {
    let usage = || "usage: heavy -- COMMAND...".to_owned();
    let run = match burrow_heavy::parse(args, burrow_heavy::Class::Ordinary) {
        Some(burrow_heavy::Call::Run(run)) => run,
        Some(burrow_heavy::Call::Status) => {
            return Err(
                "heavy status: the host's slots can't be seen from a plugin's VM".to_owned(),
            );
        }
        None => return Err(usage()),
    };
    // The command is what's left of the words after heavy's own.
    let command = &args[args.len() - run.command.len()..];
    let (program, args) = command.split_first().ok_or_else(usage)?;
    if burrow_heavy::in_slot(var(burrow_heavy::SLOT).as_deref()) {
        return Ok(Heavy::Inside { program, args });
    }
    let socket = var("HEAVY_SOCKET").ok_or("heavy isn't granted to this plugin")?;
    Ok(Heavy::Slot {
        socket,
        program,
        args,
        timeout: run.timeout.filter(|&secs| secs > 0),
    })
}

/// `heavy -- COMMAND...` in a plugin's VM: the host takes the slot and
/// holds it while the connection is open, and a call inside it just runs
/// its command.
pub fn heavy(args: &[OsString]) -> Result<u8, String> {
    match plan(args, |name| std::env::var_os(name))? {
        Heavy::Inside { program, args } => Ok(burrow_heavy::exec(program, args)),
        Heavy::Slot {
            socket,
            program,
            args,
            timeout,
        } => held(&socket, program, args, timeout),
    }
}

/// `program` in the slot the host holds while the connection to `at` is
/// open, in a process group of its own, which is all of it: stopped when
/// this heavy is (TERM, INT, HUP), at `timeout` seconds, or when the host
/// lets go of the slot (its `_hold` stopped, or gone), since the slot is
/// another run's then. Stopped, it gets TERM, and KILL [`GRACE`] later;
/// the connection stays open until all of it has gone, and a run stopped
/// for its slot or its time exits [`burrow_heavy::TIMED_OUT`].
fn held(
    at: &OsStr,
    program: &OsStr,
    args: &[OsString],
    timeout: Option<u64>,
) -> Result<u8, String> {
    let slot = UnixStream::connect(at).map_err(|e| format!("{}: {e}", Path::new(at).display()))?;
    let mut share = String::new();
    BufReader::new(&slot)
        .read_line(&mut share)
        .map_err(|e| e.to_string())?;
    let share = share.trim();
    if share.is_empty() {
        return Err("the host gave no slot".to_owned());
    }
    // Listening before the start: a signal that comes in between is the
    // command's to answer as soon as it has a group.
    let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP]).map_err(|e| e.to_string())?;
    let child = Command::new(program)
        .args(args)
        .env(burrow_heavy::SLOT, "host")
        .env("HEAVY_JOBS", share)
        .env("CARGO_BUILD_JOBS", share)
        .env("RUST_TEST_THREADS", share)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("{}: {e}", Path::new(program).display()))?;
    slot.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = timeout.and_then(|secs| Instant::now().checked_add(Duration::from_secs(secs)));
    let code = watch(child, &slot, &mut signals, deadline);
    drop(slot);
    code
}

/// Why a command in the host's slot is being stopped.
#[derive(Clone, Copy)]
enum Stop {
    /// This heavy was signalled: the command's own status, as it ends.
    Cancelled,
    /// The host let go of the slot, or the command reached its `--timeout`.
    TimedOut,
}

/// Waits for `child` to end, and for all of its group once it's stopped:
/// for a signal to this heavy, at `deadline`, or once `slot` has closed.
fn watch(
    mut child: Child,
    slot: &UnixStream,
    signals: &mut Signals,
    deadline: Option<Instant>,
) -> Result<u8, String> {
    let group = Pid::from_child(&child);
    let mut stopped: Option<(Stop, Instant)> = None;
    let mut killed: Option<Instant> = None;
    loop {
        // Reaped first: a command that ends as it's stopped keeps its own
        // status, and its group's id stays its own while any of it is left.
        let exit = child.try_wait().map_err(|e| e.to_string())?;
        if stopped.is_none()
            && let Some((why, said)) = stop_for(exit.is_none(), slot, signals, deadline)
        {
            eprintln!("heavy: {said}, stopping command");
            let _ = kill_process_group(group, Signal::TERM);
            stopped = Some((why, Instant::now() + GRACE));
        }
        match (stopped, exit) {
            (None, Some(status)) => return Ok(exit_code(status)),
            (None, None) => {}
            (Some((why, _)), Some(status)) if !group_left(group, killed) => {
                return Ok(match why {
                    Stop::Cancelled => exit_code(status),
                    Stop::TimedOut => burrow_heavy::TIMED_OUT,
                });
            }
            (Some((_, kill_at)), _) => {
                if killed.is_none() && Instant::now() >= kill_at {
                    let _ = kill_process_group(group, Signal::KILL);
                    killed = Some(Instant::now());
                }
            }
        }
        thread::sleep(LOOK);
    }
}

/// Whether a command that isn't stopped yet is to be, and what to say: this
/// heavy got a signal, or the command, still `going`, lost its slot or
/// reached `deadline`.
fn stop_for(
    going: bool,
    slot: &UnixStream,
    signals: &mut Signals,
    deadline: Option<Instant>,
) -> Option<(Stop, &'static str)> {
    if signals.pending().next().is_some() {
        Some((Stop::Cancelled, "cancelled"))
    } else if !going {
        None
    } else if let_go(slot) {
        Some((Stop::TimedOut, "the host let go of its slot"))
    } else if deadline.is_some_and(|d| Instant::now() >= d) {
        Some((Stop::TimedOut, "timed out"))
    } else {
        None
    }
}

/// Whether anything of a stopped command's group is still running. What's
/// left [`GRACE`] after KILL (`killed`) is only waiting to be reaped by
/// whoever it was handed to.
fn group_left(group: Pid, killed: Option<Instant>) -> bool {
    test_kill_process_group(group).is_ok() && killed.is_none_or(|at| at.elapsed() < GRACE)
}

/// Whether the host has let go of the slot: its end of the connection
/// closed. It never says more than the share, already read.
fn let_go(slot: &UnixStream) -> bool {
    let mut buf = [0u8; 64];
    match (&*slot).read(&mut buf) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        ),
    }
}

/// An exit status as a shell reports it.
fn exit_code(status: std::process::ExitStatus) -> u8 {
    crate::exit_code(status).clamp(0, 255) as u8
}

#[cfg(test)]
mod tests;
