# gate-reuse: a conaryd of its own answers CI's gate-reuse lookups over HTTP
# (Conary's docs/gate-reuse.md), apart from the socket's conaryd. Imported by
# modules/ledger.nix.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.ledger;
  reuse = cfg.gateReuse;
  inherit (config.burrow) user;
  inherit (config.burrow.github) machineApp;
  inherit (lib) mkOption types;

  appToken = "${config.burrow.tools.gh-token}/bin/gh-token get";
  userToken = "gh auth token";

  # Its own socket, which nobody else may reach: conaryd always serves one.
  reuseSocket = "/run/conary-gate-reuse/conaryd.sock";
  reuseCache = "${cfg.cacheDir}/gate-reuse";

  # A repo's token for the lookup, as the ledger's writers get one: the
  # program Conary runs with the repo as its last argument (token_command).
  # It reads check runs, Actions jobs and artifacts, commits and PRs.
  reuseToken = pkgs.writeShellApplication {
    name = "burrow-ledger-token";
    runtimeInputs = [ cfg.gh ];
    text =
      if machineApp == null then
        ''
          exec ${userToken}
        ''
      else
        ''
          GH_TOKEN_SOCKET=${lib.escapeShellArg machineApp.socket} exec ${appToken} "$1"
        '';
  };

  # What conaryd reads (CONARY_GATE_REUSE_CONFIG; Conary's docs/gate-reuse.md,
  # "Running it"), which refuses a field it doesn't know. Whose attestations
  # count is the ledger's own, from `env`: one fact, one home.
  reuseConfig = pkgs.writeText "conary-gate-reuse.json" (builtins.toJSON reuse.settings);
in
{
  options.burrow.ledger.gateReuse = {
    enable = lib.mkEnableOption ''
      Conary's gate-reuse lookup (its docs/gate-reuse.md): a conaryd of its
      own answers, over HTTP on `listen`, whether CI already attested a pass
      of a gate on a push's tree, for burrow's flake-check.yml (its
      `gate-reuse` and `gate-reuse-lookup`). It runs as burrow.user, with
      the ledger's GitHub tokens (as `writer` gets them) and the ledger's
      signer workflow and fresh runners, and reaches the network; the
      socket's conaryd stays as it is. The package must have conaryd from
      FieldmouseWorks/Conary#380 or later
    '';

    listen = mkOption {
      type = types.strMatching "([0-9.]+|\\[[0-9a-fA-F:.]+]):[0-9]+";
      default = "127.0.0.1:8091";
      example = "[::1]:8091";
      description = ''
        The address it listens on, IP:PORT. Plain HTTP: a runner on this
        machine may ask it over loopback, any other asks over `path`.
      '';
    };

    repos = mkOption {
      type = types.listOf (types.strMatching "[^/]+/[^/]+");
      default = [ ];
      example = [ "sam/homelab" ];
      description = "The repositories (OWNER/NAME) it answers for: any other is refused.";
    };

    host = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "example.org";
      description = "The nginx virtualHost that proxies `path` to `listen` over HTTPS.";
    };

    path = mkOption {
      type = types.nullOr (types.strMatching "/.*");
      default = null;
      example = "/conary/gate-reuse";
      description = ''
        Where on `host` nginx passes lookups to it, over HTTPS, for runners
        GitHub hosts. null: no runner off this machine can ask.
      '';
    };

    url = mkOption {
      type = types.nullOr types.str;
      readOnly = true;
      default =
        if reuse.path == null || reuse.host == null then null else "https://${reuse.host}${reuse.path}";
      defaultText = lib.literalExpression ''"https://''${host}''${path}"'';
      description = "The lookup's URL for runners off this machine: a caller's `gate-reuse-lookup`.";
    };

    settings = mkOption {
      type = types.attrs;
      readOnly = true;
      internal = true;
      default = {
        inherit (reuse) listen repos;
        token_command = lib.getExe reuseToken;
        signer = cfg.env.CONARY_SIGNER_WORKFLOW;
        fresh = cfg.env.CONARY_FRESH_RUNNERS or null;
      };
      description = "What conaryd's gate-reuse configuration file holds.";
    };

    configFile = mkOption {
      type = types.path;
      readOnly = true;
      internal = true;
      default = reuseConfig;
      description = "The rendered gate-reuse configuration file passed to conaryd and `cn gate-reuse covers`.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = reuse.enable -> reuse.repos != [ ];
        message = "burrow.ledger.gateReuse.repos: name the repositories the lookup answers for.";
      }
      {
        assertion = reuse.path != null -> reuse.enable && reuse.host != null;
        message = "burrow.ledger.gateReuse.path: needs gateReuse.enable, and gateReuse.host to serve it on.";
      }
    ];

    systemd.tmpfiles.settings.burrow = lib.mkIf reuse.enable {
      ${reuseCache}.d = {
        mode = "0700";
        inherit user;
        group = config.users.users.${user}.group;
      };
    };

    systemd.paths.conary-gate-reuse = lib.mkIf reuse.enable {
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "${cfg.dir}/key.pub";
    };

    # For runners GitHub hosts. The lookup reads at most 64 KiB of a
    # request; enforce that cap and rate-limit per client IP at nginx so
    # an internet flood cannot spend the machine App's GitHub quota.
    services.nginx = lib.mkIf (reuse.path != null) {
      commonHttpConfig = ''
        limit_req_zone $binary_remote_addr zone=conary_gate_reuse:10m rate=10r/s;
      '';
      virtualHosts.${reuse.host}.locations.${reuse.path} = {
        proxyPass = "http://${reuse.listen}";
        extraConfig = ''
          client_max_body_size 64k;
          limit_req zone=conary_gate_reuse burst=20 nodelay;
        '';
      };
    };

    # Apart from the socket's conaryd, which keeps no network and no
    # token: this one needs both, and serves a socket of its own that only
    # it can reach.
    systemd.services.conary-gate-reuse = lib.mkIf reuse.enable {
      description = "ledger: answer gate-reuse lookups on ${reuse.listen}";
      wantedBy = [ "multi-user.target" ];
      after = [
        "network-online.target"
        "burrow-ledger-access.service"
      ];
      wants = [
        "network-online.target"
        "burrow-ledger-access.service"
      ];
      # Restart atomically after daemon-reload rather than stopping before
      # reload while conary-gate-reuse.path's PathExists= would immediately
      # re-start it.
      stopIfChanged = false;
      unitConfig.ConditionPathExists = "${cfg.dir}/key.pub";
      environment = {
        CONARY_LEDGER = cfg.dir;
        CONARY_SOCKET = reuseSocket;
        CONARY_GATE_REUSE_CONFIG = "${reuseConfig}";
        CONARY_INDEX_DIR = reuseCache;
      };
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/conaryd";
        # burrow.user, whose are the ledger's tokens (the App's socket
        # lets only its users ask). It reads the ledger, which everyone
        # may, and writes nothing but its socket's directory and its private
        # cache/index directory.
        User = user;
        RuntimeDirectory = builtins.baseNameOf (builtins.dirOf reuseSocket);
        RuntimeDirectoryMode = "0700";
        ProtectSystem = "strict";
        ReadWritePaths = [ reuseCache ];
        # gh's login is in the user's home; the App's tokens aren't.
        ProtectHome = if machineApp == null then "read-only" else true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        # The App's token socket, and GitHub.
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_INET"
          "AF_INET6"
        ];
        CapabilityBoundingSet = "";
        Restart = "always";
        RestartSec = 1;
      };
    };
  };
}
