//! Which new tests count as having passed on the old code. Reading a test
//! file isn't running it: a formatter, a lint or a secrets scan reads every
//! file. A check says which tests it runs as its `testFiles`, git glob
//! pathspecs from the repo's root, in the base's flake; one that doesn't
//! say runs every test it reads. A new test passed on the old code only
//! where a check that passed runs it, and one no check here runs is for the
//! gate that does to judge: skipped, which counts for nothing.

use super::{Repo, WANTS_2};
use crate::harness::{read, repo_file, write};

/// The PR every case here makes: a code change, and a new version of the
/// test t reads.
fn vacuous(r: &Repo) -> String {
    r.pr(
        "vacuous",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/want.txt", Some("1\n# also\n")),
        ],
    )
}

/// A PR whose new test passes on the old code too doesn't test its change:
/// red, and it says what to do.
#[test]
fn a_test_that_passes_on_the_old_code_is_red() {
    let r = Repo::new();
    let ran = r.run(&vacuous(&r), "", "");
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert_eq!(ran.result(), "pass");
    assert!(
        ran.out.contains("The new tests pass on the old code"),
        "{}",
        ran.out
    );
    assert_eq!(ran.list("checks"), ["t"]);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);
}

/// The same where t says it runs the test, by any of git's globs.
#[test]
fn a_check_that_says_it_runs_the_test_counts_its_pass() {
    for runs in [
        r#""tests/*.txt""#,
        r#""tests/w?nt.txt""#,
        r#""tests/[vw]ant.txt""#,
    ] {
        let r = Repo::declaring(&format!("{{ testFiles = [ {runs} ]; }}"));
        let ran = r.run(&vacuous(&r), "", "");
        assert_eq!(ran.code, 1, "{runs}: {}", ran.out);
        assert_eq!(ran.result(), "pass", "{runs}: {}", ran.out);
    }
}

/// A file's name is compared as git has it, whatever it holds: a test
/// with quotes, a space and a non-ASCII letter in its name, run by a
/// check that says so or read by one that doesn't, isn't unrun.
#[test]
fn a_test_is_known_by_its_whole_name() {
    for t_extra in ["{ }", r#"{ testFiles = [ "tests/**" ]; }"#] {
        let r = Repo::declaring(t_extra);
        let head = r.pr(
            "named",
            &[
                ("lib.txt", Some("2\n")),
                ("tests/wänt \"q\".txt", Some("x\n")),
            ],
        );
        let ran = r.run(&head, "", "");
        assert_eq!(ran.result(), "pass", "{t_extra}: {}", ran.out);
        assert!(ran.list("unrun").is_empty(), "{t_extra}: {}", ran.out);
    }
}

/// A check that doesn't say runs only the new tests it reads: t reads
/// tests/, so a new test elsewhere is unrun beside one t runs.
#[test]
fn a_check_that_doesnt_say_runs_only_what_it_reads() {
    let r = Repo::new();
    let head = r.pr(
        "mixed",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/want.txt", Some("1\n# also\n")),
            ("docs/tests/x.txt", Some("x\n")),
        ],
    );
    let ran = r.run(&head, "", "");
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "skipped", "{}", ran.out);
    assert_eq!(ran.list("unrun"), ["docs/tests/x.txt"], "{}", ran.out);
}

/// A check that reads the test but runs none, or not that one, says
/// nothing of it: skipped, green, with the test named as unrun.
#[test]
fn a_check_that_doesnt_run_the_test_says_nothing_of_it() {
    for runs in ["[ ]", r#"[ "tests/other/**" "lib.txt" ]"#] {
        let r = Repo::declaring(&format!("{{ testFiles = {runs}; }}"));
        let ran = r.run(&vacuous(&r), "", "");
        assert_eq!(ran.code, 0, "{runs}: {}", ran.out);
        assert_eq!(ran.result(), "skipped", "{runs}: {}", ran.out);
        assert_eq!(ran.list("unrun"), ["tests/want.txt"], "{runs}");
        assert_eq!(ran.list("checks"), ["t"], "{runs}");
        // Flagged on the PR, never quietly green.
        assert!(
            ran.out
                .contains("::warning title=New tests the flake doesn't run::"),
            "{runs}: {}",
            ran.out
        );
        assert!(
            ran.out
                .contains("no check that passed here runs these new tests"),
            "{runs}: {}",
            ran.out
        );
    }
}

/// A check that runs no test still fails on the old code when the new
/// tests break it (a lint that compiles them, say): that counts.
#[test]
fn a_failure_counts_whatever_the_check_runs() {
    let r = Repo::declaring("{ testFiles = [ ]; }");
    let head = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    let ran = r.run(&head, "", WANTS_2);
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "fail", "{}", ran.out);
}

/// A test the check can't evaluate without, on its own expression, counts
/// as read: the new tests/check.nix imports the new tests/helper.nix.
#[test]
fn a_test_the_check_cant_evaluate_without_counts_as_read() {
    let r = Repo::declaring("{ testFiles = [ ]; }");
    let head = r.pr(
        "helper",
        &[
            ("lib.txt", Some("2\n")),
            (
                "tests/check.nix",
                Some("{ drv }: import ./helper.nix { inherit drv; }\n"),
            ),
            (
                "tests/helper.nix",
                Some("{ drv }: drv \"fromtests\" [ ./helper.nix ]\n"),
            ),
        ],
    );
    let ran = r.run(&head, "", "");
    assert_eq!(ran.result(), "pass", "{}", ran.out);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);
    assert!(
        ran.out
            .contains("doesn't evaluate without tests/helper.nix"),
        "{}",
        ran.out
    );
}

/// The checks with no testFiles are probed together: in the tree without
/// each new test, one nix evaluates all of them rather than one nix each,
/// its heap capped as the planner's batches are, and what each reads is
/// what it was apart. Here t (its tests directory)
/// and fromtests (tests/new.txt, through tests/check.nix) both read the new
/// test.
#[test]
fn checks_with_no_testfiles_are_probed_in_one_evaluation() {
    let r = Repo::holding(
        "{ }",
        &[(
            "tests/check.nix",
            "{ drv }: drv \"fromtests\" (if builtins.pathExists ./new.txt then [ ./new.txt ] else [ ])\n",
        )],
    );
    let head = r.pr(
        "both",
        &[("lib.txt", Some("2\n")), ("tests/new.txt", Some("x\n"))],
    );
    // nix, logging each evaluation in a tree without one of the new tests.
    let (wrap, log) = (r.g.s.join("probes"), r.g.s.join("probes.log"));
    std::fs::create_dir_all(&wrap).unwrap();
    crate::harness::executable(
        &wrap.join("nix"),
        &format!(
            "if [ \"$1\" = eval ]; then\n  case \"$*\" in */one/*) echo \"${{GC_MAXIMUM_HEAP_SIZE:-none}} $*\" >> '{}' ;; esac\nfi\nexec '{}' \"$@\"\n",
            log.display(),
            r.g.s.join("bin/nix").display()
        ),
    );
    let path = format!("{}:{}", wrap.display(), r.g.s.path_var());
    let ran = r.run_with(&head, "", &[("PATH", &path)]);
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert_eq!(ran.result(), "pass", "{}", ran.out);
    assert_eq!(ran.list("checks"), ["fromtests", "t"], "{}", ran.out);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);
    let probes = super::lines(&log);
    assert_eq!(probes.len(), 1, "{probes:?}");
    let cap = (4_i64 << 30).to_string();
    assert!(probes[0].starts_with(&format!("{cap} ")), "{probes:?}");
    assert!(
        probes[0].contains(r#""fromtests".drvPath)"#) && probes[0].contains(r#""t".drvPath)"#),
        "{probes:?}"
    );
}

/// A probe that fails for anything but its own expression (killed, here)
/// says nothing of what the check reads: it can't tell, rather than count
/// the unread test as read.
#[test]
fn a_probe_killed_cant_tell() {
    let r = Repo::new();
    let head = r.pr(
        "mixed",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/want.txt", Some("1\n# also\n")),
            ("docs/tests/x.txt", Some("x\n")),
        ],
    );
    let ran = r.run_with(&head, "", &[("EVAL_KILL", "/one/")]);
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert!(ran.found.is_none(), "{}", ran.out);
    assert!(ran.out.contains("ended with 137"), "{}", ran.out);
}

/// A test another changed file brings in counts as read: fromtests reads
/// tests/new.txt only once the new tests/check.nix does, so neither alone
/// on the old code would show it, but taking either out of the negative
/// tree changes what fromtests is.
#[test]
fn a_test_brought_in_by_another_counts_as_read() {
    let r = Repo::declaring("{ testFiles = [ ]; }");
    let head = r.pr(
        "companion",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/new.txt", Some("x\n")),
            (
                "tests/check.nix",
                Some(
                    "{ drv }: drv \"fromtests\" (if builtins.pathExists ./new.txt then [ ./new.txt ] else [ ])\n",
                ),
            ),
        ],
    );
    let ran = r.run(&head, "", "");
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert_eq!(ran.result(), "pass", "{}", ran.out);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);
}

/// A testFiles that isn't a list of paths from the repo's root (a pathspec
/// of git's own magic, a path out of the tree, a string) can't tell.
#[test]
fn a_testfiles_that_isnt_paths_cant_tell() {
    for runs in [
        r#"[ ":(exclude)lib.txt" ]"#,
        r#"[ "../x" ]"#,
        r#"[ "/tests" ]"#,
        r#""tests/**""#,
        r#""null""#,
        r#"[ "tests/\n" ]"#,
    ] {
        let r = Repo::declaring(&format!("{{ testFiles = {runs}; }}"));
        let ran = r.run(&vacuous(&r), "", "");
        assert_eq!(ran.code, 1, "{runs}: {}", ran.out);
        assert!(ran.found.is_none(), "{runs}: {}", ran.out);
        assert!(
            ran.out.contains("testFiles isn't a list of paths"),
            "{runs}: {}",
            ran.out
        );
    }
}

/// Test files no check reads aren't run here either: skipped, with nothing
/// built. (They were red, as tests nothing runs; but the negative sees only
/// the flake, and a repo's other gates may run them.)
#[test]
fn tests_no_check_reads_are_unrun() {
    let r = Repo::new();
    let head = r.pr(
        "unread",
        &[("lib.txt", Some("2\n")), ("docs/tests/x.txt", Some("x\n"))],
    );
    let ran = r.run(&head, "", "");
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "skipped", "{}", ran.out);
    assert_eq!(ran.list("unrun"), ["docs/tests/x.txt"]);
    assert!(ran.builds().is_empty(), "{:?}", ran.calls);
}

/// lib/project.nix's rust-test reads the whole workspace but runs only its
/// packages' tests, and says so (lib/rust-test-files.nix): t here is that
/// check over a workspace in tests/ with one package, a, and fixtures
/// beside it. A test in a crate the base doesn't have is unrun, though t
/// reads it (#699); one that doesn't say would count it as passing.
#[test]
fn a_test_of_a_crate_the_base_lacks_is_unrun() {
    let declared = r#"{ testFiles = import ./rust-test-files.nix { root = ./tests; prefix = "tests"; packages = [ "a" ]; include = [ ]; }; }"#;
    for (t_extra, result) in [(declared, "skipped"), ("{ }", "pass")] {
        let r = workspace(t_extra);
        let head = r.pr(
            "new-crate",
            &[
                ("lib.txt", Some("2\n")),
                ("tests/b/Cargo.toml", Some("[package]\nname = \"b\"\n")),
                ("tests/b/src/pass_tests.rs", Some("// b\n")),
            ],
        );
        let ran = r.run(&head, "", "");
        assert_eq!(ran.result(), result, "{t_extra}: {}", ran.out);
        if result == "skipped" {
            assert_eq!(ran.code, 0, "{}", ran.out);
            assert_eq!(
                ran.list("unrun"),
                ["tests/b/Cargo.toml", "tests/b/src/pass_tests.rs"],
                "{}",
                ran.out
            );
        }
    }
}

/// The same declaration still runs the tests of the packages the base
/// has, a first tests/ directory included, and the fixtures beside them:
/// new ones that pass on the old code are red.
#[test]
fn a_test_of_a_crate_the_base_has_still_runs() {
    let r = workspace(
        r#"{ testFiles = import ./rust-test-files.nix { root = ./tests; prefix = "tests"; packages = [ "a" ]; include = [ ]; }; }"#,
    );
    let head = r.pr(
        "member",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/a/tests/more.rs", Some("// more\n")),
            ("tests/a/src/more_tests.rs", Some("// more\n")),
            ("tests/fixtures/new.txt", Some("new\n")),
        ],
    );
    let ran = r.run(&head, "", "");
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert_eq!(ran.result(), "pass", "{}", ran.out);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);
}

/// Whole-tree source scanners (`testFiles = [ ]`, like `secrets` and
/// `guidance`) and whole-tree checks scoped to their own test file (like
/// `flake-gate`) change derivation for any new test file, but cannot count a
/// new-feature test absent from the base as passing (#699); leaving one
/// undeclared falsely turns the same PR red.
#[test]
fn unrelated_source_scanners_cannot_count_a_new_test_as_passing() {
    for (flake_gate_extra, expected_code, expected_result, expected_unrun) in [
        (
            r#"{ testFiles = [ "tests/flake-gate.sh" ]; }"#,
            0,
            "skipped",
            vec!["tests/dashboard.nix"],
        ),
        ("{ }", 1, "pass", vec![]),
    ] {
        let r = Repo::new();
        let system = &r.g.system;
        write(
            &r.origin.join("flake.nix"),
            &format!(
                r#"{{
  outputs = {{ self }}:
    let
      system = "{system}";
      drv = name: deps: derivation {{ inherit name system; builder = "/bin/sh"; args = [ "-c" "echo ${{toString deps}} > $out" ]; }};
    in
    {{
      checks.${{system}} = {{
        secrets = drv "secrets" [ self ] // {{ testFiles = [ ]; }};
        flake_gate = drv "flake-gate" [ self ] // {flake_gate_extra};
      }};
    }};
}}
"#
            ),
        );
        r.g.s
            .git(&r.origin, &["commit", "-qam", "whole-tree scanners"]);
        let head = r.pr(
            "dashboard",
            &[
                ("lib.txt", Some("2\n")),
                ("tests/dashboard.nix", Some("# new feature test\n")),
            ],
        );
        let ran = r.run(&head, "", "");
        assert_eq!(ran.code, expected_code, "{flake_gate_extra}: {}", ran.out);
        assert_eq!(
            ran.result(),
            expected_result,
            "{flake_gate_extra}: {}",
            ran.out
        );
        assert_eq!(
            ran.list("checks"),
            ["flake_gate", "secrets"],
            "{flake_gate_extra}: {}",
            ran.out
        );
        assert_eq!(
            ran.list("unrun"),
            expected_unrun,
            "{flake_gate_extra}: {}",
            ran.out
        );
        assert!(
            ran.out
                .contains("2 of 2 checks evaluated in one go in base")
                && ran
                    .out
                    .contains("2 of 2 checks evaluated in one go in negative"),
            "{flake_gate_extra}: {}",
            ran.out
        );
        if expected_result == "skipped" {
            assert!(
                ran.calls.iter().all(|c| !c.contains("/one/")),
                "{flake_gate_extra}: {:?}",
                ran.calls
            );
        }
    }
}

/// t over a workspace in tests/: package a and fixtures beside it, and
/// lib/rust-test-files.nix where t can import it.
fn workspace(t_extra: &str) -> Repo {
    Repo::holding(
        t_extra,
        &[
            (
                "rust-test-files.nix",
                &read(&repo_file("lib/rust-test-files.nix")),
            ),
            ("tests/Cargo.toml", "[workspace]\nmembers = [ \"a\" ]\n"),
            ("tests/a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("tests/a/src/lib.rs", "// a\n"),
            ("tests/fixtures/data.txt", "data\n"),
        ],
    )
}

/// A workspace in tests/ with enclosing package `outer`, nested package
/// `outer/tests/inner`, and unrelated package `other`, each shard declaring
/// `testFiles` via `lib/rust-test-files.nix` with its own `tested` subset.
fn sharded_nested_workspace(shards: &[(&str, &str)]) -> Repo {
    let r = Repo::holding(
        "{ }",
        &[
            (
                "rust-test-files.nix",
                &read(&repo_file("lib/rust-test-files.nix")),
            ),
            (
                "tests/Cargo.toml",
                "[workspace]\nmembers = [ \"outer\", \"outer/tests/inner\", \"other\" ]\n",
            ),
            (
                "tests/outer/Cargo.toml",
                "[package]\nname = \"outer\"\n\n[dependencies]\ninner = { path = \"tests/inner\" }\n",
            ),
            ("tests/outer/src/lib.rs", "// outer\n"),
            ("tests/outer/tests/smoke.rs", "// smoke\n"),
            ("tests/outer/tests/common/mod.rs", "// common\n"),
            (
                "tests/outer/tests/inner/Cargo.toml",
                "[package]\nname = \"inner\"\n",
            ),
            ("tests/outer/tests/inner/src/lib.rs", "// inner\n"),
            ("tests/other/Cargo.toml", "[package]\nname = \"other\"\n"),
            ("tests/other/src/lib.rs", "// other\n"),
        ],
    );
    let system = &r.g.system;
    let check_defs = shards
        .iter()
        .map(|(name, tested)| {
            format!(
                r#"        {name} = drv "{name}" [ (copy ./tests) ] // {{
          testFiles = import ./rust-test-files.nix {{
            root = ./tests;
            prefix = "tests";
            packages = [ "outer" "outer/tests/inner" "other" ];
            tested = [ "{tested}" ];
            include = [ ];
          }};
        }};"#
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    write(
        &r.origin.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}:
    let
      system = "{system}";
      drv = name: deps: derivation {{ inherit name system; builder = "/bin/sh"; args = [ "-c" "echo ${{toString deps}} > $out" ]; }};
      copy = path: builtins.path {{ inherit path; name = baseNameOf path; }};
    in
    {{
      checks.${{system}} = {{
{check_defs}
      }};
    }};
}}
"#
        ),
    );
    r.g.s
        .git(&r.origin, &["commit", "-qam", "sharded nested workspace"]);
    r.g.s
        .git(&r.co, &["pull", "-q", "--ff-only", "origin", "main"]);
    r
}

/// A vacuous test added under a nested package's `tests/` is claimed by that
/// nested package's shard (red on base), and is not falsely claimed by its
/// enclosing package's shard or an unrelated shard.
#[test]
fn nested_package_test_is_claimed_only_by_its_own_shard() {
    let all_shards = sharded_nested_workspace(&[
        ("shard_inner", "outer/tests/inner"),
        ("shard_outer", "outer"),
        ("shard_other", "other"),
    ]);
    let head = all_shards.pr(
        "nested-vacuous",
        &[
            ("lib.txt", Some("2\n")),
            (
                "tests/outer/tests/inner/tests/vacuous.rs",
                Some("// vacuous\n"),
            ),
        ],
    );
    let ran = all_shards.run(&head, "", "");
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert_eq!(ran.result(), "pass", "{}", ran.out);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);

    let without_inner =
        sharded_nested_workspace(&[("shard_outer", "outer"), ("shard_other", "other")]);
    let head = without_inner.pr(
        "nested-vacuous",
        &[
            ("lib.txt", Some("2\n")),
            (
                "tests/outer/tests/inner/tests/vacuous.rs",
                Some("// vacuous\n"),
            ),
        ],
    );
    let ran = without_inner.run(&head, "", "");
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "skipped", "{}", ran.out);
    assert_eq!(
        ran.list("unrun"),
        ["tests/outer/tests/inner/tests/vacuous.rs"],
        "{}",
        ran.out
    );
    assert_eq!(
        ran.list("checks"),
        ["shard_other", "shard_outer"],
        "{}",
        ran.out
    );
}

/// An enclosing package's shard still claims its own files and non-package
/// subdirectories inside `tests/`, while a nested package's shard does not
/// falsely claim them.
#[test]
fn enclosing_package_shard_claims_own_tests_without_nested_shard_claiming_them() {
    let outer_and_other =
        sharded_nested_workspace(&[("shard_outer", "outer"), ("shard_other", "other")]);
    let head = outer_and_other.pr(
        "enclosing-vacuous",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/outer/tests/more.rs", Some("// more\n")),
            ("tests/outer/tests/common/helper.rs", Some("// helper\n")),
        ],
    );
    let ran = outer_and_other.run(&head, "", "");
    assert_eq!(ran.code, 1, "{}", ran.out);
    assert_eq!(ran.result(), "pass", "{}", ran.out);
    assert!(ran.list("unrun").is_empty(), "{}", ran.out);

    let inner_and_other = sharded_nested_workspace(&[
        ("shard_inner", "outer/tests/inner"),
        ("shard_other", "other"),
    ]);
    let head = inner_and_other.pr(
        "enclosing-vacuous",
        &[
            ("lib.txt", Some("2\n")),
            ("tests/outer/tests/more.rs", Some("// more\n")),
            ("tests/outer/tests/common/helper.rs", Some("// helper\n")),
        ],
    );
    let ran = inner_and_other.run(&head, "", "");
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "skipped", "{}", ran.out);
    assert_eq!(
        ran.list("unrun"),
        [
            "tests/outer/tests/common/helper.rs",
            "tests/outer/tests/more.rs"
        ],
        "{}",
        ran.out
    );
}

/// When `tested` selects no package in `packages` (empty or unmatched),
/// `lib/rust-test-files.nix` claims neither workspace-level paths nor
/// `include` paths on either a virtual or root-package workspace.
#[test]
fn empty_or_unmatched_tested_subset_claims_nothing() {
    for (label, packages, tested) in [
        ("virtual-empty", r#"[ "a" ]"#, "[ ]"),
        ("virtual-unmatched", r#"[ "a" ]"#, r#"[ "missing" ]"#),
        ("root-empty", r#"[ "" "a" ]"#, "[ ]"),
        ("root-unmatched", r#"[ "" "a" ]"#, r#"[ "missing" ]"#),
    ] {
        let r = workspace(&format!(
            r#"{{ testFiles = import ./rust-test-files.nix {{ root = ./tests; prefix = "tests"; packages = {packages}; tested = {tested}; include = [ "tests/fixtures" ]; }}; }}"#
        ));
        let head = r.pr(
            label,
            &[
                ("lib.txt", Some("2\n")),
                ("tests/vacuous.txt", Some("// vacuous\n")),
                ("tests/fixtures/vacuous.txt", Some("// vacuous\n")),
            ],
        );
        let ran = r.run(&head, "", "");
        assert_eq!(ran.code, 0, "{label}: {}", ran.out);
        assert_eq!(ran.result(), "skipped", "{label}: {}", ran.out);
        assert_eq!(
            ran.list("unrun"),
            ["tests/fixtures/vacuous.txt", "tests/vacuous.txt"],
            "{label}: {}",
            ran.out
        );
    }
}
