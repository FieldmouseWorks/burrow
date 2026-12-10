# A fixture machine's `proj settings show --json`, with values from its
# flake and from the live overlay (proj's old files moved into it once),
# validates against the JSON Schema burrow-settings generates (`proj
# settings schema`), checked by a validator of its own; and a document with an option the schema doesn't declare, or
# a value from where its option can't come, doesn't. A module default that
# isn't the schema's, hidden by the flake's own value, fails the show. A
# machine with proj alone shows its settings too, a derived one's included.
{ self, pkgs, nixpkgs, ... }:
let
  # proj alone, without the modules besides it that declare its derived
  # settings' fellows (updates, autoland): with no machinery, and with one.
  projAlone = extra: (nixpkgs.lib.nixosSystem {
    modules = [ self.nixosModules.proj ../examples/machine.nix { burrow.proj.enable = true; } extra ];
  }).config.environment.etc."burrow/settings.json".text;
  alone = pkgs.writeText "proj-alone-settings.json" (projAlone { });
  aloneApp = pkgs.writeText "proj-alone-app-settings.json" (projAlone {
    burrow.github.apps.workers = { id = 2; accountId = 3; slug = "sam-workers"; keyFile = "/run/secrets/workers-key"; };
    burrow.github.machinery = "workers";
  });
  fixture = self.nixosConfigurations.example.extendModules {
    modules = [ ({ config, ... }: {
      burrow.autoland.rounds = 3;
      # An override that runs proj itself: proj's own config can't carry the
      # flake's values, or this is a cycle.
      burrow.autoland.repos."sam/kept".proofRuns.check = "${config.burrow.tools.proj}/bin/proj check-config";
      burrow.proj.maxJobs = 6;
      burrow.settings.allowed = [ "sam/kept" ];
    }) ];
  };
  proj = fixture.config.burrow.tools.proj;
  tracked = fixture.config.environment.etc."burrow/settings.json".source;
  # The settings door, on a machine GitHub sends its events to (the
  # example) and on one it doesn't (proj alone).
  doorOn = { burrow.authors = [ { login = "sam"; id = 1; } ]; burrow.settings.door = { enable = true; repo = "sam/kept"; }; };
  hooked = (fixture.extendModules { modules = [ doorOn ]; }).config;
  unhooked = (nixpkgs.lib.nixosSystem {
    modules = [ self.nixosModules.proj ../examples/machine.nix { burrow.proj.enable = true; } doorOn ];
  }).config;
  sys = fixture.config.systemd;
  overlayDir = dirOf fixture.config.burrow.settings.effective.overlay;
  # The roles a machine's flake declares (settings.nix's hostRoles): its
  # inbox labels' and ownerRole while the inbox runs, and extraRoles.
  roled = mods: fixture.extendModules { modules = mods; };
  declaring = (roled [ {
    burrow.proj.inbox = { enable = true; roles = { drift = "career-drift"; stuck-ish = "stuck"; }; ownerRole = "inbox"; };
    burrow.settings.extraRoles = [ "front-doors" "career-drift" ];
  } ]).config;
  inboxOff = (roled [ { burrow.proj.inbox = { enable = false; roles.drift = "career-drift"; ownerRole = "inbox"; }; } ]).config;
  # A module's role option naming no known role fails its assertion, which
  # says what is known; one the flake declares, or a plugin that's off,
  # doesn't.
  refused = mods: map (a: a.message) (builtins.filter (a: !a.assertion) (roled mods).config.assertions);
  roleRefusal = refused [ { burrow.autoland.plugins.fix = { enable = true; role = "fxi"; }; } ];
  manualRefusal = refused [ { burrow.autoland.plugins.fix = { enable = true; role = "manual"; }; } ];
  hostFix = refused [ { burrow.autoland.plugins.fix = { enable = true; role = "front-fix"; }; burrow.settings.extraRoles = [ "front-fix" ]; } ];
  mixedFixMod = { burrow.autoland.plugins.fix = { enable = true; role = "Fix-Custom"; }; burrow.settings.extraRoles = [ "Fix-Custom" ]; };
  mixedHostFix = refused [ mixedFixMod ];
  mixedDeclaring = (roled [ mixedFixMod ]).config;
  offFix = refused [ { burrow.autoland.plugins.fix = { enable = false; role = "fxi"; }; } ];
  mentionsRole = builtins.any (m: nixpkgs.lib.hasInfix "isn't a role a unit can start" m);
in
# No clock runs the policy (burrow#1693): a settings change's own wake, the
# overlay's and the level's paths, a job's wake, boot and each switch.
assert !(sys.timers ? burrow-settings-reconcile);
assert !(fixture.config.burrow.timerReason ? burrow-settings-reconcile);
assert sys.paths.burrow-settings-reconcile.pathConfig.PathExists == "${overlayDir}/reconcile.wake";
assert builtins.elem fixture.config.burrow.pipeline.file sys.paths.burrow-settings-reconcile.pathConfig.PathChanged;
assert builtins.elem "multi-user.target" sys.services.burrow-settings-reconcile.wantedBy;
assert sys.user.paths.proj-policy.pathConfig.PathExists == "${fixture.config.burrow.proj.jobsDir}/.policy-wake";
# A failed pass is tried again, backing off, never given up on.
assert sys.services.burrow-settings-reconcile.serviceConfig.Restart == "on-failure";
assert sys.services.burrow-settings-reconcile.serviceConfig.RestartMaxDelaySec == "5min";
assert sys.services.burrow-settings-reconcile.startLimitIntervalSec == 0;
assert sys.user.services.proj-policy.startLimitIntervalSec == 0;
# The door keeps its own clock, apart from the pipeline, and takes the
# events' fast path only where GitHub sends them.
assert hooked.systemd.timers.burrow-settings-door.timerConfig.OnUnitInactiveSec == "30s";
assert hooked.burrow.timerReason.burrow-settings-door != "";
assert hooked.burrow.events.handlers.settings-door.events == [ "issues" ];
assert hooked.burrow.events.handlers.settings-door.repos == [ "sam/kept" ];
assert hooked.burrow.events.handlers.settings-door.layer == "essential";
assert hooked.burrow.events.handlers.settings-door.wake == hooked.systemd.services.burrow-settings-door.environment.BURROW_DOOR_WAKE;
assert !(unhooked.burrow.events.handlers ? settings-door);
# Both door machines evaluate whole: their own assertions hold too.
assert builtins.all (a: a.assertion) (hooked.assertions ++ unhooked.assertions);
assert builtins.elem "d ${dirOf hooked.systemd.services.burrow-settings-door.environment.BURROW_DOOR_WAKE} 0755 ${hooked.burrow.user} - -" hooked.systemd.tmpfiles.rules;
assert unhooked.systemd.timers.burrow-settings-door.timerConfig.OnUnitInactiveSec == "30s";
assert declaring.burrow.settings.effective.hostRoles == [ "career-drift" "inbox" "front-doors" ];
assert inboxOff.burrow.settings.effective.hostRoles == [ ];
assert fixture.config.burrow.settings.effective.hostRoles == [ ];
assert builtins.any (m: nixpkgs.lib.hasPrefix ''burrow.autoland.plugins.fix.role = "fxi" isn't a role a unit can start: burrow registers advisory, '' m && nixpkgs.lib.hasInfix "machine-inbox, planner" m) roleRefusal;
assert builtins.any (m: nixpkgs.lib.hasPrefix ''burrow.autoland.plugins.fix.role = "manual" isn't a role a unit can start'' m) manualRefusal;
assert !(mentionsRole hostFix);
assert !(mentionsRole mixedHostFix);
assert builtins.elem "Fix-Custom" mixedDeclaring.burrow.settings.effective.hostRoles;
assert !(mentionsRole offFix);
assert fixture.config.systemd.services.proj-settings-migrate.serviceConfig.Type == "notify";
assert !fixture.config.systemd.services.proj-settings-migrate.restartIfChanged;
assert builtins.elem "proj-role-migration" fixture.config.burrow.updates.requiredHealth;
assert fixture.config.systemd.services.proj-settings-migrate.serviceConfig.ExecStart == "${proj}/bin/proj settings migrate --fence";
assert fixture.config.burrow.settings.effective.legacyRoles == "${fixture.config.users.users.${fixture.config.burrow.user}.home}/.config/proj";
pkgs.runCommand "settings-check" { nativeBuildInputs = [ pkgs.jq pkgs.check-jsonschema ]; } ''
  # The fixture's own config, its live files moved where the build can write.
  config=$(grep -o '/nix/store/[^ ]*-proj\.json' ${proj}/bin/proj | head -n1)
  live=$TMPDIR/live
  mkdir -p $live/jobs $live/config
  [ "$(jq -r .trackedSettings "$config")" = /etc/burrow/settings.json ]
  jq --arg live "$live" --arg pwd "$PWD" \
    '.jobs = "\($live)/jobs" | .oldConfig = "\($live)/config" | .settings.overlay = "\($live)/settings/overlay.json" | .trackedSettings = "\($pwd)/settings.json"' \
    "$config" >proj.json
  jq . ${tracked} >settings.json
  now=$(date +%s)
  printf '{"until": %d, "said": "out of usage", "job": "j1", "at": %d, "told": %d}' \
    $((now + 3600)) $now $now >$live/jobs/.usage.json
  run() { PROJ_CONFIG=$PWD/proj.json PROJ_SELF=${proj}/bin/proj ${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proj}/bin/burrow-proj "$@"; }
  # The old files, moved into the settings once; then each live value
  # through the door.
  printf 'triage claude\n' >$live/config/roles
  printf 'triage claude - low\n' >$live/config/models
  # Unmoved, proj refuses role settings rather than run the defaults.
  if run check-config 2>err; then echo "check-config took unmoved files"; exit 1; fi
  grep -F "aren't moved into the settings yet" err
  run settings migrate
  run check-config
  # The old files stay, for a generation from before the settings.
  [ -e $live/config/roles ]
  run settings role fix@sam/homelab claude
  run engines save usual
  run settings credit 214.37 "$(date -u -d '+10 days' +%F)" 200 5

  run settings schema >schema.json
  run settings show --json >show.json
  run settings show >show.txt
  cat show.txt
  check-jsonschema --schemafile schema.json show.json

  want() { got=$(jq -cS "$1" show.json); [ "$got" = "$(echo "$2" | jq -cS .)" ] || { echo "$1: $got, not $2"; exit 1; }; }
  want '.options["authors"] | .value |= sort_by(.id)' '{"value":[{"id":1,"login":"sam"},{"id":123457,"login":"sams-steward[bot]"}],"origin":"flake"}'
  want '.options["autoland.rounds"]' '{"value":3,"origin":"flake"}'
  want '.options["proj.maxJobs"]' '{"value":6,"origin":"flake"}'
  want '.options["autoland.jobIdleMinutes"]' '{"value":20,"origin":"default"}'
  want '.options["settings.allowed"].value' '["sam/kept"]'
  want '.options["settings.plugins.fallback"]' '{"value":"claude","origin":"flake"}'
  want '.options["proj.enginePlugins"].value' '{}'
  want '.options["proj.enginePlugins"].origin' '"default"'
  want '.options["proj.roles"].value' '{"*":{"engine":"claude"},"triage":{"engine":"claude"},"fix@sam/homelab":{"engine":"claude"}}'
  want '.options["proj.models"].value' '{"* claude":{"model":null,"effort":null},"* claude-api":{"model":null,"effort":null},"triage claude":{"model":null,"effort":"low"}}'
  want '.options["proj.roles"].file' "\"$live/settings/overlay.roles.json\""
  want '.options["proj.engineSetups"].value.active' '"usual"'
  want '.options["proj.engineOffers"].origin' '"default"'
  want '.options["proj.usageHolds"].origin' '"live"'
  want '.options["proj.apiCredit"].value.budgetUsd' '214.37'
  want '.options["proj.apiCredit"].file' "\"$live/settings/overlay.credit.json\""
  want '.options | length' "$(jq '.properties.options.required | length' schema.json)"

  # What the schema is for: it refuses an option it doesn't declare, a value
  # of the wrong kind, and a flake option said to come from a live file.
  refuses() {
    jq "$1" show.json >bad.json
    if check-jsonschema --schemafile schema.json bad.json; then echo "the schema took: $1"; exit 1; fi
  }
  refuses '.options["proj.undeclared"] = {"value": 1, "origin": "flake"}'
  refuses '.options["autoland.rounds"].value = "3"'
  refuses '.options["autoland.rounds"].origin = "live"'
  refuses 'del(.options["proj.roles"])'

  # The flake overrides rounds, but its module's own default still has to be
  # the schema's.
  jq '.["autoland.rounds"].default = 4' ${tracked} >settings.json
  if run settings show 2>err; then echo "show took a module default of 4"; exit 1; fi
  grep -F "autoland.rounds: its module's default is 4, the settings schema's is 5" err

  # proj alone shows its settings, a derived one's from its fellows.
  cp ${alone} settings.json
  run settings show --json >alone.json
  want() { got=$(jq -cS "$1" alone.json); [ "$got" = "$(echo "$2" | jq -cS .)" ] || { echo "proj alone: $1: $got, not $2"; exit 1; }; }
  want '.options["authors"]' '{"value":[],"origin":"default"}'
  want '.options["updates.renovate.app"]' '{"value":null,"origin":"default"}'
  want '.options["autoland.rounds"]' '{"value":5,"origin":"default"}'
  cp ${aloneApp} settings.json
  run settings show --json >alone.json
  want '.options["github.machinery"]' '{"value":"workers","origin":"flake"}'
  want '.options["updates.renovate.app"]' '{"value":"workers","origin":"default"}'
  touch $out
''
