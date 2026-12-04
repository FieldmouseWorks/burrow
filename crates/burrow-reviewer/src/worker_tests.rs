use super::*;
use crate::answer::{Finding, Severity};
use burrow_producer::egress::{Dial, Gate};
use conary_core::plugin::Executed;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

fn sample_spec() -> Spec {
    Spec {
        engine: "antigravity".into(),
        repo: "acme/widget".into(),
        prompt: "Review PR.".into(),
        model: Some("model-x".into()),
        effort: Some("high".into()),
    }
}

fn clean_answer_json() -> String {
    serde_json::to_string(&Answer {
        findings: vec![],
        summary: "Looks clean.".into(),
    })
    .unwrap()
}

struct FakeResp<'a> {
    contract: &'a str,
    engine: &'a str,
    session: Option<&'a str>,
    context: Context,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    next: Next,
    summary: String,
}

fn make_response(spec: FakeResp<'_>) -> Vec<u8> {
    serde_json::to_vec(&Response {
        contract: spec.contract.into(),
        by: Identity {
            engine: spec.engine.into(),
            session: spec.session.map(str::to_owned),
        },
        execution: Some(Executed {
            model: spec.model.map(str::to_owned),
            effort: spec.effort.map(str::to_owned),
            context: spec.context,
        }),
        answer: PluginAnswer::Job {
            summary: spec.summary,
            next: spec.next,
        },
    })
    .unwrap()
}

#[test]
fn looked_rejects_bad_provenance_and_bad_answers() {
    let spec = sample_spec();
    let ok = clean_answer_json();
    let base = || FakeResp {
        contract: CONTRACT,
        engine: "antigravity",
        session: Some("s1"),
        context: Context::Fresh,
        model: Some("model-x"),
        effort: Some("high"),
        next: Next::Done,
        summary: ok.clone(),
    };

    assert!(
        looked(
            &make_response(FakeResp {
                contract: "conary-plugin/v4",
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                engine: "other",
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                session: Some("   "),
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                context: Context::Continue {
                    session: "s1".into()
                },
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                model: Some("wrong-model"),
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                effort: Some("low"),
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                next: Next::Ask {
                    question: "q".into(),
                    default: "a".into(),
                    one_way: false
                },
                ..base()
            }),
            &spec
        )
        .is_err()
    );
    assert!(
        looked(
            &make_response(FakeResp {
                summary: "not json".into(),
                ..base()
            }),
            &spec
        )
        .is_err()
    );
}

#[test]
fn holds_login_catches_leaks_across_summary_and_all_finding_fields() {
    let token = "secret-token-abcdefghijklmnopqrstuvwxyz-012345";
    let leak_slice = &token[4..28];

    let base_finding = || Finding {
        path: "src/lib.rs".into(),
        line: Some(12),
        severity: Severity::P1,
        title: "Bug here".into(),
        body: "Breaks invariant".into(),
        covers: "Fix the bug".into(),
    };

    let clean = Answer {
        findings: vec![base_finding()],
        summary: "Clean summary".into(),
    };
    assert!(holds_login(&clean, token).is_none());

    let summary_leak = Answer {
        findings: vec![],
        summary: format!("Quoted {leak_slice} here"),
    };
    assert!(holds_login(&summary_leak, token).is_some());

    let mut f1 = base_finding();
    f1.path = format!("dir/{leak_slice}");
    assert!(
        holds_login(
            &Answer {
                findings: vec![f1],
                summary: "ok".into()
            },
            token
        )
        .is_some()
    );

    let mut f2 = base_finding();
    f2.title = format!("Leak {leak_slice}");
    assert!(
        holds_login(
            &Answer {
                findings: vec![f2],
                summary: "ok".into()
            },
            token
        )
        .is_some()
    );

    let mut f3 = base_finding();
    f3.body = format!("Leak {leak_slice}");
    assert!(
        holds_login(
            &Answer {
                findings: vec![f3],
                summary: "ok".into()
            },
            token
        )
        .is_some()
    );

    let mut f4 = base_finding();
    f4.covers = format!("Leak {leak_slice}");
    assert!(
        holds_login(
            &Answer {
                findings: vec![f4],
                summary: "ok".into()
            },
            token
        )
        .is_some()
    );
}

fn test_base_finding() -> Finding {
    Finding {
        path: "src/lib.rs".into(),
        line: Some(12),
        severity: Severity::P1,
        title: "Bug here".into(),
        body: "Breaks invariant".into(),
        covers: "Fix the bug".into(),
    }
}

#[test]
fn holds_login_catches_token_split_across_fields() {
    let token = "secret-token-abcdefghijklmnopqrstuvwxyz-012345";
    let slice = &token[13..37]; // "abcdefghijklmnopqrstuvwx" (24 chars)
    let base_finding = test_base_finding;

    // 1. Split across title and body (12 + 12 chars, each < 24).
    let mut f_tb = base_finding();
    f_tb.title = slice[..12].into();
    f_tb.body = slice[12..].into();
    assert!(
        holds_login(
            &Answer {
                findings: vec![f_tb],
                summary: "Clean summary".into(),
            },
            token,
        )
        .is_some()
    );

    // 2. Split across summary and finding[0].title with finding[0].path in between.
    let mut f_st = base_finding();
    f_st.title = format!("{} issue", &slice[12..]);
    assert!(
        holds_login(
            &Answer {
                findings: vec![f_st],
                summary: format!("Check {}", &slice[..12]),
            },
            token,
        )
        .is_some()
    );

    // 3. Split across 4 fields out-of-order with surrounding prose (6 + 6 + 6 + 6).
    let mut f_oob = base_finding();
    f_oob.title = format!("Note: {}.", &slice[6..12]);
    f_oob.body = format!("Note: {}.", &slice[12..18]);
    f_oob.covers = format!("Note: {}.", &slice[0..6]);
    assert!(
        holds_login(
            &Answer {
                findings: vec![f_oob],
                summary: format!("Note: {}.", &slice[18..24]),
            },
            token,
        )
        .is_some()
    );

    // 4. Split into 4-char chunks across 6 findings' titles.
    let chunked_findings: Vec<Finding> = (0..6)
        .map(|i| {
            let mut f = base_finding();
            f.path = format!("src/f{i}.rs");
            f.title = slice[i * 4..(i + 1) * 4].into();
            f
        })
        .collect();
    assert!(
        holds_login(
            &Answer {
                findings: chunked_findings,
                summary: "Clean summary".into(),
            },
            token,
        )
        .is_some()
    );
}

#[test]
fn holds_login_catches_whitespace_and_json_secret_splits() {
    let token = "secret-token-abcdefghijklmnopqrstuvwxyz-012345";
    let slice = &token[13..37]; // "abcdefghijklmnopqrstuvwx" (24 chars)
    let base_finding = test_base_finding;
    let mut f_ws_inner = base_finding();
    f_ws_inner.body = format!("prefix\n  {}\t  {}  ", &slice[..12], &slice[12..]);
    assert!(
        holds_login(
            &Answer {
                findings: vec![f_ws_inner],
                summary: "Clean summary".into(),
            },
            token,
        )
        .is_some()
    );

    let mut f_ws_cross = base_finding();
    f_ws_cross.title = format!("{} ", &slice[..12]);
    f_ws_cross.body = format!("\n {}", &slice[12..]);
    assert!(
        holds_login(
            &Answer {
                findings: vec![f_ws_cross],
                summary: "Clean summary".into(),
            },
            token,
        )
        .is_some()
    );

    // 6. JSON credential with escaped slash (\/) split across fields after decoding.
    let json_cred = r#"{"access_token":"ya29.abc\/defghijklmnopqrstuvwxyz012345"}"#;
    let decoded_slice = "ya29.abc/defghijklmnopqr";
    let mut f_json = base_finding();
    f_json.title = format!("Token prefix {}", &decoded_slice[..12]);
    f_json.body = format!("{} suffix", &decoded_slice[12..]);
    assert!(
        holds_login(
            &Answer {
                findings: vec![f_json],
                summary: "Clean summary".into(),
            },
            json_cred,
        )
        .is_some()
    );
}

#[test]
fn holds_login_allows_shared_prefixes_and_unrelated_json_keys() {
    let base_finding = || Finding {
        path: "src/lib.rs".into(),
        line: Some(12),
        severity: Severity::P1,
        title: "Bug here".into(),
        body: "Breaks invariant".into(),
        covers: "Fix the bug".into(),
    };

    let oauth_token = "sk-ant-oat01-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    assert!(
        holds_login(
            &Answer {
                findings: vec![base_finding()],
                summary: "it uses sk-ant-oat01- tokens".into(),
            },
            oauth_token,
        )
        .is_none()
    );

    let json_cred = r#"{"access_token":"ya29.super-secret-value-9876543210","refresh_token":"1//0g-refresh-secret-value-987654","token_type":"Bearer"}"#;
    assert!(
        holds_login(
            &Answer {
                findings: vec![base_finding()],
                summary: "Check access_token, refresh_token, token_type Bearer scrubbing.".into(),
            },
            json_cred,
        )
        .is_none()
    );
}

fn setup_fake_plugin(tmp: &Path) -> (PathBuf, PathBuf) {
    let plugin = tmp.join("fake-plugin");
    let seen_env = tmp.join("seen.txt");
    let ok_resp = tmp.join("ok.resp");
    let leak_resp = tmp.join("leak.resp");
    let mk = |summary: &str| {
        make_response(FakeResp {
            contract: CONTRACT,
            engine: "antigravity",
            session: Some("sess-1"),
            context: Context::Fresh,
            model: Some("model-x"),
            effort: Some("high"),
            next: Next::Done,
            summary: serde_json::to_string(&Answer {
                findings: vec![],
                summary: summary.into(),
            })
            .unwrap(),
        })
    };
    fs::write(&ok_resp, mk("CLEAN")).unwrap();
    fs::write(&leak_resp, mk("secret-token-0123456789abcdef")).unwrap();
    let script = format!(
        r#"#!/bin/sh
set -eu
req="$(cat)"
{{
  echo "PWD=$PWD"
  echo "JUDGE_DIR=${{BURROW_JUDGE_DIR:-}}"
  echo "HAS_J_SCHEMA=$([ -n "${{BURROW_JUDGE_JSON_SCHEMA:-}}" ] && echo yes || echo no)"
  echo "HAS_A_SCHEMA=$([ -n "${{BURROW_ANTIGRAVITY_JSON_SCHEMA:-}}" ] && echo yes || echo no)"
  echo "HAS_PROXY=$([ -n "${{HTTPS_PROXY:-}}" ] && echo yes || echo no)"
  echo "CRED=${{FAKE_CRED:-}}"
  echo "REQ=$req"
}} > {seen}
case "${{FAKE_CRED:-}}" in
  *leak-now*) cat {leak} ;;
  *) cat {ok} ;;
esac
"#,
        seen = seen_env.display(),
        leak = leak_resp.display(),
        ok = ok_resp.display()
    );
    burrow_test::executable(&plugin, script);
    (plugin, seen_env)
}

#[test]
fn worker_look_bridges_gate_sets_env_and_refuses_token_leak() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("look");
    let tree = dir.join(TREE);
    let home = tmp.path().join("home");
    fs::create_dir_all(&tree).unwrap();
    fs::create_dir_all(&home).unwrap();

    let (plugin, seen_env) = setup_fake_plugin(tmp.path());

    let spec = sample_spec();
    fs::write(dir.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
    let ans_path = dir.join(ANSWER);
    fs::write(&ans_path, b"").unwrap();
    fs::set_permissions(&ans_path, fs::Permissions::from_mode(0o660)).unwrap();

    let echo_dial: Dial = Arc::new(|_host: &str| {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 64];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"ok");
            }
        });
        TcpStream::connect(addr)
    });
    let _gate = Gate::open(&dir.join(GATE), &["api.example.com".into()], echo_dial).unwrap();

    let mut engines = BTreeMap::new();
    engines.insert(
        "antigravity".into(),
        EngineConfig {
            plugin: plugin.clone(),
            unit: "autoland-reviewer-look-antigravity".into(),
            credential: "reviewer-login-antigravity".into(),
            credential_env: "FAKE_CRED".into(),
            hosts: vec!["api.example.com".into()],
        },
    );

    // 1. Clean run writes ANSWER in place and passes expected env & tree cwd.
    let worker = Worker {
        engines: engines.clone(),
        dir: dir.clone(),
        home: home.clone(),
        read_credential: Box::new(|_| Ok(b"good-login-token-without-leaks-here".to_vec())),
    };
    worker.look().unwrap();
    let recorded = fs::read_to_string(&seen_env).unwrap();
    assert!(recorded.contains(&format!("PWD={}", tree.display())));
    assert!(recorded.contains(&format!("JUDGE_DIR={}", tree.display())));
    assert!(recorded.contains("HAS_J_SCHEMA=yes"));
    assert!(recorded.contains("HAS_A_SCHEMA=yes"));
    assert!(recorded.contains("HAS_PROXY=yes"));
    assert!(recorded.contains("CRED=good-login-token-without-leaks-here"));

    let saved = Looked::read(&fs::read(&ans_path).unwrap()).unwrap();
    assert_eq!(saved.engine, "antigravity");
    assert_eq!(saved.session, "sess-1");
    assert_eq!(saved.model.as_deref(), Some("model-x"));

    // 2. Token leak fails closed and leaves ANSWER untouched/empty if cleared.
    fs::write(&ans_path, b"").unwrap();
    let leak_worker = Worker {
        engines,
        dir,
        home,
        read_credential: Box::new(|_| Ok(b"leak-now-secret-token-0123456789abcdef".to_vec())),
    };
    let err = leak_worker.look().unwrap_err();
    assert!(err.to_string().contains("quoted its own login"));
    assert!(fs::read(&ans_path).unwrap().is_empty());
}

#[test]
fn looked_handles_engine_default_model_and_rejects_bad_reported_models() {
    let spec = Spec {
        engine: "claude".into(),
        repo: "acme/widget".into(),
        prompt: "Review PR.".into(),
        model: None,
        effort: None,
    };
    let req = plugin_request(&spec, Path::new("/tmp/tree"));
    assert!(req.negotiated.unwrap().offers.models.is_empty());

    let ok = clean_answer_json();
    let base = || FakeResp {
        contract: CONTRACT,
        engine: "claude",
        session: Some("s1"),
        context: Context::Fresh,
        model: None,
        effort: None,
        next: Next::Done,
        summary: ok.clone(),
    };

    // Accepts Executed { model: None } when spec.model is None.
    let res_none = looked(&make_response(base()), &spec).unwrap();
    assert_eq!(res_none.model, None);

    // Accepts Executed { model: Some("default-m") } when spec.model is None.
    let res_some = looked(
        &make_response(FakeResp {
            model: Some("default-m"),
            ..base()
        }),
        &spec,
    )
    .unwrap();
    assert_eq!(res_some.model.as_deref(), Some("default-m"));

    // Rejects blank, malformed model IDs, and effort reported without a model.
    for bad in [
        FakeResp {
            model: Some("   "),
            ..base()
        },
        FakeResp {
            model: Some("bad model!"),
            ..base()
        },
        FakeResp {
            model: None,
            effort: Some("high"),
            ..base()
        },
    ] {
        assert!(looked(&make_response(bad), &spec).is_err());
    }
}

#[test]
fn worker_look_reports_usage_refusal_on_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("look");
    let tree = dir.join(TREE);
    let home = tmp.path().join("home");
    fs::create_dir_all(&tree).unwrap();
    fs::create_dir_all(&home).unwrap();

    let plugin = tmp.path().join("usage-refusing-plugin");
    burrow_test::executable(&plugin, "#!/bin/sh\ncat >/dev/null\nexit 2\n");

    let spec = Spec {
        engine: "claude".into(),
        repo: "acme/widget".into(),
        prompt: "Review PR.".into(),
        model: None,
        effort: None,
    };
    fs::write(dir.join(SPEC), serde_json::to_vec(&spec).unwrap()).unwrap();
    fs::write(dir.join(ANSWER), b"").unwrap();

    let echo_dial: Dial = Arc::new(|_host: &str| {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        std::thread::spawn(move || {
            let _ = listener.accept();
        });
        TcpStream::connect(addr)
    });
    let _gate = Gate::open(&dir.join(GATE), &["api.example.com".into()], echo_dial).unwrap();

    let mut engines = BTreeMap::new();
    engines.insert(
        "claude".into(),
        EngineConfig {
            plugin,
            unit: "autoland-reviewer-look-claude".into(),
            credential: "reviewer-login-claude".into(),
            credential_env: "FAKE_CRED".into(),
            hosts: vec!["api.example.com".into()],
        },
    );
    let worker = Worker {
        engines,
        dir,
        home,
        read_credential: Box::new(|_| Ok(b"token".to_vec())),
    };
    assert!(matches!(
        worker.look(),
        Err(LookError::UsageRefused(msg)) if msg.contains("claude")
    ));
}
