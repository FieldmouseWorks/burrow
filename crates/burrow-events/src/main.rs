//! burrow-events, as modules/events.nix runs it: EVENTS_CONFIG names its
//! config, and the webhook's secret is the `webhook` credential.

use std::collections::BTreeMap;
use std::io;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::{env, fs};

use burrow_events::handler::Config;
use burrow_events::line::{DEBOUNCE, Line, Pass};
use burrow_events::outbox::Outbox;
use burrow_events::passes::{Systemctl, Yields, check_yields, refresh, serve};
use burrow_events::routes::{Handlers, Lines, delivery, kick};
use burrow_events::stop::{STOPPED, Service, wind_down};
use burrow_events::taken::{DRAIN, Taken};
use burrow_events::{http, now, supervise};
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;

fn main() -> ExitCode {
    match run() {
        Ok(threads) => {
            // With no handlers too: exiting would be a restart every few
            // seconds.
            let gone = supervise(threads);
            if gone == STOPPED {
                return ExitCode::SUCCESS;
            }
            eprintln!("burrow-events: {gone} stopped; exiting for a restart");
            ExitCode::FAILURE
        }
        Err(e) => {
            eprintln!("burrow-events: {e}");
            ExitCode::FAILURE
        }
    }
}

/// On SIGTERM, wind the service down (`stop`), then end: the thread
/// `supervise` names STOPPED, on which the process exits 0.
fn stop_on_term(mut signals: Signals, service: Service) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().spawn(move || {
        if signals.forever().next().is_some() && !wind_down(&service, DRAIN) {
            eprintln!("burrow-events: stopped with work unfinished");
        }
    })
}

/// Start the listeners and the handlers' lines: the threads the service
/// runs on, by name.
fn run() -> Result<Vec<(String, JoinHandle<()>)>, String> {
    let path = env::var_os("EVENTS_CONFIG").ok_or("EVENTS_CONFIG isn't set")?;
    let text = fs::read(&path).map_err(|e| format!("{}: {e}", path.to_string_lossy()))?;
    let cfg: Config =
        serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", path.to_string_lossy()))?;
    let cfg = cfg.wire();
    check_yields(&cfg.handlers).map_err(|e| format!("{}: {e}", path.to_string_lossy()))?;
    let outbox = match &cfg.landing {
        Some(l) => Outbox::open(l)
            .map_err(|e| format!("{}: {e}", path.to_string_lossy()))?
            .map(Arc::new),
        None => None,
    };
    let handlers: Handlers = Arc::new(cfg.handlers);
    let lines: Lines = Arc::new(
        handlers
            .iter()
            .map(|(name, h)| (name.clone(), Line::new(h.gap)))
            .collect::<BTreeMap<_, _>>(),
    );
    for line in lines.values() {
        line.event(Pass::Full, now() - DEBOUNCE); // catching up
    }
    let mut threads = Vec::new();
    // Taken before anything starts, so a stop that comes while it does is
    // held for the thread that winds it down.
    let signals = Signals::new([SIGTERM]).map_err(|e| format!("SIGTERM: {e}"))?;
    let (taken, kicks_taken) = (Taken::default(), Taken::default());

    // GitHub's deliveries, where the machine takes them (a host and a secret).
    if cfg.deliveries {
        let file =
            PathBuf::from(env::var_os("CREDENTIALS_DIRECTORY").unwrap_or_default()).join("webhook");
        let secret = fs::read_to_string(&file)
            .map_err(|e| format!("{}: {e}", file.display()))?
            .trim()
            .to_owned();
        let (h, l, o) = (handlers.clone(), lines.clone(), outbox.clone());
        let (port, t) = http::handed()
            .and_then(|listener| {
                http::serve(
                    listener,
                    Arc::new(move |req| delivery(&h, &l, o.as_deref(), &secret, req)),
                    taken.clone(),
                )
            })
            .map_err(|e| format!("deliveries: {e}"))?;
        eprintln!("deliveries on 127.0.0.1:{port}");
        threads.push(("deliveries".to_owned(), t));
    }
    // What's held for conaryd, sent on until it takes it: what an earlier
    // run held too.
    if let Some(o) = outbox.clone() {
        let t = thread::Builder::new()
            .spawn(move || {
                // It ends only on a stop, whose own thread ends the service.
                o.forward();
                loop {
                    thread::park();
                }
            })
            .map_err(|e| format!("conaryd's outbox: {e}"))?;
        threads.push(("conaryd's outbox".to_owned(), t));
    }
    let (h, l) = (handlers.clone(), lines.clone());
    let (port, t) = TcpListener::bind(("127.0.0.1", cfg.kick_port))
        .and_then(|listener| {
            http::serve(
                listener,
                Arc::new(move |req| kick(&h, &l, req)),
                kicks_taken.clone(),
            )
        })
        .map_err(|e| format!("kicks: {e}"))?;
    let names: Vec<&str> = handlers.keys().map(String::as_str).collect();
    eprintln!("kicks on 127.0.0.1:{port}: {}", names.join(", "));
    threads.push(("kicks".to_owned(), t));

    for name in handlers.keys() {
        let (n, h, l) = (name.clone(), handlers.clone(), lines.clone());
        let t = thread::Builder::new()
            .spawn(move || {
                let yields = Yields::of(&h, &l, &n);
                serve(&n, &h[&n], &l[&n], &yields, &Systemctl, false, || {
                    refresh(&h, &l)
                })
            })
            .map_err(|e| format!("{name}: {e}"))?;
        threads.push((name.clone(), t));
    }
    let service = Service {
        listeners: vec![taken, kicks_taken],
        outbox,
        handlers,
        lines,
    };
    let t = stop_on_term(signals, service).map_err(|e| format!("SIGTERM: {e}"))?;
    threads.push((STOPPED.to_owned(), t));
    Ok(threads)
}
