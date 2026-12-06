# HOST-health: the machine's health checks and the runner that reads them
# (crates/burrow-health). Essential, not part of the update pipeline: built
# and installed wherever a module that runs or adds checks imports it
# (updates, heartbeat, ops), whether or not updates is on, so heartbeat
# watches the host the same way either way and a switch's target always has
# the runner and checks the updater compares with.
#
# Its own checks are the host's: the nix daemon, DNS, GitHub, and the
# user's manager, sshd, tailscale and ZFS where the machine has them. Modules
# add theirs to burrow.updates.health (updates/health-options.nix holds the
# contract); HOST-update adds the update pipeline's.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.updates;
  inherit (config.burrow) prefix user;
  account = config.users.users.${user} or null;
  system = pkgs.stdenv.hostPlatform.system;
  health = "${prefix}-health";

  # HOST-health, with its config built in. Its checks are in /etc/HEALTHD,
  # one for each of burrow.updates.health.
  healthD = "burrow/health.d";
  healthRunner = "burrow/health";
  healthConfig = pkgs.writeText "health.json" (builtins.toJSON {
    name = health;
    dir = "/etc/${healthD}";
    required = cfg.requiredHealth;
    explains = cfg.healthExplains;
    inherit user;
    systemctl = lib.getExe' config.systemd.package "systemctl";
    checkTimeout = 90;
    # claude-login may wait out two copies of the meter before it asks
    # (crates/burrow-engine-anthropic's usage_reset::claude::LOGIN_BUDGET, 140s).
    checkTimeouts = lib.optionalAttrs (config.burrow.claude.enable or false) {
      claude-login = 150;
    };
    checkSettleLocks = lib.optionalAttrs ((config.burrow.claude.enable or false) && account != null) {
      claude-login = "${account.home}/.claude/.oauth_refresh.lock";
    };
    settle = 20;
  });
  healthTool = pkgs.runCommand health {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = health;
  } ''
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-health}/bin/burrow-health $out/bin/${health} \
      --add-flags ${healthConfig}
  '';

  # The ZFS pools the machine needs imported, as NixOS's zfs module decides
  # it: the ones its file systems mount from (a pool only noauto mounts use
  # can be away), and the ones it imports besides, by name or GUID. ZFS support
  # alone, with none, has none to check.
  zfsPools = lib.unique (map (fs: lib.head (lib.splitString "/" fs.device))
    (lib.filter (fs: fs.fsType == "zfs" && !lib.elem "noauto" fs.options) config.system.build.fileSystems)
    ++ config.boot.zfs.extraPools);

  # What the health checks may call, beyond the system's own PATH.
  checkPath = lib.makeBinPath ((with pkgs; [ coreutils systemd curl jq getent util-linux gnugrep ])
    ++ lib.optional config.services.tailscale.enable config.services.tailscale.package
    ++ lib.optional (zfsPools != [ ]) config.boot.zfs.package);
in
{
  imports = [
    ./updates/health-options.nix
    (import ./common.nix inputs)
  ];

  options.burrow.updates.healthRunner = lib.mkOption {
    type = lib.types.str;
    internal = true;
    readOnly = true;
    default = "/etc/${healthRunner}";
    description = ''
      HOST-health as the live system has it: stable across a prefix or
      hostname change, so the updater's old process runs the target's
      runner and required checks after activation, not its own.
    '';
  };

  config = {
    burrow.tools.health = healthTool;
    environment.etc = { "${healthRunner}".source = lib.getExe healthTool; } // lib.mapAttrs'
      (name: cmd: lib.nameValuePair "${healthD}/${name}" {
        source = pkgs.writeShellScript "health-${name}" ''
          export PATH=${checkPath}:/run/wrappers/bin:/run/current-system/sw/bin
          ${cmd}
        '';
      })
      cfg.health;

    burrow.updates.health = lib.mapAttrs (_: lib.mkDefault) ({
      nix-daemon = "systemctl -q is-active nix-daemon.socket";
      dns = "getent hosts github.com";
      github = "curl -fsS -o /dev/null --max-time 15 https://github.com";
    } // lib.optionalAttrs (account != null && (account.linger or null) == true) {
      # Up with no one logged in only while the user lingers (proj has it).
      # By the uid the user has when it runs: NixOS needn't be told one.
      user-manager = "systemctl -q is-active \"user@$(id -u ${lib.escapeShellArg user}).service\"";
    } // lib.optionalAttrs config.services.openssh.enable {
      sshd = "systemctl -q is-active sshd.service";
    } // lib.optionalAttrs config.services.tailscale.enable {
      tailscale = "tailscale status --json | jq -e '.BackendState == \"Running\"'";
    } // lib.optionalAttrs (zfsPools != [ ]) {
      # A degraded mirror keeps running on one disk, quietly, until the other
      # goes. A pool that isn't there fails too, and so does zpool failing,
      # whatever it printed first. A GUID (pool names start with a letter) is
      # whichever imported pool has it, whatever its name.
      zfs = ''
        healthy() {
          local out
          [ -n "$1" ] && out=$(zpool status -x "$1") && grep -qxF "pool '$1' is healthy" <<<"$out"
        }
        named() {
          local pools guid name
          pools=$(zpool list -H -o guid,name) || return 1
          while read -r guid name; do if [ "$guid" = "$1" ]; then echo "$name"; fi; done <<<"$pools"
        }
      '' + lib.concatMapStrings (p: if builtins.match "[0-9]+" p != null
        then "name=$(named ${p}) && healthy \"$name\" || exit 1\n"
        else "healthy ${lib.escapeShellArg p} || exit 1\n") zfsPools;
    });
  };
}
