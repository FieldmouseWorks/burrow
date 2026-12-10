# The fix plugin and its broker (crates/burrow-fix; Conary's
# docs/m6-plugins.md, F). Conary's flow hands a PR's findings, red checks
# and conflicts to the plugin, which forwards each to the broker, and the
# broker runs the fix as a proj job on the fixing role: proj keeps the
# slots, engines, sandboxes, the acting App and usage overflow. The broker
# runs as burrow.user, since proj's jobs are that user's, and holds no key;
# only the flow's controller may ask it (its socket's directory and its peer
# check). Off by default: Conary#314 turns the flow's plugins on.
#
# The same broker serves the stuck role's `job` (Conary's
# docs/m6-properties.md, SJ) through a plugin of its own, which names
# itself by the stuck role's engine: burrow.autoland.plugins.job, off by
# default, and named for `job` in the flow's configuration only when on.
# Part of burrow.autoland, which imports it.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.autoland.plugins.fix;
  job = config.burrow.autoland.plugins.job;
  autoland = config.burrow.autoland;
  inherit (config.burrow) user stateDir;
  inherit (config.burrow.github) machineApp;
  flow = config.burrow.ledger.flow;
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-fix;
  # Null with no controller, which the assertion below refuses.
  socket = if flow.producers == null then null else "${flow.producers}/fix/broker.sock";

  configFile = pkgs.writeText "burrow-fix.json" (builtins.toJSON cfg.config);
  # Where the plugins read it: the machine's copy, not the store path,
  # since with the job kind on it names the flow's configs, which name the
  # plugins, as the judge's does.
  etcConfig = "burrow/autoland-fix-plugin.json";
in
{
  options.burrow.autoland.plugins.fix = {
    enable = lib.mkEnableOption ''
      Conary's fix plugin and its broker, which run the flow's fixes as proj
      jobs. Off until Conary#314 turns the flow's plugins on; it needs
      burrow.ledger.controllerUser'';

    role = lib.mkOption {
      type = lib.types.strMatching "[A-Za-z0-9-]+";
      default = "fix";
      description = ''
        The role a fix job runs as, which picks its engine, model and effort
        (`proj settings role`). The plugin offers what that role's engine
        offers, and Conary refuses an answer from any other engine: so the
        role names its model, and moves to no other engine.
      '';
    };

    config = lib.mkOption {
      type = lib.types.attrs;
      readOnly = true;
      internal = true;
      # What crates/burrow-fix reads (its Config), the plugin and the broker
      # alike.
      default = {
        inherit socket;
        inherit (flow) controller;
        # Below its layer the producer refuses every request.
        pipeline = config.burrow.pipeline.file;
        # Where the fixing role's route and its engine's offers are kept: the
        # plugin describes itself by them.
        settings = config.burrow.settings.effective;
        proj = [ "${config.burrow.tools.proj}/bin/proj" ];
        jobs = config.burrow.proj.jobsDir;
        inherit (cfg) role;
        # The stuck role, when the broker serves the job kind.
        stuck = if job.enable then job.role else null;
        # The flow's configurations, whose review and flow authors are the
        # only ones a stuck-role job is shown the discussion of, and whose
        # job_login and flow authors the only ones a follow-up issue it's
        # handed may have been opened by.
        flow = if job.enable then autoland.flowConfigs else null;
        # The machine's own work, which acts on GitHub as the machinery's App.
        app = if machineApp == null then null else machineApp.name;
        timeout = "${toString autoland.jobTimeoutMinutes}m";
        idle = "${toString autoland.jobIdleMinutes}m";
        gh = lib.getExe config.burrow.tools.gh;
        state = "${stateDir}/fix";
      };
      description = "What the plugin and the broker read.";
    };

    plugin = lib.mkOption {
      type = lib.types.path;
      readOnly = true;
      default = pkgs.writeShellScript "burrow-fix-plugin" ''
        exec ${lib.getExe package} plugin /etc/${etcConfig}
      '';
      defaultText = lib.literalExpression "the plugin's executable";
      description = "The executable the flow configuration's `plugins` names for fixes.";
    };
  };

  options.burrow.autoland.plugins.job = {
    enable = lib.mkEnableOption ''
      the stuck role's `job` plugin, which the fix broker serves: the flow
      hands a PR it can't settle to the stuck role as a proj job (Conary's
      FP11). Off by default; it needs burrow.ledger.controllerUser,
      and burrow.github.machinery's App, which a stuck-role job opens a PR's
      follow-up issue as'';

    role = lib.mkOption {
      type = lib.types.strMatching "[A-Za-z0-9-]+";
      default = "stuck";
      description = ''
        The role a stuck-role job runs as, which picks its engine, model and
        effort (`proj settings role`). The plugin offers what that role's
        engine offers, as the fix plugin does the fixing role's.
      '';
    };

    plugin = lib.mkOption {
      type = lib.types.path;
      readOnly = true;
      default = pkgs.writeShellScript "burrow-fix-job-plugin" ''
        exec ${lib.getExe package} job /etc/${etcConfig}
      '';
      defaultText = lib.literalExpression "the plugin's executable";
      description = "The executable the flow configuration's `plugins` names for the job kind.";
    };
  };

  config = lib.mkIf (autoland.enable && (cfg.enable || job.enable)) {
    assertions = [{
      assertion = config.burrow.ledger.enable && flow.controller != null;
      message = "burrow.autoland.plugins.fix: only the flow's controller may ask the broker, so it needs burrow.ledger with its controllerUser.";
    } {
      assertion = job.enable -> machineApp != null;
      message = "burrow.autoland.plugins.job: a stuck-role job opens a PR's follow-up issue as the machinery's App, and the broker takes no issue anyone else opened for one, so it needs burrow.github.machineApp.";
    }];

    burrow.proj.layerUnits."burrow-fix.service" = "proofs";

    systemd.tmpfiles.rules = [ "d ${stateDir}/fix 0700 ${user} - -" ];
    environment.etc.${etcConfig}.source = configFile;

    systemd.services.burrow-fix = {
      burrow.pipeline.layer = "proofs";
      description = "Conary's fix broker: the flow's fixes and stuck-role jobs, as proj jobs";
      wantedBy = [ "multi-user.target" ];
      # After the flow's configs are rendered, which it reads at each
      # request (autoland/shadow.nix), and linger-users.service so the
      # user manager bus is up before startup reconcile queries jobs.
      after = [ "network-online.target" "linger-users.service" ] ++ autoland.flow.render;
      wants = [ "network-online.target" ] ++ autoland.flow.render;
      # With no controller, the assertion above says why, rather than
      # flow.producer's throw.
      serviceConfig = lib.optionalAttrs (flow.controller != null) (flow.producer "fix") // {
        User = user;
        ExecStart = "${lib.getExe package} broker ${configFile}";
        # A restart leaves its jobs at work: they're proj jobs, and it
        # re-adopts them from its state. Their plugins see their connections
        # close, and the flow's request made again is answered from the job.
        Restart = "on-failure";
      };
    };
  };
}
