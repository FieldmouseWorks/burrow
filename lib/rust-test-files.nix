# Which test files a workspace's `cargo test --workspace` runs (lib/project.nix's
# rust-test), as the git glob pathspecs from the repo's root a check's
# testFiles holds. The negative run (flake-check.yml) evaluates them on the
# base, so they're the base's packages: a test in a crate the base doesn't
# have, which no check there runs, is unrun rather than passing.
#
# - root: the workspace's directory, as a path;
# - prefix: that directory from the repo's root ("" for the root itself);
# - packages: the directories of the packages in the workspace, from root
#   ("" for a root package);
# - include: the paths from the repo's root its tests read beside it;
# - tested: the subset of packages whose tests this check runs (defaults to
#   packages).
#
# A leaf package in `tested` is all its own (`a/**`, a first tests/ directory
# included). Any directory that holds a package avoids `**`, so a new sibling
# or nested crate added on a PR stays unclaimed on the base. A tested root
# package, or a tested package holding nested packages, emits its own direct
# files (`*`) and Cargo's target directories (`src`, `tests`, `benches`,
# `examples`), recursing into any target directory that holds a package
# rather than swallowing it with `**`. Non-target fixture directories (`*` and
# `fixtures/**`) are emitted only at workspace level (outside any untested
# package) or inside a package in `tested`, never while walking through an
# untested enclosing package to reach a nested one. When `tested` selects no
# package in `packages`, nothing is claimed (`[ ]`).
# Only builtins: the negative run's tests (crates/burrow-flake-check/tests/workflows) import it.
{ root, prefix, packages, include, tested ? packages }:
let
  inherit (builtins) any attrNames concatMap elem readDir stringLength substring;
  hasPrefix = p: s: substring 0 (stringLength p) s == p;
  # A name as a glob takes it literally.
  escape = builtins.replaceStrings [ "\\" "*" "?" "[" ] [ "\\\\" "\\*" "\\?" "\\[" ];
  join = a: b: if a == "" then b else if b == "" then a else "${a}/${b}";
  at = rel: glob: join (escape (join prefix rel)) glob;
  holds = rel: any (p: hasPrefix "${rel}/" p) packages;
  # Cargo's own target directories.
  targets = [ "src" "tests" "benches" "examples" ];
  walk = owner: rel:
    let
      isPkg = elem rel packages;
      isTested = elem rel tested;
      thisOwner =
        if isPkg then (if isTested then "tested" else "untested")
        else owner;
      claimed = thisOwner != "untested";
      entries = readDir (if rel == "" then root else root + "/${rel}");
      own = if isPkg && isTested then targets else [ ];
      step = sub:
        if holds sub then walk thisOwner sub
        else if elem sub packages then (if elem sub tested then [ (at sub "**") ] else [ ])
        else if claimed then [ (at sub "**") ]
        else [ ];
    in
    (if claimed then [ (at rel "*") ] else [ ])
    ++ concatMap (d: step (join rel d)) own
    ++ concatMap (name:
      let sub = join rel name; in
      if entries.${name} != "directory" || elem name own then [ ]
      else step sub) (attrNames entries);
in
if !(any (p: elem p packages) tested) then [ ]
else walk null "" ++ concatMap (p: [ (escape p) "${escape p}/**" ]) include
