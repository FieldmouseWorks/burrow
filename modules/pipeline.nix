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
      lib.mkIf (layer != null && layer != "essential") {
        partOf = [ (target layer) ];
        unitConfig.ConditionPathExists = [ (flag layer) ];
      };
  };
  kinds = { services = "service"; timers = "timer"; paths = "path"; sockets = "socket"; };

  # Where burrow's own modules are: their units are the ones that must say
  # a layer. A machine's flake classifies its own units in its own time.
  ours = file: lib.any (dir: lib.hasPrefix "${dir}/" (toString file)) cfg.sources;
  declared = kind: lib.unique (lib.concatMap (d: lib.optionals (ours d.file) (builtins.attrNames d.value))
    options.systemd.${kind}.definitionsWithLocations);
  live = kind: builtins.filter (n: config.systemd.${kind} ? ${n} && config.systemd.${kind}.${n}.enable) (declared kind);
  unclassified = lib.concatMap (kind: map (n: "${n}.${kinds.${kind}}")
    (builtins.filter (n: config.systemd.${kind}.${n}.burrow.pipeline.layer == null) (live kind)))
    (builtins.attrNames kinds);
  unreasoned = builtins.filter (n: (config.burrow.timerReason.${n} or "") == "") (live "timers");
  stale = builtins.filter (n: !(config.systemd.timers ? ${n})) (builtins.attrNames config.burrow.timerReason);

  # What each layer's target starts: its units that something would start
  # on its own (wantedBy), the timers, paths and sockets among them.
  wanted = layer: lib.concatMap (kind: lib.concatMap (n:
    let u = config.systemd.${kind}.${n}; in
    lib.optional (u.enable && u.burrow.pipeline.layer == layer && u.wantedBy != [ ] && !lib.hasSuffix "@" n) "${n}.${kinds.${kind}}")
    (builtins.attrNames config.systemd.${kind})) (builtins.attrNames kinds);
  below = layer: { train = [ ]; proofs = [ (target "train") ]; review = [ (target "proofs") ]; jobs = [ (target "review") ]; }.${layer};

  apply = pkgs.writeText "burrow-pipeline.json" (builtins.toJSON {
    pipeline = cfg.file;
    inherit run;
    systemctl = "${config.systemd.package}/bin/systemctl";
    flow = if cfg.flow == null then null else {
      runuser = "${pkgs.util-linux}/bin/runuser";
      inherit (cfg.flow) cn user env;
      procs = "/sys/fs/cgroup/system.slice/${cfg.flow.unit}/cgroup.procs";
      marker = "${stateDir}/settings/pipeline.flow-paused";
      drainSeconds = 60;
    };
  });
in
{
  key = "burrow/pipeline";
  options.systemd = lib.mapAttrs (kind: what: mkOption {
    type = types.attrsOf (types.submodule (layered what));
  }) kinds;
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
        assertion = unreasoned == [ ];
        message = "burrow: timers with no burrow.timerReason (I4 in docs/CANON.md): ${lib.concatStringsSep ", " unreasoned}";
      }
      {
        assertion = stale == [ ];
        message = "burrow: burrow.timerReason names timers that aren't declared: ${lib.concatStringsSep ", " stale}";
      }
    ];

    systemd.tmpfiles.rules = [ "d ${stateDir}/settings 0755 ${user} - -" ];

    systemd.targets = lib.listToAttrs (map (layer: lib.nameValuePair "pipeline-${layer}" {
      description = "The pipeline's ${layer} layer";
      requires = below layer;
      after = below layer;
      partOf = below layer;
      wants = wanted layer;
      unitConfig.ConditionPathExists = [ (flag layer) ];
    }) layers);

    # Essential: at boot, and at each change of the level, systemd and the
    # flow are brought to it. Lowering never waits on the flow past its
    # bound (pipeline/apply.rs).
    systemd.services.burrow-pipeline = {
      description = "The pipeline switch: bring every layer to the persisted level";
      # A switch leaves a running one be; the level's next change runs the
      # new one, and a new unit of a layer that's on starts at the switch.
      restartIfChanged = false;
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" ];
      burrow.pipeline.layer = "essential";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${package}/bin/burrow-settings ${apply} pipeline-apply";
        # The flow's drain (60 s) and the layers' stops, each bounded by
        # its own unit's stop timeout.
        TimeoutStartSec = "10min";
      };
    };
    systemd.paths.burrow-pipeline = {
      wantedBy = [ "multi-user.target" ];
      burrow.pipeline.layer = "essential";
      pathConfig.PathChanged = [ cfg.file ];
    };
  };
}
