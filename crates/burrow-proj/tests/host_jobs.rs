//! A job sees no host configuration or history in its own view. Its normal
//! CLI must still inspect and resume a different timed-out job on the host.
// It builds a job's folder by hand, its markers included, through the
// by-name door (Job::path, Job::turn).
#![allow(deprecated)]

use burrow_proj::{config::Config, job::Job, probe::Bridge};
use serde_json::json;
use std::{fs, os::unix::fs::symlink, path::Path, process::Output};

#[path = "../src/job_env_tests.rs"]
mod job_env;

fn config(root: &Path) -> Config {
    let p = |name: &str| root.join(name);
    let path = p("host.json");
    let value = json!({
        "projects":p("projects"), "jobs":p("host-jobs"), "scratch":p("scratch"),
        "slice":"test.slice", "maxJobs":4, "pipelineSlots":1,
        "maxJobsPerProject":2, "minFreeMemory":0, "jobMemoryMax":"infinity",
        "timeout":"4h", "maxWait":1800, "stallAfterMinutes":120, "awaitHours":24,
        "kick":"", "wake":p("wake.json"), "waits":null, "inboxMark":"test",
        "pipelineRepos":[], "leadRepos":[], "flake":p("projects/machine"),
        "deployed":burrow_test::program!("burrow-proj"), "apps":{}, "notify":null,
        "meters":null,
        "inbox":null,
        "tools":{"bash":"sh", "flock":"flock",
                 "gh":"false", "git":"git", "systemctl":p("systemctl"),
                 "systemdRun":p("systemd-run"), "timeout":"timeout"}
    });
    fs::write(&path, value.to_string()).unwrap();
    let mut sandbox = value.clone();
    sandbox["jobs"] = json!(p("sandbox-jobs"));
    sandbox["projects"] = json!(p("sandbox-projects"));
    fs::create_dir_all(p("sandbox-jobs/recovery")).unwrap();
    fs::create_dir_all(p("sandbox-projects")).unwrap();
    fs::write(p("sandbox.json"), sandbox.to_string()).unwrap();
    let mut cfg: Config = serde_json::from_value(value).unwrap();
    cfg.path = path;
    cfg.me = burrow_test::program!("burrow-proj").into();
    fs::create_dir_all(&cfg.jobs).unwrap();
    fs::create_dir_all(&cfg.projects).unwrap();
    burrow_test::executable(
        &cfg.tools.systemctl,
        "#!/bin/sh\ncase \"$*\" in *is-active*) exit 3;; *LoadState*) echo not-found;; *ActiveState*) echo inactive;; esac\n",
    );
    burrow_test::executable(&cfg.tools.systemd_run, "#!/bin/sh\nexit 0\n");
    cfg
}

fn cli(cfg: &Config, socket: Option<&Path>, args: &[&str]) -> Output {
    let mut command = burrow_test::command(&cfg.me);
    command
        .args(args)
        .env("PROJ_JOB", "recovery")
        .env("PROJ_CONFIG", cfg.path.with_file_name("sandbox.json"))
        .env("PROJ_SELF", &cfg.me);
    if let Some(socket) = socket {
        command.env("PROJ_HOST_JOBS_SOCKET", socket);
    }
    command.output().unwrap()
}
fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn isolated_recovery_reads_resumes_and_stops_a_host_job() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let target = Job::new(&cfg, "stalled");
    fs::create_dir(&target.dir).unwrap();
    burrow_proj::policy::bind(
        &target,
        burrow_proj::policy::Identity::Local,
        burrow_proj::policy::Kind::Manual,
    )
    .unwrap();
    target.set_turns(1).unwrap();
    fs::write(target.path("session"), "original-conversation").unwrap();
    fs::write(target.path("project"), cfg.projects.to_str().unwrap()).unwrap();
    fs::write(target.turn("1", "outcome"), "timed out after 60m").unwrap();
    fs::write(target.turn("1", "late"), "").unwrap();
    let token = format!("ghp_{}", "x".repeat(36));
    fs::write(
        target.turn("1", "jsonl"),
        json!({"type":"result", "subtype":"success",
        "result":format!("host history {token}"), "is_error":false})
        .to_string(),
    )
    .unwrap();
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    fs::create_dir_all(cfg.jobs.join(".keys")).unwrap();
    symlink("stalled", cfg.jobs.join(".keys/recovery-case")).unwrap();
    fs::create_dir(cfg.projects.join("only-host")).unwrap();
    let run = |args: &[&str]| cli(&cfg, Some(&socket), args);
    let mut unmounted = cfg.clone();
    unmounted.path = tmp.path().join("unmounted/config");
    assert!(
        success(cli(&unmounted, Some(&socket), &["log", "stalled", "--raw"]))
            .contains("host history")
    );

    assert!(success(run(&["status", "100"])).contains("stalled"));
    assert!(success(run(&[])).contains("stalled"));
    assert_eq!(success(run(&["find", "recovery-case"])), "stalled\n");
    assert!(success(run(&["list"])).contains("only-host"));
    assert_eq!(success(run(&["state", "stalled"])), "timed out after 60m\n");
    assert!(success(run(&["lifecycle", "stalled"])).contains("timed out after 60m"));
    for args in [
        vec!["log", "stalled"],
        vec!["log", "stalled", "--turn", "1", "--raw"],
    ] {
        let history = success(run(&args));
        assert!(history.contains("host history"), "{history}");
        assert!(history.contains("[redacted]"));
        assert!(!history.contains(&token));
    }
    let message = "continue this conversation\nkeep spaces, $(), and 'quotes' literal";
    success(run(&["reply", "--first", "stalled", message]));
    assert_eq!(target.turns().as_deref(), Some("2"));
    assert_eq!(
        fs::read_to_string(target.path("session")).unwrap(),
        "original-conversation"
    );
    assert!(
        fs::read_to_string(target.path("prompt.2"))
            .unwrap()
            .contains(message)
    );
    assert_eq!(
        fs::read_to_string(target.turn("2", "priority")).unwrap(),
        "first"
    );
    // The bridge preserves CLI failure codes, not just the error text.
    assert_eq!(
        run(&["reply", "--cut-off", "2", "stalled", "again"])
            .status
            .code(),
        Some(3)
    );
    // Recovery text must not count as the owner's answer to an open question.
    let question = cfg.jobs.join(".question-control/stalled/question");
    fs::write(
        &question,
        json!({"recommendation":{"default":"leave it waiting", "one_way":true},
        "due":burrow_proj::now() + 3600})
        .to_string(),
    )
    .unwrap();
    success(run(&["reply", "stalled", "continue independent work"]));
    assert_eq!(target.turns().as_deref(), Some("3"));
    assert!(
        question.exists(),
        "a machinery continuation answered the owner question"
    );
    success(run(&["stop", "stalled"]));
    assert!(target.turn("3", "stopped").exists());
}

#[test]
fn missing_host_access_is_explicit_and_never_reports_missing_history() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    for args in [
        vec!["log", "stalled"],
        vec!["reply", "stalled", "resume"],
        vec!["status"],
    ] {
        let output = cli(&cfg, None, &args);
        assert!(!output.status.success());
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("can't reach host jobs"), "{text}");
        assert!(!text.contains("has no turns"));
        assert!(!text.contains("has no session"));
    }
    let output = cli(
        &cfg,
        Some(&tmp.path().join("missing.sock")),
        &["state", "stalled"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("can't reach host jobs"));
}

#[test]
fn host_rejects_traversal_new_execution_options_and_probe_mutations() {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let root = burrow_proj::scratch::dir(&cfg, caller.id);
    // These raw requests bypass client validation and exercise the server.
    let exchange = |name: &str, words: &[&str]| {
        // Temp paths here fit sockaddr_un; production also supports long scratch paths.
        let mut stream = UnixStream::connect(root.join(name)).unwrap();
        stream
            .write_all(serde_json::to_string(words).unwrap().as_bytes())
            .unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        text
    };
    for args in [
        vec!["log", "../outside"],
        vec!["log", "stalled", "--turn", "../../outside"],
        vec!["reply", "--app", "owner", "stalled", "go"],
        vec!["run", "web", "go"],
        vec!["_exec", "stalled", "first"],
        vec!["stop", "/outside"],
        vec!["stop", "a/../outside"],
        vec!["stop", ".question-control"],
        vec!["stop", "--first"],
        vec!["stop", "bad\0name"],
    ] {
        let response = exchange("host-jobs-1.sock", &args);
        assert!(response.contains("unsupported command"), "{response}");
    }
    assert!(exchange("probe-1.sock", &["stop", "stalled"]).contains("Err"));
}

#[test]
fn redacted_snapshot_and_transcript_keep_json_framing_and_public_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let target = Job::new(&cfg, "structured");
    fs::create_dir(&target.dir).unwrap();
    target.set_turns(1).unwrap();
    fs::write(target.turn("1", "outcome"), "done").unwrap();
    fs::write(
        target.turn("1", "result"),
        r#"public prefix "quotes" Authorization: header-fixture"#,
    )
    .unwrap();
    let token = format!("ghp_{}", "x".repeat(36));
    let records = [
        json!({"type":"system", "Authorization":"field-header-fixture",
            "client_secret":"quoted \"credential\"\nsecond credential line",
            "nested":[{"api_key":r#"escaped \"credential"#, "public":17}],
            "credentials":{"value":"nested credential"}, "public":"keep this field"}),
        json!({"type":"result", "subtype":"success", "is_error":false, "num_turns":1,
            "result":format!("Authorization: header-fixture\npublic suffix \"quotes\"\npassword=\"first \\\"second\\\"; tail\"\n{token}"),
            "public":true}),
    ];
    fs::write(
        target.turn("1", "jsonl"),
        records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    let run = |args: &[&str]| success(cli(&cfg, Some(&socket), args));

    let snapshot = run(&["state", "--json", "10"]);
    let value: serde_json::Value = serde_json::from_str(&snapshot).expect("snapshot remains JSON");
    let row = value["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "structured")
        .unwrap();
    assert!(
        row["answer"]
            .as_str()
            .unwrap()
            .starts_with("public prefix \"quotes\"")
    );
    assert!(!snapshot.contains("header-fixture"));
    assert!(!snapshot.contains(&token));

    let raw = run(&["log", "structured", "--raw"]);
    let decoded: Vec<serde_json::Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).expect("each transcript record remains JSON"))
        .collect();
    assert_eq!(decoded.len(), records.len());
    assert_eq!(decoded[0]["public"], "keep this field");
    assert_eq!(decoded[0]["nested"][0]["public"], 17);
    assert_eq!(decoded[1]["public"], true);
    assert!(
        decoded[1]["result"]
            .as_str()
            .unwrap()
            .contains("public suffix \"quotes\"")
    );
    for field in ["Authorization", "client_secret", "credentials"] {
        assert_eq!(decoded[0][field], "[redacted]");
    }
    assert_eq!(decoded[0]["nested"][0]["api_key"], "[redacted]");
    for secret in [
        "header-fixture",
        "credential line",
        "nested credential",
        "second",
        "; tail",
        &token,
    ] {
        assert!(!raw.contains(secret), "{secret:?} survived redaction");
    }
    serde_json::from_str::<serde_json::Value>(&run(&["state", "--schema"])).unwrap();
}

/// Run inside a job, its `PROJ_JOB` made each start below automated work
/// this fixture's policy parked, never the timed-out job it reads back.
#[test]
fn launcher_starts_pass_inside_a_job() {
    job_env::under_a_job(&["every_launcher_name_is_usable_through_host_job_operations"]);
}

#[test]
fn every_launcher_name_is_usable_through_host_job_operations() {
    if job_env::apart() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    let run = |args: &[&str]| success(cli(&cfg, Some(&socket), args));
    let names = [
        "my app".into(),
        "web%test".into(),
        "_worker".into(),
        "日本語🐭".into(),
        " leading".into(),
        "with\ttab".into(),
        "with\nnewline".into(),
        "back\\slash".into(),
        "\"quoted\"".into(),
        ".github".into(),
        "-worker".into(),
        "x".repeat(205),
    ];
    for (index, name) in names.iter().enumerate() {
        fs::create_dir(cfg.projects.join(name)).unwrap();
        let key = format!("launcher-{index}");
        let id = burrow_proj::cmd::start_job(
            &cfg,
            &burrow_proj::cmd::New {
                local_work: true,
                key: Some(key.clone()),
                ..Default::default()
            },
            name,
            "seed original task",
        )
        .unwrap();
        let job = Job::new(&cfg, &id);
        fs::write(job.path("session"), "saved-conversation").unwrap();
        fs::write(job.turn("1", "outcome"), "timed out after 60m").unwrap();
        fs::write(
            job.turn("1", "jsonl"),
            json!({"type":"result", "result":"original answer", "num_turns":1}).to_string(),
        )
        .unwrap();
        let found = run(&["find", &key]);
        assert_eq!(found, format!("{id}\n"));
        let snapshot: serde_json::Value =
            serde_json::from_str(&run(&["state", "--json", "100"])).unwrap();
        assert!(
            snapshot["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == id)
        );
        assert_eq!(run(&["state", &id]), "timed out after 60m\n");
        assert!(run(&["lifecycle", &id]).contains("timed out after 60m"));
        assert!(run(&["log", &id]).contains("original answer"));
        assert!(run(&["log", &id, "--raw"]).contains("original answer"));
        assert_eq!(run(&["withdraw", &id]), "over\n");
        run(&["reply", &id, "continue this task"]);
        assert_eq!(job.turns().as_deref(), Some("2"));
        run(&["stop", &id]);
        assert!(job.turn("2", "stopped").exists());
    }
}

#[test]
fn summaries_redact_before_truncation_without_hiding_jobs_or_literal_entries() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    for (id, result) in [
        (
            "z-secret",
            format!(
                "password=\"{}\" public suffix",
                "PRIVATEFRAGMENT".repeat(20)
            ),
        ),
        ("a-public", "public answer".into()),
    ] {
        let job = Job::new(&cfg, id);
        fs::create_dir(&job.dir).unwrap();
        job.set_turns(1).unwrap();
        fs::write(job.turn("1", "outcome"), "done").unwrap();
        fs::write(job.turn("1", "result"), result).unwrap();
    }
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    let run = |args: &[&str]| success(cli(&cfg, Some(&socket), args));
    let text = run(&["state", "--json", "100"]);
    let snapshot: serde_json::Value = serde_json::from_str(&text).unwrap();
    for id in ["z-secret", "a-public"] {
        let row = snapshot["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .expect("public job identity retained");
        assert_eq!(row["state"], "done");
    }
    assert!(!text.contains("PRIVATEFRAGMENT"));
    assert!(
        text.contains("public suffix"),
        "redact the full answer before shortening it"
    );
    let status = run(&["status", "100"]);
    assert!(status.contains("z-secret") && status.contains("a-public"));
    assert!(!status.contains("PRIVATEFRAGMENT"));
    for name in ["password=\"first", "next public", "cat \"$file\""] {
        fs::create_dir(cfg.projects.join(name)).unwrap();
    }
    let list = run(&["list"]);
    assert!(
        list.contains("next public") && list.contains("cat \"$file\""),
        "{list}"
    );
    assert!(!list.contains("first"));
}

#[test]
fn interleaved_payloads_and_quoted_keys_are_scoped_on_both_output_streams() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    let client_cfg = cfg.clone();
    let begin = format!("-----BEGIN RSA {} ", "PRIVATE");
    let end = format!("-----END RSA {} KEY-----", "PRIVATE");
    let records = [
        json!({"call_id":"a", "output":"password=\"FIRSTSECRET"}),
        json!({"call_id":"b", "output":"other public output \"quoted\""}),
        json!({"call_id":"a", "command":"cat \"$file\""}),
        json!({"call_id":"a", "output":"SECONDSECRET\" public suffix"}),
        json!({"call_id":"key", "output":format!("password=\"{begin}")}),
        json!({"call_id":"key", "command":"printf \"public metadata\""}),
        json!({"call_id":"key", "output":format!("KEY-----\nKEYPAYLOAD\n{end}\" public key suffix")}),
        json!({"call_id":"key", "output":"following public record"}),
    ];
    let stream = records.iter().map(|v| format!("{v}\n")).collect::<String>();
    cfg.me = tmp.path().join("emitter");
    burrow_test::executable(
        &cfg.me,
        format!(
            "#!/bin/sh\ncat <<'RECORDS'\n{stream}RECORDS\ncat >&2 <<'RECORDS'\n{stream}RECORDS\n"
        ),
    );
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    let output = cli(&client_cfg, Some(&socket), &["log", "target", "--raw"]);
    assert!(output.status.success());
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for secret in ["FIRSTSECRET", "SECONDSECRET", "KEYPAYLOAD"] {
            assert!(!text.contains(secret), "{text}");
        }
        let values: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(values.len(), records.len());
        assert_eq!(values[1]["output"], records[1]["output"]);
        assert_eq!(values[2]["command"], records[2]["command"]);
        assert_eq!(values[5]["command"], records[5]["command"]);
        assert!(
            values[3]["output"]
                .as_str()
                .unwrap()
                .contains("public suffix")
        );
        assert!(
            values[6]["output"]
                .as_str()
                .unwrap()
                .contains("public key suffix")
        );
        assert_eq!(values[7]["output"], records[7]["output"]);
    }
}

#[test]
fn default_log_tail_redacts_the_complete_payload_before_dropping_earlier_records() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let job = Job::new(&cfg, "tail");
    fs::create_dir(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.turn("1", "outcome"), "timed out after 60m").unwrap();
    let records = [
        json!({"call_id":"a", "output":format!("-----BEGIN RSA {} KEY-----", "PRIVATE")}),
        json!({"call_id":"a", "command":"cat \"public metadata\""}),
        json!({"call_id":"a", "output":"SECRETTAILPAYLOAD"}),
        json!({"call_id":"b", "output":"unrelated public record"}),
        json!({"call_id":"a", "output":"SECRETTAILPAYLOAD continued"}),
    ];
    fs::write(
        job.turn("1", "jsonl"),
        records.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    let output = cli(&cfg, Some(&socket), &["log", "tail"]);
    assert!(
        !output.status.success(),
        "a timed-out turn still reports failure"
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(!text.contains("SECRETTAILPAYLOAD"), "{text}");
    assert!(text.contains("unrelated public record"), "{text}");
}

#[test]
fn failed_structured_commands_keep_native_status_and_sanitized_diagnostics() {
    for stdout in [
        "",
        "{\"output\":\"password=\\\"OUTSECRET",
        "broken password=\"OUTSECRET\" public output",
        "{\"password\":{\"nested\":\"OUTSECRET\"},\"public\":42}",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config(tmp.path());
        let client_cfg = cfg.clone();
        cfg.me = tmp.path().join("emitter");
        burrow_test::executable(
            &cfg.me,
            format!(
                "#!/bin/sh\n[ -z '{stdout}' ] || cat <<'OUTPUT'\n{stdout}\nOUTPUT\ncat >&2 <<'ERROR'\nnative failure password=\"ERRSECRET\" public diagnostic\nERROR\nexit 23\n"
            ),
        );
        let caller = Job::new(&cfg, "recovery");
        let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
        let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
        let output = cli(&client_cfg, Some(&socket), &["state", "--json"]);
        assert_eq!(output.status.code(), Some(23), "{:?}", output);
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!out.contains("OUTSECRET"), "{out}");
        assert!(!err.contains("ERRSECRET"), "{err}");
        assert!(
            err.contains("native failure") && err.contains("public diagnostic"),
            "{err}"
        );
        if stdout.contains("public output") {
            assert!(out.contains("public output"), "{out}");
        }
        if stdout.contains("nested") {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&out).unwrap()["public"],
                42
            );
        }
    }
}

#[test]
fn successful_structured_commands_still_reject_invalid_documents() {
    for stdout in ["", "{\"partial\":", "malformed"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = config(tmp.path());
        let client_cfg = cfg.clone();
        cfg.me = tmp.path().join("emitter");
        burrow_test::executable(
            &cfg.me,
            format!("#!/bin/sh\n[ -z '{stdout}' ] || cat <<'OUTPUT'\n{stdout}\nOUTPUT\nexit 0\n"),
        );
        let caller = Job::new(&cfg, "recovery");
        let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
        let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
        let output = cli(&client_cfg, Some(&socket), &["state", "--json"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("can't reach host jobs"));
    }
}

/// The owner's own commands, and the answers the host stores, posts and hands
/// on, keep every byte: only what the bridge sends a sandboxed caller is
/// redacted.
#[test]
fn only_the_bridge_view_redacts_and_the_hosts_own_answers_keep_every_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let token = format!("ghp_{}", "x".repeat(36));
    let results = [
        "**Token:** the App's installation token".to_owned(),
        "The token: it's rotated hourly.".to_owned(),
        "Set `GITHUB_TOKEN=${{ github.token }}`".to_owned(),
        "Review found: api_key = \"unterminated\nand the rest of the answer\nmore".to_owned(),
        format!("the next result names {token} and keeps its tail"),
    ];
    let job = Job::new(&cfg, "prose");
    fs::create_dir(&job.dir).unwrap();
    job.set_turns(1).unwrap();
    fs::write(job.turn("1", "outcome"), format!("stopped by {token}")).unwrap();
    let stream = job.turn("1", "jsonl");
    fs::write(
        &stream,
        results
            .iter()
            .map(|r| {
                format!(
                    "{}\n",
                    json!({"type":"result", "result":r, "is_error":false})
                )
            })
            .collect::<String>(),
    )
    .unwrap();
    let answer = burrow_proj::engine::answer(&stream);
    assert_eq!(answer, results.join("\n\n"));
    fs::write(job.turn("1", "result"), &answer).unwrap();

    // The host's own commands: no job, the host's configuration.
    let owner = |args: &[&str]| {
        success(
            burrow_proj::host_jobs::owner(&cfg.me, &cfg.path)
                .args(args)
                .output()
                .unwrap(),
        )
    };
    let log = owner(&["log", "prose"]);
    assert!(log.starts_with(&format!("{answer}\n")), "{log}");
    assert!(log.contains(&format!("stopped by {token}")), "{log}");
    let state: serde_json::Value = serde_json::from_str(&owner(&["state", "--json"])).unwrap();
    assert!(
        state["jobs"][0]["answer"]
            .as_str()
            .unwrap()
            .starts_with("**Token:** the App's installation token"),
        "{state}"
    );
    assert!(owner(&["status"]).contains("**Token:** the App's"));

    // The bridge redacts what it sends back, each result on its own: an
    // unclosed quote in one can't swallow the next.
    let caller = Job::new(&cfg, "recovery");
    let _bridge = Bridge::start(&cfg, &caller, "1", None).unwrap();
    let socket = burrow_proj::scratch::dir(&cfg, caller.id).join("host-jobs-1.sock");
    let bridged = success(cli(&cfg, Some(&socket), &["log", "prose"]));
    assert!(!bridged.contains(&token), "{bridged}");
    assert!(!bridged.contains("unterminated"), "{bridged}");
    assert!(
        bridged.contains("the next result names [redacted]"),
        "{bridged}"
    );
    assert!(bridged.contains("stopped by [redacted]"), "{bridged}");
}
