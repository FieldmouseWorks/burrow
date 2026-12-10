//! The coordinator's socket: serving requests to its state (daemon.rs) and
//! sending them from a client.

use std::{
    collections::HashMap,
    fs::{self, DirBuilder},
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixDatagram, UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{
    LOCK_TIMEOUT,
    daemon::{
        DaemonConfig, DaemonState, PeerCred, Request, Response, err_response, io_err_response,
    },
};

/// Default Unix socket path for machine-wide evaluation coordination.
pub const DEFAULT_SOCKET: &str = "/run/burrow-eval/reserve.sock";

const MAX_REQUEST_BYTES: u64 = 4096;
/// Most a reply may run to: `status` carries every lease and learned peak.
const MAX_RESPONSE_BYTES: u64 = 1 << 20;
const SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_INFLIGHT_TOTAL: usize = 32;
const MAX_INFLIGHT_PER_UID: usize = 8;

/// Live machine-wide evaluation/build reservations reported by `burrow-eval-reserve`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvalCommitments {
    pub unspent_bytes: i128,
    pub active_leases: usize,
}

fn bind_socket(socket_path: &Path) -> io::Result<UnixListener> {
    let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "evaluation reservation socket needs a parent directory",
        ));
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)?;
    match fs::symlink_metadata(socket_path) {
        Ok(meta) if meta.file_type().is_socket() => fs::remove_file(socket_path)?,
        Ok(_) => {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "{}: existing path is not a Unix socket",
                    socket_path.display()
                ),
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}

fn notify_ready() {
    let Some(notify_socket) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) else {
        return;
    };
    if notify_socket.to_string_lossy().starts_with('@') {
        return;
    }
    if let Ok(sock) = UnixDatagram::unbound() {
        let _ = sock.send_to(b"READY=1", notify_socket);
    }
}

#[derive(Default)]
struct InflightTracker {
    total: usize,
    by_uid: HashMap<u32, usize>,
}

impl InflightTracker {
    fn try_enter(&mut self, uid: u32) -> bool {
        if self.total >= MAX_INFLIGHT_TOTAL {
            return false;
        }
        let count = self.by_uid.get(&uid).copied().unwrap_or(0);
        if count >= MAX_INFLIGHT_PER_UID {
            return false;
        }
        self.total += 1;
        *self.by_uid.entry(uid).or_default() += 1;
        true
    }

    fn leave(&mut self, uid: u32) {
        self.total = self.total.saturating_sub(1);
        if let Some(count) = self.by_uid.get_mut(&uid) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.by_uid.remove(&uid);
            }
        }
    }
}

struct InflightGuard {
    tracker: Arc<Mutex<InflightTracker>>,
    uid: u32,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.tracker.lock().unwrap().leave(self.uid);
    }
}

fn peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
    let cred = rustix::net::sockopt::socket_peercred(stream)?;
    let pid = u32::try_from(cred.pid.as_raw_nonzero().get()).map_err(|_| {
        io::Error::new(
            ErrorKind::PermissionDenied,
            "invalid peer process identifier",
        )
    })?;
    Ok(PeerCred {
        pid,
        uid: cred.uid.as_raw(),
    })
}

fn handle_client(
    mut stream: UnixStream,
    peer: PeerCred,
    state: &Arc<Mutex<DaemonState>>,
    _guard: InflightGuard,
) {
    let _ = stream.set_read_timeout(Some(SERVER_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SERVER_IO_TIMEOUT));
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream.take(MAX_REQUEST_BYTES));
    let mut line = String::new();
    let resp = match reader.read_line(&mut line) {
        Ok(0) => return,
        Ok(_) if !line.ends_with('\n') && line.len() >= MAX_REQUEST_BYTES as usize => {
            err_response("invalid_input", "evaluation request exceeds maximum size")
        }
        Ok(_) => match serde_json::from_str::<Request>(line.trim_end()) {
            Ok(req) => state.lock().unwrap().handle(peer, req),
            Err(e) => err_response("invalid_data", format!("malformed evaluation request: {e}")),
        },
        Err(e) => io_err_response(&e),
    };
    if let Ok(mut encoded) = serde_json::to_vec(&resp) {
        encoded.push(b'\n');
        let _ = stream.write_all(&encoded);
        let _ = stream.flush();
    }
}

/// Starts the trusted evaluation reservation coordinator, serving requests on
/// `socket_path` and persisting lock/lease/peak state under `state_dir`.
pub fn serve(socket_path: &Path, state_dir: &Path) -> io::Result<()> {
    serve_with_stop(
        socket_path,
        state_dir,
        DaemonConfig::production(),
        None,
        None,
    )
}

pub(super) fn serve_with_stop(
    socket_path: &Path,
    state_dir: &Path,
    config: DaemonConfig,
    stop: Option<&AtomicBool>,
    ready: Option<&AtomicBool>,
) -> io::Result<()> {
    let state = Arc::new(Mutex::new(DaemonState::open(state_dir, config)?));
    let listener = bind_socket(socket_path)?;
    if stop.is_some() {
        listener.set_nonblocking(true)?;
    } else {
        notify_ready();
    }
    if let Some(r) = ready {
        r.store(true, Ordering::Release);
    }
    let inflight = Arc::new(Mutex::new(InflightTracker::default()));
    loop {
        if stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            let _ = fs::remove_file(socket_path);
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let Ok(peer) = peer_cred(&stream) else {
                    continue;
                };
                if !inflight.lock().unwrap().try_enter(peer.uid) {
                    continue;
                }
                let guard = InflightGuard {
                    tracker: inflight.clone(),
                    uid: peer.uid,
                };
                let state = state.clone();
                std::thread::spawn(move || handle_client(stream, peer, &state, guard));
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && stop.is_some() => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Validates that `path` is a real Unix domain socket (never a symlink) inside
/// a non-world-writable directory.
pub(super) fn validate_socket_path(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::PermissionDenied,
                "evaluation reservation socket has no parent directory",
            )
        })?;
    let pmeta = fs::symlink_metadata(parent)?;
    if !pmeta.file_type().is_dir() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "evaluation reservation socket parent is not a real directory",
        ));
    }
    let pmode = pmeta.mode() & 0o7777;
    if (pmode & 0o002) != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("evaluation reservation socket parent has unsafe mode {pmode:#o}"),
        ));
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "evaluation reservation path is not a Unix socket",
        ));
    }
    Ok(())
}

pub(super) fn send_request(
    socket_path: &Path,
    req: &Request,
    timeout: Duration,
) -> io::Result<Response> {
    validate_socket_path(socket_path)?;
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut encoded = serde_json::to_vec(req)?;
    encoded.push(b'\n');
    stream.write_all(&encoded)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.take(MAX_RESPONSE_BYTES));
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "evaluation reservation coordinator closed connection without replying",
        ));
    }
    serde_json::from_str::<Response>(line.trim_end())
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

/// Queries the trusted evaluation reservation coordinator at `socket_path`
/// for live unspent memory commitments across all active leases, failing
/// closed on any socket, permission, timeout, or protocol error.
pub fn socket_commitments(socket_path: &Path) -> Result<EvalCommitments, String> {
    match send_request(socket_path, &Request::UnspentCommitments, LOCK_TIMEOUT) {
        Ok(Response::Commitments {
            unspent_bytes,
            active_leases,
        }) => Ok(EvalCommitments {
            unspent_bytes: unspent_bytes.max(0),
            active_leases,
        }),
        Ok(Response::Error { message, .. }) => Err(message),
        Ok(other) => Err(format!(
            "unexpected coordinator response to unspent_commitments: {other:?}"
        )),
        Err(e) => Err(format!("{}: {e}", socket_path.display())),
    }
}
