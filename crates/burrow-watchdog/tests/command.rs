//! The command as the machine runs it: its config, and proj, notify and
//! burrow-events' kick port for real processes and sockets.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use burrow_events::http::listen;
use serde_json::json;

fn script(path: &Path, body: &str) {
    burrow_test::executable(path, format!("#!/bin/sh\n{body}"));
}

fn watchdog(config: &Path, args: &[&str]) -> Output {
    Command::new(burrow_test::program!("burrow-watchdog"))
        .args(args)
        .env("WATCHDOG_CONFIG", config)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

// A pass kicks one stall's pass and hands the other to a job; status shows
// it all and changes nothing; wait holds one on a condition.
#[test]
fn command() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let (state, watch) = (d.join("state"), d.join("steward.json"));
    fs::create_dir(&state).unwrap();
    script(
        &d.join("proj"),
        &format!(
            "echo \"$*\" >>'{log}'\ncase $1 in run) echo job-1 ;; state) echo running ;; esac\n",
            log = d.join("proj.log").display()
        ),
    );
    script(&d.join("notify"), "[ \"$1\" != pending ] || exit 1\n");
    let kicks = Arc::new(Mutex::new(Vec::new()));
    let seen = kicks.clone();
    let (port, _) = listen(
        0,
        Arc::new(move |req| {
            seen.lock().unwrap().push(req.target.clone());
            202
        }),
    )
    .unwrap();
    let config = d.join("config.json");
    let level = burrow_settings::pipeline::Level::Jobs;
    burrow_settings::pipeline::seed(&d.join("pipeline.json"), level).unwrap();
    fs::write(
        &config,
        json!({
            "settings": {"overlay":d.join("overlay.json"),"allowed":["sam/r","sam/q"],"pipelineRepos":[],
                         "pipeline": d.join("pipeline.json")},
            "stateDir": state, "proj": d.join("proj"), "project": "homelab", "jobTimeout": 60, "jobIdle": 20,
            "sources": {"autoland": {"file": watch, "about": "the PR steward", "look": "journalctl -u autoland.",
                                     "kick": "autoland", "stale": null}},
            "kick": format!("http://127.0.0.1:{port}/kick"), "escalateAfter": 7200, "releasedGrace": 300,
            "stewardKick": "autoland", "labels": null, "notify": d.join("notify"), "owner": "Sam", "host": "box",
        })
        .to_string(),
    )
    .unwrap();
    let now = burrow_watchdog::now();
    let item = |what: &str, kick| {
        json!({"what": what, "link": null, "phase": "waiting for CI", "since": now - 3.0 * 3600.0,
               "due": now - 60.0, "kick": kick})
    };
    fs::write(
        &watch,
        json!({"at": now, "items": {"sam/r#7": item("PR #7", Some("autoland/sam/r")), "sam/q#2": item("PR #2", None)}})
            .to_string(),
    )
    .unwrap();

    let status = watchdog(&config, &["status"]);
    assert!(status.status.success(), "{}", text(&status.stderr));
    assert!(
        text(&status.stdout).contains("OVERDUE sam/r#7: waiting for CI"),
        "{}",
        text(&status.stdout)
    );
    assert!(!state.join("state.json").exists() && kicks.lock().unwrap().is_empty());

    let pass = watchdog(&config, &[]);
    assert!(pass.status.success(), "{}", text(&pass.stderr));
    assert_eq!(*kicks.lock().unwrap(), ["/kick/autoland/sam/r"]);
    let log = fs::read_to_string(d.join("proj.log")).unwrap();
    assert!(
        // Whether the machine is out of Claude usage, which would hold it.
        log.starts_with(
            "usage\nrun --pipeline --timeout 60m --idle 20m --kick watchdog --role watchdog --owned homelab "
        ),
        "{log}"
    );
    assert!(log.contains("PR #2") && !log.contains("PR #7"), "{log}");
    let wake: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("wake.json")).unwrap()).unwrap();
    assert!(wake[""].as_f64().is_some(), "{wake}");

    holds(&config);
}

// wait holds a stall on a condition, and takes only what it should.
fn holds(config: &Path) {
    // A unit that isn't there reads inactive, or can't be read here at all:
    // either way it holds.
    let unit = "burrow-watchdog-test-none.service";
    let held = watchdog(
        config,
        &[
            "wait",
            "autoland",
            "sam/q#2",
            "30",
            "unit",
            unit,
            "inactive",
            "a long build",
        ],
    );
    assert!(held.status.success(), "{}", text(&held.stderr));
    assert!(
        text(&held.stdout).starts_with(&format!("waiting on {unit} is inactive until ")),
        "{}",
        text(&held.stdout)
    );
    let status = text(&watchdog(config, &["status"]).stdout);
    assert!(
        status.contains(&format!("(waiting on {unit} is inactive until "))
            && status.contains(": a long build): PR #2"),
        "{status}"
    );
    assert!(status.contains("(kicked): PR #7"), "{status}");

    let none = watchdog(
        config,
        &[
            "wait", "autoland", "sam/x#1", "30", "unit", unit, "inactive", "why",
        ],
    );
    assert!(!none.status.success() && text(&none.stderr).contains("nothing to hold"));
    let mood = watchdog(
        config,
        &["wait", "autoland", "sam/q#2", "30", "mood", "fine", "why"],
    );
    assert!(!mood.status.success() && text(&mood.stderr).contains("a condition is"));
    for bad in [
        &[
            "wait", "autoland", "x", "soon", "unit", unit, "inactive", "why",
        ][..],
        &[
            "wait", "autoland", "sam/q#2", "30", "unit", unit, "inactive",
        ],
        &["snooze", "autoland", "sam/q#2", "30", "a long build"],
        &["status", "now"],
        &["pass"],
    ] {
        let out = watchdog(config, bad);
        assert!(
            !out.status.success() && text(&out.stderr).contains("usage"),
            "{bad:?}"
        );
    }
}

// A config it can't read is a failure that names it.
#[test]
fn bad_config() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.json");
    fs::write(&config, r#"{"stateDir": "/x"}"#).unwrap();
    let out = watchdog(&config, &[]);
    assert!(
        !out.status.success() && text(&out.stderr).contains("config.json"),
        "{}",
        text(&out.stderr)
    );
}
