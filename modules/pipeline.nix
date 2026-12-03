# The pipeline switch (docs/CANON.md, "The pipeline switch"): one persisted
# level, off < train < proofs < review < jobs, which settings writes
# (crates/burrow-settings/src/pipeline.rs) and this module's
# burrow-pipeline unit applies. Every unit a burrow module declares says its
# layer, or that it's essential: a layer's units, timers, paths and sockets
# are part of its pipeline-LAYER.target and start only while
# /run/burrow/layer-LAYER exists, so no timer, path or socket can start one
# below its level. Essentials never look at the level. Every timer a burrow
# module declares says why it's a timer (burrow.timerReason, I4).
#
# Imported by common.nix, so every module has it once.
inputs:
{ config, lib, pkgs, options, ... }:
let
  inherit (lib) mkOption types;
  inherit (config.burrow) stateDir user;
  cfg = config.burrow.pipeline;
  layers = [ "train" "proofs" "review" "jobs" ];
  run = "/run/burrow";
  flag = layer: "${run}/layer-${layer}";
  target = layer: "pipeline-${layer}.target";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-settings;

  # RemainAfterExit as systemd reads it: free-form, so a Nix bool or any of
  # systemd's truthy spellings counts.
  remains = sc: builtins.elem (lib.toLower (toString (sc.RemainAfterExit or false))) [ "1" "yes" "true" "on" "y" "t" ];

  # The layer option every unit takes, and what a layer makes of its unit.
  layered = kind: { config, ... }: {
    options.burrow.pipeline.layer = mkOption {
      type = types.nullOr (types.enum ([ "essential" ] ++ layers));
      default = null;
      description = ''
        The pipeline layer this ${kind} belongs to, or `essential` for one
        that runs whatever the level. A burrow module's every ${kind} says one
        (checked at evaluation); one in a layer is part of its
        pipeline-LAYER.target and starts only while that layer is on.
      '';
    };
    config = let layer = config.burrow.pipeline.layer; in
      lib.mkIf (layer != null && layer != "essential") ({
        partOf = [ (target layer) ];
        unitConfig.ConditionPathExists = [ (flag layer) ];
      } // lib.optionalAttrs (kind == "service") {
        serviceConfig.TimeoutStopSec = lib.mkDefault "30s";
      });
  };
  userLayered = kind: {
    options.burrow.pipeline.layer = mkOption {
      type = types.nullOr (types.enum ([ "essential" ] ++ layers));
      default = null;
      description = ''
        The pipeline layer this user ${kind} belongs to, or `essential` for
        one that runs whatever the level. Every burrow module's user ${kind}
        says one (checked at evaluation); non-essential units must be system
        units so system pipeline-LAYER.target stops and starts them.
      '';
    };
  };
  kinds = { services = "service"; timers = "timer"; paths = "path"; sockets = "socket"; };

  # Where burrow's own modules are: their units are the ones that must say
  # a layer. A machine's flake classifies its own units in its own time.
  ours = file: lib.any (dir: lib.hasPrefix "${dir}/" (toString file)) cfg.sources;
  declares = v:
    if !(builtins.isAttrs v) then true
    else if v ? _type && v._type == "if" then v.condition && declares v.content
    else if v ? _type && v._type == "merge" then lib.any declares v.contents
    else if v ? _type && (v._type == "override" || v._type == "order") then declares v.content
    else builtins.any (k: !(builtins.elem k [ "restartIfChanged" "environment" ])) (builtins.attrNames v);
  declaredIn = opts: kind: lib.unique (lib.concatMap
    (d: lib.optionals (ours d.file) (builtins.attrNames (lib.filterAttrs (_: declares) d.value)))
    opts.${kind}.definitionsWithLocations);
  liveIn = units: opts: kind: builtins.filter (n: units.${kind} ? ${n} && units.${kind}.${n}.enable) (declaredIn opts kind);
  userUnits = kind: liveIn config.systemd.user options.systemd.user kind;
  unclassified = lib.concatMap (kind: map (n: "${n}.${kinds.${kind}}")
    (builtins.filter (n: config.systemd.${kind}.${n}.burrow.pipeline.layer == null) (liveIn config.systemd options.systemd kind)))
    (builtins.attrNames kinds)
    ++ lib.concatMap (kind: map (n: "user/${n}.${kinds.${kind}}")
      (builtins.filter (n: config.systemd.user.${kind}.${n}.burrow.pipeline.layer == null) (userUnits kind)))
      (builtins.attrNames kinds);
  nonEssentialUser = lib.concatMap (kind: map (n: "user/${n}.${kinds.${kind}}")
    (builtins.filter (n: let u = config.systemd.user.${kind}.${n}; in u.enable && u.burrow.pipeline.layer != null && u.burrow.pipeline.layer != "essential")
      (builtins.attrNames config.systemd.user.${kind})))
    (builtins.attrNames kinds);
  unreasoned = builtins.filter (n: (config.burrow.timerReason.${n} or "") == "") (liveIn config.systemd options.systemd "timers")
    ++ map (n: "user/${n}") (builtins.filter (n: (config.burrow.timerReason.${n} or "") == "") (userUnits "timers"));
  stale = builtins.filter (n: !(config.systemd.timers ? ${n}) && !(config.systemd.user.timers ? ${n})) (builtins.attrNames config.burrow.timerReason);

  # What each layer's target starts: its units that something would start
  # on its own (wantedBy), the timers, paths and sockets among them.
  wanted = layer: lib.concatMap (kind: lib.concatMap (n:
    let u = config.systemd.${kind}.${n}; in
    lib.optional (u.enable && u.burrow.pipeline.layer == layer && u.wantedBy != [ ] && !lib.hasSuffix "@" n) "${n}.${kinds.${kind}}")
    (builtins.attrNames config.systemd.${kind})) (builtins.attrNames kinds);
  below = layer: { train = [ ]; proofs = [ (target "train") ]; review = [ (target "proofs") ]; jobs = [ (target "review") ]; }.${layer};

  oneshotLayerServices = builtins.filter (n:
    let
      u = config.systemd.services.${n};
      sc = u.serviceConfig;
    in u.enable
      && u.burrow.pipeline.layer != null
      && u.burrow.pipeline.layer != "essential"
      && (sc.Type or "simple") == "oneshot"
      && !(remains sc)
  ) (builtins.attrNames config.systemd.services);

  # Systemd treats SIGTERM as clean termination on every service type except
  # Type=oneshot: when lowering the switch stops an in-flight pass
  # (remi-update, renovate, house-sync, proj-inbox), it must deactivate cleanly
  # instead of landing in failed state and alerting health checks.
  # RemainAfterExit units (proof/judge workers) stay excluded so a stopped
  # worker is never mistaken for a finished outcome. Emitted as drop-ins in
  # systemd.packages to avoid a NixOS attrsOf cycle inside serviceConfig.
  oneshotStopDropins = pkgs.runCommand "burrow-pipeline-oneshot-stop" {
    preferLocalBuild = true;
    allowSubstitutes = false;
  } (''
    mkdir -p $out/lib/systemd/system
  '' + lib.concatMapStrings (n: ''
    mkdir -p $out/lib/systemd/system/${lib.escapeShellArg "${n}.service.d"}
    printf '[Service]\nSuccessExitStatus=SIGTERM 143\n' > $out/lib/systemd/system/${lib.escapeShellArg "${n}.service.d/50-burrow-pipeline-stop.conf"}
  '') oneshotLayerServices);

  apply = pkgs.writeText "burrow-pipeline.json" (builtins.toJSON {
    pipeline = cfg.file;
    inherit run;
    systemctl = "${config.systemd.package}/bin/systemctl";
    flow = if cfg.flow == null then null else {
      runuser = "${pkgs.util-linux}/bin/runuser";
      inherit (cfg.flow) cn user env;
      procs = "/sys/fs/cgroup/system.slice/${cfg.flow.unit}/cgroup.procs";
      marker = "${stateDir}/settings/pipeline.flow-paused";
      pauseSeconds = 15;
      drainSeconds = 60;
    };
  });
in
{
  key = "burrow/pipeline";
  options.systemd = lib.mapAttrs (kind: what: mkOption {
    type = types.attrsOf (types.submodule (layered what));
  }) kinds // {
    user = lib.mapAttrs (kind: what: mkOption {
      type = types.attrsOf (types.submodule (userLayered what));
    }) kinds;
  };
  options.burrow.pipeline = {
    sources = mkOption {
      type = types.listOf types.str;
      default = [ (toString ../modules) (toString ../lib) ];
      defaultText = lib.literalMD "burrow's `modules/` and `lib/`";
      internal = true;
      description = "Where the units that must say a layer and the timers that must say why are declared: burrow's own modules. A machine's flake classifies its own units in its own time (checks/pipeline-layers.nix adds a stand-in's).";
    };
    file = mkOption {
      type = types.str;
      default = "${stateDir}/settings/pipeline.json";
      defaultText = lib.literalExpression ''"''${config.burrow.stateDir}/settings/pipeline.json"'';
      readOnly = true;
      description = "The persisted level: written by `settings pipeline LEVEL` and the settings door, read by every actor's entry check. Missing, unreadable or malformed is `off`.";
    };
    flow = mkOption {
      type = types.nullOr (types.submodule {
        options = {
          unit = mkOption { type = types.str; description = "The flow's service, whose workers a drain waits on."; };
          user = mkOption { type = types.str; description = "Who the flow runs as: its pause is written as them."; };
          cn = mkOption { type = types.str; description = "The flow's `cn`."; };
          env = mkOption { type = types.attrsOf types.str; description = "The flow's environment, so `cn` finds its data directory."; };
        };
      });
      default = null;
      internal = true;
      description = "The machine's conaryd flow, set where it's declared (autoland/landing.nix): below `train` the switch writes its machine pause.";
    };
  };
  options.burrow.timerReason = mkOption {
    type = types.attrsOf types.str;
    default = { };
    example = { burrow-backup = "the offsite copy is taken at a time of day, not on an event"; };
    description = ''
      Why each timer a burrow module declares is a timer, by the timer's
      name (I4 in docs/CANON.md: work starts from an event; a timer says why
      not). Checked at evaluation: every such timer has one, and none names
      a timer that isn't there.
    '';
  };

  config = {
    assertions = [
      {
        assertion = unclassified == [ ];
        message = "burrow: units with no pipeline layer (set burrow.pipeline.layer to essential or a layer; docs/CANON.md, The pipeline switch): ${lib.concatStringsSep ", " unclassified}";
      }
      {
        assertion = nonEssentialUser == [ ];
        message = "burrow: user units cannot join system pipeline-LAYER.target (make them system units with User = config.burrow.user, or essential if they run at every level): ${lib.concatStringsSep ", " nonEssentialUser}";
      }
      {
        assertion = unreasoned == [ ];
        message = "burrow: timers with no burrow.timerReason (I4 in docs/CANON.md): ${lib.concatStringsSep ", " unreasoned}";
      }
      {
        assertion = stale == [ ];
        message = "burrow: burrow.timerReason names timers that aren't declared: ${lib.concatStringsSep ", " stale}";
      }
    ];

    systemd.tmpfiles.rules = [
      "d ${stateDir}/settings 0755 ${if config.users.users ? ${user} then user else "root"} - -"
    ];

    systemd.packages = lib.optional (oneshotLayerServices != [ ]) oneshotStopDropins;

    systemd.targets = lib.listToAttrs (map (layer: lib.nameValuePair "pipeline-${layer}" {
      description = "The pipeline's ${layer} layer";
      requires = below layer;
      after = below layer;
      partOf = below layer;
      wants = wanted layer;
      unitConfig.ConditionPathExists = [ (flag layer) ];
    }) layers);

    # Essential: as it starts (at boot) and at each change of the level,
    # systemd and the flow are brought to it. Lowering never waits on the
    # flow past its bound (pipeline/apply.rs). It watches the level itself:
    # a path unit misses a change made while the unit it started still runs.
    systemd.services.burrow-pipeline = {
      description = "The pipeline switch: bring every layer to the persisted level";
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" "systemd-tmpfiles-setup.service" ];
      burrow.pipeline.layer = "essential";
      # Never given up on: a level that can't be applied is off, and only
      # this unit says so to systemd.
      startLimitIntervalSec = 0;
      serviceConfig = {
        Type = "notify";
        TimeoutStartSec = "120s";
        ExecStart = "${package}/bin/burrow-settings ${apply} pipeline-watch";
        Restart = "always";
        RestartSec = "1s";
      };
    };
  };
}
