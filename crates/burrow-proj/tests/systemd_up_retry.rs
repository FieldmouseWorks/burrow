//! `systemd::up` retries transient user-bus disconnects during a system switch
//! while staying fail-closed on non-bus errors and persistent disconnects.
use burrow_proj::config::Config;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

fn config_with_systemctl(systemctl: &Path) -> Config {
    serde_json::from_value(json!({
        "projects": "/unused",
        "jobs": "/unused",
        "scratch": "/unused",
        "slice": "unused",
        "maxJobs": 1,
        "pipelineSlots": 1,
        "maxJobsPerProject": 1,
        "minFreeMemory": 0,
        "jobMemoryMax": "1G",
        "timeout": "1m",
        "maxWait": 1,
        "stallAfterMinutes": 1,
        "awaitHours": 1,
        "kick": "",
        "wake": "/unused",
        "waits": null,
        "inboxMark": "",
        "pipelineRepos": [],
        "leadRepos": [],
        "flake": "/unused",
        "deployed": "/unused",
        "apps": {},
        "machinery": null,
        "notify": null,
        "meters": null,
        "inbox": null,
        "tools": {
            "gh": "false",
            "git": "git",
            "bash": "unused",
            "flock": "unused",
            "systemctl": systemctl,
            "systemdRun": "unused",
            "timeout": "unused"
        }
    }))
    .unwrap()
}

#[test]
fn up_retries_transient_user_bus_disconnect() {
    let tmp = tempfile::tempdir().unwrap();
    let counter = tmp.path().join("attempts");
    let systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\ncount='{}'\nn=0\n[ -f \"$count\" ] && read n < \"$count\"\nn=$((n + 1))\nprintf '%s\\n' \"$n\" > \"$count\"\nif [ \"$n\" -lt 3 ]; then\n  printf 'Failed to connect to user scope bus: Connection refused\\n' >&2\n  exit 1\nfi\nprintf 'proj-demo-1.service loaded active running demo\\n'\n",
            counter.display()
        ),
    );
    let cfg = config_with_systemctl(&systemctl);
    let got = burrow_proj::systemd::up(&cfg, "proj-*.service");
    assert_eq!(got, Some(HashSet::from(["proj-demo-1.service".to_owned()])));
    assert_eq!(fs::read_to_string(&counter).unwrap().trim(), "3");
}

#[test]
fn up_fails_closed_without_retry_on_non_bus_error() {
    let tmp = tempfile::tempdir().unwrap();
    let counter = tmp.path().join("attempts");
    let systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\ncount='{}'\nn=0\n[ -f \"$count\" ] && read n < \"$count\"\nn=$((n + 1))\nprintf '%s\\n' \"$n\" > \"$count\"\nprintf 'Unknown operation\\n' >&2\nexit 1\n",
            counter.display()
        ),
    );
    let cfg = config_with_systemctl(&systemctl);
    assert_eq!(burrow_proj::systemd::up(&cfg, "proj-*.service"), None);
    assert_eq!(fs::read_to_string(&counter).unwrap().trim(), "1");
}

#[test]
fn up_fails_closed_after_exhausting_bus_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let counter = tmp.path().join("attempts");
    let systemctl = tmp.path().join("systemctl");
    burrow_test::executable(
        &systemctl,
        format!(
            "#!/bin/sh\ncount='{}'\nn=0\n[ -f \"$count\" ] && read n < \"$count\"\nn=$((n + 1))\nprintf '%s\\n' \"$n\" > \"$count\"\nprintf 'Failed to connect to user scope bus: Connection refused\\n' >&2\nexit 1\n",
            counter.display()
        ),
    );
    let cfg = config_with_systemctl(&systemctl);
    assert_eq!(burrow_proj::systemd::up(&cfg, "proj-*.service"), None);
    assert_eq!(fs::read_to_string(&counter).unwrap().trim(), "20");
}
