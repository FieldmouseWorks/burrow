//! burrow-guard as the hook runs it: a config, the hook's JSON on stdin,
//! and nothing or a decision on stdout.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod guard_common;

fn run_with_dir(extra_args: &[&str], config: &str, dir: &Path, input: &str) -> String {
    let path = dir.join("guard.json");
    fs::write(&path, config).unwrap();
    let mut cmd = Command::new(burrow_test::program!("burrow-guard"));
    cmd.args(extra_args);
    if !(extra_args == ["--format", "antigravity"] && config.is_empty()) {
        cmd.arg(&path);
    }
    let mut child = cmd
        .env("XDG_RUNTIME_DIR", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // A config it can't read answers without reading its input, and may be
    // gone by now: what it answers is the test's to judge.
    if let Err(e) = child.stdin.take().unwrap().write_all(input.as_bytes()) {
        assert_eq!(e.kind(), ErrorKind::BrokenPipe, "{e}");
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

/// What `burrow-guard [ARGS] CONFIG` prints for `input`.
fn hook_with_args(extra_args: &[&str], config: &str, input: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    run_with_dir(extra_args, config, dir.path(), input)
}

/// What `burrow-guard CONFIG` prints for `input`.
fn hook(config: &str, input: &str) -> String {
    hook_with_args(&[], config, input)
}

fn agy(cmd: &str, cwd: &Path) -> serde_json::Value {
    let payload = serde_json::json!({
        "hookEventName": "PreToolUse",
        "cwd": cwd.to_string_lossy(),
        "toolCall": {
            "id": "toolu_01",
            "name": "run_command",
            "args": {
                "CommandLine": cmd,
            }
        }
    });
    serde_json::from_str(&hook_with_args(
        &["--format", "antigravity"],
        CONFIG,
        &payload.to_string(),
    ))
    .unwrap()
}

const CONFIG: &str =
    r#"{"git": "git", "zfs": "/no-such-zfs", "snapshotDatasets": [], "askAfterSeconds": 8}"#;

#[test]
fn a_command_it_lets_through_gets_no_answer() {
    let input =
        r#"{"session_id": "x", "tool_name": "Bash", "tool_input": {"command": "ls"}, "cwd": "/"}"#;
    assert_eq!(hook(CONFIG, input), "");
}

#[test]
fn a_question_is_the_hooks_ask_decision() {
    let input =
        r#"{"tool_name": "Bash", "tool_input": {"command": "efibootmgr -o 1"}, "cwd": "/"}"#;
    let out: serde_json::Value = serde_json::from_str(&hook(CONFIG, input)).unwrap();
    assert_eq!(
        out,
        serde_json::json!({"hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "ask",
            "permissionDecisionReason": "Changes UEFI boot entries (R2: a bad one can stop the box booting).",
        }})
    );
}

/// A guard that can't read what it guards asks, rather than let the
/// command through unguarded.
#[test]
fn a_guard_that_cant_check_asks() {
    let ls = r#"{"tool_name": "Bash", "tool_input": {"command": "ls"}}"#;
    let overlong_dataset = format!("pool/{}", "x".repeat(223));
    let overlong_config = format!(
        r#"{{"git": "git", "zfs": "zfs", "snapshotDatasets": ["{overlong_dataset}"], "askAfterSeconds": 8}}"#
    );
    for (config, input) in [
        (CONFIG, "not json"),
        (r#"{"git": "git"}"#, ls),
        (
            r#"{"git": "git", "zfs": "zfs", "snapshotDatasets": [], "askAfterSeconds": 8, "extra": 1}"#,
            ls,
        ),
        (overlong_config.as_str(), ls),
    ] {
        let out: serde_json::Value = serde_json::from_str(&hook(config, input)).unwrap();
        let reason = out["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(
            reason.starts_with("The guard couldn't check this command ("),
            "{reason}"
        );
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "ask");
    }
}

/// A guard stuck past its deadline asks, as the hook's timeout would let the
/// command run unchecked.
#[test]
fn a_guard_that_takes_too_long_asks() {
    let git = guard_common::stand_ins().join("hang");
    let config = format!(
        r#"{{"git": "{}", "zfs": "/no-such-zfs", "snapshotDatasets": [], "askAfterSeconds": 1}}"#,
        git.display()
    );
    let input = r#"{"tool_name": "Bash", "tool_input": {"command": "git push --force-with-lease --force-if-includes"}, "cwd": "/"}"#;
    let started = Instant::now();
    let out: serde_json::Value = serde_json::from_str(&hook(&config, input)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(
        out["hookSpecificOutput"]["permissionDecisionReason"],
        "The guard couldn't check this command (no answer after 1 s), so it asks."
    );
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "ask");
}

/// A force-push with no lease on the head its pusher saw has a safe
/// spelling, so the guard refuses it rather than ask.
#[test]
fn an_unleased_force_push_is_refused_not_asked() {
    let input = r#"{"tool_name": "Bash", "tool_input": {"command": "git push -f origin feature"}, "cwd": "/"}"#;
    let out: serde_json::Value = serde_json::from_str(&hook(CONFIG, input)).unwrap();
    assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason = out["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        reason.contains("--force-with-lease --force-if-includes"),
        "{reason}"
    );
}

#[test]
fn antigravity_allows_harmless_and_non_shell_tools() {
    assert_eq!(
        agy("ls -la", Path::new("/")),
        serde_json::json!({ "decision": "allow" })
    );
    let read = serde_json::json!({
        "hookEventName": "PreToolUse",
        "cwd": "/",
        "toolCall": {
            "id": "toolu_02",
            "name": "read_file",
            "args": { "Path": "/etc/hosts" }
        }
    });
    let out: serde_json::Value = serde_json::from_str(&hook_with_args(
        &["--format", "antigravity"],
        CONFIG,
        &read.to_string(),
    ))
    .unwrap();
    assert_eq!(out, serde_json::json!({ "decision": "allow" }));
}

#[test]
fn antigravity_snapshots_before_destroy_and_asks_when_zfs_fails() {
    let dir = tempfile::tempdir().unwrap();
    let zfs = guard_common::zfs(dir.path());
    let config = format!(
        r#"{{"git": "git", "zfs": "{}", "snapshotDatasets": ["pool/a", "pool/b"], "askAfterSeconds": 8}}"#,
        zfs.display()
    );
    let payload = serde_json::json!({
        "hookEventName": "PreToolUse",
        "cwd": "/",
        "toolCall": {
            "id": "toolu_03",
            "name": "run_command",
            "args": { "CommandLine": "rm -rf build" }
        }
    })
    .to_string();

    let out: serde_json::Value = serde_json::from_str(&run_with_dir(
        &["--format", "antigravity"],
        &config,
        dir.path(),
        &payload,
    ))
    .unwrap();
    assert_eq!(out, serde_json::json!({ "decision": "allow" }));
    let log = fs::read_to_string(dir.path().join("zfs.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 1, "{log:?}");
    assert!(
        lines[0].contains("snapshot pool/a@pre-") && lines[0].contains(" pool/b@pre-"),
        "{lines:?}"
    );

    fs::remove_file(dir.path().join("burrow-guard-last-snapshot")).unwrap();
    fs::write(dir.path().join("fail"), "permission denied\n").unwrap();
    let out: serde_json::Value = serde_json::from_str(&run_with_dir(
        &["--format", "antigravity"],
        &config,
        dir.path(),
        &payload,
    ))
    .unwrap();
    assert_eq!(out["decision"], "force_ask");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.contains("Couldn't take the undo snapshot"),
        "{reason}"
    );
}

#[test]
fn antigravity_force_pushes_and_one_way_doors() {
    let deny_out = agy("git push -f origin feature", Path::new("/"));
    assert_eq!(deny_out["decision"], "deny");
    assert!(
        deny_out["reason"]
            .as_str()
            .unwrap()
            .contains("--force-with-lease --force-if-includes")
    );

    let leased = "git push --force-with-lease --force-if-includes";
    assert_eq!(
        agy(&format!("{leased} origin main"), Path::new("/"))["decision"],
        "force_ask"
    );
    assert_eq!(
        agy(&format!("{leased} origin my-branch"), Path::new("/")),
        serde_json::json!({ "decision": "allow" })
    );

    let on_main = guard_common::clone_on("main");
    let on_feature = guard_common::clone_on("feature");
    assert_eq!(agy(leased, on_main.path())["decision"], "force_ask");
    assert_eq!(
        agy(leased, on_feature.path()),
        serde_json::json!({ "decision": "allow" })
    );

    // `toolCall.args.Cwd` overrides top-level `cwd`.
    let args_cwd_main = serde_json::json!({
        "hookEventName": "PreToolUse",
        "cwd": on_feature.path().to_string_lossy(),
        "toolCall": {
            "id": "toolu_04",
            "name": "run_command",
            "args": {
                "CommandLine": leased,
                "Cwd": on_main.path().to_string_lossy(),
            }
        }
    });
    let override_out: serde_json::Value = serde_json::from_str(&hook_with_args(
        &["--format", "antigravity"],
        CONFIG,
        &args_cwd_main.to_string(),
    ))
    .unwrap();
    assert_eq!(override_out["decision"], "force_ask");

    assert_eq!(
        agy("efibootmgr -o 1", Path::new("/"))["decision"],
        "force_ask"
    );
    assert_eq!(
        agy("efibootmgr -v", Path::new("/")),
        serde_json::json!({ "decision": "allow" })
    );
    assert_eq!(
        agy(
            "curl -X POST https://robot-ws.your-server.de/server/1.2.3.4/cancellation",
            Path::new("/"),
        )["decision"],
        "force_ask"
    );
    assert_eq!(
        agy("robot reset hw", Path::new("/")),
        serde_json::json!({ "decision": "allow" })
    );
}

#[test]
fn antigravity_fails_closed_on_bad_input_unknown_format_and_timeout() {
    let run_command = r#"{"toolCall":{"name":"run_command","args":{"CommandLine":"ls"}}}"#;
    for (config, input) in [
        (CONFIG, "not json"),
        (r#"{"git": "git"}"#, run_command),
        (CONFIG, r#"{"cwd":"/"}"#),
        (CONFIG, r#"{"toolCall":{"name":"run_command","args":{}}}"#),
        (CONFIG, r#"{"toolCall":{"name":"run_command"}}"#),
        ("", run_command),
    ] {
        let out: serde_json::Value =
            serde_json::from_str(&hook_with_args(&["--format", "antigravity"], config, input))
                .unwrap();
        assert_eq!(
            out["decision"], "force_ask",
            "config={config} input={input}"
        );
        let reason = out["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("The guard couldn't check this command ("),
            "{reason}"
        );
    }

    let unknown_fmt: serde_json::Value =
        serde_json::from_str(&hook_with_args(&["--format", "bogus"], CONFIG, run_command)).unwrap();
    assert_eq!(
        unknown_fmt["hookSpecificOutput"]["permissionDecision"],
        "ask"
    );

    let git = guard_common::stand_ins().join("hang");
    let config = format!(
        r#"{{"git": "{}", "zfs": "/no-such-zfs", "snapshotDatasets": [], "askAfterSeconds": 1}}"#,
        git.display()
    );
    let payload = serde_json::json!({
        "toolCall": {
            "name": "run_command",
            "args": { "CommandLine": "git push --force-with-lease --force-if-includes" }
        },
        "cwd": "/"
    })
    .to_string();
    let started = Instant::now();
    let out: serde_json::Value = serde_json::from_str(&hook_with_args(
        &["--format", "antigravity"],
        &config,
        &payload,
    ))
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(out["decision"], "force_ask");
    assert_eq!(
        out["reason"],
        "The guard couldn't check this command (no answer after 1 s), so it asks."
    );
}
