# What lib/project.nix's Rust checks leave in the store is that they
# passed, never their cargo target: nothing builds on a check's output, and
# a workspace's tests' target packs to GiBs, more than the build store takes
# in one upload. burrow's own never got there, so every negative run built
# the base's again to tell that it passes (#1730). Here on the smallest
# project that has them, and the one with a native library.
{ self, pkgs, system, ... }:
let
  checks = self.checks.${system};
  outputs = [
    checks.house-rust-test
    checks.house-rust-clippy
    checks.house-native-rust-test
    checks.house-native-rust-clippy
  ];
in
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
