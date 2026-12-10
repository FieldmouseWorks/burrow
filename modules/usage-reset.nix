# usage-reset: the Claude plan's banked weekly reset gets used, once, when the
# week's usage is nearly gone, rather than every Claude on the machine
# stopping at the limit with a reset sitting unused (crates/burrow-engine-anthropic/src/usage_reset.rs).
# Each pass also keeps Claude's meter (its session and week) for proj's usage
# hold, and books the next no more than 15 minutes on so it stays fresh.
# Each pass reads the weekly meter through Claude Code itself, as burrow.user,
# whose login is the owner's plan; past the line it types /limit-reset weekly
# into a Claude Code of its own and confirms it, once a week at most, and
# HOST-notify tells the owner. With nothing banked it does nothing. It's a
# burrow-events handler that books its own next pass, sooner as the week runs
# out: no timer, and no model calls.
inputs:
{ config, lib, pkgs, utils, ... }:
let
  cfg = config.burrow.usageReset;
  inherit (lib) mkOption types;
  inherit (config.burrow) user;
  name = "burrow-usage-reset";
  dir = "${config.burrow.stateDir}/usage-reset";
  meters = "${dir}/meters";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engine-anthropic;

  configFile = pkgs.writeText "${name}.json" (builtins.toJSON {
    claude = lib.getExe' config.burrow.claude.package "claude";
    tmux = lib.getExe config.burrow.tools.tmux;
    inherit (cfg) below;
    inherit meters;
    stateDir = dir;
    # Below `jobs` a pass does nothing (crates/burrow-engine-anthropic/src/usage_reset.rs).
    pipeline = config.burrow.pipeline.file;
    notify = lib.optionalString (config.burrow.tools ? notify) (lib.getExe config.burrow.tools.notify);
  });
in
{
  imports = [
    (import ./common.nix inputs)
    { key = "burrow/proj"; imports = [ (import ./proj.nix inputs) ]; }
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
  ];

  options.burrow.usageReset = {
    enable = lib.mkEnableOption ''
      the usage watcher: once the Claude plan's week has less than `below`
      percent left, it uses a banked weekly reset through Claude Code's
      /limit-reset and tells the owner. burrow.user's Claude Code has to be
      logged in to the plan
    '';

    below = mkOption {
      type = types.numbers.between 0 100;
      default = 2;
      description = ''
        The reset is used once the week has less than this percent left. A
        reset that can only be used at the limit waits for it.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.burrow.claude.enable or false;
        message = "burrow.usageReset watches Claude Code's weekly usage meter and requires burrow.claude.enable = true.";
      }
    ];
    burrow.proj.meters = lib.mkDefault meters;
    burrow.events.handlers.usage-reset = {
      # Nothing on GitHub: its own wake-ups, and the hourly catch-up.
      events = [ ];
      repos = [ ];
      perRepo = false;
      unit = name;
      wake = "${dir}/wake.json";
    };
    systemd.services.${name} = {
      burrow.pipeline.layer = "jobs";
      description = "Use the Claude plan's banked weekly reset when the week is nearly gone";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      environment.USAGE_RESET_CONFIG = "${configFile}";
      serviceConfig = {
        Type = "notify";
        # Claude Code's login, and its config, are the user's.
        User = user;
        # Claude Code asks whether to trust a folder on its first start
        # there, and nobody is at this one's terminal: its folder is marked
        # trusted first, so the question never comes up. Should that fail,
        # the pass still runs and says so if it meets the question.
        ExecStartPre = "-${utils.escapeSystemdExecArgs [ (lib.getExe config.burrow.tools.claude-trust) "${dir}/claude" ]}";
        ExecStart = "${package}/bin/${name}";
        # Each Claude Code query and reset screen keeps its own internal
        # timeout, while Type=notify keeps systemctl start synchronous until
        # burrow-usage-reset finishes its pass and sends READY=1 (+ BARRIER=1)
        # before exiting 0 (restartIfChanged = false via burrow.events keeps
        # switches from waiting on a running pass). On unit stop or host
        # shutdown, KillMode = "mixed" sends SIGTERM only to the main process
        # so it waits for .oauth_refresh.lock to clear before ending Claude
        # Code, keeping TimeoutStopSec finite for burrow.switch while
        # EXTEND_TIMEOUT_USEC extends it when stopped while the pipeline is at
        # jobs. On pipeline stop (< jobs), it bounds that wait within this
        # unit's 30s stop budget without extending systemd's deadline.
        NotifyAccess = "main";
        TimeoutStartSec = "infinity";
        KillMode = "mixed";
        TimeoutStopSec = "30s";
      };
    };
    systemd.tmpfiles.settings.burrow = {
      ${dir}.d = { mode = "0755"; inherit user; group = config.users.users.${user}.group; };
      # Claude's weekly meter before meters/ held every engine's.
      "${dir}/meter.json".r = { };
    };

    burrow.claude.referenceMd = lib.mkOrder 1320 ''
      ## Usage reset

      ${name} reads the plan's weekly meter through Claude Code and, once
      the week has less than ${toString cfg.below}% left, uses a banked weekly reset with
      /limit-reset (once a week at most) and tells ${config.burrow.owner} with a notice.
      It drives its own Claude Code in `tmux -L ${name}`; leave that one
      alone. Don't run /limit-reset yourself unless ${config.burrow.owner} asks.
      ${dir}/state.json says what it last saw. Claude's fresh reading (its
      session and week) goes to ${meters}/claude.json and appends to
      ${meters}/log; proj reads it for its usage hold.
    '';
  };
}
