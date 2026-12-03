# HOST-health as the example machine builds it (crates/burrow-health,
# whose tests are the rest): it reads its config, and with no checks
# and no systemd in the sandbox, reports every required proj check missing.
# With updates and proj off, the host's own checks (modules/health.nix)
# stay installed and the update pipeline's don't.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  before = self.nixosConfigurations.example.config;
  after = (self.nixosConfigurations.example.extendModules {
    modules = [{
      networking.hostName = lib.mkForce "after";
      burrow.prefix = "changed";
      burrow.updates.enable = lib.mkForce false;
      burrow.updates.requiredHealth = [ "target-required" ];
    }];
  }).config;
  # No update pipeline and no proj, with what its checks would watch still
  # on: only the host's checks are left. The user lingers of its own accord
  # (proj, off here, would have it), so its manager is checked.
  host = (self.nixosConfigurations.example.extendModules {
    modules = [({ config, ... }: {
      burrow.updates.enable = lib.mkForce false;
      burrow.proj.enable = lib.mkForce false;
      services.openssh.enable = true;
      users.users.${config.burrow.user}.linger = true;
    })];
  }).config;
  eventsCheck = (self.nixosConfigurations.example.extendModules {
    modules = [{
      burrow.stateDir = lib.mkForce "/build/events-state";
    }];
  }).config;
  essential = [ "nix-daemon" "user-manager" "dns" "github" "sshd" "zfs" ];
  updateOnly = [ "proj-config" "events" "claude" "claude-login" ];
  installed = name: host.environment.etc ? "burrow/health.d/${name}";
  health = before.environment.etc."burrow/health".source;
  targetHealth = after.environment.etc."burrow/health".source;
in
assert health == lib.getExe before.burrow.tools.health;
assert targetHealth == lib.getExe after.burrow.tools.health;
assert !(after.burrow.updates.enable);
assert lib.all (name: before.burrow.updates.health ? ${name}) updateOnly;
assert !host.burrow.updates.enable && !host.burrow.proj.enable;
assert host.burrow.events.enable && host.burrow.claude.enable;
assert host.environment.etc."burrow/health".source == lib.getExe host.burrow.tools.health;
assert lib.assertMsg (lib.all installed essential)
  "with updates off, missing host checks: ${toString (lib.filter (n: !installed n) essential)}";
assert lib.assertMsg (!lib.any installed updateOnly)
  "with updates off, update checks still installed: ${toString (lib.filter installed updateOnly)}";
pkgs.runCommand "health-config-check" { } ''
  got=$(${health} 2>err) || { echo "HOST-health failed (exit $?): $(cat err)"; exit 1; }
  [ "$got" = "$(printf 'check:proj-config fail\ncheck:proj-retry-transfer fail\ncheck:proj-role-migration fail')" ] || { echo "HOST-health reported: $got"; exit 1; }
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
    FAKE_ACTIVE="$1" PATH="$TMPDIR/bin:$PATH" bash -c ${lib.escapeShellArg eventsCheck.burrow.updates.health.events}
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
