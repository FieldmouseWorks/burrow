# gate: human-in-the-loop outbound approval broker.
#
# Separates proposing an irreversible external action (send email, invite
# external calendar attendees, spend money, publish publicly) from approving
# and executing it:
#
# - Agents (`burrow.user`) talk only to `/run/burrow-gate/agent.sock` (0660
#   burrow-gate:<user-group>), which exposes propose/list/status/cancel and NO
#   approve/execute endpoints.
# - The owner approves/rejects through `/run/burrow-gate/ui.sock` (0600
#   burrow-gate:burrow-gate, reachable by root/`tailscale serve` HTTPS and
#   inaccessible to `burrow.user` and other unprivileged accounts), with strict
#   Origin, optional Tailscale-User-Login, frame-ancestors 'none', and single-use
#   atomic execution under kernel flock.
# - Approved action commands run with ONLY their declared systemd LoadCredential
#   files staged in a private 0700 dir; `burrow.user` never sees the raw secrets.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.gate;
  inherit (config.burrow) user;
  userGroup = config.users.users.${user}.group;
  account = "burrow-gate";
  stateDir = "/var/lib/${account}";
  runDir = "/run/${account}";

  actionSubmodule = lib.types.submodule {
    options = {
      description = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "Human-readable description shown in the approval card and `burrow-gate actions`.";
      };
      command = lib.mkOption {
        type = lib.types.path;
        description = "Executable run when a proposal is approved. Receives approved JSON on stdin and its declared credentials under `$BURROW_GATE_CREDENTIALS_DIR`.";
      };
      requiredFields = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Payload keys required at proposal time.";
      };
      summaryFields = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Payload keys highlighted in the approval card header and push notification (never include secret body fields).";
      };
      bodyField = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional payload key rendered as a full preformatted body in the approval card (excluded from push notifications).";
      };
      timeout = lib.mkOption {
        type = lib.types.ints.positive;
        default = 60;
        description = "Maximum execution time in seconds for this action's command.";
      };
      credentials = lib.mkOption {
        type = lib.types.attrsOf lib.types.str;
        default = { };
        description = "Map of credential filename -> host secret path loaded via systemd LoadCredential and staged only for this action.";
      };
    };
  };

  actionCredName = action: key: "act-${action}-${key}";

  actionLoadCredentials = lib.concatLists (
    lib.mapAttrsToList (
      actionName: actionCfg:
      lib.mapAttrsToList (key: path: "${actionCredName actionName key}:${path}") actionCfg.credentials
    ) cfg.actions
  );

  notifyLoadCredentials =
    lib.optional (cfg.notify.urlFile != null) "notify-url:${cfg.notify.urlFile}"
    ++ lib.optional (cfg.notify.tokenFile != null) "notify-token:${cfg.notify.tokenFile}";

  daemonConfig = pkgs.writeText "burrow-gate-config.json" (
    builtins.toJSON {
      inherit stateDir;
      agentSocket = "${runDir}/agent.sock";
      agentGroup = userGroup;
      inherit (cfg) defaultTtl publicBaseUrl;
      ui = {
        socketPath = cfg.ui.socketPath;
        origins = cfg.ui.origins;
        allowedUsers = cfg.ui.allowedUsers;
      };
      notify = {
        url = cfg.notify.url;
        urlCredential = if cfg.notify.urlFile != null then "notify-url" else null;
        tokenCredential = if cfg.notify.tokenFile != null then "notify-token" else null;
        pingBurst = cfg.notify.pingBurst;
        pingInterval = cfg.notify.pingInterval;
      };
      actions = lib.mapAttrs (actionName: actionCfg: {
        inherit (actionCfg)
          description
          requiredFields
          summaryFields
          bodyField
          timeout
          ;
        command = toString actionCfg.command;
        credentialMap = lib.mapAttrs (key: _: actionCredName actionName key) actionCfg.credentials;
      }) cfg.actions;
    }
  );

  cli = pkgs.writeShellApplication {
    name = "burrow-gate";
    text = ''
      export BURROW_GATE_SOCKET=${lib.escapeShellArg "${runDir}/agent.sock"}
      exec ${pkgs.python3}/bin/python3 -I ${./gate/cli.py} "$@"
    '';
  };
in
{
  imports = [ (import ./common.nix inputs) ];

  options.burrow.gate = {
    enable = lib.mkEnableOption "human-in-the-loop outbound approval broker (burrow-gate)";

    defaultTtl = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 86400;
      description = "Seconds before an unapproved proposal expires (`0` disables expiry).";
    };

    publicBaseUrl = lib.mkOption {
      type = lib.types.str;
      default = "";
      example = "https://host.tailnet.ts.net:8445";
      description = "Public (tailnet HTTPS) base URL used for clickable links in push notifications and CLI output.";
    };

    ui = {
      socketPath = lib.mkOption {
        type = lib.types.str;
        default = "${runDir}/ui.sock";
        description = "Unix socket path (mode `0600 burrow-gate:burrow-gate`) for the owner approval UI, suitable for `tailscale serve unix:...`.";
      };

      origins = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = lib.optional (cfg.publicBaseUrl != "") cfg.publicBaseUrl;
        defaultText = lib.literalExpression ''lib.optional (config.burrow.gate.publicBaseUrl != "") config.burrow.gate.publicBaseUrl'';
        description = "Allowed `Origin` values for approve/reject POST requests.";
      };

      allowedUsers = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "Optional allowlist of `Tailscale-User-Login` headers permitted to view or act on approvals. Empty allows any client reaching `ui.sock`.";
      };
    };

    notify = {
      url = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional non-secret ntfy topic URL for push notifications.";
      };

      urlFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional secret file containing the ntfy topic URL (loaded via systemd LoadCredential).";
      };

      tokenFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional secret file containing an ntfy Bearer token (loaded via systemd LoadCredential).";
      };

      pingBurst = lib.mkOption {
        type = lib.types.ints.positive;
        default = 5;
        description = "Maximum burst size for one-way `burrow-gate ping` notifications before rate-limiting (HTTP 429).";
      };

      pingInterval = lib.mkOption {
        type = lib.types.ints.positive;
        default = 60;
        description = "Seconds per token refill for one-way `burrow-gate ping` notifications.";
      };
    };

    actions = lib.mkOption {
      type = lib.types.attrsOf actionSubmodule;
      default = { };
      description = "Declarative outbound actions that require human approval before executing.";
    };
  };

  config = lib.mkIf cfg.enable {
    users.users.${account} = {
      isSystemUser = true;
      group = account;
      extraGroups = [ userGroup ];
      home = stateDir;
    };
    users.groups.${account} = { };

    environment.systemPackages = [ cli ];

    systemd.services.${account} = {
      description = "burrow-gate human approval broker";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        Type = "notify";
        User = account;
        Group = account;
        StateDirectory = account;
        StateDirectoryMode = "0700";
        RuntimeDirectory = account;
        RuntimeDirectoryMode = "0755";
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        InaccessiblePaths = [ "-/data" ];
        NoNewPrivileges = true;
        Restart = "always";
        RestartSec = 2;
        TimeoutStopSec = "30s";
        LoadCredential = actionLoadCredentials ++ notifyLoadCredentials;
        ExecStart = "${pkgs.python3}/bin/python3 -I ${./gate/daemon.py} --config ${daemonConfig}";
      };
    };
  };
}
