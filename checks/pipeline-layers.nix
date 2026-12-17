# Every unit burrow's modules declare is in a pipeline layer or essential,
# and every timer says why it's a timer (modules/pipeline.nix), on the
# example with every actor on (ledger gateReuse, settings door). A layer's
# units are part of its target and start only while its layer is on;
# essentials aren't; each target requires the one below. And the evaluation
# refuses a unit that says no layer and a timer that says no reason.
# Evaluated, never built.
{
  self,
  pkgs,
  nixpkgs,
  ...
}:
let
  lib = nixpkgs.lib;
  every =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.ledger.gateReuse = {
            enable = true;
            repos = [ "sam/homelab" ];
          };
          burrow.settings.door = {
            enable = true;
            repo = "sam/homelab";
          };
        }
      ];
    }).config;
  unclassified =
    (self.nixosConfigurations.example.extendModules {
      modules = [ ../tests/pipeline-layers/unclassified.nix ];
    }).config;
  oomdOff =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.ops = {
            enable = true;
            oomd = false;
          };
          services.openssh.enable = true;
        }
      ];
    }).config;
  customHandler =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.events.handlers.custom = {
            events = [ "push" ];
            unit = "custom-handler";
          };
          systemd.services.custom-handler.serviceConfig.ExecStart = "true";
          systemd.services."custom-handler@".serviceConfig.ExecStart = "true";
        }
      ];
    }).config;
  failed = c: map (a: a.message) (builtins.filter (a: !a.assertion) c.assertions);
  s = every.systemd.services;
  layer = u: u.burrow.pipeline.layer;
  expected = {
    burrow-events = "train";
    burrow-ledger = "train";
    conary-gate-reuse = "train";
    burrow-pipeline = "essential";
    burrow-settings-door = "essential";
    burrow-backup = "essential";
    burrow-heartbeat = "essential";
    burrow-boot-trial = "essential";
    burrow-browser = "essential";
    burrow-ledger-access = "essential";
    conaryd = "essential";
  };
  wrong = lib.filterAttrs (n: l: !(s ? ${n}) || layer s.${n} != l) expected;
  socket = every.systemd.sockets.burrow-events-deliveries-8787;
  gated =
    u: l:
    builtins.elem "/run/burrow/layer-${l}" u.unitConfig.ConditionPathExists
    && builtins.elem "pipeline-${l}.target" u.partOf;
  targets = every.systemd.targets;
  handlers = every.burrow.events.handlers;
in
assert lib.assertMsg (
  failed every == [ ]
) "pipeline-layers: the every-actor machine fails: ${builtins.toJSON (failed every)}";
assert lib.assertMsg (wrong == { })
  "pipeline-layers: units out of their layer: ${
    builtins.toJSON (lib.mapAttrs (n: _: if s ? ${n} then layer s.${n} else "missing") wrong)
  }";
assert lib.assertMsg (
  gated s.burrow-events "train" && gated s.burrow-ledger "train" && gated s.conary-gate-reuse "train"
) "pipeline-layers: a layer's unit isn't part of its target, or starts without its layer's flag";
assert lib.assertMsg (
  gated socket "train" && gated every.systemd.timers.burrow-events-catch-up "train"
) "pipeline-layers: a socket or timer can start its layer's work below its level";
assert lib.assertMsg (
  !(s.burrow-settings-door.unitConfig ? ConditionPathExists) && s.burrow-pipeline.partOf == [ ]
) "pipeline-layers: an essential waits on the level";
assert lib.assertMsg (lib.all (n: (s.${n}.serviceConfig.TimeoutStopSec or null) == "30s") [
  "burrow-events"
  "burrow-ledger"
  "conary-gate-reuse"
]) "pipeline-layers: a layer service stop can exceed the 120s budget";
assert lib.assertMsg (failed oomdOff == [ ])
  "pipeline-layers: a disabled conditional burrow unit fails classification: ${builtins.toJSON (failed oomdOff)}";
assert lib.assertMsg
  (failed customHandler == [ ] && customHandler.burrow.events.handlers.custom.layer == "jobs")
  "pipeline-layers: a machine-specific events handler fails layer classification or doesn't default to jobs: ${builtins.toJSON (failed customHandler)}";
assert lib.assertMsg (
  targets.pipeline-jobs.requires == [ "pipeline-review.target" ]
  && targets.pipeline-proofs.requires == [ "pipeline-train.target" ]
  && targets.pipeline-train.requires == [ ]
  && builtins.elem "burrow-events.service" targets.pipeline-train.wants
  && builtins.elem "burrow-events-catch-up.timer" targets.pipeline-train.wants
  && builtins.elem "burrow-events-switched-ledger.service" targets.pipeline-train.wants
  && gated s.burrow-events-switched-ledger "train"
) "pipeline-layers: the targets don't stack, or don't start their layer";
assert lib.assertMsg (
  handlers.ledger.layer == "train" && handlers.settings-door.layer == "essential"
) "pipeline-layers: an events handler's layer isn't its unit's";
assert lib.assertMsg
  (builtins.any (
    m:
    lib.hasInfix "units with no pipeline layer" m
    && lib.hasInfix "burrow-unclassified.service" m
    && lib.hasInfix "user/burrow-unclassified-user.service" m
  ) (failed unclassified))
  "pipeline-layers: a system or user unit that says no layer evaluates: ${builtins.toJSON (failed unclassified)}";
assert lib.assertMsg (builtins.any
  (
    m:
    lib.hasInfix "user units cannot join system pipeline-LAYER.target" m
    && lib.hasInfix "user/burrow-layered-user.timer" m
  )
  (failed unclassified)
) "pipeline-layers: a non-essential user unit evaluates: ${builtins.toJSON (failed unclassified)}";
assert lib.assertMsg
  (builtins.any (
    m:
    lib.hasInfix "timers with no burrow.timerReason" m
    && lib.hasInfix "burrow-unclassified" m
    && lib.hasInfix "user/burrow-layered-user" m
  ) (failed unclassified))
  "pipeline-layers: a timer that says no reason evaluates: ${builtins.toJSON (failed unclassified)}";
pkgs.writeText "pipeline-layers" "every unit in a layer or essential, every timer with its reason\n"
