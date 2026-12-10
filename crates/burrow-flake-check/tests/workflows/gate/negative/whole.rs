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

/// A run keeps the base's derivations, and the next run on that base takes
/// them rather than evaluating the base again: it evaluates only the
/// negative tree, and finds what the first found. A run on another base
/// evaluates its own.
#[test]
fn a_base_kept_from_an_earlier_run_isnt_evaluated_again() {
    let r = Repo::new();
    let head = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    let kept = r.g.s.mkdtemp();
    let keep = ("BURROW_NEGATIVE_BASE_CACHE_DIR", kept.to_str().unwrap());
    let run = || r.run_with(&head, "", &[("BUILD_FAIL_TEXT", WANTS_2), keep]);
    let (first, second) = (run(), run());
    let taken = "checks' derivations are kept from an earlier run";
    assert!(
        first
            .out
            .contains("3 of 3 checks evaluated in one go in base")
            && !first.out.contains(taken),
        "{}",
        first.out
    );
    assert!(
        second.out.contains(taken)
            && !second.out.contains("in one go in base")
            && second
                .out
                .contains("3 of 3 checks evaluated in one go in negative"),
        "{}",
        second.out
    );
    assert_eq!(
        found(&first),
        found(&second),
        "{}\n{}",
        first.out,
        second.out
    );
    assert_eq!(found(&second).0, "fail", "{}", second.out);
    // Another commit on main is another base: evaluated, and kept too.
    r.g.s.git(
        &r.origin,
        &["commit", "-q", "--allow-empty", "-m", "another base"],
    );
    let moved = r.pr(
        "moved",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    let third = r.run_with(&moved, "", &[("BUILD_FAIL_TEXT", WANTS_2), keep]);
    assert!(
        third
            .out
            .contains("3 of 3 checks evaluated in one go in base")
            && !third.out.contains(taken),
        "{}",
        third.out
    );
    let entries = std::fs::read_dir(&kept).unwrap().count();
    assert_eq!(entries, 2, "one entry a base");
}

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

/// A build still going when the new tests are caught failing on the old
/// code is stopped: nothing it finds changes what the run says, and a VM
/// test can hold the runner half an hour (#1730). The check's own build or
/// what it's built from, each a child of the run's.
#[test]
fn a_build_still_going_when_the_base_is_caught_is_stopped() {
    for hangs in [
        r#"drv "hangs" [ (copy ./lib.txt) (copy ./tests) ]"#,
        r#"drv "a" [ (copy ./lib.txt) (copy ./tests) (drv "hangs" [ ]) ]"#,
    ] {
        stopped_after_a_catch(hangs);
    }
}

fn stopped_after_a_catch(hangs: &str) {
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
        a_hangs = {hangs};
        b_fast = derivation {{
          name = "b-fast";
          inherit system want;
          builder = "/bin/sh";
          args = [ "-c" "echo ${{toString [ (copy ./lib.txt) (copy ./tests) ]}} > $out" ];
        }};
      }};
    }};
}}"#
        ),
    );
    r.g.s.git(&r.origin, &["commit", "-qam", "one that hangs"]);
    let head = r.pr(
        "real",
        &[("lib.txt", Some("2\n")), ("tests/want.txt", Some("2\n"))],
    );
    // Room for both side by side, whatever this machine's evaluations
    // have learned to hold: a peak learned, as an unseen one runs one at a
    // time to learn it.
    let state = r.g.s.mkdtemp();
    let peak: i128 = 4 << 30;
    crate::harness::write(
        &state.join("peaks.json"),
        &serde_json::json!({ "peaks": { "a-build-still-going:apart":
            { "recent": [peak], "max": peak, "updated_ms": 1 } } })
        .to_string(),
    );
    let meminfo = r.g.s.mkdtemp().join("meminfo");
    crate::harness::write(
        &meminfo,
        "MemTotal:       67108864 kB\nMemAvailable:   67108864 kB\n",
    );
    let started = std::time::Instant::now();
    let ran = r.run_with(
        &head,
        "",
        &[
            ("BUILD_FAIL_TEXT", WANTS_2),
            ("BUILD_HANG", "-hangs.drv"),
            ("BURROW_EVAL_STATE_DIR", state.to_str().unwrap()),
            ("BURROW_EVAL_KEY", "a-build-still-going"),
            ("MEMINFO", meminfo.to_str().unwrap()),
        ],
    );
    let took = started.elapsed();
    assert_eq!(ran.code, 0, "{hangs}\n{}", ran.out);
    assert_eq!(ran.result(), "fail", "{hangs}\n{}", ran.out);
    assert_eq!(
        ran.list("tests"),
        ["tests/want.txt"],
        "{hangs}\n{}",
        ran.out
    );
    assert!(
        ran.list("checks").contains(&"b_fast"),
        "{hangs}\n{}",
        ran.out
    );
    assert!(
        took < std::time::Duration::from_secs(120),
        "{hangs}: the run waited {took:?} on a build that can't change it:\n{}",
        ran.out
    );
}
