# units: what's broken on the machine itself goes to the stall watchdog
# (crates/burrow-watchdog). A unit that fails, and a program that dumps core,
# is an item in its watch file, due graceMinutes after it's seen; past that
# the watchdog hands it to a Claude job, which finds out why and fixes the
# cause, then to the stuck issue, then to the owner. A unit that runs again,
# or is reset, and a crash older than crashHours, leave the file.
#
# burrow-units-watch follows the journal for systemd's word that a unit
# failed or one in the watch file recovered and systemd-coredump's that a
# program dumped core, and asks for a pass: it kicks burrow-units' burrow-events handler, which
# also passes on the hourly catch-up. No timer of its own, and no unit's OnFailure= or
# OnSuccess= touched, so whatever a service says of its own failures holds.
# Only burrow-units.service passes, with the whole journal: `burrow-units`
# run by hand, and its `clear`, ask it to. A burrow-units that stops
# passing goes stale, which the watchdog catches.
#
# A crash that something running sees for itself isn't the machine's: one
# in a Nix build fails that build, and one in a proj job's unit (a proof of
# concept, a test binary) is the job's. Neither is an item.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.watchdog.units;
  inherit (lib) mkOption types;
  inherit (config.burrow) user;
  name = "burrow-units";
  dir = "${config.burrow.stateDir}/units";
  file = "${dir}/watch.json";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-watchdog;
  inherit (config.burrow.events) kick;

  configFile = pkgs.writeText "${name}.json" (builtins.toJSON {
    inherit file;
    inherit (cfg) clearSocket;
    inherit (cfg) ignore;
    grace = cfg.graceMinutes * 60;
    window = cfg.crashHours * 3600;
    buildGid = if config.nix.enable then config.ids.gids.nixbld else null;
    inherit (cfg) ownedSlices workTrees;
    systemctl = "${config.systemd.package}/bin/systemctl";
    journalctl = "${config.systemd.package}/bin/journalctl";
    own = "${kick}/units";
    kick = if config.burrow.events.handlers ? watchdog then "${kick}/watchdog" else null;
  });
  # Anyone can ask for a pass: the watchdog's job, once it's fixed what it
  # found.
  units = pkgs.writeShellScriptBin name ''
    export UNITS_CONFIG=''${UNITS_CONFIG:-${configFile}}
    exec ${package}/bin/${name} "$@"
  '';
in
{
  imports = [
    (import ../common.nix inputs)
    { key = "burrow/events"; imports = [ (import ../events.nix inputs) ]; }
    { key = "burrow/watchdog/sources"; imports = [ ./sources.nix ]; }
  ];

  options.burrow.watchdog.units = {
    clearSocket = mkOption {
      type = types.str;
      internal = true;
      readOnly = true;
      default = "/run/burrow-units/clear.sock";
      description = "The host acknowledgement socket, also granted to sandboxed jobs.";
    };
    enable = mkOption {
      type = types.bool;
      default = config.burrow.watchdog.enable or false;
      defaultText = lib.literalExpression "config.burrow.watchdog.enable";
      description = ''
        Failed units and programs that dumped core go to the stall watchdog,
        whose Claude job finds out why and fixes the cause.
      '';
    };

    ignore = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "flaky-sensor.service" "/nix/store/*/bin/game-server" ];
      description = ''
        Globs (`*`, `?`, `[...]`) of unit names and program paths it never
        watches: ones that fail by design.
      '';
    };

    ownedSlices = mkOption {
      type = types.listOf types.str;
      default = lib.optional (config.burrow.proj.enable or false) config.burrow.proj.slice;
      defaultText = lib.literalExpression "[ config.burrow.proj.slice ] when proj is on";
      description = ''
        Slices whose units run someone's own work: a crash in one is theirs
        to see (a job's proof of concept or test binary), never an item.
      '';
    };

    workTrees = mkOption {
      type = types.listOf types.str;
      default = [ "${config.burrow.projectsDir}/*" "${config.burrow.scratchDir}/*" ];
      defaultText = lib.literalExpression ''[ "''${config.burrow.projectsDir}/*" "''${config.burrow.scratchDir}/*" ]'';
      description = ''
        Globs of the work trees people and jobs build in. A program there
        is someone's build (a release under test, a test binary), and its
        crash is whoever ran it's, from whatever slice: never an item.
      '';
    };

    graceMinutes = mkOption {
      type = types.ints.positive;
      default = 10;
      description = "How long a failure or crash waits before it's a stall: time for a restart, or a person, to get there first.";
    };

    crashHours = mkOption {
      type = types.ints.positive;
      default = 24;
      description = "How long a crash counts for: a program that crashed and hasn't since leaves the watch after this.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ units ];

    systemd.sockets.burrow-units-clear = {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "sockets.target" ];
      listenStreams = [ cfg.clearSocket ];
      socketConfig = {
        Accept = true;
        SocketUser = user;
        SocketMode = "0600";
        DirectoryMode = "0755";
        MaxConnections = 8;
      };
    };
    systemd.services."burrow-units-clear@" = {
      burrow.pipeline.layer = "essential";
      description = "Acknowledge resolved program crashes on the host";
      serviceConfig = {
        User = user;
        Environment = "UNITS_CONFIG=${configFile}";
        ExecStart = "${package}/bin/${name} serve-clear";
        StandardInput = "socket";
        StandardOutput = "socket";
        Type = "oneshot";
        TimeoutStartSec = "30s";
        NoNewPrivileges = true;
        PrivateTmp = true;
        # Strict leaves everything read-only, /home included, but the units
        # state, wherever stateDir puts it (under /home, or a symlink into
        # it). ProtectHome would hide that state from the handler, and
        # ReadWritePaths can't reopen it.
        ProtectSystem = "strict";
        ReadWritePaths = [ dir ];
        RestrictAddressFamilies = [ "AF_UNIX" "AF_INET" "AF_INET6" ];
      };
    };

    burrow.events.handlers.units = {
      # Nothing on GitHub: its kicks, and the hourly catch-up.
      events = [ ];
      repos = [ ];
      perRepo = false;
      unit = name;
    };
    systemd.services.${name} = {
      burrow.pipeline.layer = "essential";
      description = "burrow-units: failed units and crashes, for the stall watchdog";
      serviceConfig = {
        Type = "oneshot";
        # Its watch file is the watchdog's to read, as the user's are.
        User = user;
        # Every user's core dumps are in the journal.
        SupplementaryGroups = [ "systemd-journal" ];
        Environment = "UNITS_CONFIG=${configFile}";
        ExecStart = "${package}/bin/${name} pass";
        TimeoutStartSec = "2min";
      };
    };
    systemd.services."${name}-watch" = {
      burrow.pipeline.layer = "essential";
      description = "burrow-units' watcher: a pass each time a unit fails, a watched one recovers or a program dumps core";
      wantedBy = [ "multi-user.target" ];
      after = [ "burrow-events.service" ];
      # A watcher that can't keep going fails for good, which the hourly
      # catch-up's pass then sees, like any other failed unit.
      startLimitIntervalSec = 300;
      startLimitBurst = 5;
      serviceConfig = {
        # It reads the watch file, under its lock, to tell a watched unit's
        # recovery from any other start: as the pass's user, since the state
        # may be under /home, and only reading, everything read-only.
        User = user;
        SupplementaryGroups = [ "systemd-journal" ];
        Environment = "UNITS_CONFIG=${configFile}";
        ExecStart = "${package}/bin/${name} watch";
        Restart = "always";
        RestartSec = 5;
        ProtectSystem = "strict";
        ProtectHome = "read-only";
        NoNewPrivileges = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_INET6" "AF_UNIX" ];
      };
    };
    systemd.tmpfiles.settings.burrow.${dir}.d = { mode = "0755"; inherit user; group = config.users.users.${user}.group; };

    burrow.watchdog.sources.units = {
      inherit file;
      about = "burrow-units, which watches for failed units and crashes";
      look = "`systemctl status UNIT` and `journalctl -b -u UNIT` say why a unit failed, `coredumpctl info EXE` why a program crashed. Fix the cause in the machine's flake or burrow; once it's live, the unit running again (or `systemctl reset-failed UNIT` for a one-off that's done) clears a unit, and `${name} clear EXE` (the path the item names) a program's crashes so far. `${name}` alone asks for a pass, as `clear` does, and the watch file has it a moment later. A crash after that is back in the watch.";
      kick = "units";
      # It writes on every pass, and has one at least hourly (burrow-events'
      # catch-up).
      staleMinutes = 120;
    };

    burrow.claude.referenceMd = lib.mkOrder 1061 ''
      Failed units and programs that dumped core are the stall watchdog's too (`${name}`):
      ${toString cfg.graceMinutes} minutes after one is seen it goes to its Claude job. Units and programs that fail by
      design go in `burrow.watchdog.units.ignore`.
    '';
  };
}
