# lib/project.nix's rust.members, on tests/house/rust-members: each program
# a package of its own that runs, packages.default with both, and each built
# from only the code it reaches, so a change to another member's code leaves
# it as it was. And every package and test check builds on the workspace's
# shared dependency builds, which hold what each of them builds already.
{ self, pkgs }:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  fixture = "tests/house/rust-members";
  # The repo as a store path, as a flake's self is, with only the fixture
  # and the toolchain file its own links to, less what `keep` leaves out.
  project = keep: (projectWith keep { }).packages.${system};
  projectWith = keep: extra: self.lib.project {
    self = builtins.path {
      path = ./..;
      name = "source";
      filter = path: _:
        let rel = lib.removePrefix "${toString ./..}/" (toString path); in
        keep rel && lib.any (p: rel == p || lib.hasPrefix "${p}/" rel || lib.hasPrefix "${rel}/" p)
          [ fixture "crates/rust-toolchain.toml" ];
    };
    systems = [ system ];
    rust = { dir = fixture; members = true; } // extra;
  };
  all = project (_: true);
  checks = (projectWith (_: true) { }).checks.${system};
  hello = all.members-hello;
  # Built with a tool each program runs with (rust.runtimeInputs).
  carried = (projectWith (_: true) { runtimeInputs = p: [ p.hello ]; }).packages.${system}.members-hello;
  # Without a file of the other program's.
  less = project (rel: rel != "${fixture}/other/src/seven.rs");
  # Without the tests of the library it reaches (lib/project.nix's
  # cargoTests).
  untested = projectWith (rel: rel != "${fixture}/shared/src/tests.rs") { };
  tests = lib.filterAttrs (n: _: lib.hasPrefix "rust-test-" n);
  # The workspace's dependencies a build compiled rather than took from the
  # shared build, from cargo's messages in FILE: none may be, and itoa (from
  # the registry) must be among those it took, so the check reads something.
  fresh = file: ''
    compiled=$(jq -r 'select(.reason == "compiler-artifact" and (.package_id | startswith("path+") | not) and (.fresh | not)) | .package_id' ${file})
    [ -z "$compiled" ] || { printf 'built again rather than taken from the shared dependency build:\n%s\n' "$compiled"; exit 1; }
    jq -e -s 'any(.[]; .reason == "compiler-artifact" and (.package_id | test("#itoa@")) and .fresh)' ${file} >/dev/null \
      || { echo "itoa isn't among what it took from the shared dependency build"; exit 1; }
  '';
in
{
  house-members-package = pkgs.runCommand "house-members-package-check" { } ''
    [ "$(${hello}/bin/members-hello)" = 42 ] || { echo "members-hello didn't say 42"; exit 1; }
    [ "$(PATH= ${carried}/bin/members-hello)" = 42 ] && grep -q '${pkgs.hello}/bin' ${carried}/bin/members-hello \
      || { echo "a member's program doesn't carry its runtimeInputs"; exit 1; }
    # A program named tests is a program (lib/project.nix's cargoTests).
    [ "$(${hello}/bin/tests)" = tests ] || { echo "members-hello has no program named tests"; exit 1; }
    [ "$(${all.members-other}/bin/members-other)" = 7 ] || { echo "members-other didn't say 7"; exit 1; }
    for p in members-hello members-other; do
      [ -x ${all.default}/bin/$p ] || { echo "packages.default has no $p"; exit 1; }
    done
    ${lib.optionalString (all ? members-shared) "echo 'the library members-shared is a package'; exit 1"}
    # members-hello is built from its code and the library's it reaches,
    # and of members-other only the manifest, which Cargo reads to load the
    # workspace and lockfile.
    cd ${hello.src}
    got=$(find . ! -type d | sort)
    want=$(printf '%s\n' ./Cargo.lock ./Cargo.toml ./hello/Cargo.toml ./hello/src/bin/tests.rs ./hello/src/main.rs \
      ./other/Cargo.toml ./shared/Cargo.toml ./shared/src/lib.rs)
    [ "$got" = "$want" ] || { printf "members-hello's source has:\n%s\n" "$got"; exit 1; }
    touch $out
  '';
  # The packages, and rust-package-sources, which builds as they do, build
  # from the directory alone, never what the tests read beside it
  # (rust.include, a .cargo there): they're the same without reading it,
  # so they evaluate where only the directory is checked out
  # (flake-check.yml builds burrow-flake-check from a sparse checkout of
  # crates and lib). Code that reads it fails the build, not the
  # evaluation, as a check the base hasn't must for the negative run to
  # tell.
  house-members-include-apart =
    let
      alone = projectWith (_: true) { include = throw "the packages read rust.include"; };
      same = builtins.tryEval (
        lib.all (n: alone.packages.${system}.${n}.drvPath == all.${n}.drvPath) (lib.attrNames all)
        && alone.checks.${system}.rust-package-sources.drvPath == checks.rust-package-sources.drvPath
      );
    in
    pkgs.runCommand "house-members-include-apart-check" { } (
      if !same.success then "echo 'the packages or rust-package-sources read rust.include'; exit 1"
      else if !same.value then "echo 'rust.include changes the packages or rust-package-sources'; exit 1"
      else "touch $out"
    );
  house-members-apart = pkgs.runCommand "house-members-apart-check" { } (
    if hello.drvPath == less.members-hello.drvPath then "touch $out"
    else "echo '${fixture}/other/src/seven.rs, which members-hello never reaches, changes its package'; exit 1"
  );
  house-members-tests-apart = pkgs.runCommand "house-members-tests-apart-check" { } (
    let
      moved = builtins.filter (n: checks.${n}.drvPath != untested.checks.${system}.${n}.drvPath) (lib.attrNames (tests checks));
    in
    if !builtins.pathExists ../${fixture}/shared/src/tests.rs then "echo '${fixture}/shared/src/tests.rs, the test this takes away, is gone'; exit 1"
    else if hello.drvPath != untested.packages.${system}.members-hello.drvPath then "echo '${fixture}/shared/src/tests.rs, a test, changes the package of members-hello'; exit 1"
    else if moved != [ "rust-test-members-shared" ] then "echo '${fixture}/shared/src/tests.rs, a test of members-shared, changes ${toString moved}, not just rust-test-members-shared'; exit 1"
    else "touch $out"
  );
  # One dependency build a profile, for every check and package: the
  # members' packages and rust-package-sources take the release one,
  # clippy and each package's tests the dev one. And what a member's package
  # and a package's tests build of the dependencies is all there: they
  # compile none of it. Code without them fails the build, not the
  # evaluation (house-members-include-apart).
  house-members-shared-deps =
    let
      on = d: d.cargoArtifacts.drvPath or "none";
      release = lib.unique (map on [ hello all.members-other checks.rust-package-sources ]);
      dev = lib.unique (map on ([ checks.rust-clippy ] ++ lib.attrValues (tests checks)));
      built = all.members-other.overrideAttrs (o: {
        nativeBuildInputs = o.nativeBuildInputs ++ [ pkgs.jq ];
        postBuild = (o.postBuild or "") + fresh ''"$cargoBuildLog"'';
      });
      # With a rustc of the tests' own first on PATH, as crates' testInputs
      # put one: cargo still builds with the toolchain the dependencies were
      # built with, and the library's doctests with its rustdoc.
      withRustc = (projectWith (_: true) { testInputs = p: [ p.rustc ]; }).checks.${system};
      tested = withRustc.rust-test-members-other.overrideAttrs (o: {
        nativeBuildInputs = o.nativeBuildInputs ++ [ pkgs.jq ];
        preCheck = ''
          cargoWithProfile test --locked -p members-other --no-run --message-format json-render-diagnostics >"$TMPDIR/built.json"
          ${fresh ''"$TMPDIR/built.json"''}
        '' + (o.preCheck or "");
      });
    in
    pkgs.runCommand "house-members-shared-deps-check" { } (
      if builtins.length release != 1 || lib.elem "none" release
      then "echo 'the member packages and rust-package-sources build on different dependency builds: ${toString release}'; exit 1"
      else if builtins.length dev != 1 || lib.elem "none" dev
      then "echo 'clippy and the tests build on different dependency builds: ${toString dev}'; exit 1"
      else ''
        [ -x ${built}/bin/members-other ] && [ -e ${tested} ] && [ -e ${withRustc.rust-test-members-shared} ] && touch $out
      ''
    );
  # rust.testBins: a package whose tests run another's program has its check
  # build that program first, beside its tests as `cargo test --workspace`
  # would have, and nothing else changes; a name it can't build is refused.
  # Code without it fails the build, not the evaluation
  # (house-members-include-apart).
  house-members-test-bins =
    let
      withBins = bins: projectWith (_: true) { testBins = bins; };
      bins = withBins { members-shared = [ "members-other" ]; };
      # The checks of each package's tests, and the packages, it changes.
      moved = builtins.filter (n: (bins.checks.${system}.${n}.drvPath or null) != checks.${n}.drvPath) (lib.attrNames (tests checks))
        ++ builtins.filter (n: (bins.packages.${system}.${n}.drvPath or null) != all.${n}.drvPath) (lib.attrNames all);
      # What it takes that it should refuse: a name no tested package has,
      # a library, and a name not in a list.
      taken = builtins.filter (b: (builtins.tryEval ((withBins b).checks.${system}.rust-test-members-shared.drvPath or null)).success)
        [ { members-shard = [ "members-other" ]; } { members-shared = [ "members-shared" ]; } { members-shared = "members-other"; } ];
      # members-shared's tests, then members-other's program where they ran.
      tested = bins.checks.${system}.rust-test-members-shared.overrideAttrs (o: {
        postCheck = ''
          [ "$("''${CARGO_TARGET_DIR:-target}"/debug/members-other)" = 7 ] \
            || { echo "members-shared's check didn't build members-other's program beside its tests"; exit 1; }
        '' + (o.postCheck or "");
      });
    in
    pkgs.runCommand "house-members-test-bins-check" { } (
      if moved != [ "rust-test-members-shared" ] then "echo 'rust.testBins changes ${if moved == [ ] then "nothing" else toString moved}, where it should change rust-test-members-shared alone'; exit 1"
      else if taken != [ ] then "echo ${lib.escapeShellArg "rust.testBins takes ${builtins.toJSON taken}"}; exit 1"
      else "[ -e ${tested} ] && touch $out"
    );
}
