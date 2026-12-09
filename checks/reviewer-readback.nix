# What burrow-reviewer posts, read back by Conary at the rev burrow's crates
# pin, as its `conary` reviewer adapter (`cn ingest`): the word the ledger
# records for a head is the one the poster meant. The tests are #[ignore]d
# where no `cn` is given (crates' rust-test-burrow-judge); here they get the
# pinned one.
{ self, pkgs, crates, system, ... }:
let
  tests = crates.checks.${system}.rust-test-burrow-judge.testBinaries;
in
pkgs.runCommand "reviewer-readback" {
  BURROW_REVIEWER_CN = "${self.packages.${system}.conary}/bin/cn";
  # The tests it runs, for the negative run (lib/project.nix's checks).
  passthru.testFiles = [ "checks/reviewer-readback.nix" "crates/burrow-judge/**" ];
} ''
  ran=
  for t in ${tests}/bin/readback-*; do
    "$t" --ignored
    ran=1
  done
  [ -n "$ran" ] || { echo "no readback test binary in ${tests}/bin"; exit 1; }
  touch $out
''
