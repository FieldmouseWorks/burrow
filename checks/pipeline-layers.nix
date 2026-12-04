# Every unit burrow's modules declare is in a pipeline layer or essential,
# and every timer says why it's a timer (modules/pipeline.nix), on the
# example with every actor on: the flow and its plugins, the review ask,
# the inbox and the engines door. A layer's units are part of its target
# and start only while its layer is on; essentials aren't; each target
# requires the one below. And the evaluation refuses a unit that says no
# layer and a timer that says no reason. Evaluated, never built.
{ self, pkgs, nixpkgs, ... }:
let
  lib = nixpkgs.lib;
  every = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.ledger.controllerUser = "conary-flow";
      burrow.github.apps.reviewer = {
        id = 123459;
        accountId = 123458;
        slug = "sams-reviewer";
        keyFile = "/run/secrets/reviewer-app-key";
      };
      burrow.autoland = {
        shadow = [ "sam/homelab" ];
        askAsOwner.repos = [ "sam/homelab" ];
        reviewer = {
          enable = true;
          githubApp = "reviewer";
          claudeTokenFile = "/run/secrets/reviewer-claude-token";
        };
        plugins = {
          fix.enable = true;
          job.enable = true;
          proof = { enable = true; producer = "sam/proof"; keyFile = "/run/secrets/proof-key"; publicKey = "-cJQ-PhqqsjCfRc-cjAfPbqv4JUSRtJnSPQUJMlij08"; };
          judge = {
            enable = true;
            producer = "sam/judge";
            keyFile = "/run/secrets/judge-key";
            sealFile = "/run/secrets/judge-seal";
            claudeTokenFile = "/run/secrets/judge-claude-token";
            publicKey = "RBb1DHObOnTDtFA1uTBi9xeBGncjjA_H-miBBJmJKaI";
          };
        };
      };
      burrow.autoland.repos."sam/homelab".trainNegative = "negative";
      burrow.landing.conaryd = [ "sam/homelab" ];
      burrow.settings.door = { enable = true; repo = "sam/homelab"; authors = [ { login = "sam"; id = 1; } ]; };
      burrow.proj.inbox = { enable = true; authors = [ { login = "sam"; id = 1; } ]; };
      burrow.proj.engines.door = { enable = true; repo = "sam/homelab"; label = "switch-engines"; };
    }];
  }).config;
  unclassified = (self.nixosConfigurations.example.extendModules {
    modules = [ ../tests/pipeline-layers/unclassified.nix ];
  }).config;
  oomdOff = (self.nixosConfigurations.example.extendModules {
    modules = [{ burrow.ops = { enable = true; oomd = false; }; services.openssh.enable = true; }];
  }).config;
  customHandler = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.events.handlers.custom = { events = [ "push" ]; unit = "custom-handler"; };
      systemd.services.custom-handler.serviceConfig.ExecStart = "true";
      systemd.services."custom-handler@".serviceConfig.ExecStart = "true";
    }];
  }).config;
  failed = c: map (a: a.message) (builtins.filter (a: !a.assertion) c.assertions);
  s = every.systemd.services;
  layer = u: u.burrow.pipeline.layer;
  # The actors the canon names, in the layers it names them.
  expected = {
    conary-flow = "train"; burrow-landing = "train"; burrow-events = "train"; burrow-review-ask = "train"; burrow-update = "train";
    autoland-proof = "proofs"; burrow-fix = "proofs"; autoland-judge = "review"; autoland-reviewer = "review";
    proj-inbox = "jobs"; proj-watch = "jobs"; burrow-watchdog = "jobs"; renovate = "jobs";
    renovate-sweep = "jobs"; cargo-follow = "jobs"; advisory-watch = "jobs"; house-sync = "jobs";
    burrow-usage-reset = "jobs"; firmware-review = "jobs"; rustup-update = "jobs";
    burrow-pipeline = "essential"; burrow-settings-door = "essential"; burrow-probe = "essential";
    burrow-backup = "essential"; burrow-heartbeat = "essential"; burrow-boot-trial = "essential";
    burrow-settings-reconcile = "essential"; firmware-check = "essential";
  };
  wrong = lib.filterAttrs (n: l: !(s ? ${n}) || layer s.${n} != l) expected;
  socket = every.systemd.sockets.burrow-events-deliveries-8787;
  gated = u: l: builtins.elem "/run/burrow/layer-${l}" u.unitConfig.ConditionPathExists
    && builtins.elem "pipeline-${l}.target" u.partOf;
  targets = every.systemd.targets;
  handlers = every.burrow.events.handlers;
in
assert lib.assertMsg (failed every == [ ]) "pipeline-layers: the every-actor machine fails: ${builtins.toJSON (failed every)}";
assert lib.assertMsg (wrong == { }) "pipeline-layers: units out of their canon layer: ${builtins.toJSON (lib.mapAttrs (n: _: if s ? ${n} then layer s.${n} else "missing") wrong)}";
assert lib.assertMsg (gated s.conary-flow "train" && gated s.burrow-update "train" && gated s.autoland-judge "review" && gated s.autoland-reviewer "review" && gated s.proj-inbox "jobs" && gated s.rustup-update "jobs")
  "pipeline-layers: a layer's unit isn't part of its target, or starts without its layer's flag";
assert lib.assertMsg (gated socket "train" && gated every.systemd.timers.advisory-watch "jobs" && gated every.systemd.timers.rustup-update "jobs")
  "pipeline-layers: a socket or timer can start its layer's work below its level";
assert lib.assertMsg (!(s.burrow-settings-door.unitConfig ? ConditionPathExists) && s.burrow-pipeline.partOf == [ ])
  "pipeline-layers: an essential waits on the level";
assert lib.assertMsg (every.systemd.user.services.proj-policy.burrow.pipeline.layer == "essential"
  && every.systemd.user.services."proj-ended@".burrow.pipeline.layer == "essential")
  "pipeline-layers: proj user services must stay essential";
assert lib.assertMsg (s.conary-flow.serviceConfig.KillMode == "mixed" && s.conary-flow.serviceConfig.TimeoutStopSec == "30s")
  "pipeline-layers: the flow's workers can outlive its stop or exceed the 120s budget";
assert lib.assertMsg (lib.all (n: (s.${n}.serviceConfig.TimeoutStopSec or null) == "30s") [
    "conary-flow" "burrow-update" "rustup-update" "burrow-usage-reset"
    "burrow-events" "burrow-fix" "autoland-judge" "autoland-reviewer" "proj-inbox"
  ])
  "pipeline-layers: a layer service stop can exceed the 120s budget";
assert lib.assertMsg (failed oomdOff == [ ])
  "pipeline-layers: a disabled conditional burrow unit fails classification: ${builtins.toJSON (failed oomdOff)}";
assert lib.assertMsg (failed customHandler == [ ] && customHandler.burrow.events.handlers.custom.layer == "jobs")
  "pipeline-layers: a machine-specific events handler fails layer classification or doesn't default to jobs: ${builtins.toJSON (failed customHandler)}";
assert lib.assertMsg (targets.pipeline-jobs.requires == [ "pipeline-review.target" ]
  && targets.pipeline-proofs.requires == [ "pipeline-train.target" ] && targets.pipeline-train.requires == [ ]
  && builtins.elem "burrow-events.service" targets.pipeline-train.wants
  && builtins.elem "advisory-watch.timer" targets.pipeline-jobs.wants
  && builtins.elem "rustup-update.timer" targets.pipeline-jobs.wants
  && builtins.elem "burrow-events-switched-proj-inbox.service" targets.pipeline-jobs.wants
  && gated s.burrow-events-switched-proj-inbox "jobs")
  "pipeline-layers: the targets don't stack, or don't start their layer";
assert lib.assertMsg (handlers.update.layer == "train" && handlers.landing.layer == "train" && handlers.renovate.layer == "jobs" && handlers.probe.layer == "essential")
  "pipeline-layers: an events handler's layer isn't its unit's";
assert lib.assertMsg (every.burrow.pipeline.flow.unit == "conary-flow.service")
  "pipeline-layers: the switch can't reach the flow to pause it";
assert lib.assertMsg (every.burrow.proj.layerUnits == { "burrow-fix.service" = "proofs"; })
  "pipeline-layers: proj layerUnits doesn't match the fix broker";
assert lib.assertMsg (builtins.any (m: lib.hasInfix "units with no pipeline layer" m
    && lib.hasInfix "burrow-unclassified.service" m
    && lib.hasInfix "user/burrow-unclassified-user.service" m) (failed unclassified))
  "pipeline-layers: a system or user unit that says no layer evaluates: ${builtins.toJSON (failed unclassified)}";
assert lib.assertMsg (builtins.any (m: lib.hasInfix "user units cannot join system pipeline-LAYER.target" m
    && lib.hasInfix "user/burrow-layered-user.timer" m) (failed unclassified))
  "pipeline-layers: a non-essential user unit evaluates: ${builtins.toJSON (failed unclassified)}";
assert lib.assertMsg (builtins.any (m: lib.hasInfix "timers with no burrow.timerReason" m
    && lib.hasInfix "burrow-unclassified" m
    && lib.hasInfix "user/burrow-layered-user" m) (failed unclassified))
  "pipeline-layers: a timer that says no reason evaluates: ${builtins.toJSON (failed unclassified)}";
pkgs.writeText "pipeline-layers" "every unit in a layer or essential, every timer with its reason\n"
