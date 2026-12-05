//! `burrow-reviewer` entrypoint:
//! - `burrow-reviewer serve CONFIG`: priority-scheduled two-pass reviewer daemon
//! - `burrow-reviewer look CONFIG ID`: isolated look worker in its `DynamicUser` unit
//! - `burrow-reviewer ask SOCKET REPO PR HEAD`: `review_ask` socket client

use burrow_judge::reviewer::config::Config;
use burrow_judge::reviewer::service::{ASK_TIMEOUT, ApiFactory, AskRequest, Service, ask_client};
use burrow_judge::reviewer::worker::{EXIT_REFUSED_USAGE, LookError, Worker};
use burrow_producer::egress::dial;
use burrow_producer::units::{Systemd, Units};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = match args.as_slice() {
        [cmd, cfg_path] if cmd == "serve" => serve(Path::new(cfg_path)).map_err(LookError::Failed),
        [cmd, cfg_path, id] if cmd == "look" => look(Path::new(cfg_path), id),
        [cmd, socket, repo, pr, head] if cmd == "ask" => {
            ask(Path::new(socket), repo, pr, head).map_err(LookError::Failed)
        }
        _ => {
            eprintln!(
                "usage: burrow-reviewer serve CONFIG | look CONFIG ID | ask SOCKET REPO PR HEAD"
            );
            return ExitCode::from(2);
        }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(LookError::UsageRefused(why)) => {
            eprintln!("burrow-reviewer: {why}");
            ExitCode::from(EXIT_REFUSED_USAGE)
        }
        Err(LookError::Failed(why)) => {
            eprintln!("burrow-reviewer: {why}");
            ExitCode::FAILURE
        }
    }
}

fn serve(cfg_path: &Path) -> Result<(), String> {
    let cfg = Config::read(cfg_path)?;
    let gh = cfg.gh.clone();
    let api: ApiFactory = Arc::new(move || {
        Box::new(burrow_github::Gh {
            program: Some(gh.clone().into_os_string()),
            ..Default::default()
        })
    });
    let units: BTreeMap<String, Box<dyn Units>> = cfg
        .engines
        .iter()
        .map(|(name, eng)| {
            (
                name.clone(),
                Box::new(Systemd {
                    systemctl: cfg.systemctl.clone(),
                    unit: eng.unit.clone(),
                }) as Box<dyn Units>,
            )
        })
        .collect();
    let svc = Arc::new(Service::new(cfg, api, units, Arc::new(dial))?);
    svc.run()
}

fn look(cfg_path: &Path, id: &str) -> Result<(), LookError> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LookError::Failed(format!("{id:?} isn't a look's id")));
    }
    let cfg = Config::read(cfg_path).map_err(LookError::Failed)?;
    let home = std::env::temp_dir().join("look");
    std::fs::create_dir_all(&home)
        .map_err(|e| LookError::Failed(format!("{}: {e}", home.display())))?;
    Worker {
        engines: cfg.engines.clone(),
        dir: cfg.look(id),
        home,
        read_credential: Box::new(burrow_producer::credential::read),
    }
    .look()
}

fn ask(socket: &Path, repo: &str, pr: &str, head: &str) -> Result<(), String> {
    let pr: u64 = pr
        .parse()
        .map_err(|e| format!("invalid PR number {pr:?}: {e}"))?;
    let round: u64 = match std::env::var("CONARY_REVIEW_ROUND") {
        Ok(val) if !val.trim().is_empty() => val
            .trim()
            .parse()
            .map_err(|e| format!("invalid CONARY_REVIEW_ROUND {val:?}: {e}"))?,
        _ => 1,
    };
    let since = std::env::var("CONARY_REVIEW_SINCE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let req = AskRequest {
        repo: repo.to_owned(),
        pr,
        head: head.to_owned(),
        round,
        since,
    };
    let reply = ask_client(socket, &req, ASK_TIMEOUT)?;
    if reply.accepted {
        println!("{}", reply.message);
        Ok(())
    } else {
        Err(reply.message)
    }
}
