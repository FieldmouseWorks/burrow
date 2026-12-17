# HOST-health as the example machine builds it (crates/burrow-health,
# whose tests are the rest): it reads its config, and installs HOST-health on
# PATH and its checks in /etc/burrow/health.d.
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
  essential = [
    "nix-daemon"
    "user-manager"
    "dns"
    "github"
    "sshd"
    "zfs"
  ];
  installed = cfg: name: cfg.environment.etc ? "burrow/health.d/${name}";
  health = before.environment.etc."burrow/health".source;
  targetHealth = after.environment.etc."burrow/health".source;
in
assert health == lib.getExe before.burrow.tools.health;
assert targetHealth == lib.getExe after.burrow.tools.health;
assert builtins.elem before.burrow.tools.health before.environment.systemPackages;
assert builtins.elem host.burrow.tools.health host.environment.systemPackages;
assert host.environment.etc."burrow/health".source == lib.getExe host.burrow.tools.health;
assert lib.assertMsg (lib.all (installed host) essential)
  "missing host checks: ${toString (lib.filter (n: !(installed host n)) essential)}";
pkgs.runCommand "health-config-check" { } ''
  got=$(${health} 2>err) || { echo "HOST-health failed (exit $?): $(cat err)"; exit 1; }
  [ -z "$got" ] || { echo "HOST-health unexpectedly reported: $got"; exit 1; }
  [ -x ${targetHealth} ]
  ${targetHealth} > target 2>err
  grep -qx 'check:target-required fail' target

  touch $out
''
