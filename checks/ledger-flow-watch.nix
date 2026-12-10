# conary-flow watchdog source, owner-notice projection, event-driven path unit,
# and per-repo kick wiring (modules/ledger.nix + modules/watchdog.nix, burrow#1306).
{
  self,
  pkgs,
  nixpkgs,
  system,
  ...
}:
let
  lib = nixpkgs.lib;
  machine = modules: (self.nixosConfigurations.example.extendModules { inherit modules; }).config;
  failing = c: map (a: a.message) (lib.filter (a: !a.assertion) c.assertions);
  plain = machine [ ];
  withFlow =
    controller:
    machine [
      {
        burrow.ledger.controllerUser = lib.mkIf controller "conary-flow";
        burrow.autoland.shadow = [ "Sam/HomeLab" ];
        burrow.autoland.repos."sam/homelab".trainNegative = "check / negative";
        burrow.landing.conaryd = [ "sam/homelab" ];
      }
    ];
  on = withFlow false;
  controlled = withFlow true;
  watchDir = "${on.burrow.stateDir}/ledger-flow-watch";
  watchFile = "${watchDir}/watch.json";
  noticesFile = "${watchDir}/owner-notices.json";
  flowData = on.burrow.ledger.flow.data;
  watchExec = on.systemd.services.conary-flow-watch.serviceConfig.ExecStart;
  kickAllExec = on.systemd.services.conary-flow-kick.serviceConfig.ExecStart;
  kickExec = on.systemd.services."conary-flow-kick@".serviceConfig.ExecStart;
  watchCfgPath = lib.last (lib.splitString " " watchExec);
  kickCfgPath = lib.elemAt (lib.splitString " " kickExec) 2;
  landingBin = "${self.packages.${system}.burrow-conary}/bin/burrow-landing";
  wrong = lib.filter (x: x != null) [
    (
      if plain.burrow.watchdog.sources ? conary-flow then
        "plain machine with no conaryd repos registers conary-flow watchdog source"
      else
        null
    )
    (
      if plain.burrow.watchdog.ownerNotices ? conary-flow then
        "plain machine registers conary-flow owner notices"
      else
        null
    )
    (
      if plain.systemd.services ? conary-flow-watch then
        "plain machine defines conary-flow-watch service"
      else
        null
    )
    (
      if failing on != [ ] then "conary-flow machine fails assertions: ${toString (failing on)}" else null
    )
    (
      if failing controlled != [ ] then
        "controlled conary-flow machine fails assertions: ${toString (failing controlled)}"
      else
        null
    )
    (
      if (on.burrow.watchdog.sources.conary-flow.file or null) != watchFile then
        "watchdog source file mismatch"
      else
        null
    )
    (
      if (on.burrow.watchdog.sources.conary-flow.kick or null) != "conary-flow" then
        "watchdog source kick mismatch"
      else
        null
    )
    (
      if (on.burrow.watchdog.ownerNotices.conary-flow or null) != noticesFile then
        "watchdog ownerNotices path mismatch"
      else
        null
    )
    (
      let
        h = on.burrow.events.handlers.conary-flow or null;
      in
      if
        h == null
        || !h.perRepo
        || h.events != [ ]
        || h.repos != [ "sam/homelab" ]
        || h.unit != "conary-flow-kick"
        || h.layer != "train"
        || h.landing
      then
        "burrow-events conary-flow handler must dispatch to conary-flow-kick"
      else
        null
    )
    (
      if
        !(lib.hasInfix "burrow-landing kick " kickAllExec)
        || lib.hasInfix "burrow-landing watch " kickAllExec
      then
        "conary-flow-kick.service must run burrow-landing kick (not watch) for stale-source recovery"
      else
        null
    )
    (
      if on.systemd."timers" ? conary-flow-watch || on.systemd."timers" ? conary-flow-kick then
        "conary-flow-watch and conary-flow-kick must be event-driven with no polling timer"
      else
        null
    )
    (
      let
        p = on.systemd.paths.conary-flow-watch.pathConfig.PathChanged or [ ];
      in
      if
        !(lib.elem "${flowData}/events.json" p)
        || !(lib.elem "${flowData}/flow/machine.pause" p)
        || !(lib.elem "${flowData}/flow/sam/homelab/open" p)
        || !(lib.elem "${flowData}/flow/sam/homelab/pause" p)
        || !(lib.elem "${on.burrow.autoland.flowConfigs}/sam/homelab.json" p)
        || !(lib.elem on.burrow.settings.effective.overlay p)
        || !(lib.elem on.burrow.landing.record p)
      then
        "conary-flow-watch.path misses required event-driven inputs"
      else
        null
    )
    (
      if
        controlled.systemd.services.conary-flow-watch.serviceConfig.User != "conary-flow"
        ||
          controlled.systemd.services.conary-flow-watch.environment.CONARY_DATA or null
          != "${controlled.burrow.stateDir}/flow"
      then
        "conary-flow-watch does not run as controller on flowData"
      else
        null
    )
    (
      if
        controlled.systemd.services.conary-flow-kick.serviceConfig.User != "conary-flow"
        ||
          controlled.systemd.services.conary-flow-kick.environment.CONARY_DATA or null
          != "${controlled.burrow.stateDir}/flow"
        || controlled.systemd.services."conary-flow-kick@".serviceConfig.User != "conary-flow"
        ||
          controlled.systemd.services."conary-flow-kick@".environment.CONARY_DATA or null
          != "${controlled.burrow.stateDir}/flow"
      then
        "conary-flow-kick units do not run as controller on flowData"
      else
        null
    )
    (
      if
        controlled.systemd.tmpfiles.settings.burrow."${controlled.burrow.stateDir}/ledger-flow-watch".d.mode
        != "0755"
        ||
          controlled.systemd.tmpfiles.settings.burrow."${controlled.burrow.stateDir}/ledger-flow-watch".d.user
          != "conary-flow"
      then
        "ledger-flow-watch tmpfiles dir does not expose 0755 owned by flow user"
      else
        null
    )
    (
      if
        on.systemd.services.conary-flow-watch.burrow.pipeline.layer != "train"
        || on.systemd.services.conary-flow-kick.burrow.pipeline.layer != "train"
        || on.systemd.services."conary-flow-kick@".burrow.pipeline.layer != "train"
        || on.systemd.paths.conary-flow-watch.burrow.pipeline.layer != "train"
      then
        "conary-flow-watch and conary-flow-kick units are not in train pipeline layer"
      else
        null
    )
    (
      let
        sc = on.systemd.services.conary-flow-watch.serviceConfig;
      in
      if
        (sc.Restart or null) != "no"
        || (sc.RestartForceExitStatus or null) != [ 75 ]
        || (sc.RestartSec or null) == null
        || (sc.RestartSteps or null) == null
        || (sc.RestartMaxDelaySec or null) == null
      then
        "conary-flow-watch must force-restart only on exit 75 with backoff"
      else
        null
    )
    (
      if
        on.systemd.services.conary-flow-kick.serviceConfig.TimeoutStartSec != "30min"
        || on.systemd.services."conary-flow-kick@".serviceConfig.TimeoutStartSec != "15min"
      then
        "conary-flow-kick must allow 30min for full-pass kicks across all held repos"
      else
        null
    )
  ];
in
pkgs.runCommand "ledger-flow-watch-check" { nativeBuildInputs = [ pkgs.jq ]; } ''
  fail() { echo "$*"; exit 1; }
  ${lib.concatMapStrings (w: "fail ${lib.escapeShellArg "ledger-flow-watch: ${w}"}\n") wrong}
  ${landingBin} watch --check ${watchCfgPath} || fail "burrow-landing watch refuses generated config"
  ${landingBin} kick --check ${kickCfgPath} || fail "burrow-landing kick refuses generated config"
  ${on.systemd.services.burrow-watchdog.serviceConfig.ExecStart} status | grep -q "conary-flow: no watch file yet" \
    || fail "burrow-watchdog status did not load conary-flow source from generated config"
  jq -e --arg watch "${watchFile}" --arg notices "${noticesFile}" \
    '.watch == $watch and .ownerNotices == $notices and .kickHandler == "conary-flow"' ${watchCfgPath} >/dev/null \
    || fail "generated watch config missing expected paths"
  printf '{malformed' > "$TMPDIR/bad-watch.json"
  rc=0
  ${landingBin} watch "$TMPDIR/bad-watch.json" >/dev/null 2>&1 || rc=$?
  [ "$rc" -eq 1 ] || fail "burrow-landing watch must exit 1 on malformed input (got $rc)"
  touch $out
''
