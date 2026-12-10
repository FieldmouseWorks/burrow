# burrow.lib.project: a project's dev shell and its gate, so each repo's
# flake.nix is a few lines and gets better when burrow does (Renovate bumps
# the burrow input, pinned by commit as templates/project/flake.nix has it).
#
#   inputs.burrow.url = "git+https://github.com/FieldmouseWorks/burrow?ref=main&rev=COMMIT";
#   outputs = { self, burrow }: burrow.lib.project {
#     inherit self;
#     rust = { };                      # or { dir = "client"; }
#     python = { };
#   };
#
# `nix develop` gets the toolchains; `nix flake check` is the gate: what it
# runs is the same on a laptop, in an agent's sandbox and in CI. The checks
# are hermetic (the Nix sandbox, no network). A repo's heavier gates (VM
# replays, browsers, databases) stay its own and run in `nix develop`. A Rust
# workspace's binaries are its packages.default, for machines to install.
# Every project's gate also looks for secrets in its tracked files.
{ nixpkgs, rust-overlay, crane }:
{
  self,
  systems ? [ "x86_64-linux" "aarch64-linux" ],
  # Rust: fmt, clippy (all targets, warnings are errors) and the tests of the
  # Cargo workspace in DIR, built with the toolchain DIR/rust-toolchain.toml
  # (or the repo root's) pins; latest stable without one. `test = false` skips
  # the tests (say, when they need a database); `testInputs = pkgs: [ pkgs.git ]`
  # puts tools the tests run on their PATH, and `runtimeInputs` the same on
  # every program the package installs, so a program that runs git carries
  # the git it was built with, whatever PATH starts it. `include = [ "docs/spec.md" ]`
  # names files outside DIR, from the repo's root, that the tests read: the
  # checks then build from the root with DIR and only those, so a test finds
  # each where a checkout has it. A workspace that links native
  # libraries names them for every build, check and the dev shell:
  # `nativeBuildInputs = pkgs: [ pkgs.pkg-config ]` for the tools its build
  # scripts run, `buildInputs = pkgs: [ pkgs.alsa-lib ]` for the libraries.
  # `members = true` (a workspace with no root package) makes each member
  # with a binary a package of its own, named as its crate and built from
  # only the code of the members it reaches by path: what runs one program
  # rebuilds for a change to code that reaches it, or to a manifest or the
  # lockfile, which the shared dependency build (deps) is made from.
  # packages.default then joins them. Each package's tests are a check of
  # its own, rust-test-PACKAGE, built without the other packages' tests, so
  # a change to one package's tests reruns only its own; `readsTests =
  # [ "lints" ]` names the packages whose tests read every package's tests
  # (a lint over them), whose checks build with them all. `testBins =
  # { cli-tests = [ "cli" ]; }` names, for a package whose tests run other
  # packages' programs, those packages: its check builds their programs
  # first (`cargo build --bins -p`), beside its tests where `cargo test
  # --workspace` would have (its testBinaries holds only the tests).
  rust ? null,
  # Python: ruff's error rules (syntax errors, undefined names) over DIRS.
  # `format = true` also holds them to `ruff format`.
  python ? null,
  # Node: the current LTS in the dev shell. Its checks stay in the repo's own
  # CI, which needs node_modules.
  node ? null,
  # More dev shell tools: pkgs: [ pkgs.godot ].
  packages ? (_: [ ]),
  # More hermetic checks: pkgs: { name = derivation; }. A check that reads
  # test files without running them all says which it runs, as git glob
  # pathspecs from the repo's root: `passthru.testFiles = [ "server/**" ]`,
  # or `[ ]` for one that runs none (a formatter, a lint). The negative run
  # (flake-check.yml) counts a new test as passing on the old code only
  # where a check that runs it passed; one that doesn't say runs every test
  # it reads.
  checks ? (_: { }),
}:
let
  lib = nixpkgs.lib;
  forAll = f: lib.genAttrs systems (system: f (import nixpkgs {
    inherit system;
    overlays = [ rust-overlay.overlays.default ];
  }));

  rustCfg = {
    dir = ".";
    test = true;
    testInputs = _: [ ];
    runtimeInputs = _: [ ];
    include = [ ];
    members = false;
    readsTests = [ ];
    testBins = { };
    nativeBuildInputs = _: [ ];
    buildInputs = _: [ ];
  } // (if rust == null then { } else rust);
  pyCfg = { dirs = [ "." ]; format = false; } // (if python == null then { } else python);
  rustDir = if rustCfg.dir == "." then self else self + "/${rustCfg.dir}";
  # The commit the packages are built from: a dirty tree's says so, and a
  # path with no git has none.
  rev = self.rev or self.dirtyRev or null;

  # What the repo's rust-toolchain(.toml) asks for, as rust-overlay's
  # fromRustupToolchain takes it; without one, latest stable with rustfmt and
  # clippy and nothing else (rustup's default profile would add 700 MiB of
  # offline docs to every build that needs the toolchain).
  toolchainSpec =
    let
      file = lib.findFirst builtins.pathExists null [
        (rustDir + "/rust-toolchain.toml")
        (rustDir + "/rust-toolchain")
        (self + "/rust-toolchain.toml")
        (self + "/rust-toolchain")
      ];
      text = builtins.readFile file;
      # The legacy rust-toolchain file is either TOML or just the channel.
      spec =
        if lib.hasInfix "[toolchain]" text then (builtins.fromTOML text).toolchain
        else { channel = lib.trim text; };
    in
    { components = [ ]; } // (if file != null then spec else { channel = "stable"; profile = "minimal"; components = [ "rustfmt" "clippy" ]; });

  # extra: components on top of the repo's own (the shell's rust-analyzer).
  toolchainFor = pkgs: extra:
    pkgs.rust-bin.fromRustupToolchain (toolchainSpec // {
      components = toolchainSpec.components ++ extra;
    });

  craneFor = pkgs: (crane.mkLib pkgs).overrideToolchain (toolchainFor pkgs [ ]);

  # What a package's build adds so each program it installs finds
  # rust.runtimeInputs ahead of its caller's PATH: nothing without any.
  runtime = pkgs: let tools = rustCfg.runtimeInputs pkgs; in lib.optionalAttrs (tools != [ ]) {
    nativeBuildInputs = rustCfg.nativeBuildInputs pkgs ++ [ pkgs.makeWrapper ];
    postInstall = ''
      for p in $out/bin/*; do
        wrapProgram "$p" --prefix PATH : ${lib.makeBinPath tools}
      done
    '';
  };

  # The workspace's binaries, built for release: packages.default, what a
  # machine installs.
  rustPackage = pkgs: let shared = rustShared pkgs; in (craneFor pkgs).buildPackage ({
    src = packageSource pkgs;
    strictDeps = true;
    nativeBuildInputs = rustCfg.nativeBuildInputs pkgs;
    buildInputs = rustCfg.buildInputs pkgs;
    cargoArtifacts = shared.release;
    inherit (shared.settings) cargoVendorDir RUSTC;
    cargoExtraArgs = "--locked --workspace";
    # The gate runs the tests.
    doCheck = false;
    # The commit, for what holds a package to one (burrow.ledger.package).
    passthru = { inherit rev; };
  } // runtime pkgs);

  # rust.members: each member with a binary, built alone (`cargo build -p`)
  # from the code of the packages it reaches (coneOf) and, of every other,
  # only what Cargo reads to load the workspace: its manifest and the
  # stand-in for each of its targets that the shared dependency build's
  # source has. Its dependencies are built there already (deps).
  readToml = path: builtins.fromTOML (builtins.readFile path);
  rootToml = readToml (rustDir + "/Cargo.toml");
  memberDirs =
    let dirs = rootToml.workspace.members or [ ]; in
    if rootToml ? package then throw "rust.members: the workspace in ${rustCfg.dir} has a root package; members wants one without"
    else if lib.any (d: builtins.match ".*[*?[].*" d != null) dirs then throw "rust.members: name each member in ${rustCfg.dir}/Cargo.toml, not by a glob"
    else dirs;
  memberToml = dir: readToml (rustDir + "/${dir}/Cargo.toml");
  # A manifest's dependency tables, by kind and by target.
  depTables = toml:
    lib.concatMap (t: map (kind: t.${kind} or { }) [ "dependencies" "dev-dependencies" "build-dependencies" ])
      ([ toml ] ++ lib.attrValues (toml.target or { }));
  # What the packages are built from: the workspace's Cargo sources, less
  # its tests (cargoTests). A member's package takes its own part of it.
  packageSource = pkgs: lib.cleanSourceWith {
    src = (craneFor pkgs).cleanCargoSource rustDir;
    name = "source";
    filter = path: type: !(cargoTests (toString path) type);
  };
  # Whether PATH (a source file's absolute path) of TYPE is tests that
  # Cargo builds a package's library and programs without, which a package
  # leaves out of its source: it runs no test (doCheck = false), so a change
  # to a test alone leaves the package, and every check built from it, as it
  # was. The checks that run tests (rustChecks) take the whole directory,
  # and the negative run (flake-check.yml) builds only the checks a PR's
  # tests change, so it builds those, not every machine test that runs the
  # programs. Only what is plainly tests goes, and whatever a build could
  # need stays:
  # - a package's integration tests: the `tests` directory beside its
  #   manifest;
  # - a module whatever its name (its file, its mod.rs, its directory of
  #   modules, or the file a #[path] names) that every declaration reading
  #   it marks #[cfg(test)] (`#[cfg(test)] mod tests;`,
  #   `#[cfg(test)] #[path = "sweep_tests.rs"] mod tests;`), which Cargo
  #   drops before reading its file, and nothing a declaration without it
  #   reads (a program in src/bin named tests has no module declaring it);
  # and neither when it is, or holds, a target's file (a test target's
  # included: Cargo checks a declared target's file is there; src/lib.rs
  # and src/main.rs are always ones), anything in a directory Cargo finds
  # targets in by itself (src/bin, examples, benches), or a crate, nor
  # anywhere in a package with a build script or whose Rust, outside what
  # it leaves out, has any include!, include_str! or include_bytes! at all
  # (their argument can be computed), a path attribute naming tests or
  # inside a cfg_attr, an inline module block that isn't #[cfg(test)]
  # (whose reads can't be told from here), or any mod or path attribute
  # that isn't a declaration it reads, nor in a package that loads a module
  # from another crate's directory or outside its own, or whose modules
  # another package loads. Declarations are read from the code as Rust
  # lexes it, without its comments and strings. What no reading of the text
  # can see (a macro from another crate that includes a file named at the
  # call, a proc macro reading one) the rust-package-sources check sees:
  # the build itself, from the whole directory, says which files it read.
  cargoTests = path: type:
    let
      name = baseNameOf path;
      dir = dirOf path;
      at = pathOf;
      pkg = packageOf (builtins.unsafeDiscardStringContext dir);
      integration = name == "tests" && type == "directory" && dir == pkg.dir;
      module = (type == "directory" || lib.hasSuffix ".rs" name) && pkg.modules.${path} or false;
    in
    pkg != null && (integration || module) && pkg.prunable && !(pkg.kept path)
    && !(type == "directory" && lib.any (f: baseNameOf f == "Cargo.toml") (lib.filesystem.listFilesRecursive (at path)));
  # Every package Cargo loads, by its directory's absolute path, with its
  # targets' files and build script (as absolute paths, `..` resolved) and
  # whether cargoTests may leave anything of it out. Cargo loads the root
  # manifest, the workspace's members (globs matched as Cargo does, less its
  # exclude), and whatever any of those depends on by path, its own or the
  # workspace's; any other Cargo.toml (a fixture) is just a file.
  rustRoot = builtins.unsafeDiscardStringContext (toString rustDir);
  # An absolute path under rustRoot, as a path into rustDir: read through
  # it as Nix read the source, whatever the file's name.
  pathOf = p: if p == rustRoot then rustDir else rustDir + "/${lib.removePrefix "${rustRoot}/" p}";
  # PATH, relative to DIR, as an absolute path, with `.` and `..` resolved.
  resolvePath = dir: rel: "/" + lib.concatStringsSep "/" (lib.foldl'
    (acc: part: if part == "" || part == "." then acc else if part == ".." then lib.init acc else acc ++ [ part ])
    [ ] (lib.splitString "/" "${dir}/${rel}"));
  # The workspace's members its manifest names: those its globs match, less
  # its exclude.
  cargoMembers =
    let
      ws = rootToml.workspace or { };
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
    in
    builtins.filter
      (d: d != rustRoot && lib.any (g: builtins.match (globRegex g) (relOf d) != null) (ws.members or [ ])
        && !(cargoExcluded d))
      manifestDirs;
  # The root and the members, and what they reach by path through the
  # directories THROUGH takes.
  cargoReach = through: map (x: x.key) (builtins.genericClosure {
    startSet = map (key: { inherit key; }) ([ rustRoot ] ++ cargoMembers);
    # One outside the directory isn't built from it.
    operator = x: map (key: { inherit key; })
      (builtins.filter (d: lib.hasPrefix "${rustRoot}/" d && through d) (pathDepsOf x.key));
  });
  cargoDirs = cargoReach (_: true);
  # A directory under rustRoot from it, with a trailing slash.
  relOf = d: lib.removePrefix "${rustRoot}/" d + "/";
  # Whether the workspace's exclude leaves DIR out of its members.
  cargoExcluded = d: lib.any (e: lib.hasPrefix (relOf (resolvePath rustRoot e)) (relOf d)) (rootToml.workspace.exclude or [ ]);
  # The directories DIR's manifest depends on by path.
  pathDepsOf = dir: lib.concatMap (t: lib.concatLists (lib.mapAttrsToList (name: d:
    let inherited = rootToml.workspace.dependencies.${name} or { }; in
    if !builtins.isAttrs d then [ ]
    else if d ? path then [ (resolvePath dir d.path) ]
    else if (d.workspace or false) && builtins.isAttrs inherited && inherited ? path then [ (resolvePath rustRoot inherited.path) ]
    else [ ]) t)) (depTables (readToml (pathOf "${dir}/Cargo.toml")));
  # The package a directory under rustRoot is in: the nearest one, itself
  # included, whose manifest has a [package], or null.
  packageOf = d:
    if cargoPackages ? ${d} then cargoPackages.${d}
    else if d == rustRoot || !(lib.hasPrefix "${rustRoot}/" d) then null
    else packageOf (dirOf d);
  # The packages DIR builds on: itself and those it depends on by path, dev
  # and build dependencies too, as Cargo loads them.
  coneOf = dir: map (x: x.key) (builtins.genericClosure {
    startSet = [ { key = dir; } ];
    operator = x: map (key: { inherit key; }) (builtins.filter (d: cargoPackages ? ${d}) (pathDepsOf x.key));
  });
  # The packages `cargo test --workspace` tests, by directory: with no
  # [workspace], the root package alone; with one, the members, a root
  # package among them, and what they depend on by path in the directory,
  # as Cargo finds them, so never through a package the exclude leaves out
  # or one that is a workspace of its own. Each with its name and its
  # directory from the workspace's root ("" for a root package).
  testedDirs =
    if !(rootToml ? workspace) then [ rustRoot ]
    else builtins.filter (d: cargoPackages ? ${d})
      (cargoReach (d: !(cargoExcluded d) && !(readToml (pathOf "${d}/Cargo.toml") ? workspace)));
  nameOf = d: cargoPackages.${d}.toml.package.name;
  fromRust = d: if d == rustRoot then "" else lib.removePrefix "${rustRoot}/" d;
  cargoPackages =
    let
      info = dir:
        let
          toml = readToml (pathOf "${dir}/Cargo.toml");
          resolve = resolvePath dir;
          kinds = { bin = "src/bin"; example = "examples"; bench = "benches"; test = "tests"; };
          targets = lib.concatLists (lib.mapAttrsToList (k: d: lib.concatMap
            (t: if t ? path then [ (resolve t.path) ] else [ (resolve "${d}/${t.name}.rs") (resolve "${d}/${t.name}/main.rs") ])
            (toml.${k} or [ ])) kinds)
            ++ lib.optional (toml.lib.path or null != null) (resolve toml.lib.path)
            ++ lib.optional (builtins.isString (toml.package.build or null)) (resolve toml.package.build)
            # And Cargo's own: a library and a program at their default paths
            # (src/bin, examples and benches are kept whole, kept).
            ++ [ (resolve "src/lib.rs") (resolve "src/main.rs") ];
          build = builtins.pathExists (pathOf "${dir}/build.rs") && (toml.package.build or true) != false
            || builtins.isString (toml.package.build or null);
          str = f: builtins.unsafeDiscardStringContext (toString f);
          files = lib.filesystem.listFilesRecursive (pathOf dir);
          names = builtins.filter (f: lib.hasSuffix ".rs" (str f)) files;
          # The crates inside it (any directory with a Cargo.toml, loaded or
          # not): their files are theirs, never its modules.
          nested = map (f: dirOf (str f)) (builtins.filter (f: baseNameOf (str f) == "Cargo.toml" && dirOf (str f) != dir) files);
          own = file: !(lib.any (d: file == d || lib.hasPrefix "${d}/" file) nested);
          # Whether a module's attributes make it #[cfg(test)]: cfg(test), or
          # cfg(all(...)) with test among its terms.
          isTest = attrs: builtins.match
            ".*#[[]cfg[(](test|all[(]([^()]*,)?[[:space:]]*test[[:space:]]*(,[^()]*)?[)])[)][]].*" attrs != null;
          count = re: s: builtins.length (builtins.filter builtins.isList (builtins.split re s));
          # Rust's tokens, as far as the scans need them: a file's code with
          # its comments gone and every string blanked to "\", which no
          # #[path] reads, but a path attribute's plain one. So no comment
          # or string makes or hides a declaration or an attribute. A char
          # literal is blanked to '_', so its quote starts no string and its
          # bracket closes no attribute. Its tokens
          # are matched once, so the forms they don't lex are found before
          # lexing can hide them.
          tokens = text: builtins.split ("(" + lib.concatStringsSep "|" [
            ''path[[:space:]]*=[[:space:]]*"[^"\\]*"''
            ''"([^"\\]|\\.)*"''
            ''b?r"[^"]*"''
            ''b?r#"([^"]|"+[^"#])*"+#''
            "'([^'\\\\]|\\\\.)'"
            "//[^\n]*"
            ''/[*]([^*]|[*]+[^*/])*[*]+/''
          ] + ")") text;
          lex = lib.concatMapStrings (m:
            if builtins.isString m then m
            else
              let c = builtins.substring 0 1 (builtins.head m); in
              if c == "/" then " " else if c == "p" then builtins.head m else if c == "'" then "'_'" else ''"\"'');
          # What those tokens don't lex: a block comment with one nested in
          # it (the token ends at the inner one's close), a shebang line
          # (which Rust drops before lexing) and a raw string with more than
          # one #.
          unlexable = text: toks:
            lib.any (m: builtins.isList m && (let t = builtins.head m; in
              lib.hasPrefix "/*" t && lib.hasInfix "/*" (builtins.substring 2 (builtins.stringLength t) t))) toks
            || (let body = lib.removePrefix (builtins.fromJSON ''"\ufeff"'') text; in
              lib.hasPrefix "#!" body && !(lib.hasPrefix "#![" body))
            || count ''r##+"'' text > 0;
          attrsRe = ''((#[[:space:]]*[[][^]]*[]][[:space:]]*)*)(pub([(][^)]*[)])?[[:space:]]+)?mod[[:space:]]+(r#)?([[:alnum:]_]+)[[:space:]]*'';
          # A path attribute, and the word mod.
          pathRe = ''#[[:space:]]*[[][[:space:]]*path[^[:alnum:]_]'';
          modRe = ''(^|[^[:alnum:]_])mod([^[:alnum:]_]|$)'';
          # What cargoTests keeps however a file is declared: a target's file
          # and any directory holding one, what a declaration that isn't
          # #[cfg(test)] reads, and the directories Cargo finds targets in
          # itself, with all they hold and the directories holding them.
          auto = map (d: "${dir}/${d}") [ "src/bin" "examples" "benches" ];
          kept = path: lib.any (t: t == path || lib.hasPrefix "${path}/" t) (targets ++ needed ++ auto)
            || lib.any (d: lib.hasPrefix "${d}/" path) auto;
          # Whether its Rust reads what can't be told from here: any include
          # macro (its argument can be computed), a path attribute naming
          # tests, inside a cfg_attr, or in a string this doesn't read (raw or
          # escaped), an inline module block that isn't #[cfg(test)], inside
          # which the declarations' paths are relative to a directory this
          # doesn't follow, or, in its own files, any mod or path attribute
          # that isn't a declaration this reads (or is a raw identifier, or
          # has brackets in it), and code the tokens above don't lex.
          # Each is looked for in the file as written and as lexed. A file of
          # its own that it leaves out (an integration test, a test module
          # or a file in one's directory) doesn't count: Cargo builds the
          # package without reading it. A crate's inside it does: it's built
          # from what it reads.
          testDirs = [ "${dir}/tests" ] ++ builtins.filter (p: modules.${p}) (builtins.attrNames modules);
          out = file: own file && !(kept file) && (modules.${file} or false || lib.any (p: lib.hasPrefix "${p}/" file) testDirs);
          unclear = lib.any (d: d.unresolved && !(out d.file)) declarations || lib.any (x:
            !(out x.file) && (lib.any (s:
              count "include(_str|_bytes)?[[:space:]]*!|[^[:alnum:]_]path[[:space:]]*=[[:space:]]*\"([^\"]*/)?tests(/|[.]rs\")|cfg_attr[[:space:]]*[(][^]]*[^[:alnum:]_]path[[:space:]]*=" s > 0
              || lib.any (m: builtins.isList m && !(isTest (builtins.elemAt m 0))) (builtins.split (attrsRe + "[{]") s))
              [ x.text x.code ]
              || x.unlexed || count ''/[*]|[*]/'' x.code > 0
              # A path or cfg_attr attribute named by a raw identifier, or an
              # attribute with brackets inside it, which the scan reads only
              # up to the first ].
              || count ''r#(path|cfg_attr)([^[:alnum:]_]|$)'' x.code > 0
              || count ''#[[:space:]]*[[][^]]*[[]'' x.code > 0
              || own x.file && (count modRe x.code != builtins.length x.decls + count (attrsRe + "[{]") x.code
                || count pathRe x.code != lib.foldl' (n: d: n + count pathRe d.attrs) 0 x.decls))) sources;
          # Each Rust file in it, lexed, with its own files' `mod NAME;` and
          # the attributes just before each.
          sources = map (r: rec {
            file = str r;
            here = dirOf file;
            base = baseNameOf file;
            text = builtins.readFile r;
            toks = tokens text;
            code = lex toks;
            unlexed = unlexable text toks;
            decls = lib.optionals (own file) (map (m: { attrs = builtins.elemAt m 0; name = builtins.elemAt m 5; })
              (builtins.filter builtins.isList (builtins.split (attrsRe + ";") code)));
          }) names;
          scans = builtins.filter (x: own x.file) sources;
          # A declaration's #[path] file, relative to the declaring file's
          # directory: null without one, false for one in a string this
          # doesn't read (raw, escaped or empty) or more than one.
          pathed = here: attrs:
            let
              plain = builtins.match ''.*#[[:space:]]*[[][[:space:]]*path[[:space:]]*=[[:space:]]*"([^"\\]+)"[[:space:]]*[]].*'' attrs;
              n = count pathRe attrs;
            in
            if n == 0 then null
            else if n == 1 && plain != null then resolvePath here (builtins.head plain)
            else false;
          # The files a #[path] loads.
          loaded = lib.concatMap (x: lib.concatMap (d: let p = pathed x.here d.attrs; in lib.optional (builtins.isString p) p) x.decls) scans;
          # Every declaration as what it reads (its module's file, mod.rs and
          # directory of modules, or its #[path]'s file) and whether it's
          # #[cfg(test)]. Beside a crate root, a mod.rs or a file a #[path]
          # loads, a module's files are its siblings; beside FILE.rs, in
          # FILE/; a file loaded both ways has both.
          declarations = lib.concatMap (x:
            let
              root = x.base == "mod.rs" || builtins.elem x.file targets;
              children = lib.optional (root || builtins.elem x.file loaded) x.here
                ++ lib.optional (!root) "${x.here}/${lib.removeSuffix ".rs" x.base}";
            in
            map (d:
              let p = pathed x.here d.attrs; in
              {
                inherit (x) file;
                test = isTest d.attrs;
                unresolved = p == false;
                reads = if builtins.isString p then [ p ]
                  else lib.concatMap (c: [ "${c}/${d.name}.rs" "${c}/${d.name}/mod.rs" "${c}/${d.name}" ]) children;
              })
              x.decls)
            scans;
          # Each path some declaration reads, as whether every one that reads
          # it is #[cfg(test)].
          modules = lib.mapAttrs (_: ds: lib.all (d: d.test) ds)
            (lib.groupBy (x: x.path) (lib.concatMap (d: map (path: { inherit path; inherit (d) test; }) d.reads) declarations));
          # What a declaration that isn't #[cfg(test)] reads: never left out,
          # nor any directory holding it.
          needed = lib.concatMap (d: lib.optionals (!d.test) d.reads) declarations;
          # What its declarations read past its own files: a crate's inside
          # it, or anything outside it. Whose modules those are, and what
          # they declare in turn, is read by neither side, so neither may
          # leave anything out.
          crossing = lib.concatMap (d: lib.optionals (!(out d.file))
            (builtins.filter (p: !(own p && lib.hasPrefix "${dir}/" p)) d.reads)) declarations;
        in
        lib.nameValuePair dir { inherit dir toml build modules kept crossing; prunable = !build && !unclear && crossing == [ ]; };
      infos = map info (builtins.filter (d: (readToml (pathOf "${d}/Cargo.toml")) ? package) cargoDirs);
      crossed = lib.concatMap (x: x.value.crossing) infos;
      reached = d: lib.any (p: p == d || lib.hasPrefix "${d}/" p || lib.hasPrefix "${p}/" d) crossed;
    in
    lib.listToAttrs (map (x: x // { value = x.value // { prunable = x.value.prunable && !(reached x.name); }; }) infos);
  hasBinary = dir:
    (memberToml dir).bin or [ ] != [ ]
    || builtins.pathExists (rustDir + "/${dir}/src/main.rs")
    || builtins.pathExists (rustDir + "/${dir}/src/bin");
  memberPackage = pkgs: shared: dir:
    let
      craneLib = craneFor pkgs;
      toml = memberToml dir;
      name = toml.package.name;
      version = toml.package.version or "0.0.0";
      cone = coneOf (resolvePath rustRoot dir);
      others = builtins.filter (d: !(builtins.elem d cone)) (lib.attrNames cargoPackages);
      # Another package's stand-in, beside its own manifest: crane's empty
      # target files, and an empty build script where it has one (one that
      # links a library must), wherever its manifest puts it.
      standIn = d:
        let
          at = lib.escapeShellArg (fromRust d);
          b = cargoPackages.${d}.toml.package.build or true;
          script = lib.escapeShellArg (fromRust (resolvePath d (if builtins.isString b then b else "build.rs")));
        in
        ''
          mkdir -p ${at}
          cp -rn --no-preserve=mode ${shared.standIn}/${at}/. ${at}/
        '' + lib.optionalString cargoPackages.${d}.build ''
          mkdir -p "$(dirname ${script})"
          touch ${script}
        '';
    in
    craneLib.buildPackage ({
      pname = name;
      version = if builtins.isAttrs version then rootToml.workspace.package.version else version;
      src = lib.cleanSourceWith {
        src = craneLib.cleanCargoSource rustDir;
        name = "${name}-source";
        filter = path: type:
          let p = toString path; in
          (lib.any (d: p == d || lib.hasPrefix "${d}/" p) cone
            || type == "directory" && lib.any (d: lib.hasPrefix "${p}/" "${d}/") (lib.attrNames cargoPackages)
            || builtins.elem p [ "${rustRoot}/Cargo.toml" "${rustRoot}/Cargo.lock" ]
            || baseNameOf p == "Cargo.toml" && cargoPackages ? ${dirOf p})
          && !(cargoTests p type);
      };
      postPatch = lib.concatMapStrings standIn others;
      # The commit, for what holds a package to one (burrow.ledger.package).
      passthru = { inherit rev; };
      strictDeps = true;
      nativeBuildInputs = rustCfg.nativeBuildInputs pkgs;
      buildInputs = rustCfg.buildInputs pkgs;
      cargoArtifacts = shared.release;
      inherit (shared.settings) cargoVendorDir RUSTC;
      cargoExtraArgs = "--locked -p ${name}";
      doCheck = false;
      meta = lib.optionalAttrs ((toml.bin or [ ]) == [ ] && builtins.pathExists (rustDir + "/${dir}/src/main.rs")) {
        mainProgram = name;
      };
    } // runtime pkgs);
  memberPackages = pkgs:
    let
      shared = rustShared pkgs;
      members = lib.listToAttrs (map (dir: lib.nameValuePair (memberToml dir).package.name (memberPackage pkgs shared dir))
        (builtins.filter hasBinary memberDirs));
    in
    members // {
      default = pkgs.symlinkJoin {
        name = "${rootToml.workspace.metadata.crane.name or "workspace"}-${rootToml.workspace.package.version or "0.0.0"}";
        paths = lib.attrValues members;
        passthru = { inherit rev; };
      };
    };

  # What the checks build from: the whole directory, not only the Cargo
  # sources, since tests read fixtures. With files outside it to include, the
  # repo's root with only DIR and those, and the build in DIR (crane's way
  # for a workspace below its source's root).
  rustSrc =
    if rustCfg.include == [ ] then { src = lib.cleanSource rustDir; }
    else {
      src = lib.cleanSourceWith {
        src = lib.cleanSource self;
        filter = path: type:
          let rel = lib.removePrefix "${toString self}/" (toString path); in
          lib.any (p: rel == p || lib.hasPrefix "${p}/" rel || (type == "directory" && lib.hasPrefix "${rel}/" p))
            ([ rustCfg.dir ] ++ rustCfg.include);
      };
      # Each file alone: a flake's self is a store path, and a path into it
      # would make every check depend on the whole repo.
      cargoLock = builtins.path { path = rustDir + "/Cargo.lock"; name = "Cargo.lock"; };
      cargoToml = builtins.path { path = rustDir + "/Cargo.toml"; name = "Cargo.toml"; };
      postUnpack = ''
        cd "$sourceRoot"/${lib.escapeShellArg rustCfg.dir}
        sourceRoot=.
      '';
    };

  # Where rustSrc has the workspace, from its root.
  srcPrefix = lib.optionalString (rustCfg.include != [ ]) "${rustCfg.dir}/";
  # rustSrc less every package's tests (cargoTests), and a package's own
  # files (not those of a package inside it): a check of one package's tests
  # builds from the first with the second over it, so a change to another
  # package's tests leaves it as it was, and the other packages' code is
  # still there for a test that reads it.
  untestedSrc = lib.cleanSourceWith {
    inherit (rustSrc) src;
    name = "source";
    filter = path: type: !(cargoTests (builtins.unsafeDiscardStringContext (toString path)) type);
  };
  ownSource = d: lib.cleanSourceWith {
    src = lib.cleanSource (pathOf d);
    name = "source";
    filter = path: type:
      let
        p = builtins.unsafeDiscardStringContext (toString path);
        o = packageOf (if type == "directory" then p else dirOf p);
      in
      o != null && o.dir == d;
  };

  # What every Rust check and package builds on, per package set: the
  # settings they share (every member, as `cargo test` builds them, where
  # crane's default is release, which drops debug assertions and overflow
  # checks), crane's stand-in source (the manifests and lockfile, each
  # target an empty file) and on it the dependencies' builds, one a profile.
  # Cargo gives a dependency the features of the packages a command builds,
  # so each is built every way the checks and packages build it: the whole
  # workspace (clippy, rust-package-sources, a workspace's package) and each
  # package alone (its rust-test-PACKAGE, and its package under
  # rust.members), and a check that builds programs for its tests
  # (rust.testBins) has a layer of its own on the dev one (rustChecks). No
  # change to code rebuilds them, and every check and package compiles only
  # the workspace's own crates. Their targets go to the store as crane
  # packs them, compressed: the build store takes each in one upload, which
  # must end within its token's few minutes.
  rustShared = pkgs:
    let
      craneLib = craneFor pkgs;
      settings = {
        strictDeps = true;
        cargoExtraArgs = "--locked --workspace";
        CARGO_PROFILE = "dev";
        nativeBuildInputs = rustCfg.nativeBuildInputs pkgs;
        buildInputs = rustCfg.buildInputs pkgs;
        # One set of vendored crates for all of them: Cargo knows a built
        # dependency by its source's path. From the lockfile alone, which
        # is all that names them.
        cargoVendorDir = craneLib.vendorCargoDeps { cargoLock = builtins.path { path = rustDir + "/Cargo.lock"; name = "Cargo.lock"; }; };
        # And one compiler, the toolchain's, whatever else puts a rustc on
        # PATH first (a testInputs one, for tests that run rustc): Cargo
        # knows a built dependency by its compiler too, so built with
        # another it builds them all again. Its rustdoc too, which builds
        # the doctests against what that compiler built.
        RUSTC = lib.getExe' craneLib.rustc "rustc";
        RUSTDOC = lib.getExe' craneLib.rustc "rustdoc";
      };
      # The packages' side (release, the stand-in, rust-package-sources):
      # the directory alone, as the packages build from it. rust.include is
      # what the tests read, so no package waits on it, and a package
      # evaluates where only the directory is there (flake-check.yml builds
      # burrow-flake-check from a sparse checkout of crates and lib).
      packaged = settings // { src = lib.cleanSource rustDir; };
      # The checks' side (dev): rustSrc, with what the tests read beside
      # the directory. The stand-in keeps a .cargo/config.toml but nothing
      # beside it, where a config names files (a workspace wrapper). An
      # included .cargo goes in whole, each on its own so the stand-in
      # changes only with it.
      common = settings // rustSrc // {
        extraDummyScript = lib.concatMapStrings (p: ''
          mkdir -p $out/${p}
          chmod -R u+w $out/${p}
          cp -rT ${builtins.path { path = self + "/${p}"; name = "dot-cargo"; }} $out/${p}
          chmod -R u+w $out/${p}
        '') (builtins.filter (p: baseNameOf p == ".cargo") rustCfg.include);
      };
      deps = side: profile: commands: craneLib.buildDepsOnly (side // {
        # Named as crane names the workspace, or else as a workspace.
        pname = rootToml.package.metadata.crane.name or rootToml.package.name or rootToml.workspace.metadata.crane.name or "workspace";
        CARGO_PROFILE = profile;
        doCheck = false;
        buildPhaseCargoCommand = lib.concatMapStringsSep "\n" (c: "cargoWithProfile ${c}") commands;
      });
      alone = command: names: map (n: "${command} -p ${lib.escapeShellArg n}") names;
    in
    {
      inherit settings packaged common;
      standIn = craneLib.mkDummySrc packaged;
      dev = deps common "dev" ([ "check --locked --workspace --all-targets" ]
        ++ lib.optionals rustCfg.test (alone "test --locked --no-run" (map nameOf testedDirs)));
      release = deps packaged "release" ([ "build --locked --workspace" ]
        ++ lib.optionals rustCfg.members (alone "build --locked" (map (d: (memberToml d).package.name) (builtins.filter hasBinary memberDirs))));
    };

  rustChecks = pkgs:
    let
      craneLib = craneFor pkgs;
      inherit (rustShared pkgs) packaged common dev release;
      # PACKAGE's tests, `cargo test -p PACKAGE`, and their test executables.
      tests = d:
        let
          name = nameOf d;
          whole = builtins.elem name rustCfg.readsTests;
          extraBins = rustCfg.testBins.${name} or [ ];
          programs = lib.concatMapStrings (p: "cargoWithProfile build --locked --bins -p ${lib.escapeShellArg p}\n") extraBins;
          # untestedSrc with its own files over it, or all of it.
          view = common // {
            src = if whole then rustSrc.src else untestedSrc;
            pname = name;
            cargoArtifacts = dev;
            cargoExtraArgs = "--locked -p ${lib.escapeShellArg name}";
            postUnpack = lib.optionalString (!whole) ''
              cp -rT --no-preserve=ownership ${ownSource d} "$sourceRoot"/${lib.escapeShellArg (srcPrefix + fromRust d)}
              chmod -R u+w "$sourceRoot"
            '' + (rustSrc.postUnpack or "");
            # Nor on these. A test target packs to GiBs, more than the build
            # store takes in one upload: the base's pass never got there, and
            # each negative run built and ran it again to tell that the base
            # passes (#1730).
            doInstallCargoArtifacts = false;
          };
        in
        craneLib.cargoTest (view // {
          nativeBuildInputs = rustCfg.nativeBuildInputs pkgs ++ rustCfg.testInputs pkgs;
          # It reads the whole directory, but runs only its package's tests
          # and the fixtures beside them (lib/rust-test-files.nix).
          passthru.testFiles = import ./rust-test-files.nix {
            root = rustDir;
            prefix = if rustCfg.dir == "." then "" else rustCfg.dir;
            packages = map fromRust (lib.attrNames cargoPackages);
            tested = [ (fromRust d) ];
            inherit (rustCfg) include;
          };
          # Its test executables, built as it builds them but not run, each
          # in bin/, for a check that runs the tests a Nix build can't
          # (#[ignore]d, with --include-ignored) where they can, a VM test:
          # the sandbox's seccomp filter refuses every setxattr, so no ACL,
          # say. Only a change to its tests or to code changes them, and the
          # negative run builds a check that runs them only for those; such
          # a check says so in its testFiles. Its cargo arguments are written
          # into the command, as cargoTest writes them, so the shell unquotes
          # whatever escapeShellArg quotes; expanded from a variable, it
          # wouldn't.
          passthru.testBinaries = craneLib.mkCargoDerivation (builtins.removeAttrs view [ "cargoExtraArgs" ] // {
            pnameSuffix = "-test-binaries";
            nativeBuildInputs = rustCfg.nativeBuildInputs pkgs ++ [ pkgs.jq ];
            buildPhaseCargoCommand = ''
              cargoWithProfile test --locked -p ${lib.escapeShellArg name} --no-run --message-format json-render-diagnostics >"$TMPDIR/built.json"
            '';
            installPhaseCommand = ''
              mkdir -p $out/bin
              jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null) | .executable' \
                "$TMPDIR/built.json" | while read -r f; do cp "$f" $out/bin/; done
              [ -n "$(ls $out/bin)" ]
            '';
          });
        } // lib.optionalAttrs (extraBins != [ ]) {
          # The programs its tests run (rust.testBins), built first into the
          # target directory its tests run from. `cargo build --bins -p`
          # gives a dependency the features of the program alone, without
          # the dev-dependencies `cargo test` adds, so the dev build may hold
          # it built another way: this check's own layer on it builds that,
          # from the dev build's stand-in source, and crane stores only what
          # the layer adds. No other check changes.
          cargoArtifacts = craneLib.mkCargoDerivation (common // {
            src = dev.src;
            pname = name;
            pnameSuffix = "-test-programs-deps";
            cargoArtifacts = dev;
            doCheck = false;
            buildPhaseCargoCommand = programs;
          });
          preCheck = programs;
        });
      # A name that isn't a tested package's would leave the lint it means
      # without the tests it reads.
      unknown = lib.subtractLists (map nameOf testedDirs) rustCfg.readsTests;
      # rust.testBins: a tested package's name to a list of names, each a
      # workspace package with a program for `cargo build --bins -p`.
      binsShaped = builtins.isAttrs rustCfg.testBins
        && lib.all (v: builtins.isList v && lib.all builtins.isString v) (lib.attrValues rustCfg.testBins);
      binsUnknown = lib.subtractLists (map nameOf testedDirs) (lib.attrNames rustCfg.testBins);
      binsWithout = builtins.filter (p: !(lib.any (d: nameOf d == p && hasBinary (fromRust d)) testedDirs))
        (lib.concatLists (lib.attrValues rustCfg.testBins));
    in
    assert lib.assertMsg (unknown == [ ])
      "rust.readsTests names no package whose tests the checks run: ${toString unknown}";
    assert lib.assertMsg binsShaped
      "rust.testBins takes, for a tested package's name, a list of the packages whose programs its tests run";
    assert lib.assertMsg (binsUnknown == [ ])
      "rust.testBins names no package whose tests the checks run: ${toString binsUnknown}";
    assert lib.assertMsg (binsWithout == [ ])
      "rust.testBins names no package of the workspace with a program: ${toString binsWithout}";
    {
      # They read the tests, and clippy compiles them, but neither runs one.
      rust-fmt = craneLib.cargoFmt (rustSrc // { cargoExtraArgs = "--all"; passthru.testFiles = [ ]; });
      rust-clippy = craneLib.cargoClippy (common // {
        cargoArtifacts = dev;
        cargoClippyExtraArgs = "--all-targets -- -D warnings";
        # A check's output says only that it passed: nothing builds on its
        # target (checks/house-check-outputs.nix).
        doInstallCargoArtifacts = false;
        passthru.testFiles = [ ];
      });
      # The packages leave out the tests cargoTests finds by reading the
      # source, and what reading can't see, the build can: the workspace's
      # libraries and programs, built as a package builds them but from the
      # whole directory, read none of the files the packages leave out.
      # rustc's dep-info names every file a crate read: its modules, any
      # file include!d however its path was made, through whichever crate's
      # macro, and what a proc macro tracks. Built for release, as the
      # packages are, so code only release compiles is read too, and from
      # the directory alone, as they are.
      rust-package-sources = craneLib.mkCargoDerivation (packaged // {
        CARGO_PROFILE = "release";
        cargoArtifacts = release;
        pnameSuffix = "-package-sources";
        buildPhaseCargoCommand = "cargoWithProfile build --locked --workspace";
        doInstallCargoArtifacts = false;
        nativeBuildInputs = rustCfg.nativeBuildInputs pkgs ++ [ pkgs.diffutils ];
        installPhaseCommand = ''
          export LC_ALL=C
          (cd ${craneLib.cleanCargoSource rustDir} && find . -type f | sort) >"$TMPDIR/all"
          (cd ${packageSource pkgs} && find . -type f | sort) >"$TMPDIR/kept"
          comm -23 "$TMPDIR/all" "$TMPDIR/kept" | sed 's|^[.]/||' >"$TMPDIR/left"
          # Each file a dep-info names on a line of its own (a space in its
          # name escaped, as make reads it), from the workspace's root as
          # rustc and cargo ran there: as named, and with its links
          # followed to the file itself. Either way it's a file the
          # packages must have.
          find target -name '*.d' -exec grep -h '^[^ ].*:$' {} + | sed 's/:$//; s/\\\(.\)/\1/g' | sort -u >"$TMPDIR/named"
          { xargs -r -d '\n' realpath -m -s --relative-to="$PWD" -- <"$TMPDIR/named"
            xargs -r -d '\n' realpath -m --relative-to="$PWD" -- <"$TMPDIR/named"; } | sort -u >"$TMPDIR/read"
          if read=$(comm -12 "$TMPDIR/left" "$TMPDIR/read") && [ -n "$read" ]; then
            echo "The packages leave these out as tests, but building them reads them:"
            echo "$read"
            echo "Only #[cfg(test)] modules read each, as lib/project.nix's cargoTests reads the code; its comment says how it reads it."
            exit 1
          fi
          mkdir -p $out
        '';
        passthru.testFiles = [ ];
      });
    } // lib.optionalAttrs rustCfg.test (lib.listToAttrs (map (d: lib.nameValuePair "rust-test-${nameOf d}" (tests d)) testedDirs));

  # The house rules' "never commit secrets": gitleaks over every tracked
  # file (a flake's source is the repo's tracked tree), with its own rules for
  # credentials that have a known shape (GitHub, cloud and API tokens,
  # private keys), but not its generic "API key" guess, which takes every
  # invented test password for one. Its config also skips files by path
  # (lockfiles, SVGs, vendored and minified code), and a token in any tracked
  # text file is a leak, so here no allowlist names a path: one that does
  # nothing else goes, and one that ANDs a path with the rest goes whole
  # rather than widening to every file. A false alarm is answered in the
  # repo: `gitleaks:allow` in a comment on the line, or the finding's
  # fingerprint in .gitleaksignore. Files over 5 MB (recordings, databases)
  # and binaries aren't read.
  gitleaksConfig = pkgs: pkgs.runCommand "gitleaks.toml" { nativeBuildInputs = [ pkgs.remarshal pkgs.jq ]; } ''
    toml2json ${pkgs.gitleaks.src}/config/gitleaks.toml | jq '
      def unpathed: [ .[]
        | if has("paths") and ((.condition // "or") | ascii_downcase) == "and" then empty else del(.paths) end
        | select(has("regexes") or has("stopwords") or has("commits")) ];
      def allowlists: .allowlists = ((.allowlists // []) + [.allowlist // empty] | unpathed) | del(.allowlist);
      allowlists
      | .rules |= map(select(.id != "generic-api-key") | allowlists | if .allowlists == [] then del(.allowlists) end)
    ' > config.json
    # Fail closed on a config whose shape this no longer matches.
    jq -e '([.. | objects | select(has("paths") or has("allowlist"))] == []) and (.rules | length > 100)' config.json >/dev/null
    json2toml config.json $out
  '';
  # A finding is reported by file, line, rule and fingerprint, never by what
  # the file says: a public repo's CI log is public too. gitleaks' own output
  # stays out of the log, since it can quote a file: its verbose findings
  # show the line around a secret with only that secret redacted, and its
  # warning for a .gitleaksignore line that isn't a fingerprint quotes the
  # line, a token pasted there included. Leaks exit 2, so any other failure
  # (a scan that stopped, a bad config) still fails, with a pointer to
  # gitleaks' log in a build kept with --keep-failed.
  secretsCheck = pkgs: pkgs.runCommand "secrets" {
    nativeBuildInputs = [ pkgs.gitleaks pkgs.jq ];
    # It reads every file and runs none.
    passthru.testFiles = [ ];
  } ''
    cd ${self}
    status=0
    gitleaks dir --no-banner --redact --config ${gitleaksConfig pkgs} --max-target-megabytes 5 \
      --exit-code 2 --report-format json --report-path "$TMPDIR/leaks.json" . >"$TMPDIR/gitleaks.log" 2>&1 || status=$?
    if grep -q 'Invalid .gitleaksignore entry' "$TMPDIR/gitleaks.log"; then
      echo ".gitleaksignore has lines that aren't a fingerprint (FILE:RULE:LINE), and they ignore nothing"
    fi
    if [ -e "$TMPDIR/leaks.json" ]; then
      jq -r '.[] | "\(.File):\(.StartLine): \(.RuleID) (fingerprint \(.Fingerprint))"' "$TMPDIR/leaks.json"
    fi
    case $status in
      0) jq -e 'length == 0' "$TMPDIR/leaks.json" >/dev/null ;;
      2) exit 1 ;;
      *)
        echo "gitleaks stopped (exit $status) before it finished. Its log isn't shown here; nix build this check with --keep-failed and read gitleaks.log in the build directory it keeps."
        exit 1
        ;;
    esac
    touch $out
  '';

  pyChecks = pkgs:
    let dirs = lib.escapeShellArgs pyCfg.dirs; in
    {
      python-ruff = pkgs.runCommand "python-ruff" { nativeBuildInputs = [ pkgs.ruff ]; passthru.testFiles = [ ]; } ''
        cd ${self}
        ruff check --no-cache --select E9,F63,F7,F82 ${dirs}
        ${lib.optionalString pyCfg.format "ruff format --no-cache --check ${dirs}"}
        touch $out
      '';
    };
in
{
  devShells = forAll (pkgs: {
    default = pkgs.mkShell {
      packages =
        lib.optionals (rust != null) (
          [ (toolchainFor pkgs [ "rust-src" "rust-analyzer" ]) ]
          ++ rustCfg.nativeBuildInputs pkgs
        )
        ++ lib.optionals (python != null) [ pkgs.python3 pkgs.ruff pkgs.uv ]
        ++ lib.optional (node != null) pkgs.nodejs
        ++ packages pkgs;
      buildInputs = lib.optionals (rust != null) (rustCfg.buildInputs pkgs);
    };
  });

  checks = forAll (pkgs:
    { secrets = secretsCheck pkgs; }
    // lib.optionalAttrs (rust != null) (rustChecks pkgs)
    // lib.optionalAttrs (python != null) (pyChecks pkgs)
    // checks pkgs);

  formatter = forAll (pkgs: pkgs.nixfmt-rfc-style);
} // lib.optionalAttrs (rust != null) {
  packages = forAll (pkgs: if rustCfg.members then memberPackages pkgs else { default = rustPackage pkgs; });
}
