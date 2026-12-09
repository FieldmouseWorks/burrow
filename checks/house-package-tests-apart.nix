# lib/project.nix's package leaves the workspace's tests out of its source
# (its cargoTests): the same workspace without them makes the same package,
# but not the same rust-test-PACKAGE of the package they're in, which runs
# them, and no other package's: each builds from the others' code without
# their tests, on a dependency build no test is in. So a PR that changes
# only one package's tests rebuilds the one check that runs them, not every
# check built from the programs nor every package's tests, and the negative
# run (flake-check.yml) builds just that. tests/house-members.nix shows the
# same of rust.members' packages. A package whose tests read every
# package's (rust.readsTests) changes with them all.
{ self, pkgs, system, nixpkgs, ... }:
let
  inherit (nixpkgs) lib;
  fixture = "tests/house/rust";
  # The repo as a store path, as a flake's self is, with only the fixture
  # and the toolchain file its own links to, less what `keep` leaves out.
  project = keep: projectWith keep { };
  projectWith = keep: extra: self.lib.project {
    self = builtins.path {
      path = ./..;
      name = "source";
      filter = path: type:
        let rel = lib.removePrefix "${toString ./..}/" (toString path); in
        keep rel type && lib.any (p: rel == p || lib.hasPrefix "${p}/" rel || lib.hasPrefix "${rel}/" p)
          [ fixture "crates/rust-toolchain.toml" ];
    };
    systems = [ system ];
    rust = { dir = fixture; } // extra;
  };
  whole = project (_: _: true);
  # Without the member's unit tests (src/tests.rs, a module's tests by a
  # path attribute, src/halve_tests.rs, and a module of tests by another
  # name, in src/sorting/) and its integration test (tests/).
  tests = map (t: "${fixture}/member/${t}") [ "src/tests.rs" "src/halve_tests.rs" "src/sorting/sorting_tests.rs" "tests" ];
  untested = project (rel: _: !(builtins.elem rel tests));
  # The checks of one package's tests that change without them.
  movedWith = extra: let a = projectWith (_: _: true) extra; b = projectWith (rel: _: !(builtins.elem rel tests)) extra; in
    builtins.filter (n: lib.hasPrefix "rust-test-" n && a.checks.${system}.${n}.drvPath != b.checks.${system}.${n}.drvPath)
      (builtins.attrNames a.checks.${system});
  moved = movedWith { };
  # The root package's tests read the member's too.
  reading = movedWith { readsTests = [ "house-fixture" ]; };
  # And a name no package has is refused.
  typo = builtins.tryEval (projectWith (_: _: true) { readsTests = [ "house-fixtur" ]; }).checks.${system}.rust-test-house-fixture.drvPath;
in
assert lib.assertMsg (builtins.length (builtins.filter (lib.hasPrefix "rust-test-") (builtins.attrNames whole.checks.${system})) > 2)
  "${fixture} has no check of each package's tests";
assert lib.assertMsg (lib.all (t: builtins.pathExists ../${t}) tests)
  "${fixture}'s member has lost the tests this check takes away";
assert lib.assertMsg (whole.packages.${system}.default.drvPath == untested.packages.${system}.default.drvPath)
  "${fixture}'s package changes with its tests: every check built from it would rebuild when only a test changes";
assert lib.assertMsg (moved == [ "rust-test-house-fixture-member" ])
  "${fixture}/member's tests change ${toString moved}, where only rust-test-house-fixture-member runs them";
assert lib.assertMsg (reading == [ "rust-test-house-fixture" "rust-test-house-fixture-member" ])
  "with rust.readsTests = [ \"house-fixture\" ], ${fixture}/member's tests change ${toString reading}, not the root package's check too";
assert lib.assertMsg (!typo.success) "rust.readsTests takes a name no package has";
pkgs.runCommand "house-package-tests-apart-check" { } "touch $out"
