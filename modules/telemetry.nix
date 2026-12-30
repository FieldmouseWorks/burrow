# Local operational measurements only. The reader needs neither network access
# nor credentials. Every writer runs unprivileged, outside the build path.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  inherit (config.burrow) user stateDir tools;
  cfg = config.burrow.telemetry;
  app = config.burrow.github.machineApp or null;
  online = cfg.owners != [ ];
  caches = config.burrow.rustCache.enable or false;
  # Cache producers occupy the first slots. Heavy-only users cannot submit
  # cache samples, even if they have access to the events socket.
  users = lib.unique (cacheUsers ++ [ user ] ++ cfg.heavyUsers);
  dir = "${stateDir}/telemetry";
  db = "${dir}/stats.sqlite";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-stats;
  stats =
    pkgs.runCommand "burrow-stats"
      {
        nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
        meta.mainProgram = "burrow-stats";
      }
      ''
        makeBinaryWrapper ${package}/bin/burrow-stats $out/bin/burrow-stats --set-default BURROW_STATS_DB ${lib.escapeShellArg db}
      '';
  settings = pkgs.writeText "burrow-telemetry.json" (
    builtins.toJSON {
      inherit db users;
      cacheSlots = builtins.length cacheUsers;
      inherit (cfg) owners labels;
      days = cfg.retentionDays;
      socket = "/run/burrow-telemetry/events";
      sa = cfg.saDirectory;
      conary = cfg.conarySocket;
      sadf = "${pkgs.sysstat}/bin/sadf";
      sccache = if caches then lib.getExe tools.sccache else null;
      gh = if online && app != null then "${app.gh}/bin/gh" else null;
    }
  );
  common = {
    UMask = "0077";
    LimitCORE = 0;
    NoNewPrivileges = true;
    ProtectSystem = "strict";
    ProtectHome = true;
    ProtectKernelTunables = true;
    ProtectControlGroups = true;
    PrivateTmp = true;
    PrivateDevices = true;
    RestrictAddressFamilies = [ "AF_UNIX" ];
    PrivateNetwork = true;
    MemoryMax = "256M";
    MemorySwapMax = 0;
    Nice = 15;
    CPUQuota = "50%";
    CapabilityBoundingSet = "";
  };
  service =
    mode:
    common
    // {
      User = user;
      ReadWritePaths = [ dir ];
      ExecStart = "${package}/bin/burrow-stats-collect ${mode} ${settings}";
      Type = "oneshot";
      TimeoutStartSec = "3min";
    };
  timer = interval: {
    wantedBy = [ "timers.target" ];
    timerConfig = {
      OnBootSec = "1min";
      OnUnitInactiveSec = interval;
      AccuracySec = "15s";
    };
  };
  cacheUsers = lib.optionals caches (lib.unique ([ user ] ++ config.burrow.rustCache.users));
  perCache =
    f: lib.listToAttrs (map (u: lib.nameValuePair "burrow-telemetry-cache-${u}" (f u)) cacheUsers);
in
{
  imports = [ (import ./common.nix inputs) ];

  options.burrow.telemetry = {
    enable = lib.mkEnableOption "local operational history and burrow-stats";
    retentionDays = mkOption {
      type = types.ints.between 1 90;
      default = 30;
      description = "Days of operational history under burrow.stateDir/telemetry.";
    };
    owners = mkOption {
      type = types.listOf (types.strMatching "[a-zA-Z0-9][a-zA-Z0-9-]*");
      default = [ ];
      description = "GitHub App installations to sample. Empty disables all network collection.";
    };
    labels = mkOption {
      type = types.listOf (types.strMatching "[a-zA-Z0-9._ +/()-]+");
      default = [ ];
      description = "Safe workflow file stems and literal job names to display alongside numeric or opaque IDs.";
    };
    saDirectory = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Existing sysstat saDD directory for pressure history.";
    };
    conarySocket = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "Optional read-only conaryd socket for GitHub PR provenance.";
    };
    heavyUsers = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = "Additional heavy producers besides root, burrow.user and the cache users.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = !online || (app != null && builtins.elem user app.users);
        message = "burrow.telemetry.owners requires burrow.github.machinery with access for burrow.user.";
      }
      {
        assertion = cfg.conarySocket == null || online;
        message = "burrow.telemetry.conarySocket joins PRs collected via burrow.telemetry.owners.";
      }
      {
        assertion = builtins.all (u: config.users.users ? ${u}) users;
        message = "burrow.telemetry producers must be local accounts.";
      }
    ];
    environment.systemPackages = [ stats ];
    burrow.tools.stats = stats;
    systemd.tmpfiles.rules = [ "d ${dir} 0700 ${user} ${config.users.users.${user}.group} -" ];

    systemd.services = {
      burrow-telemetry = {
        description = "Receive local burrow timing and cache samples";
        wantedBy = [ "multi-user.target" ];
        serviceConfig = service "listen" // {
          Type = "notify";
          RuntimeDirectory = "burrow-telemetry";
          RuntimeDirectoryMode = "0755";
          Restart = "on-failure";
          RestartSec = 5;
        };
      };
      burrow-telemetry-sample = {
        description = "Expire old telemetry and sample existing pressure history";
        restartIfChanged = false;
        serviceConfig = service "sample";
      };
    }
    // lib.optionalAttrs online {
      burrow-telemetry-sync = {
        description = "Collect Actions and delivery statistics via the machinery App";
        restartIfChanged = false;
        wants = [ "network-online.target" ];
        after = [ "network-online.target" ];
        serviceConfig = service "sync" // {
          PrivateNetwork = false;
          RestrictAddressFamilies = [
            "AF_UNIX"
            "AF_INET"
            "AF_INET6"
          ];
          TimeoutStartSec = "6min";
        };
      };
    }
    // perCache (
      u:
      let
        daemon = "burrow-rust-cache-${u}";
      in
      {
        description = "Sample a single rust-cache daemon";
        wants = [ "burrow-telemetry.service" ];
        after = [
          "burrow-telemetry.service"
          "${daemon}.service"
        ];
        environment = {
          inherit (config.systemd.services.${daemon}.environment) SCCACHE_CONF SCCACHE_SERVER_UDS;
        };
        serviceConfig = common // {
          User = u;
          Type = "oneshot";
          TimeoutStartSec = 15;
          ExecStart = "${package}/bin/burrow-stats-collect cache ${settings}";
        };
      }
    );
    systemd.timers = {
      burrow-telemetry-sample = timer "5min";
    }
    // lib.optionalAttrs online {
      burrow-telemetry-sync = timer "15min";
    }
    // perCache (_: timer "5min");
  };
}
