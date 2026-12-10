# watchdog: work that has stopped moving gets a look before anyone has to
# notice it (crates/burrow-watchdog). Each source (proj's jobs, say)
# keeps a watch file of what it waits on, by when that should have moved
# on, and what it found of what ends the wait. One rule reads them all: a
# wait released but not moving, one that can't end, or one overdue is a
# stall; a paused repo's is shown, never one. The watchdog kicks the item's
# pass, then hands it to an agent job, then to the owner, as a notice (the
# stuck issue's publisher, the steward's pass, is gone: burrow#1302 brings
# one back). A job that finds a stall legitimately waiting holds it on a
# condition the watchdog reads itself, until a deadline.
# It's a burrow-events handler: a source kicks it when its items change, its
# job's end kicks it, and it books its own next pass at the next deadline.
# No timer, and no GitHub calls of its own but reading a held condition.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.watchdog;
  inherit (lib) mkOption types;
  inherit (config.burrow) user;
  inherit (cfg) dir;
  autoland = config.burrow.autoland.enable or false;

  configFile = pkgs.writeText "burrow-watchdog.json" (builtins.toJSON {
    settings = config.burrow.settings.effective;
    stateDir = dir;
    sources = lib.mapAttrs (_: s: {
      inherit (s) file about look kick;
      stale = if s.staleMinutes == null then null else s.staleMinutes * 60;
    }) cfg.sources;
    inherit (cfg) ownerNotices;
    proj = "${config.burrow.tools.proj}/bin/proj";
    inherit (cfg) project;
    jobTimeout = cfg.jobTimeoutMinutes;
    jobIdle = cfg.jobIdleMinutes;
    # It's the machine's own work, so its job acts on GitHub as the
    # machinery's App (proj run --app); null for none.
    app = if config.burrow.github.machineApp == null then null else config.burrow.github.machineApp.name;
    inherit (config.burrow.events) kick;
    escalateAfter = cfg.escalateAfterMinutes * 60;
    releasedGrace = cfg.releasedGraceMinutes * 60;
    # The stuck issue had the steward's pass publish it; with the steward
    # gone (burrow#1310) nothing does until its own publisher (burrow#1302),
    # so an escalation is an owner notice.
    stewardKick = null;
    labels = if autoland then { inherit (config.burrow.autoland.labels) owner hold; } else null;
    notify = lib.optionalString (config.burrow.tools ? notify) (lib.getExe config.burrow.tools.notify);
    inherit (config.burrow) owner;
    host = config.networking.hostName;
  });
  # The command, with this machine's config, so its jobs can hold a stall
  # on a condition and anyone can ask for its status from any shell.
  watchdog = pkgs.writeShellScriptBin "burrow-watchdog" ''
    export WATCHDOG_CONFIG=''${WATCHDOG_CONFIG:-${configFile}}
    exec ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-watchdog}/bin/burrow-watchdog "$@"
  '';
in
{
  imports = [
    (import ./common.nix inputs)
    (import ./watchdog/degradations.nix inputs)
    { key = "burrow/proj"; imports = [ (import ./proj.nix inputs) ]; }
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
    { key = "burrow/watchdog/sources"; imports = [ ./watchdog/sources.nix ]; }
    { key = "burrow/watchdog/units"; imports = [ (import ./watchdog/units.nix inputs) ]; }
  ];

  options.burrow.watchdog = {
    enable = lib.mkEnableOption ''
      the stall watchdog: what its sources wait on that's released but not
      moving, can't end, or is past its deadline is kicked, then handed to
      an agent job, then to the steward's stuck issue
      and its job (the owner hears only when there's no steward, or the
      steward or that job is what's stuck)
    '';

    project = mkOption {
      type = types.str;
      default = baseNameOf config.burrow.flake;
      defaultText = lib.literalExpression "baseNameOf config.burrow.flake";
      description = ''
        The project (a folder in burrow.projectsDir) its Claude jobs run in:
        the machine's own flake by default, where the journals, the
        services and the operator's notes are.
      '';
    };

    escalateAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 120;
      description = ''
        How long its Claude job has with a stall before it goes to the
        steward's stuck issue (sooner once the job has ended with it still
        stuck, or if the job hasn't started in 15 minutes).
      '';
    };

    releasedGraceMinutes = mkOption {
      type = types.ints.positive;
      default = 5;
      description = ''
        How long work has to move once what ends its wait came about (the
        CI it awaited finished, the job it waited on ended) before that's a
        stall, whatever its deadline.
      '';
    };

    jobTimeoutMinutes = mkOption {
      type = types.ints.positive;
      default = 60;
      description = "How long its Claude job's turn may run (proj run --timeout).";
    };

    jobIdleMinutes = mkOption {
      type = types.ints.positive;
      default = 20;
      description = "How long its Claude job's turn may say nothing before it's stopped as stuck (proj run --idle).";
    };
  };

  config = lib.mkIf cfg.enable {
    burrow.proj.enable = true;
    environment.systemPackages = [ watchdog ];

    burrow.events.handlers.watchdog = {
      # Nothing on GitHub: its sources' kicks, its job's end and its own
      # wake-ups start its passes, which read only this machine.
      events = [ ];
      repos = [ ];
      perRepo = false;
      unit = "burrow-watchdog";
      wake = "${dir}/wake.json";
    };
    systemd.services.burrow-watchdog = {
      burrow.pipeline.layer = "jobs";
      description = "burrow-watchdog: take what has stopped moving a step further";
      # gh and systemctl read what a held stall waits on.
      path = [ config.burrow.tools.proj config.burrow.github.machineGh config.systemd.package ];
      serviceConfig = {
        Type = "oneshot";
        # proj's jobs are the user's, and so are its sources' files.
        User = user;
        ExecStart = "${watchdog}/bin/burrow-watchdog";
        TimeoutStartSec = "5min";
      };
    };
    systemd.tmpfiles.settings.burrow.${dir}.d = { mode = "0755"; inherit user; group = config.users.users.${user}.group; };

    burrow.claude.referenceMd = lib.mkOrder 1060 ''
      ## Stalls

      `burrow-watchdog` watches what the pipeline waits on (${lib.concatStringsSep ", " (lib.attrNames cfg.sources)}). A wait
      released but not moving, one that can't end, or one past its deadline is a stall: it kicks it,
      then hands it to an agent job, then to the stuck issue, whose own job takes it from there;
      ${config.burrow.owner} hears only when the steward or that job is what's stuck. A paused repo's
      waits are shown as paused, never stalls. A job that finds a stall legitimately waiting ends with
      `burrow-watchdog wait SOURCE KEY MINUTES CONDITION... WHY`, and nothing launches until the
      condition changes or the deadline passes. `burrow-watchdog status` shows what it watches,
      what's paused and what's stalled.
    '';
  };
}
