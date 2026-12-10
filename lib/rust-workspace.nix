# Which crates a Cargo directory's manifests make Cargo load, and which of
# them `cargo test --workspace` tests, read from the manifests alone
# (lib/project.nix's rust outputs, and checks/house-rust-workspace.nix).
#
# - lib: nixpkgs' lib;
# - rustDir: the directory with the root Cargo.toml, as a path.
#
# Directories are absolute paths as strings (rustRoot and below it);
# fromRust turns one into its path from rustDir ("" for rustDir itself).
{ lib, rustDir }:
let
  readToml = path: builtins.fromTOML (builtins.readFile path);
  rootToml = readToml (rustDir + "/Cargo.toml");
  ws = rootToml.workspace or { };
  rustRoot = builtins.unsafeDiscardStringContext (toString rustDir);
  # An absolute path under rustRoot, as a path into rustDir: read through
  # it as Nix read the source, whatever the file's name.
  pathOf = p: if p == rustRoot then rustDir else rustDir + "/${lib.removePrefix "${rustRoot}/" p}";
  tomlAt = d: readToml (pathOf "${d}/Cargo.toml");
  fromRust = d: if d == rustRoot then "" else lib.removePrefix "${rustRoot}/" d;
  # PATH, relative to DIR, as an absolute path, with `.` and `..` resolved.
  resolvePath = dir: rel: "/" + lib.concatStringsSep "/" (lib.foldl'
    (acc: part: if part == "" || part == "." then acc else if part == ".." then lib.init acc else acc ++ [ part ])
    [ ] (lib.splitString "/" "${dir}/${rel}"));
  # A directory's path from the root, with a trailing slash ("" for the root).
  relOf = d: if d == rustRoot then "" else lib.removePrefix "${rustRoot}/" d + "/";
  under = d: lib.hasPrefix "${rustRoot}/" d;
  # A manifest's dependency tables, by kind and by target.
  depTables = toml:
    lib.concatMap (t: map (kind: t.${kind} or { }) [ "dependencies" "dev-dependencies" "build-dependencies" ])
      ([ toml ] ++ lib.attrValues (toml.target or { }));
  excludedRels = map (e: relOf (resolvePath rustRoot e)) (ws.exclude or [ ]);
  # The members entries taken literally, as Cargo takes them against
  # exclude: a glob's only matches a directory named with its characters.
  literalRels = map (m: relOf (resolvePath rustRoot m)) (ws.members or [ ]);
  # Whether the workspace's exclude takes in directory D: one under it,
  # unless also under a members entry (Cargo's is_excluded).
  cargoExcluded = d: lib.any (e: lib.hasPrefix e (relOf d)) excludedRels
    && !(lib.any (m: lib.hasPrefix m (relOf d)) literalRels);
  # The directories DIR's manifest depends on by path, its own or the
  # workspace's.
  pathDepsOf = dir: lib.concatMap (t: lib.concatLists (lib.mapAttrsToList (name: d:
    let inherited = ws.dependencies.${name} or { }; in
    if !builtins.isAttrs d then [ ]
    else if d ? path then [ (resolvePath dir d.path) ]
    else if (d.workspace or false) && builtins.isAttrs inherited && inherited ? path then [ (resolvePath rustRoot inherited.path) ]
    else [ ]) t)) (depTables (tomlAt dir));
  # Cargo's member globs as regexes over a directory's path from the
  # root, with a trailing slash: `*`, `?`, `[...]` and `[!...]` within
  # a part, `**` for any number of parts, everything else literal, and
  # `.` and `..` parts resolved first. Matched against every directory
  # with a Cargo.toml, so a branch the glob doesn't reach is no error.
  globRegex = pattern:
    let
      parts = lib.foldl' (acc: p: if p == "" || p == "." then acc else if p == ".." then lib.init acc else acc ++ [ p ])
        [ ] (lib.splitString "/" pattern);
      # One character on: st is what's made so far, whether it's in a
      # class, and whether the class has nothing in it yet (where `!`
      # negates and `]` is itself, as a POSIX bracket takes it first).
      char = st: c:
        let add = x: st // { out = st.out + x; fresh = false; }; in
        if st.inClass then
          (if c == "]" && !st.fresh then add "]" // { inClass = false; }
          else if c == "!" && st.fresh && lib.hasSuffix "[" st.out then st // { out = st.out + "^"; }
          # A class's characters are its own: a POSIX bracket has no escapes.
          else add c)
        else if c == "[" then st // { out = st.out + "["; inClass = true; fresh = true; }
        else if c == "*" then add "[^/]*"
        else if c == "?" then add "[^/]"
        else if builtins.elem c [ "." "+" "(" ")" "{" "}" "|" "^" "$" "\\" "]" ] then add ("\\" + c)
        else add c;
      part = p: if p == "**" then "([^/]+/)*"
        else (lib.foldl' char { inClass = false; fresh = false; out = ""; } (lib.stringToCharacters p)).out + "/";
    in
    lib.concatStrings (map part parts);
  manifestDirs = map (f: builtins.unsafeDiscardStringContext (toString (dirOf f)))
    (builtins.filter (f: baseNameOf f == "Cargo.toml") (lib.filesystem.listFilesRecursive rustDir));
  # The workspace's explicit members: its globs matched, less its exclude.
  members = builtins.filter
    (d: d != rustRoot && lib.any (g: builtins.match (globRegex g) (relOf d) != null) (ws.members or [ ])
      && !(cargoExcluded d))
    manifestDirs;
  # START and every directory it reaches by path, through those
  # `FOLLOW FROM DIR` lets in for a dependency DIR of FROM's.
  closure = start: follow: map (x: x.key) (builtins.genericClosure {
    startSet = map (key: { inherit key; }) start;
    operator = x: map (key: { inherit key; }) (builtins.filter (follow x.key) (pathDepsOf x.key));
  });
in
{
  inherit readToml rootToml rustRoot pathOf fromRust resolvePath relOf under depTables cargoExcluded pathDepsOf closure;
  # Every package Cargo loads, by its directory: the root manifest, the
  # workspace's members (globs matched as Cargo does, less its exclude),
  # and whatever any of those depends on by path; any other Cargo.toml (a
  # fixture) is just a file.
  # One outside the directory isn't built from it.
  cargoDirs = closure ([ rustRoot ] ++ members) (_: under);
  # The packages `cargo test --workspace` tests. Without a [workspace],
  # the root package alone: its path dependencies are other packages, not
  # members. With one, the root package, its explicit members, and every
  # path dependency under it that isn't excluded or a workspace of its
  # own (Cargo's implicit members), nor anything reached only through one
  # of those.
  testedDirs =
    if !(rootToml ? workspace) then lib.optional (rootToml ? package) rustRoot
    else builtins.filter (d: d != rustRoot || rootToml ? package)
      (closure ([ rustRoot ] ++ members) (_: d: under d && !(cargoExcluded d) && !((tomlAt d) ? workspace)));
}
