//! `burrow-judge plugin CONFIG`: the plugin the flow runs, on stdin and
//! stdout. `burrow-judge producer CONFIG`: the producer it forwards to, as
//! its own user, with its keys. `burrow-judge look CONFIG ID`: one of the
//! producer's looks, in its unit, as the look's own user. `burrow-judge
//! build CONFIG ID`: one of its builds, in its unit, as burrow-proof's
//! worker, whose exit is how it came out; its command `enter`s its fence.
use burrow_judge::egress::dial;
use burrow_judge::look::Looks;
use burrow_judge::producer::{GitHub, Producer, seal_key};
use burrow_judge::worker::Worker;
use burrow_judge::{Config, conary, plugin};
use burrow_producer::serve::{Controller, Gate, Server, Work};
use burrow_producer::sign::Signer;
use burrow_producer::units::Systemd;
use burrow_settings::pipeline::Layer;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (verb, path, id) = match args.as_slice() {
        [verb, path] => (verb, path, None),
        [verb, path, id] if verb == "look" => (verb, path, Some(id)),
        [verb, path, id] if verb == "build" => return build(path, id),
        [verb, fence, dashes, program, rest @ ..] if verb == "enter" && dashes == "--" => {
            let e = burrow_process::fence::enter(Path::new(fence), program, rest);
            eprintln!("burrow-judge: enter {fence}: {program}: {e}");
            // What a shell says of a command it can't run.
            return ExitCode::from(126);
        }
        _ => {
            eprintln!(
                "usage: burrow-judge plugin|producer CONFIG, or burrow-judge look|build CONFIG ID"
            );
            return ExitCode::from(2);
        }
    };
    let run = || -> Result<(), String> {
        let cfg = Config::read(path.as_ref())?;
        match (verb.as_str(), id) {
            ("plugin", None) => {
                plugin(&cfg)?.answer(&mut std::io::stdin().lock(), &mut std::io::stdout().lock())
            }
            ("producer", None) => serve_producer(cfg),
            ("look", Some(id)) => {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(format!("{id:?} isn't a look's id"));
                }
                // Its own /tmp (PrivateTmp, which DynamicUser brings), gone
                // with the unit.
                let home = std::env::temp_dir().join("look");
                std::fs::create_dir_all(&home).map_err(|e| format!("{}: {e}", home.display()))?;
                Worker {
                    engines: cfg.engines.clone(),
                    dir: cfg.look(id),
                    home,
                    read_credential: Box::new(burrow_producer::credential::read),
                }
                .look()
            }
            (other, _) => Err(format!("{other} isn't plugin, producer or look")),
        }
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("burrow-judge: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve_producer(cfg: Config) -> Result<(), String> {
    let signer = Signer::load(&cfg.producer, &cfg.credential)?;
    let seal = seal_key(&cfg.seal)?;
    let controller = Controller::named(&cfg.controller)?;
    // The judge is in `review`: below it, no request.
    let gate = Gate {
        pipeline: cfg.pipeline.clone(),
        layer: Layer::Review,
    };
    gate.admit()?;
    let server = Server::bind(&cfg.socket, controller, gate)
        .map_err(|e| format!("{}: {e}", cfg.socket.display()))?;
    let gh = cfg.gh.clone();
    let github: GitHub = Box::new(move || {
        Box::new(burrow_github::Gh {
            program: Some(gh.clone().into_os_string()),
            ..Default::default()
        })
    });
    let units: std::collections::BTreeMap<String, Box<dyn burrow_producer::units::Units>> = cfg
        .engines
        .iter()
        .map(|(name, eng)| {
            (
                name.clone(),
                Box::new(Systemd {
                    systemctl: cfg.systemctl.clone(),
                    unit: eng.unit.clone(),
                }) as Box<dyn burrow_producer::units::Units>,
            )
        })
        .collect();
    let builds = Box::new(Systemd {
        systemctl: cfg.systemctl.clone(),
        unit: cfg.build.clone(),
    });
    let looks = Looks::new(
        cfg.clone(),
        conary(&cfg.api, &cfg.token)?,
        units,
        builds,
        Arc::new(dial),
    )?;
    let read = conary(&cfg.api, &cfg.token)?;
    let producer = Arc::new(Producer::new(
        cfg,
        read,
        github,
        Box::new(looks),
        signer,
        seal,
    )?);
    let finished = producer.reconcile()?;
    if finished > 0 {
        eprintln!("finished {finished} judgments a restart interrupted");
    }
    server
        .serve(move |request, work: &Work| producer.handle(request, work))
        .map_err(|e| e.to_string())
}

/// Build `id`, in its unit: burrow-proof's worker on the producer's bench,
/// routed through `burrow-heavy` slot admission when configured, each command
/// fenced in a cgroup of the unit's, entered through this program. Its exit is
/// how it came out, and anything but a pass or a fail is the machine failing.
fn build(path: &str, id: &str) -> ExitCode {
    use burrow_proof::work::{BROKE, HELD_ENV, held, hold_as, note, work};
    let is_held = std::env::var_os(HELD_ENV).is_some();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("burrow-judge: {id:?} isn't a build's id");
        return ExitCode::from(held(BROKE, is_held));
    }
    let cfg = match Config::read(path.as_ref()) {
        Ok(cfg) => cfg,
        Err(why) => {
            eprintln!("burrow-judge: {why}");
            return ExitCode::from(held(BROKE, is_held));
        }
    };
    let code = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let exe = std::env::current_exe().map_err(|e| format!("which program this is: {e}"))?;
        let in_slot = std::env::var_os("HEAVY_SLOT").is_some_and(|s| !s.is_empty());
        if !in_slot && let Some(heavy) = cfg.bench().heavy {
            return Ok(hold_as(
                cfg.bench(),
                id,
                heavy,
                &exe,
                "build",
                Path::new(path),
            ));
        }
        let mut fences = burrow_proof::fence::Cgroups::own(exe)?;
        Ok(work(cfg.bench(), id, &mut fences))
    }))
    .unwrap_or_else(|_| Err("its worker panicked".to_owned()));
    let code = code.unwrap_or_else(|why| {
        eprintln!("burrow-judge: {why}");
        note(cfg.bench(), id, &why);
        BROKE
    });
    ExitCode::from(held(code, is_held))
}
