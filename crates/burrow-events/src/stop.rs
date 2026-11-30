//! A stop (SIGTERM: a switch, a new secret) winds the service down rather
//! than end it mid-work: its listeners take no more and answer what they
//! took, its lines start no more passes, conaryd's forwarder stops between
//! sends (what it holds is on disk, for the next process to send), and the
//! issue lists its passes were told are removed. Then the process exits 0,
//! and what comes meanwhile waits on systemd's socket for the next one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::outbox::Outbox;
use crate::passes::forget_told;
use crate::routes::{Handlers, Lines};
use crate::taken::Taken;

/// The name of the thread that winds the service down, which `supervise`
/// reports once it has: the service stopped as asked, not failed.
pub const STOPPED: &str = "stop";

/// What a stop winds down.
pub struct Service {
    /// Each listener's connections.
    pub listeners: Vec<Taken>,
    pub outbox: Option<Arc<Outbox>>,
    pub handlers: Handlers,
    pub lines: Lines,
}

/// Wind `service` down, within `within` all told: whether all of it was.
pub fn wind_down(service: &Service, within: Duration) -> bool {
    let by = Instant::now() + within;
    // Nothing new first, then wait on what's under way.
    for taken in &service.listeners {
        taken.halt();
    }
    for line in service.lines.values() {
        line.close();
    }
    let mut all = true;
    for taken in &service.listeners {
        if !taken.drained(by) {
            eprintln!("burrow-events: stopping with a delivery unanswered");
            all = false;
        }
    }
    if let Some(outbox) = &service.outbox
        && !outbox.stop(by.saturating_duration_since(Instant::now()))
    {
        eprintln!("burrow-events: stopping mid-send to conaryd; it's held for the next start");
        all = false;
    }
    forget_told(&service.handlers) && all
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::{Service, wind_down};
    use crate::handler::Handler;
    use crate::http::{self, tests::post};
    use crate::line::{Line, Pass};
    use crate::routes::{Handlers, Lines};
    use crate::taken::Taken;

    // A request under way when the stop comes is answered before the stop
    // is done; one after it isn't taken at all; no pass starts; and the
    // issue lists told to passes are gone.
    #[test]
    fn a_stop_answers_what_it_took_takes_no_more_and_forgets_what_it_told() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("inbox");
        std::fs::create_dir(&told).unwrap();
        std::fs::write(told.join("sam-r"), "7\n").unwrap();
        let handler: Handler = serde_json::from_value(
            json!({"events": ["issues"], "unit": "proj-inbox", "issueDir": told}),
        )
        .unwrap();
        let handlers: Handlers = Arc::new(BTreeMap::from([("inbox".to_owned(), handler)]));
        let lines: Lines = Arc::new(BTreeMap::from([("inbox".to_owned(), Line::new(0.0))]));
        lines["inbox"].event(Pass::Full, 0.0);

        // A handler that answers only once it's let go.
        let (entered, inside) = mpsc::channel();
        let (go, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let taken = Taken::default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, _) = http::serve(
            listener,
            Arc::new(move |_| {
                entered.send(()).unwrap();
                gate.lock().unwrap().recv().unwrap();
                202
            }),
            taken.clone(),
        )
        .unwrap();
        let first = thread::spawn(move || post(port, "/k", b"", &[]));
        inside.recv_timeout(Duration::from_secs(10)).unwrap();

        let service = Service {
            listeners: vec![taken],
            outbox: None,
            handlers,
            lines: lines.clone(),
        };
        let stopping = thread::spawn(move || wind_down(&service, Duration::from_secs(10)));
        thread::sleep(Duration::from_millis(200));
        assert!(
            !stopping.is_finished(),
            "it stopped with a request unanswered"
        );
        go.send(()).unwrap();
        assert_eq!(first.join().unwrap(), 202);
        assert!(stopping.join().unwrap());

        // Not taken: no answer, however long it waits.
        let mut late = TcpStream::connect(("127.0.0.1", port)).unwrap();
        late.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        late.write_all(b"POST /k HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        let mut got = Vec::new();
        assert!(late.read_to_end(&mut got).is_err() && got.is_empty());
        assert!(inside.try_recv().is_err());

        assert!(lines["inbox"].closed());
        assert_eq!(std::fs::read_dir(&told).unwrap().count(), 0);
    }

    // The stop is bounded: one request that never finishes doesn't hold it
    // past its time, and it says so.
    #[test]
    fn a_stop_is_bounded() {
        let taken = Taken::default();
        let (entered, inside) = mpsc::channel();
        let entered = Mutex::new(entered);
        let (port, _) = http::serve(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            Arc::new(move |_| {
                entered.lock().unwrap().send(()).unwrap();
                thread::sleep(Duration::from_secs(30));
                202
            }),
            taken.clone(),
        )
        .unwrap();
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"POST /k HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        // Taken, and under way, before the stop comes.
        inside.recv_timeout(Duration::from_secs(10)).unwrap();
        let service = Service {
            listeners: vec![taken],
            outbox: None,
            handlers: Arc::default(),
            lines: Arc::default(),
        };
        let start = Instant::now();
        assert!(!wind_down(&service, Duration::from_millis(300)));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
