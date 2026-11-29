# A switch that changes a handler's units kicks that handler's full
# pass, and only its: the switch restarts an active unit that changed,
# so the example's burrow-events-switched-house must change with
# house-sync's units (either of them) and stay active once started,
# renovate's must not change, and its start must kick house, but not
# at boot.
{ self, pkgs, ... }:
let
  base = self.nixosConfigurations.example;
  moved = svc: base.extendModules { modules = [{ systemd.services.${svc}.environment.MOVED = "1"; }]; };
  unit = c: h: let n = "burrow-events-switched-${h}.service"; in "${c.config.systemd.units.${n}.unit}/${n}";
  start = base.config.systemd.services.burrow-events-switched-house.serviceConfig.ExecStart;
in pkgs.runCommand "events-switch-check" { } ''
  differ() { ! cmp -s "$1" "$2" || { echo "$3"; exit 1; }; }
  differ ${unit base "house"} ${unit (moved "house-sync") "house"} "house-sync.service changed, house's didn't"
  differ ${unit base "house"} ${unit (moved "house-sync@") "house"} "house-sync@.service changed, house's didn't"
  cmp -s ${unit base "renovate"} ${unit (moved "house-sync") "renovate"} || { echo "house-sync changed renovate's"; exit 1; }
  grep -qx RemainAfterExit=true ${unit base "house"} || { echo "not active once started"; exit 1; }
  grep -qx WantedBy=multi-user.target ${unit base "house"} || { echo "not started"; exit 1; }

  # Its start, with stand-ins for systemctl and curl.
  mkdir bin
  printf '#!${pkgs.runtimeShell}\necho "$STATE"\n' >bin/systemctl
  printf '#!${pkgs.runtimeShell}\necho "$*" >>%s/kicks\n' "$PWD" >bin/curl
  chmod +x bin/*
  PATH=$PWD/bin:$PATH STATE=starting ${start}
  [ ! -e kicks ] || { echo "kicked at boot: $(cat kicks)"; exit 1; }
  PATH=$PWD/bin:$PATH STATE=running ${start}
  grep -q ' http://127.0.0.1:[0-9]*/kick/house$' kicks || { echo "kicked: $(cat kicks)"; exit 1; }
  touch $out
''
