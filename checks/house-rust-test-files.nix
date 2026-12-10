# lib/rust-test-files.nix on tests/house/rust across tested subsets and
# nested packages (tests/support and crates/outer/tests/inner): every
# nested package is reached, enclosing targets holding nested packages
# recurse instead of swallowing with **, untested enclosing paths emit
# nothing, and directories holding packages avoid **.
{ self, pkgs, nixpkgs, system, ... }:
let
  inherit (nixpkgs) lib;
  root = ../tests/house/rust;
  prefix = "tests/house/rust";
  packages =
    let
      tomls = builtins.filter (p: baseNameOf p == "Cargo.toml") (lib.filesystem.listFilesRecursive root);
      dirs = map (p:
        let d = toString (dirOf p); in
        if d == toString root then "" else lib.removePrefix "${toString root}/" d) tomls;
    in
    builtins.filter (d: d != "crates/across/src/shared") dirs;
  run = args: import ../lib/rust-test-files.nix ({
    inherit root prefix packages;
    include = [ ];
  } // args);
  sorted = lib.sort builtins.lessThan;
  checkEq = name: got: want:
    assert lib.assertMsg (sorted got == sorted want)
      "${name}:\n  got:  ${builtins.toJSON (sorted got)}\n  want: ${builtins.toJSON (sorted want)}";
    true;
  checkHas = name: got: want: excl:
    assert lib.assertMsg (lib.all (p: builtins.elem p got) want)
      "${name}: missing expected pathspecs: ${builtins.toJSON (builtins.filter (p: !(builtins.elem p got)) want)} in ${builtins.toJSON got}";
    assert lib.assertMsg (lib.all (p: !(builtins.elem p got)) excl)
      "${name}: unexpected pathspecs present: ${builtins.toJSON (builtins.filter (p: builtins.elem p got) excl)}";
    true;

  virtualPackages = builtins.filter (p: p != "") packages;
  supportOnly = run { tested = [ "tests/support" ]; };
  innerOnly = run { tested = [ "crates/outer/tests/inner" ]; };
  rootOnly = run { tested = [ "" ]; };
  outerOnly = run { tested = [ "crates/outer" ]; };
  memberOnly = run { tested = [ "member" ]; };
  memberWithInclude = run { tested = [ "member" ]; include = [ "tests/house/rust/groups/b" ]; };
  emptyRoot = run { tested = [ ]; };
  emptyRootWithInclude = run { tested = [ ]; include = [ "tests/house/rust/groups/b" ]; };
  unmatchedRootWithInclude = run { tested = [ "nonexistent" ]; include = [ "tests/house/rust/groups/b" ]; };
  emptyVirtual = run { packages = virtualPackages; tested = [ ]; };
  emptyVirtualWithInclude = run { packages = virtualPackages; tested = [ ]; include = [ "tests/house/rust/groups/b" ]; };
  unmatchedVirtualWithInclude = run { packages = virtualPackages; tested = [ "nonexistent" ]; include = [ "tests/house/rust/groups/b" ]; };
  allDefault = run { };
  houseTestFiles = self.checks.${system}.house-rust-test.testFiles;
in
assert checkEq "tested = [ \"tests/support\" ]" supportOnly [
  "tests/house/rust/tests/support/**"
];
assert checkEq "tested = [ \"crates/outer/tests/inner\" ]" innerOnly [
  "tests/house/rust/crates/outer/tests/inner/**"
];
assert checkEq "tested = [ \"\" ]" rootOnly [
  "tests/house/rust/*"
  "tests/house/rust/src/**"
  "tests/house/rust/tests/*"
  "tests/house/rust/benches/**"
  "tests/house/rust/examples/**"
  "tests/house/rust/crates/*"
  "tests/house/rust/groups/*"
  "tests/house/rust/groups/a/*"
  "tests/house/rust/groups/a/members/*"
  "tests/house/rust/groups/b/**"
];
assert checkEq "tested = [ \"crates/outer\" ]" outerOnly [
  "tests/house/rust/crates/outer/*"
  "tests/house/rust/crates/outer/src/**"
  "tests/house/rust/crates/outer/tests/*"
  "tests/house/rust/crates/outer/benches/**"
  "tests/house/rust/crates/outer/examples/**"
];
assert checkEq "tested = [ \"member\" ]" memberOnly [
  "tests/house/rust/member/**"
];
assert checkEq "tested = [ \"member\" ] with include" memberWithInclude [
  "tests/house/rust/member/**"
  "tests/house/rust/groups/b"
  "tests/house/rust/groups/b/**"
];
assert checkEq "root workspace tested = [ ]" emptyRoot [ ];
assert checkEq "root workspace tested = [ ] with include" emptyRootWithInclude [ ];
assert checkEq "root workspace unmatched tested with include" unmatchedRootWithInclude [ ];
assert checkEq "virtual workspace tested = [ ]" emptyVirtual [ ];
assert checkEq "virtual workspace tested = [ ] with include" emptyVirtualWithInclude [ ];
assert checkEq "virtual workspace unmatched tested with include" unmatchedVirtualWithInclude [ ];
assert checkEq "default tested = packages matches house-rust-test.testFiles" allDefault houseTestFiles;
assert checkHas "default tested = packages invariants" allDefault [
  "tests/house/rust/*"
  "tests/house/rust/src/**"
  "tests/house/rust/tests/*"
  "tests/house/rust/tests/support/**"
  "tests/house/rust/benches/**"
  "tests/house/rust/examples/**"
  "tests/house/rust/crates/*"
  "tests/house/rust/crates/outer/*"
  "tests/house/rust/crates/outer/src/**"
  "tests/house/rust/crates/outer/tests/*"
  "tests/house/rust/crates/outer/tests/inner/**"
  "tests/house/rust/crates/outer/benches/**"
  "tests/house/rust/crates/outer/examples/**"
  "tests/house/rust/member/**"
  "tests/house/rust/groups/*"
  "tests/house/rust/groups/a/*"
  "tests/house/rust/groups/a/members/*"
  "tests/house/rust/groups/a/members/grouped/**"
  "tests/house/rust/groups/b/**"
] [
  "tests/house/rust/**"
  "tests/house/rust/tests/**"
  "tests/house/rust/crates/**"
  "tests/house/rust/crates/outer/**"
  "tests/house/rust/crates/outer/tests/**"
  "tests/house/rust/groups/**"
  "tests/house/rust/groups/a/**"
  "tests/house/rust/groups/a/members/**"
];
pkgs.runCommand "house-rust-test-files-check" { } "touch $out"
