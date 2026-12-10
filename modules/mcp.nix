# The machine's engine-neutral MCP registry. proj renders it per turn for
# both engines; live Claude sessions receive it through Claude's own CLI,
# so an update never rewrites ~/.claude.json while a session is reading it.
{ config, lib, pkgs, ... }:
let
  inherit (lib) mkOption types;
  inherit (config.burrow) user;
  servers = config.burrow.mcpServers;
  # Each as Claude keeps it, to tell one that's already there.
  json = builtins.toJSON (lib.mapAttrs (_: s: { type = "stdio"; inherit (s) command args; }
    // lib.optionalAttrs (s.env != { }) { inherit (s) env; }) servers);
  register = pkgs.writeShellApplication {
    name = "burrow-claude-mcp";
    runtimeInputs = [ config.burrow.claude.package pkgs.coreutils pkgs.jq pkgs.systemd ];
    text = ''
      servers=${lib.escapeShellArg json}
      config_file="$HOME/.claude.json"
      state_file="$HOME/.local/state/burrow/claude-mcp.json"
      state_dir=$(dirname "$state_file")
      mapfile -t names < <(jq -r 'keys[]' <<<"$servers")
      prev='[]'
      if [ -f "$state_file" ]; then
        prev=$(jq -sc 'if length == 1 and (.[0] | type == "array") then .[0] | map(select(type == "string")) | unique else [] end' "$state_file" 2>/dev/null || printf '[]')
        [ -n "$prev" ] || prev='[]'
      fi
      remove_state() {
        if [ -e "$state_file" ] || [ -L "$state_file" ]; then
          rm -f "$state_file"
          sync "$state_dir"
        fi
      }
      write_state() {
        local content=$1
        if [ "$content" = "[]" ]; then
          remove_state
          return 0
        fi
        mkdir -p "$state_dir"
        local tmp
        tmp=$(mktemp "$state_dir/.claude-mcp.XXXXXX")
        if ! { printf '%s\n' "$content" >"$tmp" && sync "$tmp" && mv -fT "$tmp" "$state_file"; }; then
          rm -f "$tmp"
          return 1
        fi
        sync "$state_dir"
      }
      case ''${1:?add or remove} in
        add)
          [ -f "$config_file" ] || exit 0
          want_state=$(jq -c 'keys' <<<"$servers")
          union_state=$(jq -c --argjson cur "$servers" '($cur | keys) + . | unique' <<<"$prev")
          if [ "$union_state" != "$prev" ]; then
            write_state "$union_state"
          fi
          mapfile -t dropped < <(jq -r --argjson cur "$servers" '.[] as $k | select(($cur | has($k)) | not) | $k' <<<"$prev")
          for n in "''${dropped[@]}"; do
            jq -e --arg n "$n" '(.mcpServers // {}) | has($n)' "$config_file" >/dev/null || continue
            claude mcp remove -s user "$n"
          done
          for n in "''${names[@]}"; do
            want=$(jq -c --arg n "$n" '.[$n]' <<<"$servers")
            jq -e --arg n "$n" --argjson w "$want" '(.mcpServers // {})[$n] == $w' "$config_file" >/dev/null && continue
            claude mcp remove -s user "$n" >/dev/null 2>&1 || true
            claude mcp add-json -s user "$n" "$want"
          done
          if [ "$want_state" = "[]" ]; then
            remove_state
          elif [ ! -f "$state_file" ] || [ "$union_state" != "$want_state" ]; then
            write_state "$want_state"
          fi ;;
        remove)
          # Shutting down isn't turning them off.
          [ "$(systemctl is-system-running || true)" = stopping ] && exit 0
          if [ ! -f "$config_file" ]; then
            remove_state
            exit 0
          fi
          mapfile -t to_remove < <(jq -r --argjson cur "$servers" '($cur | keys) + . | unique[]' <<<"$prev")
          for n in "''${to_remove[@]}"; do
            # One already gone by hand is as good as removed.
            jq -e --arg n "$n" '(.mcpServers // {}) | has($n)' "$config_file" >/dev/null || continue
            claude mcp remove -s user "$n"
          done
          remove_state ;;
      esac
    '';
  };
  home = config.users.users.${user}.home;
in
{
  options.burrow.mcpServers = mkOption {
    type = types.attrsOf (types.submodule {
      options = {
        command = mkOption {
          type = types.str;
          example = "/run/current-system/sw/bin/burrow-browser-mcp";
          description = ''
            What a job engine starts, over stdio: a path that stays put when its
            package changes, so Claude's config doesn't.
          '';
        };
        args = mkOption {
          type = types.listOf types.str;
          default = [ ];
        };
        env = mkOption {
          type = types.attrsOf types.str;
          default = { };
          description = "Environment given to this server by every engine, an approved plugin's included.";
        };
        envVars = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = "Additional environment names copied from the job into each engine's server config. Never filled for an engine plugin.";
        };
        actsAsOwner = mkOption {
          type = types.bool;
          default = false;
          description = ''
            Whether its tools can act as the owner (a browser signed in to
            their accounts, say). No engine plugin gets such a server, even
            one listed in burrow.agents.engines.NAME.mcpServers. Jobs on the
            host and Claude sessions still have it.
          '';
        };
        readPaths = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = "Host paths (including socket directories) job commands may read for this server.";
        };
        writePaths = mkOption {
          type = types.listOf types.str;
          default = [ ];
          description = "Host paths job commands may write for this server.";
        };
      };
    });
    default = { };
    description = ''
      Machine MCP servers for every job engine and Claude session, by name. Added
      once Claude has a config, and removed once they leave this option.
    '';
  };

  # Waits for Claude to have a config: making one would read as logged in.
  # Burrow-managed server names are persisted in
  # ~/.local/state/burrow/claude-mcp.json so the service can restart atomically
  # after daemon-reload (stopIfChanged = false) without its path unit re-firing
  # the old unit mid-switch, while still removing dropped or renamed servers.
  # Keeping the service present (without the path unit) when burrow.mcpServers
  # is empty lets switches and HOST-switch reverts that remove the last server
  # stop the path unit before reload and reconcile the empty set atomically.
  config = lib.mkIf (config.burrow.claude.enable or false) {
    systemd.services.burrow-claude-mcp = {
      burrow.pipeline.layer = "essential";
      description = "Give Claude Code burrow's MCP servers";
      wantedBy = [ "multi-user.target" ];
      # Restart atomically after daemon-reload rather than stopping before
      # reload while its path unit's PathExists= would immediately re-start it.
      stopIfChanged = false;
      unitConfig.ConditionPathExists = "${home}/.claude.json";
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        User = user;
        ExecStart = "${lib.getExe register} add";
        ExecStop = "${lib.getExe register} remove";
      };
    };
    systemd.paths.burrow-claude-mcp = lib.mkIf (servers != { }) {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "${home}/.claude.json";
    };
  };
}
