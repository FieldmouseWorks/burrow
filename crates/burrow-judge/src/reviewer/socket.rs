//! Unix domain socket wire protocol and bounded framing for `burrow-reviewer ask`
//! and `burrow-reviewer serve`.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

/// Timeout enforced by `burrow-reviewer ask` on socket roundtrip.
pub const ASK_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LINE_BYTES: usize = 16 * 1024;

/// Ask sent by `burrow-reviewer ask` over `Config.socket`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskRequest {
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub round: u64,
    #[serde(default)]
    pub since: Option<String>,
}

/// Immediate synchronous reply from the reviewer service to `ask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskReply {
    pub accepted: bool,
    pub message: String,
}

impl AskReply {
    pub(crate) fn ok(msg: impl Into<String>) -> Self {
        Self {
            accepted: true,
            message: msg.into(),
        }
    }

    pub(crate) fn err(msg: impl Into<String>) -> Self {
        Self {
            accepted: false,
            message: msg.into(),
        }
    }
}

/// Client called by `burrow-reviewer ask SOCKET REPO PR HEAD`.
pub fn ask_client(socket: &Path, req: &AskRequest, timeout: Duration) -> Result<AskReply, String> {
    let mut stream =
        UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut bytes = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .and_then(|()| stream.flush())
        .map_err(|e| format!("send ask: {e}"))?;
    let _ = stream.shutdown(Shutdown::Write);
    let line =
        read_bounded_line(&stream)?.ok_or_else(|| "reviewer closed connection".to_string())?;
    serde_json::from_str(&line).map_err(|e| format!("invalid reply JSON: {e}"))
}

/// Bind `path` cleanly (`0o666`, peer-cred check is the security gate).
pub fn bind_socket(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_socket() => fs::remove_file(path)?,
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))?;
    Ok(listener)
}

pub(crate) fn read_bounded_line(stream: &UnixStream) -> Result<Option<String>, String> {
    let mut reader = BufReader::new(stream.take(MAX_LINE_BYTES as u64 + 1));
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("read socket line: {e}"))?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > MAX_LINE_BYTES {
        return Err("request exceeded size limit".into());
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
}

pub(crate) fn send_reply(stream: &mut UnixStream, reply: &AskReply) {
    if let Ok(mut bytes) = serde_json::to_vec(reply) {
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes);
        let _ = stream.flush();
    }
}
