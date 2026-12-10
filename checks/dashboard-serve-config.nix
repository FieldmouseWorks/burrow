# burrow-dashboard-serve must wait for tailscale under Type=exec without
# blocking multi-user.target or exhausting start limits, trap TERM/INT while
# waiting, bound `tailscale serve` with timeout 60, and tolerate stop while
# logged out (ExecStop = "-...").
{ self, pkgs, nixpkgs, ... }:
let
  inherit (nixpkgs) lib;
  machine = (lib.nixosSystem {
    modules = [
      self.nixosModules.dashboard
      ../examples/machine.nix
      {
        services.tailscale.enable = true;
        burrow.dashboard = {
          enable = true;
          host = "burrow.tail1234.ts.net";
          port = 8473;
          owner = { id = 583231; login = "sam"; };
          serve = {
            enable = true;
            httpsPort = 8443;
          };
        };
      }
    ];
  }).config;
  serve = machine.systemd.services.burrow-dashboard-serve;
  sc = serve.serviceConfig;
  unitText = machine.systemd.units."burrow-dashboard-serve.service".text;
  # Same module with a stand-in tailscale package so we can exercise the
  # generated ExecStart script's wait/trap/serve behavior directly.
  fakeTailscale = pkgs.writeShellScriptBin "tailscale" ''
    echo "$*" >>"$LOG"
    case "$1" in
      wait)
        if [ -n "''${BLOCK_WAIT:-}" ]; then
          touch "$READY"
          sleep 60
        fi
        ;;
      serve)
        ;;
    esac
  '';
  fakeMachine = (lib.nixosSystem {
    modules = [
      self.nixosModules.dashboard
      ../examples/machine.nix
      {
        services.tailscale = {
          enable = true;
          package = fakeTailscale;
        };
        burrow.dashboard = {
          enable = true;
          host = "burrow.tail1234.ts.net";
          port = 8473;
          owner = { id = 583231; login = "sam"; };
          serve = {
            enable = true;
            httpsPort = 8443;
          };
        };
      }
    ];
  }).config;
  execStart = fakeMachine.systemd.services.burrow-dashboard-serve.serviceConfig.ExecStart;
in
assert lib.assertMsg (serve.burrow.pipeline.layer == "essential")
  "dashboard-serve-config: burrow-dashboard-serve must be essential";
assert lib.assertMsg (serve.startLimitIntervalSec == 0)
  "dashboard-serve-config: startLimitIntervalSec must be 0";
assert lib.assertMsg ((sc.Type or null) == "exec")
  "dashboard-serve-config: Type must be exec";
assert lib.assertMsg ((sc.RemainAfterExit or false) == true)
  "dashboard-serve-config: RemainAfterExit must be true";
assert lib.assertMsg ((sc.Restart or null) == "on-failure" && (sc.RestartSec or null) == 15)
  "dashboard-serve-config: Restart must be on-failure with RestartSec = 15";
assert lib.assertMsg (!(sc ? TimeoutStartSec))
  "dashboard-serve-config: TimeoutStartSec must not cap waiting for login";
assert lib.assertMsg (lib.hasPrefix "-" (sc.ExecStop or "")
  && lib.hasInfix "serve" sc.ExecStop
  && lib.hasInfix "--https=8443" sc.ExecStop
  && lib.hasInfix "off" sc.ExecStop)
  "dashboard-serve-config: ExecStop must ignore failure while logged out: ${toString (sc.ExecStop or "")}";
assert lib.assertMsg (lib.elem "tailscaled.service" serve.after && lib.elem "burrow-dashboard.service" serve.after)
  "dashboard-serve-config: must order after tailscaled and burrow-dashboard";
assert lib.assertMsg (lib.elem "tailscaled.service" serve.wants && lib.elem "burrow-dashboard.service" serve.wants)
  "dashboard-serve-config: must want tailscaled and burrow-dashboard";
assert lib.assertMsg (lib.hasInfix "wait" serve.script && lib.hasInfix "trap" serve.script && lib.hasInfix "timeout" serve.script && lib.hasInfix "--bg" serve.script && lib.hasInfix "--yes" serve.script)
  "dashboard-serve-config: script must wait, trap TERM/INT, and run timeout 60 tailscale serve --bg --yes";
assert lib.assertMsg (lib.hasInfix "Type=exec" unitText && lib.hasInfix "StartLimitIntervalSec=0" unitText)
  "dashboard-serve-config: rendered unit missing Type=exec or StartLimitIntervalSec=0";
pkgs.runCommand "dashboard-serve-config" { } ''
  # 1. Normal path: wait completes, then serve --bg --yes runs with configured ports.
  export LOG="$PWD/normal.log"
  ${execStart}
  grep -qx 'wait' "$LOG" || { echo "missing wait call: $(cat "$LOG")"; exit 1; }
  grep -qx 'serve --bg --yes --https=8443 http://127.0.0.1:8473' "$LOG" || { echo "unexpected serve call: $(cat "$LOG")"; exit 1; }

  # 2. SIGTERM while waiting for login: trap kills wait child and exits 0 cleanly.
  export LOG="$PWD/term.log"
  export READY="$PWD/ready"
  BLOCK_WAIT=1 ${execStart} &
  pid=$!
  for _ in $(seq 1 50); do
    [ -e "$READY" ] && break
    sleep 0.1
  done
  [ -e "$READY" ] || { echo "tailscale wait never started"; exit 1; }
  kill -TERM "$pid"
  wait "$pid"
  ! grep -q '^serve ' "$LOG" || { echo "serve ran after SIGTERM during wait: $(cat "$LOG")"; exit 1; }
  touch $out
''
