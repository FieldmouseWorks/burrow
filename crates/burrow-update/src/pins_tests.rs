//! Pin validation, Nix 2.34 multi-target parsing, and end-to-end bump pin
//! regeneration tests (`pins.rs`).

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use burrow_github::fake::{Fake, ok};
use serde_json::json;

use super::*;
use crate::VERDICT;
use crate::run::once;
use crate::testing::{BRANCH, Machine, checked, listed, lock, sha, takes_labels, train};

fn pin_machine(train_mode: bool) -> Machine {
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a')), ("burrow", &sha('b'))]);
    m.cfg.train = train_mode.then(train);
    m.cfg.checks = vec!["pins".into()];
    m.cfg.pins = BTreeMap::from([("tests/secrets.json".into(), "pins.secrets".into())]);
    // Put an initial pin matching main on main so baseline main passes pin-check.
    fs::write(m.home("pin-input-pins.secrets"), "burrow").unwrap();
    fs::write(
        m.home("pin-check"),
        "pins tests/secrets.json pins.secrets\n",
    )
    .unwrap();
    let initial_pin = format!("pins.secrets:{}", sha('b'));
    m.landed("tests/secrets.json", &initial_pin);
    m.at_main();
    if !train_mode {
        let sys = crate::running::build(&m.cfg).unwrap();
        m.runs(&sys);
    }
    fs::remove_file(m.home("nix.log")).unwrap_or_default();
    let _ = fs::remove_file(m.path("calls"));
    m
}

fn no_open_prs() -> Fake {
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(200, json!([]), &[])],
    );
    gh.on(
        "POST",
        "repos/sam/homelab/pulls",
        vec![ok(
            201,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    gh
}

fn open_red(head: &str) -> Fake {
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(
            200,
            listed(&[(8, head.into(), json!("sam/homelab"))]),
            &[],
        )],
    );
    let red = json!({"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "FAILURE"});
    gh.on(
        "POST",
        "graphql",
        vec![
            ok(200, checked(head, std::slice::from_ref(&red), false), &[]),
            ok(200, checked(head, &[red], false), &[]),
        ],
    );
    gh.on(
        "PATCH",
        "repos/sam/homelab/pulls/8",
        vec![ok(
            200,
            json!({"html_url": "https://github.com/sam/homelab/pull/8"}),
            &[],
        )],
    );
    gh
}

#[test]
fn validates_pin_paths_and_outputs() {
    for (path, out) in [
        ("tests/secrets.json", "pins.secrets"),
        ("pins.txt", "legacyPackages.x86_64-linux.pins.secrets"),
        ("a/b/c.json", "packages.x86_64-linux.my-pin_1"),
        ("out.json", "pins.multi^out"),
    ] {
        validate_entry(path, out, Some("claude-code.json")).expect(path);
    }

    for bad_path in [
        "",
        "/abs.json",
        "tests/",
        "tests//secrets.json",
        ".",
        "./tests/secrets.json",
        "tests/./secrets.json",
        "..",
        "../secrets.json",
        "tests/../secrets.json",
        ".git",
        ".git/config",
        "sub/.git/config",
        "flake.lock",
        "claude-code.json",
        "tests/\nsecrets.json",
        "tests/\x1bsecrets.json",
    ] {
        assert!(
            validate_entry(bad_path, "pins.secrets", Some("claude-code.json")).is_err(),
            "accepted bad path {bad_path:?}"
        );
    }

    for bad_out in [
        "",
        "-option",
        "pins.a b",
        "pins.a\tb",
        "pins.a\nb",
        "pins.a#b",
        "pins.\x1ba",
    ] {
        assert!(
            validate_entry("tests/secrets.json", bad_out, None).is_err(),
            "accepted bad output {bad_out:?}"
        );
    }
}

#[test]
fn parses_nix_build_json_including_nix_234_quadratic_duplicates() {
    let one = r#"[{"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}}]"#;
    assert_eq!(
        parse_built_paths(one, 1).unwrap(),
        vec![PathBuf::from("/nix/store/a")]
    );

    let plain =
        r#"["/nix/store/plain",{"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}}]"#;
    assert_eq!(
        parse_built_paths(plain, 2).unwrap(),
        vec![
            PathBuf::from("/nix/store/plain"),
            PathBuf::from("/nix/store/a")
        ]
    );

    // Nix 2.34 emits m^2 copies when m distinct attributes yield the same output path.
    let quad = r#"[
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/b.drv","outputs":{"out":"/nix/store/b"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/c.drv","outputs":{"out":"/nix/store/c"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}},
      {"drvPath":"/nix/store/a.drv","outputs":{"out":"/nix/store/a"}}
    ]"#;
    assert_eq!(
        parse_built_paths(quad, 5).unwrap(),
        vec![
            PathBuf::from("/nix/store/a"),
            PathBuf::from("/nix/store/b"),
            PathBuf::from("/nix/store/a"),
            PathBuf::from("/nix/store/c"),
            PathBuf::from("/nix/store/a"),
        ]
    );

    let multi = r#"[{"drvPath":"/nix/store/m.drv","outputs":{"out":"/nix/store/m","dev":"/nix/store/m-dev"}}]"#;
    assert!(
        parse_built_paths(multi, 1)
            .unwrap_err()
            .contains("expected 1 output")
    );
    assert!(parse_built_paths(one, 2).is_err());
    assert!(parse_built_paths("not json", 1).is_err());
}

#[test]
fn train_bump_regenerates_changed_pin_once_amends_commit_and_opens_pr() {
    let mut m = pin_machine(true);
    // Two pin paths sharing one output plus a second output in a nested dir:
    // still only one `nix build --json` call with deduplicated outputs.
    m.cfg
        .pins
        .insert("tests/copy.json".into(), "pins.secrets".into());
    m.cfg
        .pins
        .insert("tests/nested/other.json".into(), "pins.other".into());
    fs::write(m.home("pin-static-pins.other"), "static-other\n").unwrap();

    m.upstream("burrow", &sha('d'));
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), 0);

    let pr_head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    let main = m.main();
    let changed_files = m.origin(&["diff", "--name-only", &format!("{main}..{pr_head}")]);
    let mut files: Vec<&str> = changed_files.lines().collect();
    files.sort_unstable();
    assert_eq!(
        files,
        [
            "flake.lock",
            "tests/copy.json",
            "tests/nested/other.json",
            "tests/secrets.json"
        ]
    );
    assert_eq!(
        m.origin(&["show", &format!("{pr_head}:tests/secrets.json")]),
        format!("pins.secrets:{}", sha('d'))
    );
    assert_eq!(
        m.origin(&["show", &format!("{pr_head}:tests/copy.json")]),
        format!("pins.secrets:{}", sha('d'))
    );
    assert_eq!(
        m.origin(&["show", &format!("{pr_head}:tests/nested/other.json")]),
        "static-other"
    );

    let msg = m.origin(&["log", "-1", "--format=%B", &pr_head]);
    assert!(
        msg.starts_with("deps: update burrow bbbbbbb -> ddddddd\n\n"),
        "{msg}"
    );
    assert!(
        msg.contains(
            "Regenerated pins: tests/copy.json, tests/nested/other.json, tests/secrets.json."
        ),
        "{msg}"
    );
    let pr_body = gh
        .asked("POST")
        .into_iter()
        .find(|(_, p, _, _)| p == "repos/sam/homelab/pulls")
        .unwrap()
        .2
        .as_ref()
        .unwrap()["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        pr_body.contains(
            "Regenerated pins: tests/copy.json, tests/nested/other.json, tests/secrets.json."
        ),
        "{pr_body}"
    );

    // One nix build --json invocation with deduplicated targets.
    let nix_log = m.kept("nix.log");
    let json_builds: Vec<&str> = nix_log
        .lines()
        .filter(|l| l.contains("--json") && l.contains("#pins."))
        .collect();
    assert_eq!(json_builds.len(), 1, "{nix_log}");
    assert_eq!(
        json_builds[0].matches("#pins.secrets").count(),
        1,
        "{}",
        json_builds[0]
    );
    assert_eq!(
        json_builds[0].matches("#pins.other").count(),
        1,
        "{}",
        json_builds[0]
    );

    // Temporary out-links dir cleaned up.
    assert!(!links_dir(&m.cfg.work).exists());
    assert!(
        m.did("notices")
            .contains("close pins: Pins regenerated cleanly.")
    );
}

#[test]
fn train_bump_with_unchanged_pin_output_leaves_pin_untouched() {
    let m = pin_machine(true);
    // Only nixpkgs moves; pins.secrets tracks burrow, so output is unchanged.
    m.upstream("nixpkgs", &sha('c'));
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), 0);

    let pr_head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    let main = m.main();
    assert_eq!(
        m.origin(&["diff", "--name-only", &format!("{main}..{pr_head}")]),
        "flake.lock"
    );
    let msg = m.origin(&["log", "-1", "--format=%B", &pr_head]);
    assert!(!msg.contains("Regenerated pins:"), "{msg}");
}

#[test]
fn bare_main_never_regenerates_stale_pins_and_fails_pin_check() {
    let m = pin_machine(true);
    // Corrupt tests/secrets.json on main so it's stale; no upstream moves.
    m.landed("tests/secrets.json", "stale-pin");
    let main_before = m.main();
    fs::write(
        m.home("pin-check"),
        "pins tests/secrets.json pins.secrets\n",
    )
    .unwrap();

    // Even with --force, !self.changed must never amend/rewrite main.
    let mut gh = Fake::default();
    takes_labels(&mut gh);
    gh.on(
        "GET",
        "repos/sam/homelab/pulls?",
        vec![ok(200, json!([]), &[])],
    );
    assert_eq!(once(&m.cfg, &mut gh, true), VERDICT);
    assert_eq!(m.main(), main_before);
    assert!(
        !m.kept("nix.log").contains("#pins."),
        "must not build pins on bare main"
    );
    assert_eq!(m.work(&["show", "HEAD:tests/secrets.json"]), "stale-pin");
    assert!(gh.asked("POST").is_empty(), "no PR opened");
}

#[test]
fn pin_build_failures_handle_verdict_daemon_lost_and_bad_target_types() {
    // 1. Genuine build failure -> VERDICT + dispatch "pins" naming logs/pins.log, no PR.
    let m = pin_machine(true);
    m.upstream("burrow", &sha('d'));
    fs::write(m.home("pins-fails"), "").unwrap();
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), VERDICT);
    assert!(gh.asked("POST").is_empty(), "no PR on pin build failure");
    let proj = m.kept("proj.log");
    assert!(proj.contains("pins.log"), "{proj}");
    assert!(proj.contains("--role update"), "{proj}");
    assert!(m.cfg.state.join("jobs/pins").exists());

    // 2. nix-daemon disconnect -> exit 1 (Interrupted), no dispatch, no PR.
    let m = pin_machine(true);
    m.upstream("burrow", &sha('d'));
    fs::write(m.home("pins-disconnects"), "").unwrap();
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), 1);
    assert_eq!(m.kept("proj.log"), "");
    assert!(gh.asked("POST").is_empty());

    // 3. Directory output -> VERDICT + dispatch "pins", no PR.
    let m = pin_machine(true);
    m.upstream("burrow", &sha('d'));
    fs::write(m.home("pin-dir-pins.secrets"), "").unwrap();
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), VERDICT);
    assert!(gh.asked("POST").is_empty());
    assert!(
        fs::read_to_string(m.cfg.state.join("logs/pins.log"))
            .unwrap()
            .contains("is not a regular file")
    );
    assert!(m.kept("proj.log").contains("pins.log"));

    // 4. Symlink output -> VERDICT + dispatch "pins", no PR.
    let m = pin_machine(true);
    m.upstream("burrow", &sha('d'));
    fs::write(m.home("pin-symlink-pins.secrets"), "").unwrap();
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), VERDICT);
    assert!(gh.asked("POST").is_empty());
    assert!(
        fs::read_to_string(m.cfg.state.join("logs/pins.log"))
            .unwrap()
            .contains("is not a regular file")
    );

    // 5. Multi-output JSON mismatch -> VERDICT + dispatch "pins", no PR.
    let m = pin_machine(true);
    m.upstream("burrow", &sha('d'));
    fs::write(
        m.home("pins-json"),
        r#"[{"drvPath":"/nix/store/x.drv","outputs":{"out":"/nix/store/a","dev":"/nix/store/b"}}]"#,
    )
    .unwrap();
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), VERDICT);
    assert!(gh.asked("POST").is_empty());
    assert!(
        fs::read_to_string(m.cfg.state.join("logs/pins.log"))
            .unwrap()
            .contains("expected 1 output")
    );
}

#[test]
fn kept_bump_recomputes_pins_against_new_main() {
    let mut m = pin_machine(true);
    m.cfg.checks = vec!["pins".into(), "boot".into()];
    m.upstream("burrow", &sha('d'));

    // First VM test ends and main moves on unrelated file while burrow stays at d.
    let next = m.path("next");
    m.git(
        m.dir.path(),
        &[
            "clone",
            "-q",
            m.path("origin.git").to_str().unwrap(),
            "next",
        ],
    );
    fs::write(next.join("system.nix"), "main moved\n").unwrap();
    m.git(&next, &["add", "system.nix"]);
    m.git(&next, &["commit", "-qm", "landed"]);
    fs::write(
        m.home("after-check"),
        format!(
            "rm -f {}\ngit -C {} push -q origin HEAD:main\nprintf {} >{}\n",
            m.home("during-check").display(),
            next.display(),
            sha('e'),
            m.home("upstream-burrow").display()
        ),
    )
    .unwrap();
    // Main moves once both VM tests are building, as they do two at once.
    m.waiting_for_company(30);

    // Main is still live initially, wait: README changed on main -> main deploys first.
    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert!(m.cfg.state.join("kept-bump").exists());
    let new_main = m.main();
    // Both VM tests ran on the bump, two at once, before main moved under it.
    let ran = m.kept("vm-tests");
    assert!(
        ["pins ", "boot "]
            .iter()
            .all(|c| ran.lines().any(|l| l.starts_with(c))),
        "{ran}"
    );

    // Next run brings kept flake.lock (burrow at d) onto new_main, recomputes pins
    // fresh, and passes both VM tests from the memo (pins too!): their
    // derivations are the ones the first run built.
    let before = ran.lines().count();
    assert_eq!(once(&m.cfg, &mut no_open_prs(), false), 0);
    let built: Vec<String> = m
        .kept("vm-tests")
        .lines()
        .skip(before)
        .map(String::from)
        .collect();
    assert!(built.is_empty(), "{built:?}");
    let pr_head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_eq!(m.work(&["rev-parse", "HEAD^"]), new_main);
    assert_eq!(
        m.origin(&["show", &format!("{pr_head}:tests/secrets.json")]),
        format!("pins.secrets:{}", sha('d'))
    );
}

#[test]
fn replaces_uses_amended_tree_with_regenerated_pins() {
    let m = pin_machine(true);
    // Simulate a stuck red PR #8 whose commit only updated flake.lock (stale pin).
    m.origin(&["branch", BRANCH, "main"]);
    let stale_lock = lock(&[("nixpkgs", &sha('a')), ("burrow", &sha('d'))]);
    let red_head = m.pushed("pr", BRANCH, "flake.lock", &stale_lock);
    fs::write(m.cfg.state.join("proposed"), format!("{red_head}\n")).unwrap();
    m.upstream("burrow", &sha('d'));

    // With pin regeneration, HEAD's tree differs from red_head's tree (because
    // tests/secrets.json is now regenerated), so replaces() succeeds and updates #8.
    let mut gh = open_red(&red_head);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let new_head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_ne!(new_head, red_head);
    assert_eq!(
        m.origin(&["show", &format!("{new_head}:tests/secrets.json")]),
        format!("pins.secrets:{}", sha('d'))
    );

    // If #8 is stuck again at new_head (already carrying regenerated pin), holding.
    let mut gh = open_red(&new_head);
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    assert_eq!(m.status()["result"], "held");
}

#[test]
fn non_train_bump_rebuilds_system_after_amending_pins_and_preserves_untested_line() {
    // 1. Non-train bump amending pins rebuilds self.new after amend.
    let m = pin_machine(false);
    m.upstream("burrow", &sha('d'));
    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    let head = m.main();
    assert_eq!(
        fs::read_to_string(m.path("current-system/revision"))
            .unwrap()
            .trim(),
        head,
        "switched toplevel must match the amended commit SHA"
    );
    assert_eq!(
        m.origin(&["show", &format!("{head}:tests/secrets.json")]),
        format!("pins.secrets:{}", sha('d'))
    );
    assert_eq!(m.recorded("deployed"), Some(m.running()));

    // 2. When a VM test fails on main too and a serious CVE is fixed (self.amend),
    // the commit message preserves `Regenerated pins: ...`.
    let m = pin_machine(false);
    m.upstream("burrow", &sha('e'));
    // Make `pins` check pass on `e` by NOT enabling check-fails for pins; add a
    // second check `vm` that fails on both bump and main while `burrow` fixes a CVE.
    let mut m = m;
    m.cfg.checks = vec!["pins".into(), "vm".into()];
    fs::write(m.home("check-breaks"), sha('a')).unwrap();
    fs::write(
        m.path("vulnix-db"),
        format!("{} CVE-2099-0001 openssl 9.8\n", sha('b')),
    )
    .unwrap();
    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    let head = m.main();
    let body = m.origin(&["log", "-1", "--format=%B", &head]);
    assert!(body.contains("CVE-2099-0001 openssl"), "{body}");
    assert!(
        body.contains("Regenerated pins: tests/secrets.json."),
        "{body}"
    );
}

#[test]
fn input_by_input_and_heavy_slot_regenerate_pins() {
    let mut m = pin_machine(true);
    m.cfg.heavy = Some(crate::testing::bin().join("heavy"));
    m.cfg.work_limit = Some(Duration::from_secs(60));
    m.upstream("nixpkgs", &sha('c'));
    m.upstream("burrow", &sha('d'));
    // nixpkgs at c breaks build; input_by_input falls back to burrow at d only.
    fs::write(m.home("build-breaks"), sha('c')).unwrap();

    let mut gh = no_open_prs();
    assert_eq!(once(&m.cfg, &mut gh, false), 0);
    let pr_head = m.origin(&["rev-parse", &format!("refs/heads/{BRANCH}")]);
    assert_eq!(
        m.origin(&["show", &format!("{pr_head}:tests/secrets.json")]),
        format!("pins.secrets:{}", sha('d'))
    );
    assert!(m.kept("nix.log").contains("slot taken"));
}
