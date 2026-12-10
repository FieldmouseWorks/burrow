# lib/rust-workspace.nix: cargoDirs is every crate Cargo loads, testedDirs
# only those `cargo test --workspace` tests (`cargo metadata --no-deps`'s
# workspace_members). A package without a [workspace] tests itself alone,
# not its path dependency; a workspace's path dependency is a member unless
# the workspace excludes it or it's a workspace of its own, and nothing is
# reached through either. An exclude doesn't take in what's under a members
# entry named literally (Cargo's is_excluded), only what a glob names.
{ pkgs, nixpkgs, ... }:
let
  inherit (nixpkgs) lib;
  dirs = rustDir:
    let w = import ../lib/rust-workspace.nix { inherit lib rustDir; }; in
    { cargo = map w.fromRust w.cargoDirs; tested = map w.fromRust w.testedDirs; };
  sorted = lib.sort builtins.lessThan;
  checkEq = name: got: want:
    assert lib.assertMsg (sorted got == sorted want)
      "${name}:\n  got:  ${builtins.toJSON (sorted got)}\n  want: ${builtins.toJSON (sorted want)}";
    true;
  single = dirs ../tests/house/rust-workspace/single;
  workspace = dirs ../tests/house/rust-workspace/workspace;
  rust = dirs ../tests/house/rust;
  results = [
    (checkEq "single: cargoDirs" single.cargo [ "" "dep" ])
    (checkEq "single: testedDirs" single.tested [ "" ])
    (checkEq "workspace: cargoDirs" workspace.cargo [ "" "member" "vendor/kept" "app" "app/sub" "implicit" "nested" "nested/inner" "excluded" ])
    (checkEq "workspace: testedDirs" workspace.tested [ "" "member" "vendor/kept" "app" "app/sub" "implicit" ])
    # tests/house/rust has neither: every crate Cargo loads is a member,
    # its path dependencies nested in a member's tests/ included.
    (checkEq "rust: testedDirs" rust.tested rust.cargo)
    (checkEq "rust: nested members" (builtins.filter (d: builtins.elem d [ "" "member" "crates/outer" "tests/support" "crates/outer/tests/inner" ]) rust.tested)
      [ "" "member" "crates/outer" "tests/support" "crates/outer/tests/inner" ])
  ];
in
assert lib.all (x: x) results;
pkgs.runCommand "house-rust-workspace-check" { } "touch $out"
