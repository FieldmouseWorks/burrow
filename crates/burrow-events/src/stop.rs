//! A stop (SIGTERM: a switch, a new secret) winds the service down rather
//! than end it mid-work: its listeners take no more and answer what they
//! took, its lines start no more passes, conaryd's forwarder stops between
//! sends (what it holds is on disk, for the next process to send), active
//! told passes are drained up to the deadline, and any leftover issue lists
//! are removed without disturbing a pass that is still running. Then the
//! process exits 0, and what comes meanwhile waits on systemd's socket for
//! the next one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::outbox::Outbox;
use crate::passes::{Systemctl, Units, forget_told};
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
    wind_down_with(service, within, &Systemctl)
}

/// Wind `service` down using `units` to check whether any told units are
/// still active or activating before cleaning up their issue lists.
pub fn wind_down_with(service: &Service, within: Duration, units: &impl Units) -> bool {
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
    for (name, h) in service.handlers.iter() {
        if h.issue_dir.is_none() {
            continue;
        }
        if let Some(line) = service.lines.get(name)
            && !line.drain(by)
        {
            eprintln!("burrow-events: stopping with a pass of {name} still running");
            all = false;
        }
    }
    forget_told(&service.handlers, &service.lines, units) && all
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::{Service, wind_down_with};
    use crate::handler::Handler;
    use crate::http::{self, tests::post};
    use crate::line::{Line, Pass};
    use crate::routes::{Handlers, Lines};
    use crate::taken::Taken;

    struct InactiveUnits;

    impl crate::passes::Units for InactiveUnits {
        fn state(&self, _unit: &str) -> String {
            "inactive".into()
        }

        fn start(&self, _unit: &str) -> bool {
            true
        }
    }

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
            json!({"events": ["issues"], "unit": "proj-inbox", "layer": "essential", "issueDir": told}),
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
        let stopping = thread::spawn(move || {
            wind_down_with(&service, Duration::from_secs(10), &InactiveUnits)
        });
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
        assert!(!wind_down_with(
            &service,
            Duration::from_millis(300),
            &InactiveUnits
        ));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    struct SlowUnit {
        dir: std::path::PathBuf,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
        seen: Arc<Mutex<Option<String>>>,
    }

    impl crate::passes::Units for SlowUnit {
        fn state(&self, _unit: &str) -> String {
            "inactive".into()
        }

        fn start(&self, unit: &str) -> bool {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = self.release.lock().unwrap().recv();
            let instance = unit
                .trim_start_matches("proj-inbox@")
                .trim_end_matches(".service");
            *self.seen.lock().unwrap() = std::fs::read_to_string(self.dir.join(instance)).ok();
            true
        }
    }

    #[test]
    fn a_stop_waits_for_an_active_told_pass_before_forgetting() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("inbox");
        std::fs::create_dir(&told).unwrap();
        std::fs::write(told.join("stale"), "99\n").unwrap();
        let handler: Handler = serde_json::from_value(
            json!({"events": ["issues"], "unit": "proj-inbox", "layer": "essential", "issueDir": told}),
        )
        .unwrap();
        let handlers: Handlers = Arc::new(BTreeMap::from([("inbox".to_owned(), handler)]));
        let lines: Lines = Arc::new(BTreeMap::from([("inbox".to_owned(), Line::new(0.0))]));
        lines["inbox"].issue(Pass::repo("sam/r"), 7, -100.0);

        let (entered, inside) = mpsc::channel();
        let (go, release) = mpsc::channel::<()>();
        let seen = Arc::new(Mutex::new(None));
        let units = SlowUnit {
            dir: told.clone(),
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(release),
            seen: seen.clone(),
        };
        let serving = {
            let (handlers, lines) = (handlers.clone(), lines.clone());
            thread::spawn(move || {
                crate::passes::serve(
                    "inbox",
                    &handlers["inbox"],
                    &lines["inbox"],
                    &crate::passes::Yields::default(),
                    &units,
                    true,
                    || {},
                );
            })
        };
        inside.recv_timeout(Duration::from_secs(10)).unwrap();

        let service = Service {
            listeners: Vec::new(),
            outbox: None,
            handlers,
            lines,
        };
        let stopping = thread::spawn(move || {
            wind_down_with(&service, Duration::from_secs(10), &InactiveUnits)
        });
        thread::sleep(Duration::from_millis(200));
        assert!(
            !stopping.is_finished(),
            "it stopped while an active told pass was still running"
        );
        assert_eq!(std::fs::read_to_string(told.join("sam-r")).unwrap(), "7\n");

        go.send(()).unwrap();
        assert!(stopping.join().unwrap());
        serving.join().unwrap();
        assert_eq!(seen.lock().unwrap().as_deref(), Some("7\n"));
        assert_eq!(std::fs::read_dir(&told).unwrap().count(), 0);
    }

    #[test]
    fn a_stop_timeout_keeps_an_active_told_pass_scope_file() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("inbox");
        std::fs::create_dir(&told).unwrap();
        std::fs::write(told.join("stale"), "99\n").unwrap();
        let handler: Handler = serde_json::from_value(
            json!({"events": ["issues"], "unit": "proj-inbox", "layer": "essential", "issueDir": told}),
        )
        .unwrap();
        let handlers: Handlers = Arc::new(BTreeMap::from([("inbox".to_owned(), handler)]));
        let lines: Lines = Arc::new(BTreeMap::from([("inbox".to_owned(), Line::new(0.0))]));
        lines["inbox"].issue(Pass::repo("sam/r"), 7, -100.0);

        let (entered, inside) = mpsc::channel();
        let (go, release) = mpsc::channel::<()>();
        let seen = Arc::new(Mutex::new(None));
        let units = SlowUnit {
            dir: told.clone(),
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(release),
            seen: seen.clone(),
        };
        let serving = {
            let (handlers, lines) = (handlers.clone(), lines.clone());
            thread::spawn(move || {
                crate::passes::serve(
                    "inbox",
                    &handlers["inbox"],
                    &lines["inbox"],
                    &crate::passes::Yields::default(),
                    &units,
                    true,
                    || {},
                );
            })
        };
        inside.recv_timeout(Duration::from_secs(10)).unwrap();

        let service = Service {
            listeners: Vec::new(),
            outbox: None,
            handlers,
            lines,
        };
        assert!(!wind_down_with(
            &service,
            Duration::from_millis(200),
            &InactiveUnits
        ));
        assert!(
            !told.join("stale").exists(),
            "stale scope file should be removed"
        );
        assert_eq!(std::fs::read_to_string(told.join("sam-r")).unwrap(), "7\n");

        go.send(()).unwrap();
        serving.join().unwrap();
        assert_eq!(seen.lock().unwrap().as_deref(), Some("7\n"));
        assert!(!told.join("sam-r").exists());
    }

    struct ActivatingUnit {
        active_unit: String,
        activating: AtomicBool,
        starts: AtomicUsize,
        dir: std::path::PathBuf,
        entered: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
        seen: Mutex<Option<String>>,
    }

    impl crate::passes::Units for ActivatingUnit {
        fn state(&self, unit: &str) -> String {
            if unit == self.active_unit && self.activating.load(Ordering::SeqCst) {
                "activating".into()
            } else {
                "inactive".into()
            }
        }

        fn start(&self, unit: &str) -> bool {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = self.release.lock().unwrap().recv();
            let instance = unit
                .trim_start_matches("proj-inbox@")
                .trim_end_matches(".service");
            *self.seen.lock().unwrap() = std::fs::read_to_string(self.dir.join(instance)).ok();
            self.activating.store(false, Ordering::SeqCst);
            true
        }
    }

    #[test]
    fn a_stop_waits_for_an_already_activating_told_pass_before_forgetting() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("inbox");
        std::fs::create_dir(&told).unwrap();
        std::fs::write(told.join("sam-r"), "7\n").unwrap();
        let handler: Handler = serde_json::from_value(
            json!({"events": ["issues"], "unit": "proj-inbox", "layer": "essential", "issueDir": told}),
        )
        .unwrap();
        let handlers: Handlers = Arc::new(BTreeMap::from([("inbox".to_owned(), handler)]));
        let lines: Lines = Arc::new(BTreeMap::from([("inbox".to_owned(), Line::new(0.0))]));
        lines["inbox"].issue(Pass::repo("sam/r"), 9, -100.0);

        let (entered, inside) = mpsc::channel();
        let (go, release) = mpsc::channel::<()>();
        let units = Arc::new(ActivatingUnit {
            active_unit: "proj-inbox@sam-r.service".into(),
            activating: AtomicBool::new(true),
            starts: AtomicUsize::new(0),
            dir: told.clone(),
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(release),
            seen: Mutex::new(None),
        });
        let serving = {
            let (handlers, lines, units) = (handlers.clone(), lines.clone(), units.clone());
            thread::spawn(move || {
                crate::passes::serve(
                    "inbox",
                    &handlers["inbox"],
                    &lines["inbox"],
                    &crate::passes::Yields::default(),
                    &*units,
                    true,
                    || {},
                );
            })
        };
        inside.recv_timeout(Duration::from_secs(10)).unwrap();

        let service = Service {
            listeners: Vec::new(),
            outbox: None,
            handlers,
            lines,
        };
        let stopping = {
            let units = units.clone();
            thread::spawn(move || wind_down_with(&service, Duration::from_secs(10), &*units))
        };
        thread::sleep(Duration::from_millis(200));
        assert!(
            !stopping.is_finished(),
            "it stopped while an already-activating unit was still being awaited"
        );
        assert_eq!(std::fs::read_to_string(told.join("sam-r")).unwrap(), "7\n");

        go.send(()).unwrap();
        assert!(stopping.join().unwrap());
        serving.join().unwrap();
        assert_eq!(units.starts.load(Ordering::SeqCst), 1);
        assert_eq!(units.seen.lock().unwrap().as_deref(), Some("7\n"));
        assert_eq!(std::fs::read_dir(&told).unwrap().count(), 0);
    }

    #[test]
    fn a_stop_timeout_during_activating_wait_keeps_scope_file() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("inbox");
        std::fs::create_dir(&told).unwrap();
        std::fs::write(told.join("sam-r"), "7\n").unwrap();
        std::fs::write(told.join("stale"), "99\n").unwrap();
        let handler: Handler = serde_json::from_value(
            json!({"events": ["issues"], "unit": "proj-inbox", "layer": "essential", "issueDir": told}),
        )
        .unwrap();
        let handlers: Handlers = Arc::new(BTreeMap::from([("inbox".to_owned(), handler)]));
        let lines: Lines = Arc::new(BTreeMap::from([("inbox".to_owned(), Line::new(0.0))]));
        lines["inbox"].issue(Pass::repo("sam/r"), 9, -100.0);

        let (entered, inside) = mpsc::channel();
        let (go, release) = mpsc::channel::<()>();
        let units = Arc::new(ActivatingUnit {
            active_unit: "proj-inbox@sam-r.service".into(),
            activating: AtomicBool::new(true),
            starts: AtomicUsize::new(0),
            dir: told.clone(),
            entered: Mutex::new(Some(entered)),
            release: Mutex::new(release),
            seen: Mutex::new(None),
        });
        let serving = {
            let (handlers, lines, units) = (handlers.clone(), lines.clone(), units.clone());
            thread::spawn(move || {
                crate::passes::serve(
                    "inbox",
                    &handlers["inbox"],
                    &lines["inbox"],
                    &crate::passes::Yields::default(),
                    &*units,
                    true,
                    || {},
                );
            })
        };
        inside.recv_timeout(Duration::from_secs(10)).unwrap();

        let service = Service {
            listeners: Vec::new(),
            outbox: None,
            handlers,
            lines,
        };
        assert!(!wind_down_with(
            &service,
            Duration::from_millis(200),
            &*units
        ));
        assert!(
            !told.join("stale").exists(),
            "stale scope file should be removed"
        );
        assert_eq!(std::fs::read_to_string(told.join("sam-r")).unwrap(), "7\n");

        go.send(()).unwrap();
        serving.join().unwrap();
        assert_eq!(units.starts.load(Ordering::SeqCst), 1);
        assert_eq!(units.seen.lock().unwrap().as_deref(), Some("7\n"));
        assert_eq!(std::fs::read_to_string(told.join("sam-r")).unwrap(), "7\n");
    }

    #[test]
    fn forget_told_keeps_scope_file_for_untracked_activating_unit() {
        let dir = tempfile::tempdir().unwrap();
        let told = dir.path().join("inbox");
        std::fs::create_dir(&told).unwrap();
        std::fs::write(told.join("sam-r"), "7\n").unwrap();
        std::fs::write(told.join("stale"), "99\n").unwrap();
        let handler: Handler = serde_json::from_value(
            json!({"events": ["issues"], "unit": "proj-inbox", "layer": "essential", "issueDir": told}),
        )
        .unwrap();
        let handlers: Handlers = Arc::new(BTreeMap::from([("inbox".to_owned(), handler)]));
        let lines: Lines = Arc::new(BTreeMap::from([("inbox".to_owned(), Line::new(0.0))]));

        let (_go, release) = mpsc::channel::<()>();
        let units = ActivatingUnit {
            active_unit: "proj-inbox@sam-r.service".into(),
            activating: AtomicBool::new(true),
            starts: AtomicUsize::new(0),
            dir: told.clone(),
            entered: Mutex::new(None),
            release: Mutex::new(release),
            seen: Mutex::new(None),
        };
        let service = Service {
            listeners: Vec::new(),
            outbox: None,
            handlers,
            lines,
        };
        assert!(wind_down_with(&service, Duration::from_millis(200), &units));
        assert!(
            !told.join("stale").exists(),
            "stale scope file should be removed"
        );
        assert_eq!(std::fs::read_to_string(told.join("sam-r")).unwrap(), "7\n");
    }
}
