# Which test files a workspace's `cargo test -p PACKAGE` runs (lib/project.nix's
# rust-test-PACKAGE), as the git glob pathspecs from the repo's root a check's
# testFiles holds. The negative run (flake-check.yml) evaluates them on the
# base, so they're the base's packages: a test in a crate the base doesn't
# have, which no check there runs, is unrun rather than passing.
#
# - root: the workspace's directory, as a path;
# - prefix: that directory from the repo's root ("" for the root itself);
# - packages: the directories of the workspace's packages, from root ("" for
#   a root package);
# - tested: those of them whose tests the check runs (all of them unless
#   it says);
# - include: the paths from the repo's root its tests read beside it.
#
# A file is its nearest package's, and a tested package's are all the
# check's (`a/**`, Cargo's own target directories included), and none of
# one it doesn't test. A file in no package is the tests' fixtures
# (`fixtures/**`). But a directory that holds a package, a package's
# tests/ among them, has only its own files (`crates/*`) and its packages',
# each as its own package's, so a new crate beside them isn't run. Neither
# is anything else new there: the base can't tell a new directory of
# fixtures from a crate.
# Only builtins: the negative run's tests (crates/burrow-flake-check/tests/workflows) import it.
{ root, prefix, packages, tested ? packages, include }:
let
  inherit (builtins) any attrNames concatMap elem readDir stringLength substring;
  hasPrefix = p: s: substring 0 (stringLength p) s == p;
  # A name as a glob takes it literally.
  escape = builtins.replaceStrings [ "\\" "*" "?" "[" ] [ "\\\\" "\\*" "\\?" "\\[" ];
  join = a: b: if a == "" then b else if b == "" then a else "${a}/${b}";
  at = rel: glob: join (escape (join prefix rel)) glob;
  holds = rel: rel == "" || any (p: hasPrefix "${rel}/" p) packages;
  # Cargo's own target directories: a tested package's are the check's
  # whole, even where the base has none yet, unless one is a package, whose
  # files are its own, or holds one, which is walked like any other.
  targets = [ "src" "tests" "benches" "examples" ];
  apart = rel: holds rel || elem rel packages;
  # REL, a directory that holds a package (or the root), whose files are
  # the check's when MINE: its nearest package's tested, or it in none.
  walk = mine: rel:
    let
      entries = readDir (if rel == "" then root else root + "/${rel}");
      runs = if elem rel packages then elem rel tested else mine;
      own = if elem rel packages && runs then targets else [ ];
    in
    (if runs then [ (at rel "*") ] else [ ])
    ++ concatMap (d: if apart (join rel d) then [ ] else [ (at (join rel d) "**") ]) own
    ++ concatMap (name:
      let sub = join rel name; in
      if entries.${name} != "directory" then [ ]
      else if holds sub then walk runs sub
      else if elem sub packages then (if elem sub tested then [ (at sub "**") ] else [ ])
      else if elem name own then [ ]
      else if runs then [ (at sub "**") ]
      else [ ]) (attrNames entries);
in
walk true "" ++ concatMap (p: [ (escape p) "${escape p}/**" ]) include
