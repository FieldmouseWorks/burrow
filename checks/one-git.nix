# One git for the machine: `programs.git.package` (modules/common.nix) is
# the git the machine and burrow's units run, so a patch to it reaches
# every one of them. Two halves:
#
# - No file under modules/ or lib/ names nixpkgs' own git (`pkgs.git`),
#   but for the one place that defines the package. Each file is read
#   through Nix's own parser, so a comment, a string or `pkgs.git-lfs`
#   isn't one.
# - A git a unit gets by name (`with pkgs; [ git ]`, which no scan of the
#   text can tell from the package) is caught on the example machine: every
#   git on a unit's path, or in the system's packages, is the package. That
#   covers what that machine enables.
{
  self,
  pkgs,
  nixpkgs,
  system,
  ...
}:
let
  inherit (pkgs) lib;
  machine = self.nixosConfigurations.example.config;
  package = machine.programs.git.package;
  ledgerMachine =
    (nixpkgs.lib.nixosSystem {
      modules = [
        self.nixosModules.ledger
        ../examples/machine.nix
        {
          burrow.ledger = {
            enable = true;
            anchorRepo = "sam/homelab";
            reviewers = [
              {
                login = "sams-steward[bot]";
                id = 123457;
              }
            ];
          };
        }
      ];
    }).config;
  badLedgerMachine =
    (nixpkgs.lib.nixosSystem {
      modules = [
        self.nixosModules.ledger
        ../examples/machine.nix
        {
          burrow.ledger = {
            enable = true;
            package = self.packages.${system}.conary;
            anchorRepo = "sam/homelab";
            reviewers = [
              {
                login = "sams-steward[bot]";
                id = 123457;
              }
            ];
          };
        }
      ];
    }).config;
  ledgerPkg = ledgerMachine.burrow.ledger.package;
  ledgerGit = ledgerMachine.programs.git.package;
  evalChecks = [
    {
      ok = ledgerPkg.git.outPath == ledgerGit.outPath;
      why = "burrow.ledger.package.git must match programs.git.package";
    }
    {
      ok = ledgerPkg.git.outPath != pkgs.git.outPath;
      why = "burrow.ledger.package.git must not fall back to unpatched pkgs.git";
    }
    {
      ok = lib.all (a: a.assertion) ledgerMachine.assertions;
      why = "ledgerMachine assertions failed: ${
        lib.concatStringsSep "; " (
          map (a: a.message) (lib.filter (a: !a.assertion) ledgerMachine.assertions)
        )
      }";
    }
    {
      ok = lib.any (
        a: !a.assertion && lib.hasInfix "not programs.git.package" a.message
      ) badLedgerMachine.assertions;
      why = "overriding burrow.ledger.package to un-overridden conary (wrapping pkgs.git) was not refused";
    }
  ];
  evalFailed = map (c: c.why) (lib.filter (c: !c.ok) evalChecks);
  isGit = p: lib.isDerivation p && (p.meta.mainProgram or null) == "git";
  # Each unit, and the system's packages, with the gits that aren't the package.
  units =
    kind:
    lib.mapAttrsToList (
      n: s: {
        name = "${kind} ${n}";
        path = s.path or [ ];
      }
    );
  places =
    units "unit" machine.systemd.services
    ++ units "user unit" machine.systemd.user.services
    ++ [
      {
        name = "environment.systemPackages";
        path = machine.environment.systemPackages;
      }
    ];
  strays = lib.concatMap (
    u: map (p: "${u.name}: ${p.name}") (lib.filter (p: isGit p && p.outPath != package.outPath) u.path)
  ) places;
  sources = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions (
      map (lib.fileset.fileFilter (f: f.hasExt "nix")) [
        ../modules
        ../lib
      ]
    );
  };
  # What the scan must tell apart, so a parser whose output changes can't
  # leave it blind: one that names `pkgs.git` four ways, one that doesn't.
  names = pkgs.writeText "names.nix" ''
    { pkgs, ... }: { a = "''${pkgs.git}/bin/git"; b = with pkgs; pkgs . git; c = pkgs."git"; d = pkgs.git.overrideAttrs (o: o); }
  '';
  clean = pkgs.writeText "clean.nix" ''
    # pkgs.git, in a comment
    { pkgs, config, ... }: { a = pkgs.git-lfs; b = "pkgs.git, in a string"; c = config.programs.git.package; d = pkgs.gitty; }
  '';
in
pkgs.runCommand "one-git-check"
  {
    nativeBuildInputs = [ pkgs.nix ];
    # It scans Nix files under modules/ and lib/ and runs no tests.
    passthru.testFiles = [ ];
  }
  ''
    export NIX_STATE_DIR=$TMPDIR/state NIX_LOG_DIR=$TMPDIR/log HOME=$TMPDIR
    # How often FILE, parsed, selects `git` from `pkgs`: the parser prints
    # each select as `(pkgs).git`, whatever its spelling in the file.
    count() {
      nix-instantiate --parse "$1" >$TMPDIR/parsed || { echo "$1 doesn't parse" >&2; exit 1; }
      { grep -oP "\(pkgs\)\.git(?![\w'-])" $TMPDIR/parsed || true; } | wc -l
    }
    [ "$(count ${names})" = 4 ] || { echo "the scan misses a pkgs.git: $(cat $TMPDIR/parsed)"; exit 1; }
    [ "$(count ${clean})" = 0 ] || { echo "the scan takes what isn't pkgs.git for it: $(cat $TMPDIR/parsed)"; exit 1; }

    bad=0
    ${lib.concatMapStrings (f: "echo ${lib.escapeShellArg f}; bad=1\n") evalFailed}
    cd ${sources}
    for f in $(find modules lib -name '*.nix' | sort); do
      n=$(count "$f")
      # The one place that may: where the package is made from it, once.
      want=0; [ "$f" != modules/common.nix ] || want=1
      [ "$n" = "$want" ] || { echo "$f names pkgs.git $n times, not $want: take config.programs.git.package"; bad=1; }
    done
    ${lib.concatMapStrings (
      s: "echo ${lib.escapeShellArg "a git that isn't programs.git.package: ${s}"}; bad=1\n"
    ) strays}

    check_ledger_wrappers() {
      local pkg=$1 want_git=$2 found=0
      for prog in ${
        lib.escapeShellArgs (
          ledgerPkg.binaries or [
            "cn"
            "conaryd"
            "conary-mcp"
          ]
        )
      }; do
        if [ ! -x "$pkg/bin/$prog" ]; then
          echo "$pkg/bin/$prog missing or not executable" >&2
          return 1
        fi
      done
      for bin in "$pkg/bin/"*; do
        [ -e "$bin" ] || continue
        found=1
        if ! grep -qaF "$want_git/bin" "$bin"; then
          echo "$bin does not wrap $want_git/bin" >&2
          return 1
        fi
        local gits
        gits=$(tr '\0' '\n' < "$bin" | grep -oE "/nix/store/[a-z0-9]{32}-git(-minimal)?-[0-9][^/:\"'[:space:]]*" | sort -u || true)
        if [ -z "$gits" ]; then
          echo "$bin has no git store path" >&2
          return 1
        fi
        for g in $gits; do
          if [ "$g" != "$want_git" ]; then
            echo "$bin wraps git $g instead of $want_git" >&2
            return 1
          fi
        done
      done
      [ "$found" = 1 ] || { echo "$pkg/bin is empty" >&2; return 1; }
    }
    check_ledger_wrappers "${ledgerPkg}" "${ledgerGit}" || bad=1
    if check_ledger_wrappers "${self.packages.${system}.conary}" "${ledgerGit}" 2>/dev/null; then
      echo "one-git check failed to reject un-overridden conary wrapping pkgs.git" >&2
      bad=1
    fi
    [ "$bad" = 0 ] || exit 1
    touch $out
  ''
