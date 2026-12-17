# lib/rust-test-files.nix on tests/house/rust across tested subsets and
# nested packages (tests/support, crates/outer/tests/inner, and
# crates/outer/benches): every nested package is reached, enclosing
# targets holding nested packages recurse instead of swallowing with **,
# untested enclosing paths emit nothing, directories holding packages
# avoid **, and via git pathspecs every per-package rust-test-PACKAGE
# shard claims only its own package's files while the full set claims all.
{ self, pkgs, nixpkgs, system, ... }:
let
  inherit (nixpkgs) lib;
  root = ../tests/house/rust;
  prefix = "tests/house/rust";
  shards = lib.filterAttrs (n: _: lib.hasPrefix "rust-test-" n)
    (self.lib.project { self = root; systems = [ system ]; rust = { }; }).checks.${system};
  rel = f: lib.removePrefix "${toString root}/" (toString f);
  files = map rel (lib.filesystem.listFilesRecursive root);
  # Each package's directory by its check, from the manifests: a Cargo.toml
  # named for no check is a fixture's.
  dirs = lib.listToAttrs (lib.concatMap (f:
    let toml = builtins.fromTOML (builtins.readFile (root + "/${f}")); d = dirOf f; in
    lib.optional (toml ? package && shards ? "rust-test-${toml.package.name}")
      (lib.nameValuePair (if d == "." then "" else d) "rust-test-${toml.package.name}"))
    (builtins.filter (f: baseNameOf f == "Cargo.toml") files));
  packages = lib.attrNames dirs;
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
  benchesOnly = run { tested = [ "crates/outer/benches" ]; };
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
  everyone = run { prefix = ""; };

  # A file's package's check: the nearest directory, up from its own, that is one.
  parent = p: let d = dirOf p; in if d == "." then "" else d;
  owner = f: let up = d: if dirs ? ${d} then dirs.${d} else if d == "" then "" else up (parent d); in up (parent f);
  want = pkgs.writeText "want" (lib.concatMapStrings (f: "${owner f}\t${f}\n") files);
  claims = lib.concatMapStrings (n: lib.optionalString (shards.${n}.testFiles != [ ]) ''
    git ls-files -z -- ${lib.escapeShellArgs (map (g: ":(glob)${g}") shards.${n}.testFiles)} \
      | tr '\0' '\n' | awk -v n=${n} '{ print n "\t" $0 }' >>"$TMPDIR/got"
  '') (lib.attrNames shards);
  checks = self.checks.${system};
in
assert lib.assertMsg (builtins.length (lib.attrNames dirs) == builtins.length (lib.attrNames shards))
  "tests/house/rust has a check of the tests of a package house-rust-test-files can't find: ${toString (lib.subtractLists (lib.attrValues dirs) (lib.attrNames shards))}";
assert lib.assertMsg (lib.all (d: lib.any (lib.hasPrefix "${d}/") files) [ "tests/support" "crates/outer/tests/inner" "crates/outer/benches" ])
  "tests/house/rust has lost a package inside another's directory, which this check is for";
assert checkEq "tested = [ \"tests/support\" ]" supportOnly [
  "tests/house/rust/tests/support/**"
];
assert checkEq "tested = [ \"crates/outer/tests/inner\" ]" innerOnly [
  "tests/house/rust/crates/outer/tests/inner/**"
];
assert checkEq "tested = [ \"crates/outer/benches\" ]" benchesOnly [
  "tests/house/rust/crates/outer/benches/**"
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
assert checkEq "house-rust-test-house-fixture.testFiles" checks.house-rust-test-house-fixture.testFiles rootOnly;
assert checkEq "house-rust-test-house-fixture-support.testFiles" checks.house-rust-test-house-fixture-support.testFiles supportOnly;
assert checkEq "house-rust-test-house-fixture-outer.testFiles" checks.house-rust-test-house-fixture-outer.testFiles outerOnly;
assert checkEq "house-rust-test-house-fixture-inner.testFiles" checks.house-rust-test-house-fixture-inner.testFiles innerOnly;
assert checkEq "house-rust-test-house-fixture-outer-benches.testFiles" checks.house-rust-test-house-fixture-outer-benches.testFiles benchesOnly;
assert checkEq "house-rust-test-house-fixture-member.testFiles" checks.house-rust-test-house-fixture-member.testFiles memberOnly;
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
pkgs.runCommand "house-rust-test-files-check" { nativeBuildInputs = [ pkgs.git ]; } ''
  export LC_ALL=C
  cp -r ${root} repo
  chmod -R u+w repo
  cd repo
  git init -q
  git add -A -f
  : >"$TMPDIR/got"
  ${claims}
  sort ${want} >"$TMPDIR/want"
  sort -o "$TMPDIR/got" "$TMPDIR/got"
  if ! diff "$TMPDIR/want" "$TMPDIR/got"; then
    echo "The checks of tests/house/rust's packages claim files (>) other than each its own package's (<): lib/rust-test-files.nix."
    exit 1
  fi
  git ls-files -z | tr '\0' '\n' | sort >"$TMPDIR/every"
  git ls-files -z -- ${lib.escapeShellArgs (map (g: ":(glob)${g}") everyone)} | tr '\0' '\n' | sort >"$TMPDIR/everyone"
  if ! diff "$TMPDIR/every" "$TMPDIR/everyone"; then
    echo "With every package tested, lib/rust-test-files.nix leaves out files (<) of tests/house/rust."
    exit 1
  fi
  touch $out
''
