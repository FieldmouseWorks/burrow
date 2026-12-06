//! systemd notification helpers (`EXTEND_TIMEOUT_USEC`, `READY=1`, `BARRIER=1`).

use std::time::Duration;

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::io::IoSlice;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    use rustix::net::{
        SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, sendmsg_addr,
    };
    use rustix::pipe::{PipeFlags, pipe_with};

    const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);

    fn notify_socket() -> Option<OsString> {
        std::env::var_os("NOTIFY_SOCKET").filter(|p| !p.is_empty())
    }

    fn socket_addr(path: &OsStr) -> Option<SocketAddrUnix> {
        let bytes = path.as_bytes();
        if let Some(name) = bytes.strip_prefix(b"@") {
            SocketAddrUnix::new_abstract_name(name).ok()
        } else {
            SocketAddrUnix::new(bytes).ok()
        }
    }

    fn send(path: &OsStr, msg: &[u8], fds: &[OwnedFd]) -> bool {
        let Some(addr) = socket_addr(path) else {
            return false;
        };
        let Ok(socket) = UnixDatagram::unbound() else {
            return false;
        };
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        let iov = [IoSlice::new(msg)];
        if borrowed.is_empty() {
            let mut empty = SendAncillaryBuffer::default();
            return sendmsg_addr(&socket, &addr, &iov, &mut empty, SendFlags::NOSIGNAL).is_ok();
        }
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut cmsg = SendAncillaryBuffer::new(&mut space);
        if !cmsg.push(SendAncillaryMessage::ScmRights(&borrowed)) {
            return false;
        }
        sendmsg_addr(&socket, &addr, &iov, &mut cmsg, SendFlags::NOSIGNAL).is_ok()
    }

    pub(super) fn extend_timeout_on(path: Option<&OsStr>, extra: Duration) {
        let Some(path) = path else {
            return;
        };
        let msg = format!("EXTEND_TIMEOUT_USEC={}", extra.as_micros());
        let _ = send(path, msg.as_bytes(), &[]);
    }

    pub(super) fn extend_timeout(extra: Duration) {
        extend_timeout_on(notify_socket().as_deref(), extra);
    }

    pub(super) fn ready_on(path: Option<&OsStr>) {
        let Some(path) = path else {
            return;
        };
        if !send(path, b"READY=1", &[]) {
            return;
        }
        let Ok((read_end, write_end)) = pipe_with(PipeFlags::CLOEXEC) else {
            return;
        };
        if !send(path, b"BARRIER=1", &[write_end]) {
            return;
        }
        wait_barrier(&read_end, BARRIER_TIMEOUT);
    }

    pub(super) fn ready() {
        ready_on(notify_socket().as_deref());
    }

    fn wait_barrier(read_end: &OwnedFd, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return;
            };
            let ts = Timespec {
                tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: i64::from(left.subsec_nanos()),
            };
            let mut fds = [PollFd::new(read_end, PollFlags::IN | PollFlags::HUP)];
            match poll(&mut fds, Some(&ts)) {
                Ok(0) => return,
                Ok(_) if !fds[0].revents().is_empty() => return,
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(_) => return,
            }
        }
    }

    #[cfg(test)]
    pub(super) mod tests {
        use std::io::IoSliceMut;
        use std::mem::MaybeUninit;
        use std::os::unix::net::UnixDatagram;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};

        use super::{extend_timeout_on, ready_on};

        #[test]
        fn extend_timeout_sends_usec_over_notify_socket() {
            let dir = tempfile::tempdir().unwrap();
            let sock_path = dir.path().join("notify.sock");
            let sock = UnixDatagram::bind(&sock_path).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

            extend_timeout_on(Some(sock_path.as_os_str()), Duration::from_secs(120));

            let mut buf = [0u8; 128];
            let n = sock.recv(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"EXTEND_TIMEOUT_USEC=120000000");
        }

        #[test]
        fn ready_sends_ready_and_waits_for_barrier_fd_close() {
            let dir = tempfile::tempdir().unwrap();
            let sock_path = dir.path().join("notify.sock");
            let sock = UnixDatagram::bind(&sock_path).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            let (done_tx, done_rx) = mpsc::channel();
            let notify_path = sock_path.clone();
            let t = thread::spawn(move || {
                ready_on(Some(notify_path.as_os_str()));
                let _ = done_tx.send(());
            });

            let mut first = [0u8; 64];
            let n = sock.recv(&mut first).unwrap();
            assert_eq!(&first[..n], b"READY=1");

            let mut second = [0u8; 64];
            let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut cmsg = RecvAncillaryBuffer::new(&mut cmsg_space);
            let received = {
                let mut iov = [IoSliceMut::new(&mut second)];
                recvmsg(&sock, &mut iov, &mut cmsg, RecvFlags::empty()).unwrap()
            };
            assert_eq!(&second[..received.bytes], b"BARRIER=1");
            let fds: Vec<_> = cmsg
                .drain()
                .filter_map(|m| match m {
                    RecvAncillaryMessage::ScmRights(iter) => Some(iter),
                    _ => None,
                })
                .flatten()
                .collect();
            assert_eq!(fds.len(), 1);

            assert!(
                done_rx.recv_timeout(Duration::from_millis(150)).is_err(),
                "ready returned before barrier fd was closed"
            );
            drop(fds);
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("ready did not return after barrier fd closed");
            t.join().unwrap();
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::time::Duration;

    pub(super) fn extend_timeout(_extra: Duration) {}
    pub(super) fn ready() {}
}

/// Ask systemd to extend the active startup or stop timeout by `extra`.
pub fn extend_timeout(extra: Duration) {
    imp::extend_timeout(extra);
}

/// Notify systemd (`Type=notify`) that the pass finished (`READY=1`) and
/// wait on `BARRIER=1` before exiting so PID 1 observes readiness before `SIGCHLD`.
pub fn ready() {
    imp::ready();
}
