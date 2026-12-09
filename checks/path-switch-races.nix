# PathExists= services must not be stopped before daemon-reload on switch
# (which lets their path unit immediately re-fire the old unit mid-switch),
# and ledger consumers must order around burrow-ledger-access.service without
# introducing systemd ordering cycles.
{ self, pkgs, nixpkgs, ... }:
let
  inherit (nixpkgs) lib;
  machine = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.ledger = {
        controllerUser = "conary-flow";
        gateReuse = {
          enable = true;
          repos = [ "sam/homelab" ];
        };
      };
      burrow.mcpServers.notes = {
        command = "/run/current-system/sw/bin/notes-mcp";
      };
    }];
  }).config;
  s = machine.systemd.services;
  accessKey = s.burrow-ledger-access-key;
  flowData = s.burrow-flow-data;
  conaryd = s.conaryd;
  gateReuse = s.conary-gate-reuse;
  mcp = s.burrow-claude-mcp;

  names = [
    "burrow-ledger-access.service"
    "burrow-ledger-access-key.service"
    "burrow-ledger-access-key.path"
    "burrow-flow-data.service"
    "conaryd.service"
    "conaryd.path"
    "conary-gate-reuse.service"
    "conary-gate-reuse.path"
    "burrow-claude-mcp.service"
    "burrow-claude-mcp.path"
  ];
  # Strip ExecStart/ExecStop paths to /bin/true so systemd-analyze verify checks
  # the real unit dependency graph without building runtime packages.
  unitText = name:
    let
      raw = builtins.unsafeDiscardStringContext machine.systemd.units.${name}.text;
      lines = lib.splitString "\n" raw;
      rewrite = line:
        if lib.hasPrefix "ExecStart=" line then "ExecStart=${pkgs.coreutils}/bin/true"
        else if lib.hasPrefix "ExecStop=" line then "ExecStop=${pkgs.coreutils}/bin/true"
        else if lib.hasPrefix "User=" line then ""
        else if lib.hasPrefix "DynamicUser=" line then ""
        else line;
    in lib.concatStringsSep "\n" (map rewrite lines);
  files = pkgs.linkFarm "path-switch-race-units" (map (name: {
    inherit name;
    path = pkgs.writeText name (unitText name);
  }) names);
  wanted = target: lib.filter (name:
    builtins.elem target machine.systemd.units.${name}.wantedBy) names;
in
assert lib.assertMsg (accessKey.stopIfChanged == false && accessKey.restartIfChanged == false)
  "path-switch-races: burrow-ledger-access-key must set stopIfChanged=false and restartIfChanged=false";
assert lib.assertMsg (lib.elem "burrow-ledger-access.service" accessKey.after)
  "path-switch-races: burrow-ledger-access-key must order after burrow-ledger-access.service";
assert lib.assertMsg (lib.elem "burrow-ledger-access.service" flowData.requires
  && lib.elem "burrow-ledger-access.service" flowData.after)
  "path-switch-races: burrow-flow-data must require and order after burrow-ledger-access.service";
assert lib.assertMsg (conaryd.stopIfChanged == false
  && lib.elem "burrow-ledger-access.service" conaryd.after
  && lib.elem "burrow-ledger-access.service" conaryd.wants)
  "path-switch-races: conaryd must set stopIfChanged=false and want/order after burrow-ledger-access.service";
assert lib.assertMsg (gateReuse.stopIfChanged == false
  && lib.elem "burrow-ledger-access.service" gateReuse.after
  && lib.elem "burrow-ledger-access.service" gateReuse.wants
  && lib.elem "network-online.target" gateReuse.after
  && lib.elem "network-online.target" gateReuse.wants)
  "path-switch-races: conary-gate-reuse must set stopIfChanged=false and want/order after burrow-ledger-access.service and network-online.target";
assert lib.assertMsg (mcp.stopIfChanged == false)
  "path-switch-races: burrow-claude-mcp must set stopIfChanged=false";
pkgs.runCommand "path-switch-races" { nativeBuildInputs = [ pkgs.systemd ]; } ''
  mkdir units runtime
  cp ${files}/* units/
  cat >units/multi-user.target <<'UNIT'
  [Unit]
  Wants=${lib.concatStringsSep " " (wanted "multi-user.target")}
  UNIT
  cat >units/paths.target <<'UNIT'
  [Unit]
  Wants=${lib.concatStringsSep " " (wanted "paths.target")}
  UNIT
  for target in sysinit basic shutdown network-online pipeline-train; do
    printf '[Unit]\nDefaultDependencies=no\n' >"units/$target.target"
  done
  printf '[Unit]\nDefaultDependencies=no\n[Service]\nType=oneshot\nExecStart=${pkgs.coreutils}/bin/true\n' >units/systemd-tmpfiles-setup.service
  export XDG_RUNTIME_DIR="$PWD/runtime"
  export SYSTEMD_UNIT_PATH="$PWD/units" SYSTEMD_LOG_TARGET=console
  systemd-analyze --user verify --generators=no --man=no multi-user.target paths.target >verify.log 2>&1 || {
    cat verify.log
    exit 1
  }
  cat verify.log
  if grep -q 'ordering cycle' verify.log; then
    exit 1
  fi
  touch $out
''
