use super::*;
use serde_json::json;

#[test]
fn config_covers_and_prioritizes_repos_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("cfg.json");
    std::fs::write(
        &cfg_path,
        json!({
            "socket": "/tmp/rev.sock",
            "controller": "conary-flow",
            "pipeline": "/tmp/pipeline.json",
            "settings": { "overlay": dir.path().join("overlay.json") },
            "flow": dir.path().join("flow"),
            "role": "review",
            "owner": "Sam",
            "account_id": 123458,
            "repos": ["Sam/Reviewed"],
            "lead_repos": ["Sam/Reviewed"],
            "pipeline_repos": ["Sam/Pipe"],
            "gh": "/bin/gh",
            "git": "/bin/git",
            "github": "https://github.com",
            "state": dir.path().join("state"),
            "systemctl": "/bin/systemctl",
            "timeout": 1800,
            "parallel": 2,
            "skip_paths": [],
            "engines": {}
        })
        .to_string(),
    )
    .unwrap();
    let cfg = Config::read(&cfg_path).unwrap();
    assert!(cfg.covers("sam/reviewed"));
    assert!(!cfg.covers("sam/other"));
    assert_eq!(cfg.priority("sam/reviewed"), 0);
    assert_eq!(cfg.priority("SAM/pipe"), 1);
    assert_eq!(cfg.priority("sam/other"), 2);
}

#[test]
fn flow_accounts_require_conary_adapter_and_self_account_id() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sam")).unwrap();
    let path = dir.path().join("sam/r.json");

    std::fs::write(
        &path,
        json!({
            "trusted_authors": [{"login": "sam", "id": 10}],
            "settings": {
                "review_adapter": "conary",
                "review_authors": [{"login": "sams-reviewer[bot]", "id": 101}],
                "flow_authors": [{"login": "sams-steward[bot]", "id": 100}]
            }
        })
        .to_string(),
    )
    .unwrap();
    let acc = FlowAccounts::read(dir.path(), "Sam/R", 101).unwrap();
    assert!(acc.is_reviewer(101));
    assert!(!acc.is_reviewer(10));
    assert!(acc.is_trusted_reply(10));
    assert!(acc.is_trusted_reply(100));
    assert!(acc.is_trusted_reply(101));
    assert!(!acc.is_trusted_reply(999));

    assert!(FlowAccounts::read(dir.path(), "Sam/R", 999).is_err());

    std::fs::write(
        &path,
        json!({
            "trusted_authors": [],
            "settings": {
                "review_adapter": "custom",
                "review_authors": [{"login": "sams-reviewer[bot]", "id": 101}],
                "flow_authors": []
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(FlowAccounts::read(dir.path(), "Sam/R", 101).is_err());
}
