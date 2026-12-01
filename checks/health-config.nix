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
  touch $out
''
