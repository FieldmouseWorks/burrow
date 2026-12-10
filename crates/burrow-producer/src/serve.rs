//! The producer's socket (Conary's `docs/m6-plugins.md`, "Only the flow may
//! ask" and "Restart and cancellation"). Only the flow's controller user
//! may ask, by the connection's peer credentials. A request's work lives as
//! long as its connection: the plugin sends its request and then nothing,
//! so the connection ending means the plugin is gone (killed, past its
//! deadline, cancelled), and its work is stopped and answers nothing.
//! Nor below the producer's pipeline layer: each request reads the level
//! first, and one below the layer is refused ([`Gate`]).
//! While a request's work waits in a queue it says so ([`Work::queued`]),
//! and its plugin pauses its deadline for as long ([`crate::wire`]).
use crate::wire::{self, Reply};
use burrow_settings::pipeline::{Layer, admit};
use conary_core::plugin::{Request, Response};
use rustix::net::sockopt::socket_peercred;
use std::io::{self, BufReader, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The pipeline layer a producer is in, and where the level is read
/// (docs/CANON.md, The pipeline switch): every request reads it, and one
/// below the layer is refused with why. A level that can't be read is
/// `off`.
#[derive(Clone, Debug)]
pub struct Gate {
    pub pipeline: PathBuf,
    pub layer: Layer,
}

impl Gate {
    /// A gate that never closes: an `essential` producer's.
    pub fn open() -> Self {
        Self {
            pipeline: PathBuf::new(),
            layer: Layer::Essential,
        }
    }

    /// Ok at a level that runs its layer, or why not.
    pub fn admit(&self) -> Result<(), String> {
        admit(&self.pipeline, self.layer)
    }
}

/// The one account the flow runs its plugins as, which no authoring
/// session shares (B3), by its uid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Controller(pub u32);

impl Controller {
    /// Numeric user ID of this controller account.
    pub fn uid(&self) -> u32 {
        self.0
    }

    /// The account named `name`, as /etc/passwd has it.
    pub fn named(name: &str) -> Result<Self, String> {
        let passwd =
            std::fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
        passwd
            .lines()
            .map(|l| l.split(':').collect::<Vec<_>>())
            .find(|f| f.first() == Some(&name))
            .and_then(|f| f.get(2)?.parse().ok())
            .map(Self)
            .ok_or_else(|| format!("no user {name:?}"))
    }
}

/// A request's work, as long as its connection lasts.
#[derive(Clone)]
pub struct Work {
    gone: Arc<AtomicBool>,
    draining: Arc<AtomicBool>,
    report: Arc<Mutex<Report>>,
}

/// What a request's connection is told of its queue: nothing until the
/// plugin's hello says it hears it, then the latest state, and nothing
/// once its final reply is sent.
#[derive(Default)]
struct Report {
    to: Option<UnixStream>,
    hears: bool,
    queued: bool,
    done: bool,
}

impl Report {
    fn send(&self) {
        if let (Some(to), true, false) = (&self.to, self.hears, self.done) {
            let state = if self.queued {
                Reply::Queued
            } else {
                Reply::Running
            };
            let _ = wire::send(&mut &*to, &state);
        }
    }
}

impl Work {
    fn new(draining: Arc<AtomicBool>, to: Option<UnixStream>) -> Self {
        Self {
            gone: Arc::new(AtomicBool::new(false)),
            draining,
            report: Arc::new(Mutex::new(Report {
                to,
                ..Report::default()
            })),
        }
    }

    /// A handle backed by a caller-owned cancellation flag, for services
    /// that manage their own request lifecycle outside [`Server`].
    pub fn with_flag(gone: Arc<AtomicBool>) -> Self {
        Self::with_flags(gone, Arc::new(AtomicBool::new(false)))
    }

    /// A handle with explicit abandonment and producer-drain flags.
    pub fn with_flags(gone: Arc<AtomicBool>, draining: Arc<AtomicBool>) -> Self {
        Self {
            gone,
            draining,
            report: Arc::default(),
        }
    }

    /// The work waits in a queue (a turn, a slot) and isn't running: its
    /// plugin's deadline pauses until [`Work::running`].
    pub fn queued(&self) {
        self.set(true);
    }

    /// The work left its queue, or never was in one: its plugin's deadline
    /// runs.
    pub fn running(&self) {
        self.set(false);
    }

    fn set(&self, queued: bool) {
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        if report.queued != queued {
            report.queued = queued;
            report.send();
        }
    }

    /// The plugin said it hears the queue's state: it's told where the
    /// work is now if that's queued, and every change after.
    fn heard(&self) {
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        report.hears = true;
        if report.queued {
            report.send();
        }
    }

    /// Nothing more of the queue is said: the final reply comes next.
    fn finish(&self) {
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        report.done = true;
    }

    /// Whether its connection has ended: the work stops, and publishes
    /// nothing.
    pub fn abandoned(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }

    /// Whether the producer itself is draining for a restart/deploy: in-flight
    /// worker units and durable state must be preserved so the restarted
    /// producer re-adopts them instead of stopping or withdrawing them.
    pub fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Whether either the caller disconnected or the producer is draining.
    pub fn cancelled(&self) -> bool {
        self.abandoned() || self.draining()
    }

    /// Run `command` in a process group of its own, which is killed when
    /// it's past `until`, when it finishes, and as soon as the work is
    /// abandoned or the producer is draining.
    pub fn run(
        &self,
        command: &mut Command,
        input: Option<&[u8]>,
        until: Instant,
        max: usize,
    ) -> Result<Output, String> {
        burrow_process::output_unless(command, input, until, max, &|| self.cancelled())
    }
}

/// What a producer does with one request: its answer, or why there's none.
pub trait Handler: Fn(Request, &Work) -> Result<Response, String> + Send + Sync {}
impl<T: Fn(Request, &Work) -> Result<Response, String> + Send + Sync> Handler for T {}

/// How long [`Server::serve_until`] waits for active handler threads to detach
/// during a clean drain before returning, well within systemd's 30s stop cap.
const DRAIN_GRACE: Duration = Duration::from_secs(20);

/// A producer's listening socket.
pub struct Server {
    path: PathBuf,
    listener: UnixListener,
    controller: Controller,
    gate: Arc<Gate>,
}

impl Server {
    /// Listen at `path`, in place of any socket a stopped producer left
    /// there, for `controller` only. Anyone may connect: the peer check is
    /// the gate, so the socket's mode is set to let the controller, another
    /// user, reach it whatever the umask. Each request is let through
    /// `gate` first.
    pub fn bind(path: &Path, controller: Controller, gate: Gate) -> io::Result<Self> {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_socket() => std::fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is there and isn't a socket", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o666))?;
        Ok(Self {
            path: path.to_owned(),
            listener,
            controller,
            gate: Arc::new(gate),
        })
    }

    /// Serve every connection, each on its own thread, until `SIGTERM`/`SIGINT`
    /// begins a clean drain or accepting fails for good. Running short of
    /// descriptors or memory, or a peer gone before it was accepted, only
    /// waits a moment.
    pub fn serve(&self, handler: impl Handler + 'static) -> io::Result<()> {
        let draining = Arc::new(AtomicBool::new(false));
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGINT,
        ])?;
        let signal_handle = signals.handle();
        let wake_flag = draining.clone();
        let wake_path = self.path.clone();
        let signal_thread = thread::spawn(move || {
            if signals.forever().next().is_some() {
                wake_flag.store(true, Ordering::SeqCst);
                // Wake the blocking `accept()` immediately without polling.
                let _ = UnixStream::connect(&wake_path);
            }
        });
        let result = self.serve_until(handler, draining);
        signal_handle.close();
        let _ = signal_thread.join();
        result
    }

    /// Serve connections until `draining` is set (and the listener is woken by
    /// a brief connect to its socket path) or accepting fails permanently.
    /// Waits up to [`DRAIN_GRACE`] for active connection threads to finish
    /// detaching cleanly before returning.
    pub fn serve_until(
        &self,
        handler: impl Handler + 'static,
        draining: Arc<AtomicBool>,
    ) -> io::Result<()> {
        use rustix::io::Errno;
        let handler = Arc::new(handler);
        let active = Arc::new((Mutex::new(0usize), Condvar::new()));
        for stream in self.listener.incoming() {
            if draining.load(Ordering::SeqCst) {
                break;
            }
            let stream = match stream {
                Ok(stream) => stream,
                Err(e)
                    if [
                        Errno::MFILE,
                        Errno::NFILE,
                        Errno::NOBUFS,
                        Errno::NOMEM,
                        Errno::CONNABORTED,
                    ]
                    .iter()
                    .any(|n| e.raw_os_error() == Some(n.raw_os_error())) =>
                {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if draining.load(Ordering::SeqCst) {
                drop(stream);
                break;
            }
            {
                let mut count = active.0.lock().unwrap_or_else(|e| e.into_inner());
                *count += 1;
            }
            let (handler, controller, gate, draining, active) = (
                handler.clone(),
                self.controller,
                self.gate.clone(),
                draining.clone(),
                active.clone(),
            );
            thread::spawn(move || {
                let _done = ActiveGuard(active);
                connection(stream, controller, &gate, draining, &*handler);
            });
        }
        let deadline = Instant::now() + DRAIN_GRACE;
        let mut count = active.0.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (next, _) = active
                .1
                .wait_timeout(count, left)
                .unwrap_or_else(|e| e.into_inner());
            count = next;
        }
        Ok(())
    }

    /// Serve the next connection on this thread, to its end.
    pub fn once(&self, handler: &dyn Handler) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        connection(
            stream,
            self.controller,
            &self.gate,
            Arc::new(AtomicBool::new(false)),
            handler,
        );
        Ok(())
    }
}

struct ActiveGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut count = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.0.1.notify_all();
        }
    }
}

fn connection(
    stream: UnixStream,
    controller: Controller,
    gate: &Gate,
    draining: Arc<AtomicBool>,
    handler: &dyn Handler,
) {
    match socket_peercred(&stream) {
        Ok(cred) if cred.uid.as_raw() == controller.0 => {}
        Ok(cred) => {
            return refuse(
                &stream,
                format!(
                    "only the flow's controller user may ask, and uid {} isn't it",
                    cred.uid.as_raw()
                ),
            );
        }
        Err(e) => return refuse(&stream, format!("its peer can't be told: {e}")),
    }
    if let Err(why) = gate.admit() {
        return refuse(&stream, why);
    }
    let Ok(read) = stream.try_clone() else {
        return refuse(&stream, "the connection can't be watched".into());
    };
    let mut read = BufReader::new(read);
    let request = match wire::line(&mut read) {
        Ok(Some(line)) => match serde_json::from_str::<Request>(&line) {
            Ok(request) => request,
            Err(e) => return refuse(&stream, format!("the request doesn't read: {e}")),
        },
        Ok(None) => return,
        Err(e) => return refuse(&stream, format!("the request can't be read: {e}")),
    };
    let work = Work::new(draining, stream.try_clone().ok());
    // The plugin sends nothing after its request but its hello: anything
    // that ends this read, its end or an error, is the plugin gone.
    let watched = work.clone();
    let watch = thread::spawn(move || {
        if let Ok(Some(line)) = wire::line(&mut read)
            && serde_json::from_str::<wire::Hello>(&line).is_ok_and(|h| h.wire >= wire::WIRE)
        {
            watched.heard();
        }
        let mut byte = [0];
        loop {
            match read.read(&mut byte) {
                Ok(1) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
        watched.gone.store(true, Ordering::SeqCst);
    });
    // Ends the watch's read and the plugin's wait however this ends, a
    // panicking handler included.
    let closing = Closing(&stream);
    let answer = handler(request, &work);
    work.finish();
    if !work.cancelled() {
        let reply = match answer {
            Ok(response) => Reply::Answer(Box::new(response)),
            Err(why) => Reply::Refused(why),
        };
        let _ = wire::send(&mut &stream, &reply);
    }
    drop(closing);
    let _ = watch.join();
}

/// Shuts its connection down when dropped.
struct Closing<'a>(&'a UnixStream);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

/// Answer with why there's no answer, then read and drop what the plugin
/// is still sending, at most a request's worth and for two seconds in all,
/// so that it reads the reason rather than a reset.
fn refuse(stream: &UnixStream, why: String) {
    let _ = wire::send(&mut &*stream, &Reply::Refused(why));
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let until = Instant::now() + Duration::from_secs(2);
    let mut left = wire::MOST + 1;
    let mut buf = [0u8; 8192];
    while left > 0 {
        let wait = until.saturating_duration_since(Instant::now());
        if wait.is_zero() || stream.set_read_timeout(Some(wait)).is_err() {
            return;
        }
        match (&*stream).read(&mut buf) {
            Ok(0) => return,
            Ok(n) => left = left.saturating_sub(n as u64),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}
