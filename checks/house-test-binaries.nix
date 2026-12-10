# lib/project.nix's rust-test-PACKAGE.testBinaries: PACKAGE's test
# executables, built as its check builds them (`cargo test -p PACKAGE
# --no-run`) but not run, for a VM test to run (checks/reviewer-readback.nix,
# checks/ledger-controller.nix take crates'). Here tests/house/rust's
# member's: its unit tests' and its integration test's (tests/double.rs).
{ self, pkgs, system, ... }:
let
  built = self.checks.${system}.house-rust-test-house-fixture-member.testBinaries;
in
pkgs.runCommand "house-test-binaries-check" { } ''
  for t in house_fixture_member double; do
    ls ${built}/bin | grep -q "^$t-" || { echo "house-fixture-member's testBinaries has no $t test: $(ls ${built}/bin)"; exit 1; }
  done
  touch $out
''
