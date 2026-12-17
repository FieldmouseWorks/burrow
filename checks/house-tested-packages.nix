# lib/project.nix tests the packages `cargo test --workspace` does, a check
# of each, and builds the tests of no other: with no [workspace], the root
# package alone, not the library it depends on by path
# (tests/house/rust-single); with one, never a package reached only through
# one the exclude leaves out, a workspace of its own
# (tests/house/rust-nested). Cargo refuses `cargo test -p` of either
# library, which isn't a member and has dev-dependencies, so the shared
# dependency build would fail before any check ran. Each check here builds.
{ self, pkgs, system, nixpkgs, ... }:
let
  inherit (nixpkgs) lib;
  tests = fixture: lib.filterAttrs (n: _: lib.hasPrefix "rust-test-" n)
    (self.lib.project { self = fixture; systems = [ system ]; rust = { }; }).checks.${system};
  single = tests ../tests/house/rust-single;
  nested = tests ../tests/house/rust-nested;
in
assert lib.assertMsg (lib.attrNames single == [ "rust-test-house-single" ])
  "tests/house/rust-single, one package with no [workspace], has checks ${toString (lib.attrNames single)}, not only its own package's tests";
assert lib.assertMsg (lib.attrNames nested == [ "rust-test-house-nested-app" ])
  "tests/house/rust-nested has checks ${toString (lib.attrNames nested)}, not only its one member's tests";
pkgs.runCommand "house-tested-packages-check" { } ''
  [ -e ${single.rust-test-house-single} ] && [ -e ${nested.rust-test-house-nested-app} ] && touch $out
''
