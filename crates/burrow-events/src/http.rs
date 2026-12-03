//! Just enough HTTP for the two local ports: a POST with a Content-Length
//! body, from nginx or curl on this machine, answered with a bare status and
//! the connection closed. Anything else is turned away.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use rustix::event::{PollFd, PollFlags, poll};
use sha2::Sha256;

use crate::taken::Taken;

/// GitHub's cap on a delivery.
pub const MAX_BODY: usize = 25 * 1024 * 1024;
/// A request line and headers longer than this are no request of ours.
const MAX_HEAD: usize = 64 * 1024;
/// A client that sends nothing for this long is dropped.
const TIMEOUT: Duration = Duration::from_secs(30);

pub struct Request {
    pub method: String,
    /// The path, query and all, as sent.
    pub target: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// A header's value; names are case-blind.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Read one request, or the status to turn it away with (None: the client
/// went away or stalled, so there's no one to answer).
pub fn read(stream: &mut TcpStream) -> Result<Request, Option<u16>> {
    stream.set_read_timeout(Some(TIMEOUT)).map_err(|_| None)?;
    let mut buf = Vec::new();
    let mut chunk = [0; 8192];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err(Some(431));
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return Err(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| Some(400))?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(Some(400));
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(Some(400));
    }
    let mut headers = Vec::new();
    for line in lines {
        let (k, v) = line.split_once(':').ok_or(Some(400))?;
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    let mut req = Request {
        method: method.to_owned(),
        target: target.to_owned(),
        headers,
        body: Vec::new(),
    };
    if req.method != "POST" {
        return Err(Some(501));
    }
    // A body comes with its length, and only so: GitHub and curl both send one.
    if req.header("Transfer-Encoding").is_some() {
        return Err(Some(411));
    }
    let len = match req.header("Content-Length") {
        None => 0,
        Some(v) => v.parse::<usize>().map_err(|_| Some(400))?,
    };
    if len > MAX_BODY {
        return Err(Some(413));
    }
    if req
        .header("Expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        stream
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .map_err(|_| None)?;
    }
    let mut body = buf.split_off(end + 4);
    if body.len() < len {
        let more = len - body.len();
        let got = Read::by_ref(stream)
            .take(more as u64)
            .read_to_end(&mut body)
            .map_err(|_| None)?;
        if got < more {
            return Err(None);
        }
    }
    body.truncate(len);
    req.body = body;
    Ok(req)
}

pub fn answer(stream: &mut TcpStream, code: u16) {
    let reason = match code {
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        _ => "",
    };
    // 204 may carry no Content-Length.
    let length = if code == 204 {
        ""
    } else {
        "Content-Length: 0\r\n"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\n{length}Connection: close\r\n\r\n"
    );
    let _ = stream.flush();
}

/// After turning a request away mid-send: closing with its rest unread would
/// reset the connection, and the client could lose the answer. So say we're
/// done, and let it finish sending for a moment.
fn linger(stream: &mut TcpStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = io::copy(&mut stream.take(MAX_BODY as u64), &mut io::sink());
}

/// What answers a request: the status it gets.
pub type Handle = Arc<dyn Fn(&Request) -> u16 + Send + Sync>;

/// Serve each request on 127.0.0.1:PORT (0: any free port) with `handle`, as
/// `serve` does.
pub fn listen(port: u16, handle: Handle) -> io::Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    serve(listener, handle, Taken::default())
}

/// The listening socket systemd holds for this service, handed over as its
/// stdin. It outlives the process: a connection that comes while there's
/// none waits on it for the next, where a port the process bound itself
/// refuses it.
pub fn handed() -> io::Result<TcpListener> {
    let listener = TcpListener::from(io::stdin().as_fd().try_clone_to_owned()?);
    listener.local_addr().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("stdin isn't their listening socket ({e})"),
        )
    })?;
    Ok(listener)
}

/// Serve each request on `listener` with `handle`, a thread a connection,
/// as many at once as `taken` takes (the rest wait on the socket), from a
/// thread of its own, taking none once `taken` is stopped. Returns
/// the port it listens on, and that thread, which ends only in a panic: the
/// service is no use without it (`supervise`).
pub fn serve(
    listener: TcpListener,
    handle: Handle,
    taken: Taken,
) -> io::Result<(u16, JoinHandle<()>)> {
    let port = listener.local_addr()?.port();
    // `accept` waits in poll, never holding `taken` while it does.
    listener.set_nonblocking(true)?;
    let accepting = thread::Builder::new().spawn(move || {
        accept(&listener, &handle, &taken, |work| {
            thread::Builder::new().spawn(work).map(drop)
        })
    })?;
    Ok((port, accepting))
}

/// Take connections for as long as the process runs, each on what `spawn`
/// starts. One that can't get a thread (the process at its limit) is
/// dropped, and the next one taken: a delivery lost is caught up on, a
/// listener lost never would be.
fn accept(
    listener: &TcpListener,
    handle: &Handle,
    taken: &Taken,
    spawn: impl Fn(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    loop {
        let waited = poll(&mut [PollFd::new(listener, PollFlags::IN)], None);
        let got = waited
            .map_err(io::Error::from)
            .and_then(|_| taken.take(|| listener.accept()));
        let ((mut stream, _), unanswered) = match got {
            Ok(got) => got,
            // A signal, or one that went away before it was taken.
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {
                continue;
            }
            Err(_) => {
                // Out of descriptors, say: give some time to close.
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let handle = handle.clone();
        let work = Box::new(move || {
            match read(&mut stream) {
                Ok(req) => answer(&mut stream, handle(&req)),
                Err(Some(code)) => {
                    answer(&mut stream, code);
                    linger(&mut stream);
                }
                Err(None) => {}
            }
            drop(unanswered);
        });
        if let Err(e) = spawn(work) {
            eprintln!("no thread for a connection ({e}); dropped it");
        }
    }
}

/// Whether GitHub signed this body with the secret (X-Hub-Signature-256).
pub fn signed(secret: &str, body: &[u8], header: Option<&str>) -> bool {
    let Some(hex) = header.and_then(|h| h.strip_prefix("sha256=")) else {
        return false;
    };
    let Some(sig) = unhex(hex) else {
        return false;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    // In constant time.
    mac.verify_slice(&sig).is_ok()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| s.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
        .collect()
}

#[cfg(test)]
pub mod tests {
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    use super::{Handle, accept, listen, signed};
    use crate::taken::Taken;

    pub fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let hex: String = mac
            .finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256={hex}")
    }

    /// Send raw bytes, in pieces with pauses between if asked, and read the
    /// status back.
    pub fn send(port: u16, pieces: &[&[u8]]) -> u16 {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        for p in pieces {
            s.write_all(p).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        // The final answer, after any 100 Continue.
        let last = out
            .lines()
            .rev()
            .find(|l| l.starts_with("HTTP/1.1 "))
            .unwrap_or("");
        last.split(' ')
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    /// POST BODY to PATH with these headers.
    pub fn post(port: u16, path: &str, body: &[u8], headers: &[(&str, &str)]) -> u16 {
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        send(port, &[head.as_bytes(), body])
    }

    #[test]
    fn signatures() {
        let body = br#"{"repository": {"full_name": "sam/r"}}"#;
        let sig = sign("hook-secret", body);
        assert!(signed("hook-secret", body, Some(&sig)));
        assert!(!signed("other", body, Some(&sig)));
        assert!(!signed("hook-secret", body, None));
        assert!(!signed("hook-secret", b"{}", Some(&sig)));
        assert!(!signed(
            "hook-secret",
            body,
            Some(&sig.replace("sha256=", "sha1="))
        ));
        assert!(!signed("hook-secret", body, Some(&format!("{sig}0"))));
        assert!(!signed("hook-secret", body, Some("sha256=zz")));
        assert!(!signed(
            "hook-secret",
            body,
            Some(&format!("{}é", &sig[..sig.len() - 2]))
        ));
    }

    // The body it reads is the one Content-Length says, however it arrives;
    // what isn't a POST with a length is turned away.
    #[test]
    fn requests() {
        let (port, _) = listen(
            0,
            Arc::new(|req| {
                if req.body == b"hello" && req.target == "/k?x=1" {
                    202
                } else {
                    400
                }
            }),
        )
        .unwrap();
        assert_eq!(post(port, "/k?x=1", b"hello", &[]), 202);
        assert_eq!(
            send(
                port,
                &[
                    b"POST /k?x=1 HTTP/1.1\r\nContent-Le",
                    b"ngth: 5\r\n\r",
                    b"\nhel",
                    b"lo"
                ]
            ),
            202
        );
        assert_eq!(
            post(port, "/k?x=1", b"hello", &[("Expect", "100-continue")]),
            202
        );
        assert_eq!(send(port, &[b"GET /k HTTP/1.1\r\n\r\n"]), 501);
        assert_eq!(send(port, &[b"POST /k HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"]), 411);
        assert_eq!(
            send(port, &[b"POST /k HTTP/1.1\r\nContent-Length: x\r\n\r\n"]),
            400
        );
        assert_eq!(
            send(
                port,
                &[b"POST /k HTTP/1.1\r\nContent-Length: 26214401\r\n\r\n"]
            ),
            413
        );
        assert_eq!(send(port, &[b"POST k HTTP/1.1\r\n\r\n"]), 400);
        assert_eq!(send(port, &[b"nonsense\r\n\r\n"]), 400);
        assert_eq!(send(port, &[b"POST /k HTTP/1.1\r\nno colon\r\n\r\n"]), 400);
        // Just past the cap, so the server has read all of it when it answers.
        let start = "POST /k HTTP/1.1\r\nX: ";
        let long = format!("{start}{}", "a".repeat(64 * 1024 + 4 - start.len()));
        assert_eq!(send(port, &[long.as_bytes()]), 431);
    }

    // No more connections are served at once than its Taken takes: the
    // next waits on the socket, not on a thread (and a body) of its own,
    // until one is answered. (A burst once had a thread each, unbounded.)
    #[test]
    fn connections_at_once_are_capped() {
        let (entered, inside) = std::sync::mpsc::channel();
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let (port, _) = super::serve(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            Arc::new(move |_| {
                entered.send(()).unwrap();
                gate.lock().unwrap().recv().unwrap();
                202
            }),
            Taken::at_most(2),
        )
        .unwrap();
        let clients: Vec<_> = (0..3)
            .map(|_| thread::spawn(move || post(port, "/k", b"", &[])))
            .collect();
        let wait = Duration::from_secs(10);
        inside.recv_timeout(wait).unwrap();
        inside.recv_timeout(wait).unwrap();
        assert!(
            inside.recv_timeout(Duration::from_millis(300)).is_err(),
            "a third was served beside two unanswered"
        );
        go.send(()).unwrap();
        inside.recv_timeout(wait).unwrap();
        go.send(()).unwrap();
        go.send(()).unwrap();
        for c in clients {
            assert_eq!(c.join().unwrap(), 202);
        }
    }

    // A connection that can't get a thread is dropped, and the listener
    // takes the next one.
    #[test]
    fn no_thread() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle: Handle = Arc::new(|_| 202);
        let tried = AtomicUsize::new(0);
        thread::spawn(move || {
            accept(&listener, &handle, &Taken::default(), |work| {
                if tried.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(io::Error::other("no threads left"))
                } else {
                    thread::spawn(work);
                    Ok(())
                }
            })
        });
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = s.write_all(b"POST /k HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert_eq!(out, "", "the first one got an answer");
        assert_eq!(post(port, "/k", b"", &[]), 202);
    }
}
