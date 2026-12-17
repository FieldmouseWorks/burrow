# HOST-health as the example machine builds it (crates/burrow-health,
# whose tests are the rest): it reads its config, and installs HOST-health on
# PATH and its checks in /etc/burrow/health.d. With events off, the events
# check is omitted; with events on, its check verifies burrow-pipeline and
# (at train or above) burrow-events.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  before = self.nixosConfigurations.example.config;
  after =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          networking.hostName = lib.mkForce "after";
          burrow.prefix = "changed";
          burrow.health.required = [ "target-required" ];
        }
      ];
    }).config;
  host =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        ({ config, ... }: {
          services.openssh.enable = true;
          users.users.${config.burrow.user}.linger = true;
        })
      ];
    }).config;
  noEvents =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        ({ config, ... }: {
          services.openssh.enable = true;
          users.users.${config.burrow.user}.linger = true;
          burrow.events.enable = lib.mkForce false;
        })
      ];
    }).config;
  eventsCheck =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.stateDir = lib.mkForce "/build/events-state";
        }
      ];
    }).config;
  essential = [
    "nix-daemon"
    "user-manager"
    "dns"
    "github"
    "sshd"
    "zfs"
  ];
  withEvents = essential ++ [ "events" ];
  installed = cfg: name: cfg.environment.etc ? "burrow/health.d/${name}";
  health = before.environment.etc."burrow/health".source;
  targetHealth = after.environment.etc."burrow/health".source;
in
assert health == lib.getExe before.burrow.tools.health;
assert targetHealth == lib.getExe after.burrow.tools.health;
assert builtins.elem before.burrow.tools.health before.environment.systemPackages;
assert builtins.elem host.burrow.tools.health host.environment.systemPackages;
assert host.burrow.events.enable;
assert !noEvents.burrow.events.enable;
assert host.environment.etc."burrow/health".source == lib.getExe host.burrow.tools.health;
assert lib.assertMsg (lib.all (installed host) withEvents)
  "missing host/events checks: ${toString (lib.filter (n: !(installed host n)) withEvents)}";
assert lib.assertMsg (lib.all (installed noEvents) essential)
  "with events off, missing host checks: ${
    toString (lib.filter (n: !(installed noEvents n)) essential)
  }";
assert lib.assertMsg (
  !(installed noEvents "events")
) "with events off, events health check still installed";
pkgs.runCommand "health-config-check" { } ''
  got=$(${health} 2>err) || { echo "HOST-health failed (exit $?): $(cat err)"; exit 1; }
  [ -z "$got" ] || { echo "HOST-health unexpectedly reported: $got"; exit 1; }
  [ -x ${targetHealth} ]
  ${targetHealth} > target 2>err
  grep -qx 'check:target-required fail' target

  mkdir -p "$TMPDIR/bin" /build/events-state/settings
  cat > "$TMPDIR/bin/systemctl" <<'EOF'
  #!/bin/sh
  if [ "$1" = "-q" ] && [ "$2" = "is-active" ]; then
    case " $FAKE_ACTIVE " in
      *" $3 "*) exit 0 ;;
      *) exit 3 ;;
    esac
  fi
  exit 1
  EOF
  chmod +x "$TMPDIR/bin/systemctl"

  run_events() {
    FAKE_ACTIVE="$1" PATH="$TMPDIR/bin:$PATH" bash -c ${lib.escapeShellArg eventsCheck.burrow.health.checks.events}
  }

  # 1. Missing pipeline.json (off): burrow-events off is ok while burrow-pipeline is active.
  rm -f /build/events-state/settings/pipeline.json
  run_events "burrow-pipeline.service" || { echo "events check failed at missing/off with pipeline daemon active"; exit 1; }

  # 2. Missing pipeline.json (off) with burrow-pipeline inactive: must fail.
  ! run_events "" || { echo "events check passed while burrow-pipeline.service was inactive"; exit 1; }

  # 3. pipeline.json set to off with spoofed reason: must not require burrow-events.
  printf '{"layer":"off","updatedAt":1,"actor":"host","reason":"turn train on","drain":true}\n' > /build/events-state/settings/pipeline.json
  run_events "burrow-pipeline.service" || { echo "events check fell for reason text when layer was off"; exit 1; }

  # 4. pipeline.json set to train with burrow-events inactive: must fail.
  printf '{"layer":"train","updatedAt":1,"actor":"host","reason":"","drain":true}\n' > /build/events-state/settings/pipeline.json
  ! run_events "burrow-pipeline.service" || { echo "events check passed at train with burrow-events inactive"; exit 1; }

  # 5. pipeline.json set to train with both daemons active: must pass.
  run_events "burrow-pipeline.service burrow-events.service" || { echo "events check failed at train with both daemons active"; exit 1; }

  touch $out
''
