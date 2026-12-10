# house-sync keeps the pipeline's labels as burrow sets them
# (autoland/labels.nix, burrow.house.labels): the example's house-sync is
# handed every one of burrow.autoland.labels with its colour and
# description, each on one line within the 100 characters GitHub keeps and
# none naming the steward that's gone; house on its own, without autoland,
# is handed none. A description GitHub would cut short, or a label named
# twice or both kept and retired, fails the machine's evaluation.
{ self, pkgs, nixpkgs, ... }:
let
  inherit (pkgs) lib;
  example = self.nixosConfigurations.example;
  # house on its own, as standalone-house evaluates it.
  alone = nixpkgs.lib.nixosSystem {
    modules = [
      self.nixosModules.house
      ../examples/machine.nix
      { burrow.house = { enable = true; owners = [ "sam" ]; }; }
    ];
  };
  syncOf = machine: lib.getExe (builtins.head (builtins.filter (p: (p.name or "") == "house-sync")
    machine.config.environment.systemPackages));
  # The config file a wrapper passes its house-sync.
  written = machine: ''"$(grep -a -o -m1 '/nix/store/[a-z0-9]*-house-sync\.json' ${syncOf machine})"'';
  extend = modules: (example.extendModules { inherit modules; }).config;
  evaluates = modules: (builtins.tryEval (builtins.deepSeq (extend modules).burrow.house.labels true)).success;
  refused = modules: map (a: a.message) (lib.filter (a: !a.assertion) (extend modules).assertions);
  long = n: lib.concatStrings (lib.genList (_: "x") n);
  autoland = example.config.burrow.autoland.labels;
  labels = example.config.burrow.house.labels;
  held = {
    everyLabel = map (l: l.name) labels
      == [ autoland.hold autoland.owner autoland.first autoland.batch ] ++ map (w: w.name) (lib.attrValues autoland.waiting);
    described = lib.all (l: l.description != "" && lib.stringLength l.description <= 100 && !lib.hasInfix "\n" l.description) labels;
    noSteward = !lib.any (l: lib.hasInfix "steward" (lib.toLower l.description)) labels;
    noneAlone = alone.config.burrow.house.labels == [ ];
    hundredFits = evaluates [{ burrow.autoland.labels.about.hold.description = long 100; }];
    tooLong = !evaluates [{ burrow.autoland.labels.about.hold.description = long 101; }];
    twoLines = !evaluates [{ burrow.autoland.labels.waiting.ci.description = "one\ntwo"; }];
    ownTooLong = !evaluates [{ burrow.house.labels = [{ name = "x"; color = "ffffff"; description = long 101; }]; }];
    twice = lib.any (lib.hasInfix "names these more than once") (refused [({ config, ... }: {
      burrow.house.labels = config.burrow.autoland.labels.managed ++ [{ name = "HOLD"; color = "ffffff"; description = ""; }];
    })]);
    keptAndRetired = lib.any (lib.hasInfix "names labels burrow.house.labels keeps")
      (refused [{ burrow.house.retiredLabels = [ "Waiting: CI" ]; }]);
    exampleRefusesNothing = !lib.any (lib.hasPrefix "burrow.house.") (refused [ ]);
  };
  wrong = lib.attrNames (lib.filterAttrs (_: ok: !ok) held);
in pkgs.runCommand "house-labels-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  ${lib.optionalString (wrong != [ ]) ''echo "house labels: not held: ${toString wrong}"; exit 1''}
  # What each house-sync is handed is its module's own list.
  jq -e --argjson want ${lib.escapeShellArg (builtins.toJSON labels)} \
    '.labels == $want and .retiredLabels == []' ${written example} >/dev/null ||
    { echo "example's house-sync is handed: $(jq -c '{labels, retiredLabels}' ${written example})"; exit 1; }
  jq -e '.labels == [] and .retiredLabels == []' ${written alone} >/dev/null ||
    { echo "house alone's house-sync is handed: $(jq -c '{labels, retiredLabels}' ${written alone})"; exit 1; }
  touch $out
''
