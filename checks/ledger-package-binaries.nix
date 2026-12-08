# Pinned Conary package binaries (burrow#1612): every executable burrow's
# systemd units and wrappers invoke from `burrow.ledger.package` (`cn`,
# `conaryd`, `conary-mcp`) must actually exist in the pinned `conary` package
# and be declared in its `passthru.binaries`.
{
  self,
  pkgs,
  nixpkgs,
  system,
  ...
}:
let
  inherit (pkgs) lib;
  pinned = self.packages.${system}.conary;
  sentinel =
    pkgs.runCommand "conary-sentinel"
      {
        passthru.rev = self.lib.conary.rev;
      }
      ''
        mkdir -p "$out/bin"
        cat > "$out/bin/cn" <<'EOF'
        #!${pkgs.runtimeShell}
        case "$1 $2" in "policy "*|"flow settings") exit 0;; esac
        exit 1
        EOF
        chmod +x "$out/bin/cn"
      '';
  mkMachine =
    extra:
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.ledger = {
            package = lib.mkOverride 60 sentinel;
            daemon = true;
            door.enable = true;
            controllerUser = "conary-flow";
            gateReuse = {
              enable = true;
              repos = [ "sam/homelab" ];
            };
          };
          burrow.autoland = {
            shadow = [ "sam/homelab" ];
            repos."sam/homelab".trainNegative = "negative";
          };
          burrow.landing.conaryd = [ "sam/homelab" ];
          burrow.updates.trustTrainChecks = true;
        }
        extra
      ];
    }).config;
  good = mkMachine { };
  badUnit = mkMachine {
    systemd.services.bogus-conary = {
      enable = true;
      serviceConfig.ExecStart = "${sentinel}/bin/conary-missing";
    };
  };
  badDeclared = mkMachine {
    burrow.ledger.package = lib.mkForce (sentinel // { binaries = [ "cn" ]; });
  };
  badDeclaredMsg = lib.any (
    a: !a.assertion && lib.hasInfix "passthru.binaries" a.message
  ) badDeclared.assertions;
  defaultLedger =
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
  extractUnits =
    m:
    let
      pickUnit = _name: s: {
        ExecStart = s.serviceConfig.ExecStart or null;
        ExecStartPre = s.serviceConfig.ExecStartPre or null;
        ExecStartPost = s.serviceConfig.ExecStartPost or null;
        ExecStop = s.serviceConfig.ExecStop or null;
        ExecReload = s.serviceConfig.ExecReload or null;
        script = s.script or null;
        preStart = s.preStart or null;
        environment = s.environment or { };
      };
      raw = {
        services = lib.mapAttrs pickUnit m.systemd.services;
        userServices = lib.mapAttrs pickUnit m.systemd.user.services;
        flowCn = m.burrow.pipeline.flow.cn or null;
        mcpCommand = m.burrow.mcpServers.conary.command or null;
        systemPackagesHasLedgerPkg = lib.any (
          p: p.outPath == sentinel.outPath
        ) m.environment.systemPackages;
      };
    in
    pkgs.writeText "conary-units.json" (builtins.unsafeDiscardStringContext (builtins.toJSON raw));
  flowKickConfig = lib.last (
    lib.splitString " " good.systemd.services.conary-flow-kick.serviceConfig.ExecStart
  );
  doorConfig = lib.last (
    lib.splitString " " good.systemd.services.burrow-ledger-door.serviceConfig.ExecStart
  );
  moduleSources = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.fileFilter (f: f.hasExt "nix") ../modules;
  };
  goodUnits = extractUnits good;
  badUnits = extractUnits badUnit;
  goodFailed = map (a: a.message) (lib.filter (a: !a.assertion) good.assertions);
  defaultFailed = map (a: a.message) (lib.filter (a: !a.assertion) defaultLedger.assertions);
in
assert goodFailed == [ ];
assert defaultFailed == [ ];
assert defaultLedger.burrow.ledger.package.binaries == pinned.binaries;
assert badDeclaredMsg;
pkgs.runCommand "ledger-package-binaries-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  fail() { echo "$*" >&2; exit 1; }
  sentinel_re=$(printf '%s' ${lib.escapeShellArg sentinel.outPath} | sed 's/[][\.^$*+?(){}|]/\\&/g')

  # Pinned package's passthru.binaries must match what `${pinned}/bin` actually installs.
  actual_bins=$(find ${pinned}/bin -maxdepth 1 \( -type f -o -type l \) -printf '%f\n' | LC_ALL=C sort)
  declared_bins=$(printf '%s\n' ${lib.escapeShellArgs pinned.binaries} | LC_ALL=C sort)
  [ "$actual_bins" = "$declared_bins" ] \
    || fail "pinned conary passthru.binaries ($declared_bins) differs from ${pinned}/bin ($actual_bins)"

  discover_bins() {
    local units_json=$1
    {
      grep -hoE "$sentinel_re/bin/[A-Za-z0-9._-]+" "$units_json" \
        ${good.burrow.landing.eventsTemplate} \
        ${good.burrow.ledger.writer}/bin/burrow-ledger-cn \
        ${flowKickConfig} \
        ${doorConfig} | sed 's|.*/bin/||'
      jq -r '.mcpCommand // empty' "$units_json" | xargs -r basename
      grep -rhoE '\$\{ledger\.package\}/bin/[A-Za-z0-9._-]+' ${moduleSources}/modules | sed 's|.*/bin/||'
      grep -rhoE '\$\{cfg\.package\}/bin/[A-Za-z0-9._-]+' ${moduleSources}/modules/ledger.nix ${moduleSources}/modules/ledger | sed 's|.*/bin/||'
    } | LC_ALL=C sort -u
  }

  check_binaries() {
    local units_json=$1 bin_dir=$2 declared_json=$3
    local found
    found=$(discover_bins "$units_json")
    [ -n "$found" ] || { echo "discovered no Conary binaries" >&2; return 1; }
    jq -e '.systemPackagesHasLedgerPkg == true' "$units_json" >/dev/null \
      || { echo "environment.systemPackages omits burrow.ledger.package" >&2; return 1; }
    for req in cn conaryd conary-mcp; do
      printf '%s\n' "$found" | grep -qxF "$req" \
        || { echo "expected to discover $req among unit binaries ($found)" >&2; return 1; }
    done
    for name in $found; do
      if [ ! -x "$bin_dir/$name" ]; then
        echo "missing or non-executable binary in Conary package: $name" >&2
        return 1
      fi
      if ! jq -e --arg n "$name" 'index($n) != null' "$declared_json" >/dev/null; then
        echo "binary $name not declared in passthru.binaries" >&2
        return 1
      fi
    done
  }

  printf '%s' '${builtins.toJSON pinned.binaries}' > declared.json
  check_binaries ${goodUnits} ${pinned}/bin declared.json || fail "pinned conary package lacks a binary invoked by burrow"

  # Negative proof 1: a unit referencing a binary missing from the package fails.
  if err=$(check_binaries ${badUnits} ${pinned}/bin declared.json 2>&1); then
    fail "check passed even though a unit referenced conary-missing"
  fi
  grep -q 'conary-missing' <<<"$err" || fail "missing binary error did not name conary-missing: $err"

  # Negative proof 2: a package missing a required binary (e.g. conaryd) fails.
  mkdir -p shrunk/bin
  ln -s ${pinned}/bin/cn shrunk/bin/cn
  ln -s ${pinned}/bin/conary-mcp shrunk/bin/conary-mcp
  if err=$(check_binaries ${goodUnits} "$PWD/shrunk/bin" declared.json 2>&1); then
    fail "check passed even though shrunk package lacked conaryd"
  fi
  grep -q 'conaryd' <<<"$err" || fail "missing binary error did not name conaryd: $err"

  touch $out
''
