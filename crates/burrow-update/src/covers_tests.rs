//! Unit and end-to-end tests for `cn gate-reuse covers` in `burrow-update`
//! (burrow#1686): hit, partial hit + drvPath memo, miss, unknown, malformed
//! JSON, missing/failing `cn`, unconfigured, `--force`, and local bumps.

use std::fs;
use std::path::PathBuf;

use burrow_github::fake::Fake;

use super::*;
use crate::config::Covers;
use crate::run::once;
use crate::testing::{Machine, sha};

const RUN_URL: &str = "https://github.com/sam/homelab/actions/runs/42";

/// Install a stand-in `cn` executable in `m`'s dir and configure `m.cfg.covers`.
fn with_cn(m: &mut Machine, body: &str) -> PathBuf {
    let cn = m.path("bin/cn");
    burrow_test::executable(&cn, body);
    m.cfg.covers = Some(Covers {
        cn: cn.clone(),
        config: m.path("gate-reuse.json"),
        ledger: m.path("ledger"),
        repo: "sam/homelab".into(),
    });
    cn
}

/// Stand-in `cn` script that logs every invocation to `$HOME/cn.log` and
/// executes `reply` with `$checks` set to the `--checks` argument value.
fn cn_script(reply: &str) -> String {
    format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >>"$HOME/cn.log"
checks=
prev=
for arg in "$@"; do
  if [ "$prev" = "--checks" ]; then checks=$arg; fi
  prev=$arg
done
{reply}
"#
    )
}

#[test]
fn parse_answer_accepts_contract_and_fails_closed_on_malformed() {
    assert_eq!(
        parse_answer(format!(r#"{{"evidence":"hit","run":"{RUN_URL}"}}"#).as_bytes()),
        Answer::Hit {
            run: RUN_URL.into()
        }
    );
    assert_eq!(
        parse_answer(b"{\"evidence\":\"hit\",\"run\":\"http://127.0.0.1:8091/r/1\"}\n"),
        Answer::Hit {
            run: "http://127.0.0.1:8091/r/1".into()
        }
    );
    assert_eq!(
        parse_answer(br#"{"evidence":"miss","why":"no passed check run"}"#),
        Answer::Miss {
            why: "no passed check run".into()
        }
    );
    assert_eq!(
        parse_answer(br#"{"evidence":"unknown","why":"GitHub did not answer"}"#),
        Answer::Unknown {
            why: "GitHub did not answer".into()
        }
    );

    for bad in [
        &b""[..],
        b"\n",
        b"not json",
        b"[]",
        b"42",
        b"{}",
        br#"{"evidence":"hit"}"#,
        br#"{"evidence":"hit","run":""}"#,
        br#"{"evidence":"hit","run":"not-a-url"}"#,
        br#"{"evidence":"hit","run":"https://example.org/a b"}"#,
        br#"{"evidence":"hit","run":123}"#,
        br#"{"evidence":"miss"}"#,
        br#"{"evidence":"miss","why":""}"#,
        br#"{"evidence":"unknown"}"#,
        br#"{"evidence":"unknown","why":""}"#,
        br#"{"evidence":"pass","run":"https://example.org/1"}"#,
        b"{\"evidence\":\"hit\",\"run\":\"https://example.org/1\"}\n{\"extra\":true}\n",
        &[0xff, 0xfe],
    ] {
        assert!(
            matches!(parse_answer(bad), Answer::Error(_)),
            "expected Error for {:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn ask_validates_inputs_and_passes_exact_cli_flags() {
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    let cn = with_cn(
        &mut m,
        &cn_script(&format!(
            r#"printf '{{"evidence":"hit","run":"{RUN_URL}"}}\n'"#
        )),
    );
    let covers = m.cfg.covers.clone().unwrap();
    let commit = sha('1');
    let tree = sha('d');

    // Invalid commit/tree/checks fail closed without spawning cn.
    assert!(matches!(
        ask(&m.cfg, &covers, "main", &tree, &["vm".into()]),
        Answer::Error(_)
    ));
    assert!(matches!(
        ask(
            &m.cfg,
            &covers,
            &commit,
            &tree.to_uppercase(),
            &["vm".into()]
        ),
        Answer::Error(_)
    ));
    assert!(matches!(
        ask(&m.cfg, &covers, &commit, &tree, &[]),
        Answer::Error(_)
    ));
    assert!(matches!(
        ask(&m.cfg, &covers, &commit, &tree, &["a,b".into()]),
        Answer::Error(_)
    ));
    assert!(m.kept("cn.log").is_empty());

    // Valid call passes exact CLI arguments and parses hit.
    let ans = ask(
        &m.cfg,
        &covers,
        &commit,
        &tree,
        &["vm".into(), "boot".into()],
    );
    assert_eq!(
        ans,
        Answer::Hit {
            run: RUN_URL.into()
        }
    );
    assert_eq!(
        m.kept("cn.log").trim(),
        format!(
            "gate-reuse covers --config {} --ledger {} --repo sam/homelab --commit {commit} --tree {tree} --checks vm,boot",
            covers.config.display(),
            covers.ledger.display()
        )
    );

    // Missing binary fails closed.
    fs::remove_file(&cn).unwrap();
    assert!(matches!(
        ask(&m.cfg, &covers, &commit, &tree, &["vm".into()]),
        Answer::Error(_)
    ));
}

#[test]
fn hit_skips_covered_checks_and_deploys_main() {
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    m.cfg.checks = vec!["vm".into(), "boot".into()];
    with_cn(
        &mut m,
        &cn_script(&format!(
            r#"printf '{{"evidence":"hit","run":"{RUN_URL}"}}\n'"#
        )),
    );
    fs::write(m.cfg.state.join("clean-vm"), "2\n").unwrap();
    m.landed("system.nix", "v2");

    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    assert_eq!(m.status()["result"], "ok");
    // Single `cn gate-reuse covers` call covering both checks; zero VM tests built.
    assert_eq!(m.kept("cn.log").lines().count(), 1);
    assert!(m.kept("cn.log").contains("--checks vm,boot"));
    assert!(m.kept("vm-tests").is_empty());
    assert!(!m.kept("nix.log").contains("#checks."));
    // Flaky counter untouched on covered skip, and check notices settled.
    assert_eq!(m.recorded("clean-vm").as_deref(), Some("2"));
    assert!(m.did("notices").contains("close check-vm:"));
    assert!(m.did("notices").contains("close check-boot:"));
    assert!(m.did("calls").contains("switch --toplevel"));
    assert!(m.did("calls").contains("confirm "));
}

#[test]
fn partial_hit_skips_covered_and_memoizes_uncovered_by_drv_path() {
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    m.cfg.checks = vec!["vm".into(), "extra".into()];
    // Train attests `vm`, NOT `extra`.
    with_cn(
        &mut m,
        &cn_script(&format!(
            r#"if [ "$checks" = "vm" ]; then
  printf '{{"evidence":"hit","run":"{RUN_URL}"}}\n'
else
  printf '{{"evidence":"miss","why":"check on head: it did not run [\\"extra\\"]"}}\n'
fi"#
        )),
    );
    m.landed("system.nix", "v2");

    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    assert_eq!(m.status()["result"], "ok");
    // `vm` was skipped; `extra` ran locally and was memoized by drvPath.
    let ran = m.kept("vm-tests");
    assert!(
        !ran.contains("vm "),
        "covered check should be skipped: {ran}"
    );
    assert!(ran.contains("extra "), "uncovered check must run: {ran}");
    assert!(
        m.recorded("drv-results")
            .is_some_and(|s| s.contains(" pass ") && s.contains(" extra")),
        "uncovered check must be memoized by drvPath"
    );

    // main moves again with a change that does NOT alter `extra`'s derivation
    // (fake nix hashes only `flake.lock` and `checks/<name>.nix`).
    // `vm` is covered by the train on the new tree, and `extra` reuses its
    // `drvPath` memo without rebuilding.
    fs::remove_file(m.home("vm-tests")).unwrap();
    m.landed("system.nix", "v3");
    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    assert_eq!(m.status()["result"], "ok");
    assert!(
        m.kept("vm-tests").is_empty(),
        "neither covered `vm` nor drvPath-memoized `extra` should rebuild"
    );
}

#[test]
fn miss_unknown_malformed_and_failing_cn_all_fail_closed() {
    let cases: &[(&str, &str, usize)] = &[
        (
            "miss",
            r#"printf '{"evidence":"miss","why":"no passed check run on 1 commits of this tree"}\n'"#,
            1,
        ),
        (
            "unknown",
            r#"printf '{"evidence":"unknown","why":"GitHub did not answer"}\n'"#,
            1,
        ),
        ("malformed", r#"printf '{not valid json\n'"#, 1),
        ("hit-without-run", r#"printf '{"evidence":"hit"}\n'"#, 1),
        (
            "cn-lacks-covers",
            r#"echo "error: unrecognized subcommand 'gate-reuse'" >&2; exit 2"#,
            1,
        ),
    ];
    for (label, reply, want_calls) in cases {
        let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
        m.cfg.checks = vec!["vm".into(), "boot".into()];
        with_cn(&mut m, &cn_script(reply));
        m.landed("system.nix", "v2");

        assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0, "{label}");
        assert_eq!(m.status()["result"], "ok", "{label}");
        assert_eq!(
            m.kept("cn.log").lines().count(),
            *want_calls,
            "{label}: unexpected cn call count: {}",
            m.kept("cn.log")
        );
        let ran = m.kept("vm-tests");
        assert!(
            ran.contains("vm ") && ran.contains("boot "),
            "{label}: both checks must run locally on fail-closed: {ran}"
        );
    }

    // Missing `cn` binary also fails closed and runs checks locally.
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    m.cfg.checks = vec!["vm".into()];
    m.cfg.covers = Some(Covers {
        cn: m.path("bin/no-such-cn"),
        config: m.path("gate-reuse.json"),
        ledger: m.path("ledger"),
        repo: "sam/homelab".into(),
    });
    m.landed("system.nix", "v2");
    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    assert!(m.kept("vm-tests").contains("vm "));
}

#[test]
fn unconfigured_force_and_local_bumps_never_skip_via_covers() {
    // Unconfigured (`covers: None`): runs VM tests locally.
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    m.cfg.checks = vec!["vm".into()];
    m.landed("system.nix", "v2");
    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    assert!(m.kept("vm-tests").contains("vm "));

    // `--force` skips `covers` completely even when configured.
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    m.cfg.checks = vec!["vm".into()];
    with_cn(
        &mut m,
        &cn_script(&format!(
            r#"printf '{{"evidence":"hit","run":"{RUN_URL}"}}\n'"#
        )),
    );
    m.landed("system.nix", "v2");
    assert_eq!(once(&m.cfg, &mut Fake::default(), true), 0);
    assert!(m.kept("cn.log").is_empty(), "--force must not ask covers");
    assert!(m.kept("vm-tests").contains("vm "));

    // Local bump commit (`self.changed == true`): never asks `covers` for an
    // unpushed bump commit, runs VM tests locally.
    let mut m = Machine::running_main(&[("nixpkgs", &sha('a'))]);
    m.cfg.checks = vec!["vm".into()];
    with_cn(
        &mut m,
        &cn_script(&format!(
            r#"printf '{{"evidence":"hit","run":"{RUN_URL}"}}\n'"#
        )),
    );
    m.upstream("nixpkgs", &sha('b'));
    assert_eq!(once(&m.cfg, &mut Fake::default(), false), 0);
    assert!(
        m.kept("cn.log").is_empty(),
        "local bump must not ask covers"
    );
    assert!(m.kept("vm-tests").contains("vm "));
}
