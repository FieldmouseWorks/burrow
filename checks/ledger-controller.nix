# The flow's controller user: only it can reach a producer (VM test).
{ self, pkgs, crates, system, ... }:
import ../tests/ledger-controller.nix {
  inherit self pkgs;
  # burrow-conary's tests, built: ledger_access's, those that set ACLs
  # among them, run in the VM.
  accessTests = crates.checks.${system}.rust-test.testBinaries "burrow-conary";
} // {
  # The tests it runs, for the negative run (lib/project.nix's checks).
  testFiles = [ "tests/ledger-controller.nix" "crates/burrow-conary/src/ledger_access.rs" "crates/burrow-conary/src/ledger_access/**" ];
}
