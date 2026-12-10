# Each tool burrow builds from a crate with its config built in, as
# the example machine builds it (the crates' own tests are the
# rest): its config is one its binary takes, every setting in it one
# it knows, and a word it doesn't know exits 2 with its usage before
# it runs anything.
{ self, pkgs, ... }:
let
  inherit (self.nixosConfigurations.example.config) burrow systemd;
  # The tool `exe`, whose usage is `line`.
  usage = exe: line: ''
    rc=0
    ${exe} --help 2>err || rc=$?
    [ "$rc" = 2 ] || { echo "${exe}: a usage exited $rc: $(cat err)"; exit 1; }
    grep -qxF ${pkgs.lib.escapeShellArg "usage: ${line}"} err || { echo "${exe} said: $(cat err)"; exit 1; }
  '';
  tool = name: pkgs.lib.getExe burrow.tools.${name};
  p = burrow.prefix;
  # The config HOST-update's wrapper passes it.
  updateConfig = ''"$(grep -a -o -m1 '/nix/store/[a-z0-9]*-update\.json' ${tool "update"})"'';
in
assert burrow.events.handlers.renovate-sweep.wake == "${burrow.stateDir}/renovate-sweep/wake.json";
assert burrow.events.handlers.renovate-sweep.gap <= 20;
# HOST-update's verdict on a tree (burrow-update's VERDICT) is no failed unit.
assert systemd.services."${p}-update".serviceConfig.SuccessExitStatus or null == "3";
# oomd takes the update's hours of work last (#1681).
assert systemd.services."${p}-update".serviceConfig.ManagedOOMPreference or null == "avoid";
pkgs.runCommand "tool-configs-check" { nativeBuildInputs = [ pkgs.jq ]; } (
  # A run GitHub's rate limit held off books itself in the wake file its
  # burrow-events handler reads: the same file, or no run is started when
  # the limit lifts.
  ''
    jq -e --arg wake ${pkgs.lib.escapeShellArg burrow.events.handlers.update.wake} '.wake == $wake' ${updateConfig} >/dev/null \
      || { echo "${p}-update books in $(jq -c .wake ${updateConfig}), its handler reads ${burrow.events.handlers.update.wake}"; exit 1; }
  ''
  + usage (tool "update") "${p}-update [--force | status]"
  + usage (tool "switch") "${p}-switch [FLAKE_DIR | --toplevel PATH | --status | --abort [SYSTEM]] [--allow-downgrade] [--unless-pending]"
  + usage (tool "confirm") "${p}-confirm [SYSTEM]"
  + usage (tool "boot") "${p}-boot default SYSTEM | trial [--deadline | --force] | check | status"
  + usage systemd.services.firmware-check.serviceConfig.ExecStart "firmware-check [--review]"
  + usage systemd.services.renovate.serviceConfig.ExecStart "renovate-run [OWNER/REPO]"
  + usage systemd.services.renovate-sweep.serviceConfig.ExecStart "renovate-sweep [OWNER/REPO|--key]"
  + "touch $out\n")
