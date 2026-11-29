use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use burrow_engine_antigravity::config::{Config, CredentialMode, EFFORTS, ENGINE, ModelSpec};
use conary_core::plugin::{CONTRACT, Context, Execution, Identity, Negotiated, Request, Task};
use tempfile::TempDir;

fn sample_models() -> Vec<ModelSpec> {
    vec![ModelSpec {
        id: "test-model".to_owned(),
        efforts: EFFORTS.iter().map(|e| (*e).to_owned()).collect(),
        context_tokens: Some(200_000),
        max_output_tokens: Some(16_384),
    }]
}

fn make_plugin_dir(root: &Path, name: &str, rules: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("rules")).unwrap();
    fs::write(dir.join("plugin.json"), "{\"name\":\"burrow-machine\"}\n").unwrap();
    fs::write(dir.join("rules/AGENTS.md"), rules).unwrap();
    dir
}

fn run_once(work: &Path, plugin_dir: &Path, persistent_home: Option<&Path>) -> String {
    let seen = work.join("seen-rules.txt");
    let fixture = work.join("ag-check-plugin");
    burrow_test::executable(
        &fixture,
        format!(
            "#!/bin/sh\ncat >/dev/null\ncat \"$HOME/.gemini/config/plugins/burrow-machine/rules/AGENTS.md\" > \"{}\"\nprintf '{{\"type\":\"result\",\"conversation_id\":\"mp-1\",\"result\":\"ok\"}}\\n'\n",
            seen.display()
        ),
    );
    let cfg = Config {
        binary: fixture,
        models: sample_models(),
        default_model: Some("test-model".to_owned()),
        credential_mode: CredentialMode::Env,
        host_mode: true,
        machine_plugin_dir: Some(plugin_dir.to_path_buf()),
        ..Config::default()
    };
    let cfg_path = work.join("config.json");
    fs::write(&cfg_path, serde_json::to_vec(&cfg).unwrap()).unwrap();

    let req = Request {
        contract: CONTRACT.to_owned(),
        execution: Some(Execution {
            choice: None,
            context: Context::Fresh,
        }),
        negotiated: Some(Negotiated {
            by: Identity {
                engine: ENGINE.to_owned(),
                session: None,
            },
            offers: cfg.offers(),
        }),
        task: Task::Job {
            repo: "owner/demo".to_owned(),
            workdir: work.to_string_lossy().into_owned(),
            prompt: "check machine plugin".to_owned(),
            model: None,
            effort: None,
        },
    };
    let req_bytes = serde_json::to_vec(&req).unwrap();

    let mut cmd = Command::new(burrow_test::program!("burrow-engine-antigravity"));
    cmd.arg(&cfg_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(home) = persistent_home {
        cmd.env("PROJ_ENGINE_HOME", home);
    } else {
        cmd.env_remove("PROJ_ENGINE_HOME");
    }

    let mut child = cmd.spawn().unwrap();
    child.stdin.as_mut().unwrap().write_all(&req_bytes).unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "plugin failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read_to_string(&seen).unwrap()
}

#[test]
fn host_mode_links_machine_plugin_and_updates_stale_link_across_turns() {
    let dir = TempDir::new().unwrap();
    let plugin_v1 = make_plugin_dir(dir.path(), "plugin-v1", "# machine v1\n");
    let plugin_v2 = make_plugin_dir(dir.path(), "plugin-v2", "# machine v2\n");
    let persistent_home = dir.path().join("job-home");

    assert_eq!(run_once(dir.path(), &plugin_v1, None), "# machine v1\n");
    assert_eq!(
        run_once(dir.path(), &plugin_v1, Some(&persistent_home)),
        "# machine v1\n"
    );
    assert_eq!(
        run_once(dir.path(), &plugin_v2, Some(&persistent_home)),
        "# machine v2\n"
    );
}

#[test]
fn relative_machine_plugin_dir_is_rejected() {
    let cfg = Config {
        models: sample_models(),
        default_model: Some("test-model".to_owned()),
        machine_plugin_dir: Some(PathBuf::from("relative/plugin")),
        ..Config::default()
    };
    let err = cfg.validate().unwrap_err();
    assert!(err.contains("machine_plugin_dir"), "unexpected err: {err}");
}
