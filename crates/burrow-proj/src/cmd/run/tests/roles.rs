//! A job starts only as a known role: one burrow-settings' registry has, or
//! one this machine's flake declares. A run started by hand with no
//! `--role` is the registry's `manual`, admitted as the manual work it is,
//! or as its automated parent's when a job starts it.

use super::*;
use burrow_settings::registry::MANUAL;

/// proj in `tmp`, with project `p`, whose turns launch as nothing does,
/// on a machine whose flake declares `career-drift`.
fn declaring(tmp: &std::path::Path) -> crate::config::Config {
    let mut cfg = keyed(tmp, "not-found");
    cfg.tools.systemd_run = "true".into();
    fs::create_dir_all(tmp.join("projects/p")).unwrap();
    cfg.settings.get_or_insert_with(Default::default).host_roles = vec!["career-drift".into()];
    cfg
}

/// The jobs proj made in `cfg`, by id.
fn made(cfg: &crate::config::Config) -> Vec<String> {
    let mut ids: Vec<String> = match fs::read_dir(&cfg.jobs) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect(),
        Err(_) => Vec::new(),
    };
    ids.sort();
    ids
}

#[test]
fn an_unknown_role_starts_nothing_and_the_refusal_names_the_known_ones() {
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = declaring(tmp.path());
    for typo in ["reveiw", "career_drift", "Fix", "inbox"] {
        let new = New {
            role: Some(typo.into()),
            local_work: true,
            ..New::default()
        };
        let fail = start_job(&cfg, &new, "p", "task").unwrap_err();
        assert_eq!(fail.code, 2, "{typo}: {:?}", fail.say);
        let said = fail.say.unwrap();
        assert!(
            said.starts_with(&format!("proj run --role: unknown role {typo:?}: ")),
            "{said}"
        );
        for e in burrow_settings::registry::REGISTRY {
            assert!(said.contains(e.name), "{said} names {}", e.name);
        }
        assert!(said.contains("(career-drift; "), "{said}");
        assert!(made(&cfg).is_empty(), "{typo} made a job");
    }
    // A registered role, and the flake's own, start.
    for role in ["fix", "career-drift", MANUAL] {
        let new = New {
            role: Some(role.into()),
            local_work: true,
            ..New::default()
        };
        let id = start_job(&cfg, &new, "p", "task").unwrap();
        let request = crate::job::Request::load(&Job::new(&cfg, &id)).unwrap();
        assert_eq!(request.role.as_deref(), Some(role));
    }
    // With no settings, the registry's alone are known.
    let mut bare = cfg.clone();
    bare.settings = None;
    let new = New {
        role: Some("career-drift".into()),
        local_work: true,
        ..New::default()
    };
    let fail = start_job(&bare, &new, "p", "task").unwrap_err();
    assert_eq!(fail.code, 2);
    assert!(fail.say.unwrap().contains("flake (none; "));
}

// A bare run is the manual role's, and its admission is the one a run
// with no role had: manual by hand, automated from an automated job. A
// unit can't name it to pass as work someone started by hand. In child
// processes, so neither the test runner's systemd unit nor its job counts.
#[test]
fn a_bare_run_is_manual_work_and_admitted_as_its_starter_is() {
    const CHILD: &str = "PROJ_MANUAL_ROLE_TEST";
    if let Ok(context) = std::env::var(CHILD) {
        let tmp = std::path::PathBuf::from(std::env::var("PROJ_MANUAL_ROLE_DIR").unwrap());
        let cfg = declaring(&tmp);
        let args = |flags: &[&str]| -> Vec<String> {
            flags
                .iter()
                .copied()
                .chain(["--local-work", "p", "task"])
                .map(str::to_owned)
                .collect()
        };
        match context.as_str() {
            "shell" | "job" => {
                let before = made(&cfg);
                run(&cfg, false, &args(&[])).unwrap();
                let after = made(&cfg);
                let id = after.iter().find(|id| !before.contains(id)).unwrap();
                let request = crate::job::Request::load(&Job::new(&cfg, id)).unwrap();
                assert_eq!(request.role.as_deref(), Some(MANUAL));
                let automated = crate::policy::automated_parent(&cfg, id);
                assert_eq!(automated, context == "job", "{context}: {id}");
            }
            _ => {
                let unit = ["--key", "manual/1", "--join"];
                let fail = run(
                    &cfg,
                    false,
                    &args(&[&["--role", MANUAL][..], &unit].concat()),
                )
                .unwrap_err();
                assert_eq!(fail.code, 2);
                assert_eq!(
                    fail.say.as_deref(),
                    Some(
                        "proj run from a machine unit can't be --role manual: a unit's work is the machine's"
                    )
                );
                let fail = run(&cfg, false, &args(&unit)).unwrap_err();
                assert_eq!(
                    fail.say.as_deref(),
                    Some("proj run from a machine unit needs --role NAME")
                );
                // The flake's own role is a unit's to start.
                run(
                    &cfg,
                    false,
                    &args(&[&["--role", "career-drift"][..], &unit].concat()),
                )
                .unwrap();
            }
        }
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = declaring(tmp.path());
    // The parent a job's own run is started from: automated work.
    let parent = Job::new(&cfg, "p-parent");
    fs::create_dir_all(&parent.dir).unwrap();
    crate::policy::bind(
        &parent,
        crate::policy::Identity::Local,
        crate::policy::Kind::Automated,
    )
    .unwrap();
    for context in ["shell", "job", "unit"] {
        let mut child = burrow_test::command(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "cmd::run::tests::roles::a_bare_run_is_manual_work_and_admitted_as_its_starter_is",
                "--nocapture",
            ])
            .env(CHILD, context)
            .env("PROJ_MANUAL_ROLE_DIR", tmp.path())
            .env_remove("INVOCATION_ID")
            .env_remove("SYSTEMD_EXEC_PID")
            .env_remove("PROJ_JOB");
        match context {
            "job" => {
                child.env("PROJ_JOB", "p-parent");
            }
            "unit" => {
                child
                    .env("INVOCATION_ID", "0123456789abcdef0123456789abcdef")
                    .env("SYSTEMD_EXEC_PID", "123");
            }
            _ => {}
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{context}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
