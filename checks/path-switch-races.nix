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
  # Stand-in Claude CLI that edits $HOME/.claude.json in place like `claude mcp`
  # and logs invocations to $MCP_CALL_LOG when set.
  fakeClaude = pkgs.writeShellApplication {
    name = "claude";
    runtimeInputs = [ pkgs.coreutils pkgs.jq ];
    text = ''
      if [ -n "''${MCP_CALL_LOG:-}" ]; then
        printf '%s\n' "$*" >>"$MCP_CALL_LOG"
      fi
      cfg="$HOME/.claude.json"
      case "$1 ''${2:-} ''${3:-} ''${4:-}" in
        "mcp add-json -s user")
          name=$5
          spec=$6
          tmp=$(mktemp "$HOME/.claude.json.XXXXXX")
          jq --arg n "$name" --argjson s "$spec" '.mcpServers = ((.mcpServers // {}) + {($n): $s})' "$cfg" >"$tmp"
          mv -f "$tmp" "$cfg"
          ;;
        "mcp remove -s user")
          name=$5
          if ! jq -e --arg n "$name" '(.mcpServers // {}) | has($n)' "$cfg" >/dev/null; then
            exit 1
          fi
          tmp=$(mktemp "$HOME/.claude.json.XXXXXX")
          jq --arg n "$name" 'if .mcpServers then .mcpServers |= del(.[$n]) else . end' "$cfg" >"$tmp"
          mv -f "$tmp" "$cfg"
          ;;
        *)
          echo "unexpected claude args: $*" >&2
          exit 2
          ;;
      esac
    '';
  };
  mcpConfig = mcpServers: (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.claude.package = lib.mkForce fakeClaude;
      burrow.browser.enable = lib.mkForce false;
      burrow.ledger.daemon = lib.mkForce false;
      burrow.mcpServers = lib.mkForce mcpServers;
    }];
  }).config;
  mcpBoth = mcpConfig {
    notes.command = "/run/current-system/sw/bin/notes-mcp";
    extra.command = "/run/current-system/sw/bin/extra-mcp";
  };
  mcpOne = mcpConfig {
    notes.command = "/run/current-system/sw/bin/notes-mcp";
  };
  mcpRenamed = mcpConfig {
    journal.command = "/run/current-system/sw/bin/notes-mcp";
  };
  mcpEmpty = mcpConfig { };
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
assert lib.assertMsg (
  let d = machine.systemd.tmpfiles.settings.burrow."/run/burrow-ledger-access".d; in
  d.mode == "0700" && d.user == "root" && d.group == "root"
) "path-switch-races: /run/burrow-ledger-access must be a root-only 0700 tmpfiles directory";
assert lib.assertMsg (mcpEmpty.systemd.services ? burrow-claude-mcp
  && mcpEmpty.systemd.services.burrow-claude-mcp.stopIfChanged == false
  && !(mcpEmpty.systemd.paths ? burrow-claude-mcp))
  "path-switch-races: empty burrow.mcpServers must keep burrow-claude-mcp.service (stopIfChanged=false) and drop its path unit so removing all servers stops the path before reload and reconciles atomically";
pkgs.runCommand "path-switch-races" { nativeBuildInputs = [ pkgs.jq pkgs.systemd ]; } ''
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

  # Exercise burrow-claude-mcp across post-reload atomic restarts (new ExecStop
  # followed by new ExecStart, matching stopIfChanged = false after
  # daemon-reload) and across boot-time add-only reconciliation.
  export HOME="$PWD/fake-home"
  export MCP_CALL_LOG="$PWD/mcp-calls.log"
  mkdir -p "$HOME"
  state="$HOME/.local/state/burrow/claude-mcp.json"
  printf '{"mcpServers":{"personal":{"type":"stdio","command":"/bin/personal","args":[]}}}\n' >"$HOME/.claude.json"

  assert_keys() {
    local want=$1
    local got
    got=$(jq -c '.mcpServers | keys' "$HOME/.claude.json")
    if [ "$got" != "$want" ]; then
      echo "expected .mcpServers keys $want, got $got" >&2
      cat "$HOME/.claude.json" >&2
      exit 1
    fi
  }
  assert_state() {
    local want=$1
    local got
    got=$(jq -c '.' "$state")
    if [ "$got" != "$want" ]; then
      echo "expected state $want, got $got" >&2
      exit 1
    fi
  }

  # 1. Initial activation with two burrow-managed servers alongside a personal one.
  ${mcpBoth.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["extra","notes","personal"]'
  assert_state '["extra","notes"]'

  # 2. Idempotent re-run must not invoke claude or rewrite ~/.claude.json.
  : >"$MCP_CALL_LOG"
  ${mcpBoth.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  if [ -s "$MCP_CALL_LOG" ]; then
    echo "idempotent add unexpectedly invoked claude:" >&2
    cat "$MCP_CALL_LOG" >&2
    exit 1
  fi

  # 3. Remove one server while another remains (post-reload atomic restart).
  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["notes","personal"]'
  assert_state '["notes"]'

  # 4. Rename a server (post-reload atomic restart).
  ${mcpRenamed.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpRenamed.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["journal","personal"]'
  assert_state '["journal"]'

  # 5. HOST-switch adding a server and reverting while another remains.
  ${mcpBoth.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpBoth.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["extra","notes","personal"]'
  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["notes","personal"]'
  assert_state '["notes"]'

  # 6. Remove all burrow-managed servers (and HOST-switch revert from first server to empty).
  ${mcpEmpty.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpEmpty.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["personal"]'
  [ ! -e "$state" ] || { echo "state file not removed when empty" >&2; exit 1; }

  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["notes","personal"]'
  ${mcpEmpty.systemd.services.burrow-claude-mcp.serviceConfig.ExecStop}
  ${mcpEmpty.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["personal"]'
  [ ! -e "$state" ] || { echo "state file not removed after revert to empty" >&2; exit 1; }

  # 7. Boot-time add-only reconciliation (e.g. shutdown skipped ExecStop).
  ${mcpBoth.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["extra","notes","personal"]'
  : >"$MCP_CALL_LOG"
  ${mcpOne.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["notes","personal"]'
  assert_state '["notes"]'
  if grep -q 'notes' "$MCP_CALL_LOG"; then
    echo "add-only reconciliation unexpectedly touched unchanged server notes:" >&2
    cat "$MCP_CALL_LOG" >&2
    exit 1
  fi
  ${mcpEmpty.systemd.services.burrow-claude-mcp.serviceConfig.ExecStart}
  assert_keys '["personal"]'
  [ ! -e "$state" ] || { echo "state file not removed after add-only empty reconciliation" >&2; exit 1; }

  touch $out
''
