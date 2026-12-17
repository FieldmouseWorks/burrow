# Each module on its own, with only what it imports, in a check of its
# own (standalone-NAME), so the gate's legs share the evaluations out:
# evaluating is the check, so these build nothing. A service that says
# how it runs (a Type) has something to run too: systemd refuses one
# without ExecStart or ExecStop, and only when it starts. A module that
# registers a burrow-events handler has burrow-events to run it. And a
# memory cap holds swap to it too: a unit that may swap outgrows its
# cap without ever reaching it, and the machine thrashes rather than
# the kernel killing inside the cap. The example is held to the same
# (runnable, checks/example.nix).
{ self, nixpkgs, pkgs, names, cnStandIn }:
let
  inherit (nixpkgs) lib;
  runnable =
    name: machine:
    let
      sd = machine.config.systemd;
      s = sd.services;
      empty = builtins.filter (
        n:
        s.${n}.enable
        && s.${n}.serviceConfig ? Type
        && !(s.${n}.serviceConfig ? ExecStart || s.${n}.serviceConfig ? ExecStop)
      ) (builtins.attrNames s);
      unrun = machine.config.burrow.events.handlers or { } != { } && !(s ? burrow-events);
      swapping =
        builtins.concatMap
          (
            {
              kind,
              units,
              section,
            }:
            builtins.concatMap (
              n:
              let
                c = units.${n}.${section};
              in
              lib.optional (
                toString (c.MemoryMax or "infinity") != "infinity" && toString (c.MemorySwapMax or "") != "0"
              ) "${kind} ${n}"
            ) (builtins.attrNames units)
          )
          [
            {
              kind = "service";
              units = s;
              section = "serviceConfig";
            }
            {
              kind = "slice";
              units = sd.slices;
              section = "sliceConfig";
            }
            {
              kind = "user service";
              units = sd.user.services;
              section = "serviceConfig";
            }
            {
              kind = "user slice";
              units = sd.user.slices;
              section = "sliceConfig";
            }
          ];
    in
    if empty != [ ] then
      throw "${name}: services with nothing to run: ${builtins.concatStringsSep ", " empty}"
    else if unrun then
      throw "${name}: burrow-events handlers with no burrow-events to start them"
    else if swapping != [ ] then
      throw "${name}: memory caps that let their units swap (give each MemorySwapMax = 0): ${builtins.concatStringsSep ", " swapping}"
    else
      machine;
  # What a module needs beside examples/machine.nix to evaluate on its own,
  # past its switch: the settings a machine would give it.
  needs = {
    robot = [ { burrow.robot.serverIp = "203.0.113.7"; } ];
    undo = [ { burrow.undo.datasets = [ "rpool/safe/data" ]; } ];
    backup = [
      {
        burrow.backup = {
          repository = "rclone:offsite:backups/burrow";
          passwordFile = "/run/secrets/backup-password";
          rcloneConfigFile = "/run/secrets/backup-rclone";
          datasets = [ "rpool/safe/data" ];
        };
      }
    ];
    ledger = [
      {
        burrow.ledger = {
          package = cnStandIn;
          owners = [ "sam" ];
          anchorRepo = "sam/homelab";
          reviewers = [
            {
              login = "sams-steward[bot]";
              id = 123457;
            }
          ];
          sessionLinks = [ "sam/homelab" ];
          daemon = true;
        };
      }
    ];
    builds = [
      {
        burrow.builds = {
          host = "example.org";
          repos = [ "sam/homelab" ];
        };
        burrow.ledger = {
          enable = true;
          package = cnStandIn;
          anchorRepo = "sam/homelab";
          reviewers = [
            {
              login = "sams-steward[bot]";
              id = 123457;
            }
          ];
        };
        burrow.github = {
          machinery = "workers";
          apps.workers = {
            id = 2;
            accountId = 3;
            slug = "sam-workers";
            keyFile = "/run/secrets/workers-key";
          };
        };
      }
    ];
    events = [
      {
        burrow.events = {
          host = "example.org";
          secretFile = "/run/secrets/burrow-webhook";
        };
      }
    ];
  };
  # settings, health, and github have no switch: settings/health are active
  # when imported, and github activates with an App to serve.
  switch =
    name:
    if name == "settings" || name == "health" then
      { }
    else if name == "github" then
      {
        burrow.github.apps.workers = {
          id = 2;
          accountId = 3;
          slug = "sam-workers";
          keyFile = "/run/secrets/workers-key";
        };
      }
    else
      { burrow.${{ rust-cache = "rustCache"; }.${name} or name}.enable = true; };
  standalone =
    name:
    let
      machine = lib.nixosSystem {
        modules = [
          self.nixosModules.${name}
          ../examples/machine.nix
        ]
        ++ needs.${name} or [ ]
        ++ [ (switch name) ];
      };
    in
    pkgs.writeText "burrow-standalone-${name}"
      "${builtins.unsafeDiscardStringContext (runnable name machine).config.system.build.toplevel.drvPath}\n";
  unknown = builtins.filter (n: !(builtins.elem n names)) (builtins.attrNames needs);
in
assert lib.assertMsg (unknown == [ ])
  "tests/standalone-checks.nix gives settings to modules flake.nix doesn't have: ${toString unknown}";
{
  inherit runnable;
  checks = lib.listToAttrs (map (name: lib.nameValuePair "standalone-${name}" (standalone name)) names);
}
