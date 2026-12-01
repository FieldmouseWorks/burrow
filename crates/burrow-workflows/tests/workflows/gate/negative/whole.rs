//! Every check's derivation in one evaluation a tree (#1687): the checks
//! it builds, and what it finds, are what evaluating each apart gives. A
//! check whose own evaluation throws goes apart alone; an evaluation that
//! fails as a whole sends every check apart.

use super::{Ran, Repo, WANTS_2};

/// What a run found and built, its builds in order of what they are, as
/// checks built side by side may start in either order.
fn found(ran: &Ran) -> (String, Vec<String>, Vec<String>, Vec<String>) {
    let mut builds: Vec<_> = ran.builds().into_iter().map(str::to_owned).collect();
    builds.sort();
    let list = |key| ran.list(key).into_iter().map(str::to_owned).collect();
    (
        ran.result().to_owned(),
        list("tests"),
        list("checks"),
        builds,
    )
}

/// Kills the one evaluation of a tree, which alone asks `tryEval`, so the
/// run evaluates each check apart, as it did before.
const APART: (&str, &str) = ("EVAL_KILL", "builtins.tryEval");

#[test]
fn one_evaluation_a_tree_finds_what_apart_does() {
    let r = Repo::new();
    // t reads the new test, and fails on the old code with it; `other`'s
    // derivation doesn't change.
    let real = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    // `fromtests` doesn't evaluate with the new test on the old code.
    let throws = r.pr(
        "throws",
        &[
            ("lib.txt", Some("2\n")),
            (
                "tests/check.nix",
                Some("{ drv }: throw \"needs what the change adds\"\n"),
            ),
        ],
    );
    for (head, whole_says) in [
        (&real, "3 of 3 checks evaluated in one go in negative"),
        (
            &throws,
            "2 of 3 checks evaluated in one go in negative, in ",
        ),
    ] {
        let whole = r.run_with(head, "", &[("BUILD_FAIL_TEXT", WANTS_2)]);
        let apart = r.run_with(head, "", &[("BUILD_FAIL_TEXT", WANTS_2), APART]);
        assert_eq!(whole.code, 0, "{}", whole.out);
        assert!(
            whole
                .out
                .contains("3 of 3 checks evaluated in one go in base")
                && whole.out.contains(whole_says),
            "{}",
            whole.out
        );
        assert!(
            apart
                .out
                .contains("the checks didn't evaluate in one go in base"),
            "{}",
            apart.out
        );
        assert_eq!(found(&whole), found(&apart), "{}\n{}", whole.out, apart.out);
        let (result, _, checks, builds) = found(&whole);
        assert_eq!(result, "fail", "{}", whole.out);
        assert!(checks.iter().all(|c| c != "other"), "{checks:?}");
        assert!(
            builds.iter().all(|b| !b.contains("-other.drv")),
            "{builds:?}"
        );
    }
    // The one that threw is the one apart, and it's caught as before.
    let throws = r.run_with(&throws, "", &[("BUILD_FAIL_TEXT", WANTS_2)]);
    assert!(
        throws.out.contains(": the other 1 apart") && throws.list("checks").contains(&"fromtests"),
        "{}",
        throws.out
    );
}

#[test]
fn low_memory_skips_the_whole_evaluation_and_evaluates_apart() {
    let r = Repo::new();
    let real = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    let meminfo = r.g.s.mkdtemp().join("meminfo");
    crate::harness::write(&meminfo, "MemAvailable:    2097152 kB\n");
    let low = r.run_with(
        &real,
        "",
        &[
            ("BUILD_FAIL_TEXT", WANTS_2),
            ("MEMINFO", meminfo.to_str().unwrap()),
        ],
    );
    let apart = r.run_with(&real, "", &[("BUILD_FAIL_TEXT", WANTS_2), APART]);
    assert_eq!(low.code, 0, "{}", low.out);
    assert!(
        low.out.contains("under 4G reserve")
            && low
                .out
                .contains("the checks didn't evaluate in one go in base"),
        "{}",
        low.out
    );
    assert_eq!(found(&low), found(&apart), "{}\n{}", low.out, apart.out);
}

#[test]
fn base_whole_eval_failure_skips_duplicate_negative_whole_eval() {
    let r = Repo::new();
    let real = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    let ran = r.run_with(&real, "", &[("BUILD_FAIL_TEXT", WANTS_2), APART]);
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "fail", "{}", ran.out);
    assert!(
        ran.out
            .contains("the checks didn't evaluate in one go in base"),
        "{}",
        ran.out
    );
    assert!(
        !ran.out
            .contains("the checks didn't evaluate in one go in negative"),
        "{}",
        ran.out
    );
}

#[test]
fn negative_stops_building_remaining_checks_after_first_confirmed_catch() {
    let r = Repo::new();
    let system = &r.g.system;
    crate::harness::write(
        &r.origin.join("flake.nix"),
        &format!(
            r#"{{
  outputs = {{ self }}:
    let
      system = "{system}";
      drv = name: deps: derivation {{ inherit name system; builder = "/bin/sh"; args = [ "-c" "echo ${{toString deps}} > $out" ]; }};
      copy = path: builtins.path {{ inherit path; name = baseNameOf path; }};
      want = if builtins.pathExists ./tests/want.txt then builtins.readFile ./tests/want.txt else "nothing";
    in
    {{
      checks.${{system}} = {{
        a_vm = drv "vm-test-run-a" [ (copy ./lib.txt) (copy ./tests) ];
        b_fast = derivation {{
          name = "b-fast";
          inherit system want;
          dep = drv "dep" [ ];
          builder = "/bin/sh";
          args = [ "-c" "echo ${{toString [ (copy ./lib.txt) (copy ./tests) ]}} > $out" ];
        }};
        z_vm = drv "vm-test-run-z" [ (copy ./lib.txt) (copy ./tests) ];
      }};
    }};
}}"#
        ),
    );
    r.g.s.git(&r.origin, &["commit", "-qam", "three checks"]);
    let head = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    let meminfo = r.g.s.mkdtemp().join("meminfo");
    crate::harness::write(&meminfo, "MemAvailable:    5242880 kB\n");
    let ran = r.run_with(
        &head,
        "",
        &[
            ("BUILD_FAIL_TEXT", WANTS_2),
            ("MEMINFO", meminfo.to_str().unwrap()),
        ],
    );
    assert_eq!(ran.code, 0, "{}", ran.out);
    assert_eq!(ran.result(), "fail", "{}", ran.out);
    assert_eq!(ran.list("checks"), ["a_vm", "b_fast", "z_vm"]);
    let builds = ran.builds();
    assert!(
        builds.iter().any(|b| b.contains("-b-fast.drv")),
        "{builds:?}"
    );
    assert!(
        builds.iter().all(|b| !b.contains("-vm-test-run-")),
        "{builds:?}"
    );
}
