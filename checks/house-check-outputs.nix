# What lib/project.nix's Rust checks leave in the store is that they
# passed, never their cargo target: nothing builds on a check's output, and
# a workspace's tests' target packs to GiBs, more than the build store takes
# in one upload. burrow's own never got there, so every negative run built
# the base's again to tell that it passes (#1730). Here on the smallest
# project that has them, and the one with a native library.
{ self, pkgs, system, nixpkgs, ... }:
let
  checks = self.checks.${system};
  # Every package's tests and clippy, on both (c ? testFiles excludes house-rust-test-files).
  outputs = nixpkgs.lib.attrValues (nixpkgs.lib.filterAttrs
    (n: c:
      (builtins.match "house-(native-)?rust-test-.*" n != null && c ? testFiles)
      || builtins.match "house-(native-)?rust-clippy" n != null)
    checks);
in
assert nixpkgs.lib.assertMsg (builtins.length outputs > 3) "house-check-outputs reads ${toString (builtins.length outputs)} checks, not the tests of each package";
pkgs.runCommand "house-check-outputs-check" { } ''
  for check in ${toString outputs}; do
    if [ -n "$(ls -A "$check")" ]; then
      echo "$check keeps what its build made, where it should say only that it passed:"
      ls -lA "$check"
      exit 1
    fi
  done
  touch $out
''
