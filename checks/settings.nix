# Admission settings and the independent settings door: on a machine with
# burrow.events.host set, the door gets both its essential 30s polling timer and
# the events fast path; without events.host, it keeps only the timer.
# extraRoles merges cleanly with hostRoles, and burrow-settings mutates
# allow/pause state atomically against the live overlay.
{
  self,
  pkgs,
  nixpkgs,
  ...
}:
let
  doorOn = {
    burrow.authors = [
      {
        login = "sam";
        id = 1;
      }
    ];
    burrow.settings = {
      allowed = [ "sam/kept" ];
      extraRoles = [
        "front-doors"
        "career-drift"
      ];
      door = {
        enable = true;
        repo = "sam/kept";
      };
    };
  };
  hooked = (self.nixosConfigurations.example.extendModules { modules = [ doorOn ]; }).config;
  unhooked =
    (nixpkgs.lib.nixosSystem {
      modules = [
        self.nixosModules.settings
        ../examples/machine.nix
        doorOn
      ];
    }).config;
  bin = "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-settings}/bin/burrow-settings";
  tracked = hooked.environment.etc."burrow/settings.json" or null;
  cfgFile = hooked.burrow.settings.file;
in
assert tracked == null;
assert
  hooked.burrow.settings.effective.hostRoles == [
    "front-doors"
    "career-drift"
  ];
assert hooked.burrow.settings.effective.allowed == [ "sam/kept" ];
assert hooked.systemd.timers.burrow-settings-door.timerConfig.OnUnitInactiveSec == "30s";
assert hooked.burrow.timerReason.burrow-settings-door != "";
assert hooked.burrow.events.handlers.settings-door.events == [ "issues" ];
assert hooked.burrow.events.handlers.settings-door.repos == [ "sam/kept" ];
assert hooked.burrow.events.handlers.settings-door.layer == "essential";
assert
  hooked.burrow.events.handlers.settings-door.wake
  == hooked.systemd.services.burrow-settings-door.environment.BURROW_DOOR_WAKE;
assert !(unhooked.burrow.events.handlers ? settings-door);
assert unhooked.systemd.timers.burrow-settings-door.timerConfig.OnUnitInactiveSec == "30s";
assert builtins.all (a: a.assertion) (hooked.assertions ++ unhooked.assertions);
assert builtins.elem
  "d ${dirOf hooked.systemd.services.burrow-settings-door.environment.BURROW_DOOR_WAKE} 0755 ${hooked.burrow.user} - -"
  hooked.systemd.tmpfiles.rules;
pkgs.runCommand "settings-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  live=$TMPDIR/live
  mkdir -p "$live"
  printf '{"layer":"jobs","updatedAt":1,"actor":"host","reason":"test","drain":true}\n' >"$live/pipeline.json"
  jq --arg ov "$live/overlay.json" --arg pl "$live/pipeline.json" \
    '.overlay = $ov | .pipeline = $pl' ${cfgFile} >"$live/settings.json"

  ${bin} "$live/settings.json" allows sam/kept
  ! ${bin} "$live/settings.json" allows sam/unlisted

  ${bin} "$live/settings.json" pause sam/kept
  ! ${bin} "$live/settings.json" allows sam/kept
  ${bin} "$live/settings.json" show | grep -q 'paused: sam/kept;'

  ${bin} "$live/settings.json" allow sam/kept
  ${bin} "$live/settings.json" allows sam/kept
  ${bin} "$live/settings.json" show | grep -q 'allowed: sam/kept;'

  touch $out
''
