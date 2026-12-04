//! The producer's socket (Conary's `docs/m6-plugins.md`, "Only the flow may
//! ask" and "Restart and cancellation"). Only the flow's controller user
//! may ask, by the connection's peer credentials. A request's work lives as
//! long as its connection: the plugin sends its request and then nothing,
//! so the connection ending means the plugin is gone (killed, past its
//! deadline, cancelled), and its work is stopped and answers nothing.
//! Nor below the producer's pipeline layer: each request reads the level
//! first, and one below the layer is refused ([`Gate`]).
use crate::wire::{self, Reply};
use burrow_settings::pipeline::{Layer, admit};
use conary_core::plugin::{Request, Response};
use rustix::net::sockopt::socket_peercred;
use std::io::{self, BufReader, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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
}

impl Work {
    fn new() -> Self {
        Self {
            gone: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A handle backed by a caller-owned cancellation flag, for services
    /// that manage their own request lifecycle outside [`Server`].
    pub fn with_flag(gone: Arc<AtomicBool>) -> Self {
        Self { gone }
    }

    /// Whether its connection has ended: the work stops, and publishes
    /// nothing.
    pub fn abandoned(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }

    /// Run `command` in a process group of its own, which is killed when
    /// it's past `until`, when it finishes, and as soon as the work is
    /// abandoned.
    pub fn run(
        &self,
        command: &mut Command,
        input: Option<&[u8]>,
        until: Instant,
        max: usize,
    ) -> Result<Output, String> {
        burrow_process::output_unless(command, input, until, max, &|| self.abandoned())
    }
}

/// What a producer does with one request: its answer, or why there's none.
pub trait Handler: Fn(Request, &Work) -> Result<Response, String> + Send + Sync {}
impl<T: Fn(Request, &Work) -> Result<Response, String> + Send + Sync> Handler for T {}

/// A producer's listening socket.
pub struct Server {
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
            listener,
            controller,
            gate: Arc::new(gate),
        })
    }

    /// Serve every connection, each on its own thread, until accepting
    /// fails for good. Running short of descriptors or memory, or a peer
    /// gone before it was accepted, only waits a moment.
    pub fn serve(&self, handler: impl Handler + 'static) -> io::Result<()> {
        use rustix::io::Errno;
        let handler = Arc::new(handler);
        for stream in self.listener.incoming() {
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
                Err(e) => return Err(e),
            };
            let (handler, controller, gate) = (handler.clone(), self.controller, self.gate.clone());
            thread::spawn(move || connection(stream, controller, &gate, &*handler));
        }
        Ok(())
    }

    /// Serve the next connection on this thread, to its end.
    pub fn once(&self, handler: &dyn Handler) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        connection(stream, self.controller, &self.gate, handler);
        Ok(())
    }
}

fn connection(stream: UnixStream, controller: Controller, gate: &Gate, handler: &dyn Handler) {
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
    let work = Work::new();
    // The plugin sends nothing after its request: anything that ends this
    // read, its end or an error, is the plugin gone.
    let watched = work.clone();
    let watch = thread::spawn(move || {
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
    if !work.abandoned() {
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
