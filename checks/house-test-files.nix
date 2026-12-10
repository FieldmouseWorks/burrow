# lib/project.nix's rust-test-PACKAGE says which test files it runs
# (lib/rust-test-files.nix), and here each says so of its own package's
# files and no other's: read as the negative run reads them, as git's glob
# pathspecs (crates/burrow-flake-check/src/coverage.rs), over
# tests/house/rust, whose every file is in a package (the root is one) that
# its checks test. A package inside another's directory is its own:
# tests/support, in the root package's tests/, crates/outer/tests/inner, in
# crates/outer's, and crates/outer/benches, which is crates/outer's
# benches/, none claimed by the package around it nor leaking that one's
# files to every other check. And with every package tested, which is
# lib/rust-test-files.nix's default, every file is the check's.
{ self, pkgs, system, nixpkgs, ... }:
let
  inherit (nixpkgs) lib;
  root = ../tests/house/rust;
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
  # A file's package's check: the nearest directory, up from its own, that
  # is one.
  parent = p: let d = dirOf p; in if d == "." then "" else d;
  owner = f: let up = d: if dirs ? ${d} then dirs.${d} else if d == "" then "" else up (parent d); in up (parent f);
  want = pkgs.writeText "want" (lib.concatMapStrings (f: "${owner f}\t${f}\n") files);
  claims = lib.concatMapStrings (n: lib.optionalString (shards.${n}.testFiles != [ ]) ''
    git ls-files -z -- ${lib.escapeShellArgs (map (g: ":(glob)${g}") shards.${n}.testFiles)} \
      | tr '\0' '\n' | awk -v n=${n} '{ print n "\t" $0 }' >>"$TMPDIR/got"
  '') (lib.attrNames shards);
  everyone = import ../lib/rust-test-files.nix { inherit root; prefix = ""; packages = lib.attrNames dirs; include = [ ]; };
in
assert lib.assertMsg (builtins.length (lib.attrNames dirs) == builtins.length (lib.attrNames shards))
  "tests/house/rust has a check of the tests of a package house-test-files can't find: ${toString (lib.subtractLists (lib.attrValues dirs) (lib.attrNames shards))}";
assert lib.assertMsg (lib.all (d: lib.any (lib.hasPrefix "${d}/") files) [ "tests/support" "crates/outer/tests/inner" "crates/outer/benches" ])
  "tests/house/rust has lost a package inside another's directory, which this check is for";
pkgs.runCommand "house-test-files-check" { nativeBuildInputs = [ pkgs.git ]; } ''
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
