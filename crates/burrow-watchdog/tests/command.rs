//! The command as the machine runs it: its config, and proj, notify and
//! burrow-events' kick port for real processes and sockets.

use std::fs;
use std::io::{BufRead, BufReader, pipe};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use burrow_events::http::listen;
use serde_json::json;

fn script(path: &Path, body: &str) {
    burrow_test::executable(path, format!("#!/bin/sh\n{body}"));
}

fn watchdog(config: &Path, args: &[&str]) -> Output {
    // What it reads a held condition with comes first: systemd's and
    // GitHub's stand-ins, beside its config.
    let bin = config.parent().unwrap().join("bin");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new(burrow_test::program!("burrow-watchdog"))
        .args(args)
        .env("WATCHDOG_CONFIG", config)
        .env("PATH", path)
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
    // Whether the machine is out of usage, which would hold it; whether a
    // job is still at work under its key, which it would take back; proj's
    // status for its preflight (nothing printed, so none); then its start.
    let calls: Vec<&str> = log.lines().collect();
    let [usage, find, status, run, ..] = &calls[..] else {
        panic!("{log}")
    };
    let key = find.strip_prefix("find ").expect("a find by its key");
    assert!(key.starts_with("watchdog/"), "{log}");
    assert_eq!(
        (*usage, *status),
        ("usage", "_host-view status 10"),
        "{log}"
    );
    assert!(
        run.starts_with(&format!(
            "run --pipeline --timeout 60m --idle 20m --kick watchdog --role watchdog --owned --key {key} --join homelab "
        )),
        "{log}"
    );
    assert!(!log.contains("Preflight snapshot"), "{log}");
    assert!(log.contains("PR #2") && !log.contains("PR #7"), "{log}");
    let wake: serde_json::Value =
        serde_json::from_slice(&fs::read(state.join("wake.json")).unwrap()).unwrap();
    assert!(wake[""].as_f64().is_some(), "{wake}");

    // systemd has one unit, building; GitHub has no PR 9.
    let bin = d.join("bin");
    fs::create_dir(&bin).unwrap();
    script(
        &bin.join("systemctl"),
        "case \"$*\" in\n*' -- box-build.service') printf 'LoadState=loaded\\nActiveState=activating\\n' ;;\n*) printf 'LoadState=not-found\\nActiveState=inactive\\n' ;;\nesac\n",
    );
    script(
        &bin.join("gh"),
        "printf 'HTTP/2.0 404 Not Found\\n\\n{\"message\":\"Not Found\"}'\nexit 1\n",
    );
    holds(&config);
}

// wait holds a stall on a condition it reads as named, and takes only what
// it should.
fn holds(config: &Path) {
    let unit = "box-build.service";
    let held = watchdog(
        config,
        &[
            "wait",
            "autoland",
            "sam/q#2",
            "30",
            "unit",
            unit,
            "activating",
            "a long build",
        ],
    );
    assert!(held.status.success(), "{}", text(&held.stderr));
    assert!(
        text(&held.stdout).starts_with(&format!("waiting on {unit} is activating until ")),
        "{}",
        text(&held.stdout)
    );
    let status = text(&watchdog(config, &["status"]).stdout);
    assert!(
        status.contains(&format!("(waiting on {unit} is activating until "))
            && status.contains(": a long build): PR #2"),
        "{status}"
    );
    assert!(status.contains("(kicked): PR #7"), "{status}");

    // What isn't there holds nothing: a unit systemd has no file for, and
    // a PR GitHub has none of. An issue is never read as a PR.
    for (condition, said) in [
        (
            &["unit", "box-none.service", "inactive"][..],
            "box-none.service is inactive doesn't hold now (it reads \"missing\")",
        ),
        (
            &["pr", "https://github.com/sam/r/pull/9", "open"],
            "is open doesn't hold now (it reads \"missing\")",
        ),
        (
            &["pr", "https://github.com/sam/r/issues/9", "open"],
            "an issue, not a PR",
        ),
    ] {
        let mut args = vec!["wait", "autoland", "sam/q#2", "30"];
        args.extend(condition);
        args.push("why");
        let out = watchdog(config, &args);
        assert!(
            !out.status.success() && text(&out.stderr).contains(said),
            "{condition:?}: {}",
            text(&out.stderr)
        );
    }

    let none = watchdog(
        config,
        &[
            "wait",
            "autoland",
            "sam/x#1",
            "30",
            "unit",
            unit,
            "activating",
            "why",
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

fn broken_pipe_config(d: &Path) -> PathBuf {
    let state = d.join("state");
    fs::create_dir(&state).unwrap();
    script(
        &d.join("proj"),
        "case $1 in run) echo job-1 ;; state) echo running ;; esac\n",
    );
    let level = burrow_settings::pipeline::Level::Jobs;
    burrow_settings::pipeline::seed(&d.join("pipeline.json"), level).unwrap();

    let source = |name: &str| {
        json!({
            "file": d.join(format!("{name}.json")),
            "about": name,
            "look": format!("journalctl -u {name}."),
            "kick": null,
            "stale": null
        })
    };
    let config = d.join("config.json");
    fs::write(
        &config,
        json!({
            "settings": {
                "overlay": d.join("overlay.json"),
                "allowed": ["sam/r"],
                "pipelineRepos": [],
                "pipeline": d.join("pipeline.json")
            },
            "stateDir": state,
            "proj": d.join("proj"),
            "project": "homelab",
            "jobTimeout": 60,
            "jobIdle": 20,
            "sources": {
                "autoland": source("autoland"),
                "conary-flow": source("conary-flow"),
                "degradations": source("degradations"),
                "proj": source("proj"),
                "units": source("units"),
            },
            "kick": "http://127.0.0.1:0/kick",
            "escalateAfter": 7200,
            "releasedGrace": 300,
            "stewardKick": null,
            "labels": null,
            "notify": "",
            "owner": "Sam",
            "host": "box",
        })
        .to_string(),
    )
    .unwrap();
    config
}

fn run_with_closed_stdout(bin: &str, config: &Path, args: &[&str]) -> Output {
    let (reader, writer) = pipe().unwrap();
    drop(reader);
    Command::new(bin)
        .args(args)
        .env("WATCHDOG_CONFIG", config)
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

#[test]
fn status_and_pass_exit_cleanly_on_closed_stdout_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let config = broken_pipe_config(d);
    let bin = burrow_test::program!("burrow-watchdog");

    // Sub-case A: pre-closed stdout pipe on `status`.
    let out = run_with_closed_stdout(bin, &config, &["status"]);
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "pre-closed status failed ({}): {}",
        out.status,
        text(&out.stderr)
    );

    // Sub-case B: mid-stream close (> pipe buffer) on `status`, modeling `status | grep -q` / `| head -n 1`.
    let now = burrow_watchdog::now();
    let mut items = serde_json::Map::new();
    for i in 0..2500 {
        items.insert(
            format!("sam/r#{i}"),
            json!({
                "what": format!("PR #{i}"),
                "link": null,
                "phase": "waiting for CI to complete on this pull request",
                "since": now - 3600.0,
                "due": now - 60.0,
                "kick": null
            }),
        );
    }
    fs::write(
        d.join("conary-flow.json"),
        json!({"at": now, "items": items}).to_string(),
    )
    .unwrap();
    let mut child = Command::new(bin)
        .arg("status")
        .env("WATCHDOG_CONFIG", &config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::with_capacity(64, stdout);
    let mut line = String::new();
    let mut saw_conary = false;
    for _ in 0..5 {
        line.clear();
        if reader.read_line(&mut line).unwrap() == 0 {
            break;
        }
        if line.contains("conary-flow: written") {
            saw_conary = true;
            break;
        }
    }
    assert!(saw_conary, "expected conary-flow header in status output");
    drop(reader);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "mid-stream close status failed ({}): {}",
        out.status,
        text(&out.stderr)
    );

    // Sub-case C: pre-closed stdout pipe on a pass with no args still completes and saves state.
    fs::write(
        d.join("conary-flow.json"),
        json!({
            "at": now,
            "items": {
                "sam/r#1": {
                    "what": "PR #1",
                    "link": null,
                    "phase": "waiting for CI",
                    "since": now - 10800.0,
                    "due": now - 60.0,
                    "kick": null
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let out = run_with_closed_stdout(bin, &config, &[]);
    assert!(
        out.status.success() && out.stderr.is_empty(),
        "pre-closed pass failed ({}): {}",
        out.status,
        text(&out.stderr)
    );
    assert!(
        d.join("state").join("state.json").exists(),
        "pass with closed stdout did not save state.json"
    );
}

#[test]
fn command_reads_status_through_host_view_and_scrubs_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let (state, watch) = (d.join("state"), d.join("steward.json"));
    fs::create_dir(&state).unwrap();
    let secret = "ghp_5555555555abcdefghij555555";
    script(
        &d.join("proj"),
        &format!(
            "echo \"$*\" >>'{log}'\ncase \"$1 $2 $3\" in\n  '_host-view status 10') printf 'Authorization: Bearer {secret}\\nsam-1 running\\n' ;;\n  run*) echo job-1 ;;\nesac\n",
            log = d.join("proj.log").display()
        ),
    );
    let level = burrow_settings::pipeline::Level::Jobs;
    burrow_settings::pipeline::seed(&d.join("pipeline.json"), level).unwrap();
    let config = d.join("config.json");
    fs::write(
        &config,
        json!({
            "settings": {"overlay": d.join("overlay.json"), "allowed": ["sam/r"], "pipelineRepos": [],
                         "pipeline": d.join("pipeline.json")},
            "stateDir": state, "proj": d.join("proj"), "project": "homelab", "jobTimeout": 60, "jobIdle": 20,
            "sources": {"autoland": {"file": watch, "about": "the PR steward", "look": "look",
                                     "kick": null, "stale": null}},
            "kick": "http://127.0.0.1:0/kick", "escalateAfter": 7200, "releasedGrace": 300,
            "stewardKick": null, "labels": null, "notify": "", "owner": "Sam", "host": "box",
        })
        .to_string(),
    )
    .unwrap();
    let now = burrow_watchdog::now();
    fs::write(
        &watch,
        json!({"at": now, "items": {"sam/r#7": {"what": "PR #7", "link": null, "phase": "waiting", "since": now - 3.0 * 3600.0, "due": now - 60.0, "kick": null}}})
            .to_string(),
    )
    .unwrap();

    let out = watchdog(&config, &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let log = fs::read_to_string(d.join("proj.log")).unwrap();
    assert!(log.contains("_host-view status 10\n"), "{log}");
    assert!(
        !log.contains(secret),
        "secret reached proj run argv:\n{log}"
    );
    assert!(log.contains("[redacted]"), "{log}");
}
