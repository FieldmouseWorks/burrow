use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use conary_core::plugin::{
    Answer, Choice, Context, Execution, Kind, Model, Request, Sandbox, Task,
};
use serde_json::json;

use super::*;

fn sample_model(id: &str, efforts: &[&str]) -> Model {
    Model {
        id: id.to_owned(),
        efforts: efforts.iter().map(|e| (*e).to_owned()).collect(),
        context_tokens: Some(200_000),
        max_output_tokens: Some(16_384),
    }
}

fn sample_config(mode: Mode) -> PluginConfig {
    PluginConfig {
        mode,
        models: vec![
            sample_model("test-model-a", &["low", "medium", "high"]),
            sample_model("test-model-b", &["low", "high"]),
        ],
        default_model: Some("test-model-a".to_owned()),
        default_effort: Some("medium".to_owned()),
        ..PluginConfig::default()
    }
}

#[test]
fn describe_reports_runtime_config_and_needs_sandbox() {
    for (mode, expected_engine, expected_meters) in [
        (Mode::Claude, "claude", vec!["five_hour", "seven_day"]),
        (Mode::ClaudeApi, "claude-api", vec!["credit"]),
    ] {
        let cfg = sample_config(mode);
        let res = handle_request(&cfg, &Request::describe(), &|_| None, 0);
        assert_eq!(res.exit_code, EXIT_OK);
        let resp = res.response.expect("describe response");
        assert_eq!(resp.by.engine, expected_engine);
        assert_eq!(resp.by.session, None);
        let Answer::Describe {
            versions,
            kinds,
            v2_kinds,
            v4_kinds,
            models,
            capabilities,
            meters,
        } = resp.answer
        else {
            panic!("expected describe");
        };
        assert!(versions.iter().any(|v| v == conary_core::plugin::CONTRACT));
        assert!(kinds.is_empty());
        assert_eq!(v2_kinds, [Kind::Job]);
        assert!(v4_kinds.is_empty());
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "test-model-a");
        let caps = capabilities.expect("capabilities");
        assert_eq!(caps.sandbox, Sandbox::Needs);
        assert!(caps.network);
        assert!(caps.mcp);
        assert!(caps.devices.is_empty());
        assert_eq!(meters, expected_meters);
    }
}

/// A host-mode `proj` wrapper runs on the host, where no sandbox is given:
/// it declares none, so proj's host launch (which refuses an engine that
/// needs one) runs it.
#[test]
fn describe_in_host_mode_declares_no_sandbox() {
    for mode in [Mode::Claude, Mode::ClaudeApi] {
        let cfg = PluginConfig {
            host_mode: true,
            ..sample_config(mode)
        };
        let res = handle_request(&cfg, &Request::describe(), &|_| None, 0);
        let Answer::Describe { capabilities, .. } = res.response.expect("describe").answer else {
            panic!("expected describe");
        };
        assert_eq!(capabilities.expect("capabilities").sandbox, Sandbox::None);
    }
}

#[test]
fn config_validation_rejects_bad_defaults_and_nonpositive_budget() {
    let mut cfg = sample_config(Mode::Claude);
    cfg.default_model = Some("missing-model".to_owned());
    assert!(cfg.validate().is_err());

    let mut cfg = sample_config(Mode::Claude);
    cfg.default_effort = Some("extreme".to_owned());
    assert!(cfg.validate().is_err());

    let mut cfg = sample_config(Mode::ClaudeApi);
    cfg.max_budget_usd = Some(0);
    assert!(cfg.validate().is_err());
}

#[test]
fn grants_from_env_allowlists_granted_capabilities_and_strips_github_and_creds() {
    let dir = tempfile::tempdir().unwrap();
    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        ("HOME", "/home/dev".into()),
        ("PATH", "/usr/bin".into()),
        ("GH_TOKEN", "ghp_secret".into()),
        ("GITHUB_TOKEN", "ghs_secret".into()),
        ("GH_TOKEN_SOCKET", "/run/gh.sock".into()),
        ("GH_ENTERPRISE_TOKEN", "ghe_secret".into()),
        ("GITHUB_ENTERPRISE_TOKEN", "ghe_secret".into()),
        ("ANTHROPIC_API_KEY", "api-secret".into()),
        ("ANTHROPIC_AUTH_TOKEN", "auth-secret".into()),
        ("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "3".into()),
        ("CLAUDE_CODE_OAUTH_TOKEN", "oauth-secret".into()),
        ("CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "refresh-secret".into()),
        ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "4".into()),
        ("UNRELATED_SECRET", "do-not-forward".into()),
        (
            "PROJ_CAPABILITIES",
            json!(["workspace", "probe", "mcp", "github", "environment"]).to_string(),
        ),
        ("PROJ_PROBE_SOCKET", "/run/agent/probe.sock".into()),
        ("PROJ_HOST_JOBS_SOCKET", "/run/agent/host-jobs.sock".into()),
        ("HTTP_PROXY", "http://10.0.2.100:3128".into()),
        (
            "PROJ_MCP_SERVERS",
            json!({
                "notes": {
                    "type": "stdio",
                    "command": "/bin/socat",
                    "args": ["-", "UNIX-CONNECT:/run/agent/mcp-0.sock"],
                    "env": {
                        "KEEP": "yes",
                        "GH_TOKEN": "must-be-stripped",
                        "GITHUB_TOKEN": "must-be-stripped",
                        "GH_TOKEN_SOCKET": "must-be-stripped",
                        "GH_ENTERPRISE_TOKEN": "must-be-stripped",
                        "GITHUB_ENTERPRISE_TOKEN": "must-be-stripped"
                    }
                }
            })
            .to_string(),
        ),
    ]);
    let grants = grants::from_env(&|k| env_map.get(k).cloned(), dir.path()).unwrap();
    assert!(!grants.inherit_environment);
    assert_eq!(grants.paths, vec![(dir.path().to_path_buf(), true)]);
    assert_eq!(
        grants.env.get("HOME").map(String::as_str),
        Some("/home/dev")
    );
    assert_eq!(
        grants.env.get("PROJ_PROBE_SOCKET").map(String::as_str),
        Some("/run/agent/probe.sock")
    );
    assert_eq!(
        grants
            .env
            .get("ENABLE_CLAUDEAI_MCP_SERVERS")
            .map(String::as_str),
        Some("false")
    );
    assert_eq!(
        grants.env.get("DISABLE_AUTOUPDATER").map(String::as_str),
        Some("1")
    );
    // Ungranted capabilities and forbidden variables are absent.
    let scrubbed = burrow_process::scrub::FORBIDDEN_GITHUB_ENV
        .iter()
        .chain(burrow_process::scrub::FORBIDDEN_ANTHROPIC_ENV);
    for absent in ["PROJ_HOST_JOBS_SOCKET", "HTTP_PROXY", "UNRELATED_SECRET"]
        .iter()
        .chain(scrubbed)
    {
        assert!(!grants.env.contains_key(*absent), "{absent} leaked");
    }
    let notes = grants.servers.get("notes").expect("mcp server");
    assert_eq!(notes.command, "/bin/socat");
    assert_eq!(notes.env.get("KEEP").map(String::as_str), Some("yes"));
    // Every GitHub credential, GITHUB_ENTERPRISE_TOKEN too.
    assert_eq!(notes.env.keys().collect::<Vec<_>>(), ["KEEP"]);
    // `github` and `environment` are never retained in PROJ_CAPABILITIES.
    let caps: Vec<String> = serde_json::from_str(&grants.env["PROJ_CAPABILITIES"]).unwrap();
    assert!(!caps.contains(&"github".to_owned()));
    assert!(!caps.contains(&"environment".to_owned()));
}

#[test]
fn grants_from_env_withholds_mcp_and_workspace_when_ungranted() {
    let dir = tempfile::tempdir().unwrap();
    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        ("PROJ_CAPABILITIES", "[]".into()),
        (
            "PROJ_MCP_SERVERS",
            json!({"notes": {"command": "/bin/socat", "args": []}}).to_string(),
        ),
    ]);
    let grants = grants::from_env(&|k| env_map.get(k).cloned(), dir.path()).unwrap();
    assert!(grants.paths.is_empty());
    assert!(grants.servers.is_empty());
}

#[test]
fn resolve_choice_respects_requested_and_defaults() {
    let cfg = sample_config(Mode::Claude);
    let offers = cfg.offers();
    assert_eq!(
        resolve_choice(&cfg, &offers, None, None, None).unwrap(),
        (Some("test-model-a".into()), Some("medium".into()))
    );
    let exec = Execution {
        choice: Some(Choice {
            engine: "claude".into(),
            model: Some("test-model-b".into()),
            effort: Some("high".into()),
        }),
        context: Context::Fresh,
    };
    assert_eq!(
        resolve_choice(&cfg, &offers, None, None, Some(&exec)).unwrap(),
        (Some("test-model-b".into()), Some("high".into()))
    );
    // Effort without model fails.
    assert!(resolve_choice(&cfg, &offers, None, Some("high"), None).is_err());
    // Unoffered model fails.
    assert!(resolve_choice(&cfg, &offers, Some("unknown-model"), None, None).is_err());
    // Disagreeing task and execution choices fail.
    assert!(resolve_choice(&cfg, &offers, Some("test-model-a"), None, Some(&exec)).is_err());
}

#[test]
fn extract_usage_reads_result_and_falls_back_to_assistant() {
    let records = vec![
        json!({
            "type": "assistant",
            "message": {
                "id": "msg_1",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 5,
                    "cache_read_input_tokens": 20,
                    "cache_creation_input_tokens": 10
                }
            }
        }),
        json!({
            "type": "result",
            "is_error": false,
            "result": "done",
            "total_cost_usd": 0.0125,
            "usage": {
                "input_tokens": 120,
                "output_tokens": 45,
                "cache_read_input_tokens": 20,
                "cache_creation_input_tokens": 10
            }
        }),
    ];
    let usage = run::extract_usage(&records);
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 45);
    assert_eq!(usage.cache_read_input_tokens, 20);
    assert_eq!(usage.cache_creation_input_tokens, 10);
    assert_eq!(usage.total_cost_usd, Some(0.0125));

    // Crash with no result usage falls back to assistant input/cache tokens.
    let partial = run::extract_usage(&records[..1]);
    assert_eq!(partial.input_tokens, 100);
    assert_eq!(partial.output_tokens, 0);
    assert_eq!(partial.cache_read_input_tokens, 20);
    assert_eq!(partial.cache_creation_input_tokens, 10);
    assert_eq!(partial.total_cost_usd, None);
}

/// A resumed conversation the CLI no longer has: it names the id it was asked
/// for and runs nothing. The outcome must be a `session_lost` refusal that
/// records no session, so proj starts the turn fresh with a handoff instead
/// of retrying the same id and keeping it as the conversation's.
#[test]
fn classify_output_refuses_a_resume_the_cli_cannot_find_as_session_lost() {
    let stream = concat!(
        r#"{"type":"result","subtype":"error_during_execution","duration_ms":0,"is_error":true,"num_turns":0,"session_id":"c9d0287a-6c68-425f-b004-4993e74298bb","errors":["No conversation found with session ID: c9d0287a-6c68-425f-b004-4993e74298bb"],"startup_failure_reason":"resume_target_not_found"}"#,
        "\n"
    );
    let out = run::classify_output(
        Mode::Claude,
        &Context::Continue {
            session: "c9d0287a-6c68-425f-b004-4993e74298bb".to_owned(),
        },
        stream.as_bytes(),
        b"",
        ExitStatus::from_raw(1 << 8),
        0,
    );
    let wire = serde_json::to_value(&out).unwrap();
    assert_eq!(wire["status"], "refused", "{wire}");
    assert_eq!(wire["refusal"]["kind"], "session_lost", "{wire}");
    assert!(wire["session"].is_null(), "must not record the lost id: {wire}");
}

#[test]
fn classify_output_maps_refusals_and_failures() {
    let ok_status = ExitStatus::from_raw(0);
    let fail_status = ExitStatus::from_raw(1 << 8);

    // Claude usage refusal with timestamp.
    let usage_stream = concat!(
        r#"{"type":"assistant","session_id":"s1","error":"rate_limit","api_error":"usage_limit_reached","api_error_params":{"rate_limit_info":{"status":"rejected","resetsAt":1793822400,"rateLimitType":"seven_day"}}}"#,
        "\n",
        r#"{"type":"result","subtype":"success","is_error":true,"api_error":"usage_limit_reached","result":"You've hit your weekly limit","session_id":"s1"}"#,
        "\n"
    );
    let out = run::classify_output(
        Mode::Claude,
        &Context::Fresh,
        usage_stream.as_bytes(),
        b"",
        ok_status,
        1_793_587_665,
    );
    match out {
        JobOutcome::Refused { refusal, .. } => {
            assert_eq!(refusal.kind, RefusalKind::UsageLimit);
            assert_eq!(refusal.resets_at, Some(1_793_822_400));
            assert_eq!(refusal.reason, "Claude reached its weekly allowance");
        }
        other => panic!("expected usage refusal, got {other:?}"),
    }

    // Claude login refusal.
    let login_stream = concat!(
        r#"{"type":"assistant","session_id":"s2","error":"authentication_failed","message":{"content":[{"type":"text","text":"Failed to authenticate: OAuth session expired"}]}}"#,
        "\n",
        r#"{"type":"result","is_error":true,"result":"Failed to authenticate: OAuth session expired","session_id":"s2"}"#,
        "\n"
    );
    let out = run::classify_output(
        Mode::Claude,
        &Context::Fresh,
        login_stream.as_bytes(),
        b"",
        ok_status,
        0,
    );
    match out {
        JobOutcome::Refused { refusal, .. } => {
            assert_eq!(refusal.kind, RefusalKind::LoginExpired);
            assert_eq!(refusal.resets_at, None);
        }
        other => panic!("expected login refusal, got {other:?}"),
    }

    // API budget refusal.
    let budget_stream = r#"{"type":"result","subtype":"error_max_budget_usd","is_error":true,"session_id":"s3","total_cost_usd":1.5}"#;
    let out = run::classify_output(
        Mode::ClaudeApi,
        &Context::Fresh,
        budget_stream.as_bytes(),
        b"",
        ok_status,
        0,
    );
    match out {
        JobOutcome::Refused { refusal, .. } => {
            assert_eq!(refusal.kind, RefusalKind::BudgetExhausted);
        }
        other => panic!("expected budget refusal, got {other:?}"),
    }

    // Ordinary failure without terminal result.
    let out = run::classify_output(
        Mode::Claude,
        &Context::Fresh,
        b"",
        b"boom on stderr",
        fail_status,
        0,
    );
    match out {
        JobOutcome::Failed { error, .. } => {
            assert!(error.contains("boom on stderr"), "{error}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

#[test]
fn non_job_tasks_are_rejected() {
    let cfg = sample_config(Mode::Claude);
    let req = Request::work(
        conary_core::plugin::CONTRACT,
        Task::Review {
            repo: "owner/repo".into(),
            pr: 1,
            base: "1".repeat(40),
            head: "2".repeat(40),
            author: Identity {
                engine: "other".into(),
                session: Some("s".into()),
            },
        },
    );
    let res = handle_request(&cfg, &req, &|_| None, 0);
    assert_eq!(res.exit_code, EXIT_FAILURE);
    assert!(res.response.is_none());
}

#[test]
fn judge_mode_runs_restricted_read_only_and_returns_structured_output() {
    let dir = tempfile::tempdir().unwrap();
    let look_dir = dir.path().join("look");
    std::fs::create_dir_all(&look_dir).unwrap();
    let seen_args = dir.path().join("seen-args");
    let claude_bin = dir.path().join("fake-claude");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"judge-sess\",\"structured_output\":{{\"verdict\":\"pass\",\"why\":\"Clean diff.\"}},\"modelUsage\":{{\"test-model-a\":{{\"outputTokens\":1}}}}}}\\n'\n",
        seen_args.display()
    );
    burrow_test::executable(&claude_bin, script);
    let mut cfg = sample_config(Mode::Claude);
    cfg.program = Some(claude_bin);
    cfg.judge_mode = true;

    let schema = r#"{"type":"object","required":["verdict","why"]}"#;
    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        ("BURROW_JUDGE_JSON_SCHEMA", schema.to_owned()),
        ("BURROW_JUDGE_DIR", look_dir.to_string_lossy().into_owned()),
        ("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth-token".to_owned()),
    ]);
    let req = Request {
        contract: conary_core::plugin::CONTRACT.into(),
        task: Task::Job {
            repo: "owner/repo".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            prompt: "Judge this PR.".into(),
            model: Some("test-model-a".into()),
            effort: Some("high".into()),
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: "claude".into(),
                model: Some("test-model-a".into()),
                effort: Some("high".into()),
            }),
            context: Context::Fresh,
        }),
        negotiated: None,
    };
    let res = handle_request(&cfg, &req, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(res.exit_code, 0, "stderr: {:?}", res.diagnostic);
    let response = res.response.expect("response");
    assert_eq!(response.by.engine, "claude");
    assert_eq!(response.by.session.as_deref(), Some("judge-sess"));
    let Answer::Job { summary, .. } = response.answer else {
        panic!("expected Answer::Job");
    };
    let parsed: serde_json::Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(parsed["verdict"], "pass");
    assert_eq!(parsed["why"], "Clean diff.");

    let args: Vec<String> = std::fs::read_to_string(&seen_args)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    for flag in [
        "--restricted",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--no-session-persistence",
    ] {
        assert!(args.iter().any(|a| a == flag), "missing {flag}: {args:?}");
    }
    let at = |f: &str| args[args.iter().position(|a| a == f).unwrap() + 1].clone();
    assert_eq!(at("--tools"), "Read,Grep,Glob");
    assert_eq!(at("--json-schema"), schema);
    assert_eq!(at("--add-dir"), look_dir.to_string_lossy());

    // Continuing a session is refused in judge_mode.
    let mut non_fresh = req.clone();
    non_fresh.execution.as_mut().unwrap().context = Context::Continue {
        session: "prior".into(),
    };
    let res2 = handle_request(&cfg, &non_fresh, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(res2.exit_code, EXIT_FAILURE);
}

#[test]
fn judge_mode_rejects_nonzero_exit_even_with_success_json() {
    let dir = tempfile::tempdir().unwrap();
    let claude_bin = dir.path().join("fake-claude-fail");
    let script = "#!/bin/sh\nprintf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"judge-sess\",\"structured_output\":{\"verdict\":\"pass\",\"why\":\"Clean diff.\"},\"modelUsage\":{\"test-model-a\":{\"outputTokens\":1}}}\\n'\nexit 1\n";
    burrow_test::executable(&claude_bin, script);
    let mut cfg = sample_config(Mode::Claude);
    cfg.program = Some(claude_bin);
    cfg.judge_mode = true;

    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        (
            "BURROW_JUDGE_JSON_SCHEMA",
            r#"{"type":"object","required":["verdict","why"]}"#.to_owned(),
        ),
        ("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth-token".to_owned()),
    ]);
    let req = Request {
        contract: conary_core::plugin::CONTRACT.into(),
        task: Task::Job {
            repo: "owner/repo".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            prompt: "Judge this PR.".into(),
            model: Some("test-model-a".into()),
            effort: Some("high".into()),
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: "claude".into(),
                model: Some("test-model-a".into()),
                effort: Some("high".into()),
            }),
            context: Context::Fresh,
        }),
        negotiated: None,
    };
    let res = handle_request(&cfg, &req, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(res.exit_code, EXIT_FAILURE);
    assert!(res.response.is_none());
}

#[test]
fn judge_mode_allows_engine_default_model_when_omitted() {
    use conary_core::plugin::{Capabilities, Negotiated};

    let dir = tempfile::tempdir().unwrap();
    let seen_args = dir.path().join("seen-args");
    let claude_bin = dir.path().join("fake-claude-default");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"judge-def\",\"structured_output\":{{\"verdict\":\"pass\",\"why\":\"Default model clean.\"}},\"modelUsage\":{{\"engine-default\":{{\"outputTokens\":1}}}}}}\\n'\n",
        seen_args.display()
    );
    burrow_test::executable(&claude_bin, script);
    let mut cfg = sample_config(Mode::Claude);
    cfg.program = Some(claude_bin);
    cfg.judge_mode = true;

    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        (
            "BURROW_JUDGE_JSON_SCHEMA",
            r#"{"type":"object","required":["verdict","why"]}"#.to_owned(),
        ),
        ("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth-token".to_owned()),
    ]);
    let req = Request {
        contract: conary_core::plugin::CONTRACT.into(),
        task: Task::Job {
            repo: "owner/repo".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            prompt: "Judge with engine default.".into(),
            model: None,
            effort: None,
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: "claude".into(),
                model: None,
                effort: None,
            }),
            context: Context::Fresh,
        }),
        negotiated: Some(Negotiated {
            by: Identity {
                engine: "claude".into(),
                session: None,
            },
            offers: Offers {
                models: vec![],
                capabilities: Capabilities {
                    sandbox: Sandbox::Brings,
                    network: true,
                    devices: vec![],
                    mcp: false,
                },
                meters: vec![],
            },
        }),
    };
    let res = handle_request(&cfg, &req, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(res.exit_code, EXIT_OK, "stderr: {:?}", res.diagnostic);
    let resp = res.response.expect("response");
    assert_eq!(resp.execution.as_ref().unwrap().model, None);
    let args: Vec<String> = std::fs::read_to_string(&seen_args)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(!args.iter().any(|a| a == "--model"), "args: {args:?}");

    // Empty modelUsage is rejected when model is omitted.
    let empty_bin = dir.path().join("fake-claude-empty-usage");
    burrow_test::executable(
        &empty_bin,
        "#!/bin/sh\nprintf '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"judge-def\",\"structured_output\":{\"verdict\":\"pass\",\"why\":\"Clean.\"},\"modelUsage\":{}}\\n'\n",
    );
    cfg.program = Some(empty_bin);
    let bad = handle_request(&cfg, &req, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(bad.exit_code, EXIT_FAILURE);
    assert!(bad.response.is_none());
}

#[test]
fn judge_mode_classifies_usage_limit_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let claude_bin = dir.path().join("fake-claude-usage");
    burrow_test::executable(
        &claude_bin,
        "#!/bin/sh\nprintf '{\"type\":\"result\",\"is_error\":true,\"api_error\":\"usage_limit_reached\",\"result\":\"Claude AI usage limit reached\"}\\n'\nexit 1\n",
    );
    let mut cfg = sample_config(Mode::Claude);
    cfg.program = Some(claude_bin);
    cfg.judge_mode = true;

    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        (
            "BURROW_JUDGE_JSON_SCHEMA",
            r#"{"type":"object","required":["verdict","why"]}"#.to_owned(),
        ),
        ("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth-token".to_owned()),
    ]);
    let req = Request {
        contract: conary_core::plugin::CONTRACT.into(),
        task: Task::Job {
            repo: "owner/repo".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            prompt: "Judge this PR.".into(),
            model: None,
            effort: None,
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: "claude".into(),
                model: None,
                effort: None,
            }),
            context: Context::Fresh,
        }),
        negotiated: None,
    };
    let res = handle_request(&cfg, &req, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(res.exit_code, EXIT_REFUSED_USAGE);
    assert!(res.response.is_none());
}

#[test]
fn proj_max_budget_usd_passes_flag_in_claude_and_tightens_claude_api() {
    let dir = tempfile::tempdir().unwrap();
    let seen_args = dir.path().join("seen-args");
    let claude_bin = dir.path().join("fake-claude-budget");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"s-b\",\"result\":\"ok\",\"total_cost_usd\":0.10}}\\n'\n",
        seen_args.display()
    );
    burrow_test::executable(&claude_bin, script);

    let req_for = |engine: &str| Request {
        contract: conary_core::plugin::CONTRACT.into(),
        task: Task::Job {
            repo: "owner/repo".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            prompt: "Budgeted run.".into(),
            model: None,
            effort: None,
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: engine.into(),
                model: Some("test-model-a".into()),
                effort: Some("medium".into()),
            }),
            context: Context::Fresh,
        }),
        negotiated: None,
    };

    // Mode::Claude passes PROJ_MAX_BUDGET_USD (micro-dollars -> USD string) to --max-budget-usd.
    let mut cfg = sample_config(Mode::Claude);
    cfg.program = Some(claude_bin.clone());
    let env_claude: BTreeMap<&str, String> = BTreeMap::from([
        ("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth-token".to_owned()),
        ("PROJ_CAPABILITIES", r#"["workspace"]"#.to_owned()),
        ("PROJ_MAX_BUDGET_USD", "3000000".to_owned()),
    ]);
    let res = handle_request(&cfg, &req_for("claude"), &|k| env_claude.get(k).cloned(), 0);
    assert_eq!(res.exit_code, EXIT_OK, "diag: {:?}", res.diagnostic);
    let args = std::fs::read_to_string(&seen_args).unwrap();
    assert!(
        args.contains("--max-budget-usd\n3\n") || args.contains("--max-budget-usd\n3.00"),
        "args: {args}"
    );

    // Mode::ClaudeApi uses the tighter of config.max_budget_usd ($10) and PROJ_MAX_BUDGET_USD ($2.50).
    let mut api_cfg = sample_config(Mode::ClaudeApi);
    api_cfg.program = Some(claude_bin);
    api_cfg.max_budget_usd = Some(10_000_000);
    let env_api: BTreeMap<&str, String> = BTreeMap::from([
        ("ANTHROPIC_API_KEY", "sk-ant-test".to_owned()),
        ("PROJ_CAPABILITIES", r#"["workspace"]"#.to_owned()),
        ("PROJ_MAX_BUDGET_USD", "2500000".to_owned()),
    ]);
    let res = handle_request(
        &api_cfg,
        &req_for("claude-api"),
        &|k| env_api.get(k).cloned(),
        0,
    );
    assert_eq!(res.exit_code, EXIT_OK, "diag: {:?}", res.diagnostic);
    let args = std::fs::read_to_string(&seen_args).unwrap();
    assert!(args.contains("--max-budget-usd\n2.5"), "args: {args}");
}

#[test]
fn claude_mode_classifies_error_max_budget_usd_as_budget_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let claude_bin = dir.path().join("fake-claude-over-budget");
    burrow_test::executable(
        &claude_bin,
        "#!/bin/sh\nprintf '{\"type\":\"result\",\"subtype\":\"error_max_budget_usd\",\"is_error\":true,\"session_id\":\"s-cap\",\"total_cost_usd\":3.01}\\n'\nexit 1\n",
    );
    let mut cfg = sample_config(Mode::Claude);
    cfg.program = Some(claude_bin);
    let env_map: BTreeMap<&str, String> = BTreeMap::from([
        ("CLAUDE_CODE_OAUTH_TOKEN", "test-oauth-token".to_owned()),
        ("PROJ_CAPABILITIES", r#"["workspace"]"#.to_owned()),
        ("PROJ_MAX_BUDGET_USD", "3000000".to_owned()),
    ]);
    let req = Request {
        contract: conary_core::plugin::CONTRACT.into(),
        task: Task::Job {
            repo: "owner/repo".into(),
            workdir: dir.path().to_string_lossy().into_owned(),
            prompt: "Over budget.".into(),
            model: None,
            effort: None,
        },
        execution: Some(Execution {
            choice: Some(Choice {
                engine: "claude".into(),
                model: Some("test-model-a".into()),
                effort: Some("medium".into()),
            }),
            context: Context::Fresh,
        }),
        negotiated: None,
    };
    let res = handle_request(&cfg, &req, &|k| env_map.get(k).cloned(), 0);
    assert_eq!(res.exit_code, EXIT_REFUSED_USAGE);
    let diag = res.diagnostic.expect("refusal diagnostic");
    match diag {
        DiagnosticEvent::Refusal { refusal, .. } => {
            assert_eq!(refusal.kind, RefusalKind::BudgetExhausted);
        }
        other => panic!("expected Refusal(BudgetExhausted), got {other:?}"),
    }
}
