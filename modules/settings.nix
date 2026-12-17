# Admission policy: the flake seeds one document, the independent door writes
# one runtime overlay. Every consumer uses burrow-settings to read it.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.settings;
  inherit (config.burrow) user stateDir;
  # Where a door pass GitHub's rate limit held off books the next
  # (burrow-github's deferred), for burrow-events to start it then: apart
  # from the door's own 0700 state, which burrow-events can't read.
  doorWake = "${stateDir}/settings-door-wake/wake.json";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-settings;
  # The roles burrow's code starts (crates/burrow-settings/src/registry.rs),
  # and any the machine's flake names in extraRoles.
  registryData = builtins.fromJSON (
    builtins.readFile ../crates/burrow-settings/src/registry/names.json
  );
  registeredRoles = registryData.registered;
  hostRoles = lib.subtractLists registeredRoles (lib.unique cfg.extraRoles);
  settings = {
    overlay = "${stateDir}/settings/overlay.json";
    pipeline = config.burrow.pipeline.file;
    inherit (cfg) allowed;
    legacyRoles = null;
    legacyEnginesLock = null;
    landingRecord = null;
    conaryd = [ ];
    pipelineRepos = [ ];
    engines = [ ];
    owners = cfg.owners;
    inherit hostRoles;
    pluginsDir = cfg.plugins.dir;
    pluginFallback = cfg.plugins.fallback;
    pluginSandbox = "${cfg.plugins.sandbox}/bin/bwrap";
    pluginCurl = "${cfg.plugins.curl}/bin/curl";
    pluginCheckTimeoutSeconds = cfg.plugins.checkTimeoutSeconds;
  };
  tracked = pkgs.writeText "burrow-settings.json" (builtins.toJSON settings);
  command = pkgs.writeShellScriptBin "settings" ''
    exec ${package}/bin/burrow-settings ${tracked} "$@"
  '';
  door = pkgs.writeText "settings-door.json" (
    builtins.toJSON {
      inherit settings;
      inherit (cfg.door) repo label;
      inherit (config.burrow) authors;
      state = "${stateDir}/settings-door";
    }
  );
in
{
  imports = [
    (import ./common.nix inputs)
    {
      key = "burrow/github";
      imports = [ (import ./github.nix inputs) ];
    }
    {
      key = "burrow/events";
      imports = [ (import ./events.nix inputs) ];
    }
  ];
  options.burrow.settings = {
    allowed = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Repositories whose automated work may move. Unlisted and new repositories are off. Unlisted repositories can still be triaged; explicit runtime pauses vacate every role. Runtime changes use settings allow/pause.";
    };
    extraRoles = lib.mkOption {
      type = lib.types.listOf (lib.types.strMatching "[A-Za-z0-9-]+");
      default = [ ];
      example = [ "career-drift" ];
      description = "Roles this machine's flake starts jobs as on its own (its own units' `proj run --role NAME`), beside the ones burrow registers and the inbox's own (`burrow.proj.inbox.roles`' and `ownerRole`, collected without naming them here). `proj run` starts no role that isn't known, and `proj settings roles` lists these as the machine's own.";
    };
    owners = lib.mkOption {
      type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
      default = lib.filter (a: !lib.hasSuffix "[bot]" a.login) config.burrow.authors;
      defaultText = lib.literalExpression ''lib.filter (a: !lib.hasSuffix "[bot]" a.login) config.burrow.authors'';
      description = "Authorized owner identities (by positive numeric GitHub account ID) allowed to install, update, or remove pinned engine plugins through the settings write door. Defaults to non-bot accounts in burrow.authors; empty fails closed.";
    };
    plugins = {
      dir = lib.mkOption {
        type = lib.types.str;
        default = "${stateDir}/settings/plugins";
        defaultText = lib.literalExpression ''"''${config.burrow.stateDir}/settings/plugins"'';
        description = "Host-owned directory storing verified release engine plugin artifacts and staging files.";
      };
      fallback = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "claude";
        description = "Declared default fallback engine for roles affected when an installed engine plugin is removed; null refuses removal unless a valid --fallback engine is supplied.";
      };
      sandbox = lib.mkOption {
        type = lib.types.package;
        default = pkgs.bubblewrap;
        defaultText = lib.literalExpression "pkgs.bubblewrap";
        internal = true;
        description = "Sandbox runner (bubblewrap) used to confine cn plugin check before activating a plugin.";
      };
      curl = lib.mkOption {
        type = lib.types.package;
        default = pkgs.curl;
        defaultText = lib.literalExpression "pkgs.curl";
        internal = true;
        description = "HTTP client used to fetch pinned HTTPS release plugin artifacts before hash verification.";
      };
      checkTimeoutSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 30;
        description = "Per-invocation timeout in seconds for sandboxed cn plugin check before activation.";
      };
    };
    effective = lib.mkOption {
      type = lib.types.attrs;
      readOnly = true;
      internal = true;
    };
    file = lib.mkOption {
      type = lib.types.path;
      readOnly = true;
      internal = true;
    };
    command = lib.mkOption {
      type = lib.types.str;
      readOnly = true;
      internal = true;
    };
    door = {
      enable = lib.mkEnableOption "independent settings issue door";
      gh = lib.mkOption {
        type = lib.types.package;
        default = config.burrow.github.machineGh;
        internal = true;
      };
      repo = lib.mkOption {
        type = lib.types.str;
        default = "";
        description = "Repository accepting settings requests.";
      };
      label = lib.mkOption {
        type = lib.types.str;
        default = "settings";
      };
    };
  };
  config = lib.mkMerge [
    {
      burrow.settings = {
        effective = settings;
        file = tracked;
        command = "${package}/bin/burrow-settings";
      };
      environment.systemPackages = [ command ];
      # The settings directory itself is the switch's (pipeline.nix).
      systemd.tmpfiles.rules = [ "d ${cfg.plugins.dir} 0755 ${user} - -" ];
    }
    (lib.mkIf cfg.door.enable {
      assertions = [
        {
          assertion = config.burrow.authors != [ ] && cfg.door.repo != "";
          message = "The settings door requires a repository and authorized authors (burrow.authors).";
        }
      ];
      systemd.tmpfiles.rules = [
        "d ${stateDir}/settings-door 0700 ${user} - -"
        "d ${dirOf doorWake} 0755 ${user} - -"
      ];
      # This timer is independent of the pipeline and its event dispatcher:
      # the switch's own door, essential, so the off switch works with the
      # pipeline down (burrow-events is in `train`, so at `off` this is the
      # only way a request is read). Each pass asks GitHub only whether the
      # list changed: an unchanged one is a 304 Not Modified, which costs no
      # rate limit, so an idle pass is one conditional GET and no write.
      # 30s is the longest an owner waits for `pipeline stop` (or a start)
      # with the events down; with them up, the issue's own event starts a
      # pass within seconds (the handler below).
      burrow.timerReason.burrow-settings-door = "the off switch has to work with the pipeline and its events down; 30s bounds how long a stop waits then, and an unchanged list costs a not-modified answer (burrow#1693)";
      systemd.timers.burrow-settings-door = {
        burrow.pipeline.layer = "essential";
        wantedBy = [ "timers.target" ];
        timerConfig = {
          OnBootSec = "10s";
          OnUnitInactiveSec = "30s";
        };
      };
      systemd.services.burrow-settings-door = {
        description = "Change operational settings without the pipeline";
        burrow.pipeline.layer = "essential";
        restartIfChanged = false;
        # Oneshot with no Restart= and a 30s timer: don't let systemd's default
        # 5-starts-in-10s limit refuse a burst of events or repeated manual or
        # test invocations.
        startLimitIntervalSec = 0;
        path = [ cfg.door.gh ];
        environment.GH_NO_UPDATE_NOTIFIER = "1";
        environment.BURROW_DOOR_WAKE = doorWake;
        serviceConfig = {
          Type = "oneshot";
          User = user;
          ExecStart = "${package}/bin/burrow-settings ${door} door";
          NoNewPrivileges = true;
          PrivateTmp = true;
          ProtectSystem = "full";
          TimeoutStartSec = "3min";
        };
      };
      # The fast path, on a machine GitHub sends its events to, while the
      # pipeline's events run: a settings issue's own event starts a pass, and
      # a pass the rate limit held off starts again when it lifts (doorWake).
      # The timer above never depends on it. (Not on events.enable, which a
      # handler turns on.)
      burrow.events.handlers.settings-door = lib.mkIf (config.burrow.events.host != null) {
        # A comment asks nothing: a request is its issue's body.
        events = [ "issues" ];
        unit = "burrow-settings-door";
        perRepo = false;
        repos = [ cfg.door.repo ];
        wake = doorWake;
        gap = 2;
      };
    })
  ];
}
