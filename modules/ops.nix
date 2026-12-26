# Kernel, hardware and firmware tooling for an agent that runs the machine
# all the way down (run it with sudo), plus a systemd watchdog so a hung box
# reboots into its last good generation, and systemd-oomd so a box running
# out of memory loses the job that ate it rather than drowning, with the
# ways in keeping memory back so you can still reach it.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.ops;
  inherit (config.burrow) user;
  account = config.users.users.${user} or null;
  hasKvmGroup = account != null && builtins.elem "kvm" (account.extraGroups or [ ]);
  # One of oomd's pressure watches, or a unit's way out of it, as a drop-in
  # with a name of its own: a unit's own one stands in for the one for every
  # slice, and NixOS's (overrides.conf, for any setting) stands in for
  # neither.
  pressure =
    manager: unit: action:
    pkgs.writeTextDir "lib/systemd/${manager}/${unit}.d/50-burrow-oomd.conf" ''
      [${if lib.hasSuffix ".scope" unit then "Scope" else "Slice"}]
      ManagedOOMMemoryPressure=${action}
    '';
  # The board's own watchdog, by a name no other driver can take (and not
  # hardware watchdog symlink name). The name
  # carries the identity: systemd reopens its watchdog only when the path it's
  # given changes, so a switch to another identity must change the path too.
  pinned = cfg.watchdog && cfg.watchdogIdentity != null;
  link = "hardware-watchdog-${lib.strings.sanitizeDerivationName cfg.watchdogIdentity}";
  device = "/dev/${link}";
  rule = ''SUBSYSTEM=="watchdog", ATTR{identity}=="${cfg.watchdogIdentity}", SYMLINK+="${link}"'';
  # The ways in.
  omit = {
    serviceConfig.ManagedOOMPreference = "omit";
  };
  # The ways in and what minds the machine, each keeping MiB back (protect).
  # Each connection's sshd@ runs in system-sshd.slice, so that's where theirs
  # goes.
  ssh = config.services.openssh;
  kept = 256;
  keeping = lib.filterAttrs (_: on: on) {
    "sshd.service" = ssh.enable && !ssh.startWhenNeeded;
    "system-sshd.slice" = ssh.enable && ssh.startWhenNeeded;
    "tailscaled.service" = config.services.tailscale.enable;
    "systemd-networkd.service" = config.systemd.network.enable;
    "systemd-journald.service" = true;
    "systemd-oomd.service" = cfg.oomd;
  };
in
{
  imports = [
    (import ./common.nix inputs)
    {
      key = "burrow/health";
      imports = [ (import ./health.nix inputs) ];
    }
  ];

  options.burrow.ops = {
    enable = lib.mkEnableOption "kernel, hardware and firmware tools, fwupd, smartd";
    watchdog = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Have systemd pet the hardware watchdog: if PID 1 stops answering for
        30s the board resets itself, in the initrd too. Load your board's
        watchdog driver (boot.kernelModules, and boot.initrd.kernelModules) for
        it to do anything.
      '';
    };
    watchdogIdentity = lib.mkOption {
      type = lib.types.nullOr (lib.types.strMatching "[^\"]+");
      default = null;
      example = "iTCO_wdt";
      description = ''
        The identity of the board's own watchdog, the one that resets it, as
        /sys/class/watchdog/watchdog*/identity has it. systemd pets
        /dev/watchdog0, which is whichever watchdog driver came up first, and a
        kernel can bring a second one (a CPU's overclocking watchdog, say). With
        this set, systemd pets that device whatever the order, in the initrd
        too, and burrow-health's `watchdog` check fails unless it's the one armed.
      '';
    };
    oomd = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Have systemd-oomd kill the unit that is drowning the machine:
        whichever holds the most swap once swap is 90% full, and whichever
        reclaims the most once a slice spends 80% of its time stalled on
        memory for 30s: every slice but the root, user.slice, user-.slice,
        and system-systemd\x2dzram\x2dsetup.slice (avoiding its swap.target
        ordering cycle at boot), and in each user's manager every slice but
        its root and app.slice (protecting desktop/interactive apps such as
        t3code). The kernel's own OOM killer waits until memory and swap are
        gone, and with zram it can thrash first for as long as it likes. sshd
        (socket-activated or not), tailscaled and the switch's own units
        (burrow.switch) are never picked.
      '';
    };
    protect = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Have the ways in and what minds the machine keep memory back
        (systemd's MemoryLow, ${toString kept}M each): sshd and every ssh connection,
        tailscaled, systemd-networkd, the journal and systemd-oomd. When the
        machine runs short, the kernel takes memory from everything else
        first, so you can still get in and oomd can still act. It costs
        nothing while there's room.
      '';
    };
  };

  config = lib.mkIf cfg.enable (
    lib.mkMerge [
      {
        environment.systemPackages = with pkgs; [
          # processes and kernel
          strace
          ltrace
          gdb
          perf
          bpftrace
          sysstat
          iotop
          # network
          tcpdump
          ethtool
          mtr
          dnsutils
          # hardware and firmware
          nvme-cli
          smartmontools
          dmidecode
          usbutils
          lm_sensors
          efibootmgr
          flashrom
        ];

        programs.bcc.enable = true;

        # Reboot on kernel panic/oops when watchdog is enabled, and raise
        # nofile ceilings so dev servers, browsers, and parallel builds don't
        # exhaust open descriptors (NixOS already raises inotify and mmap limits).
        boot.kernel.sysctl = lib.mkIf cfg.watchdog {
          "kernel.panic" = lib.mkDefault 10;
          "kernel.panic_on_oops" = lib.mkDefault 1;
        };
        security.pam.loginLimits = [
          {
            domain = "*";
            type = "soft";
            item = "nofile";
            value = "65536";
          }
          {
            domain = "*";
            type = "hard";
            item = "nofile";
            value = "1048576";
          }
        ];
        environment.etc."systemd/user.conf.d/50-burrow-nofile.conf".text = ''
          [Manager]
          DefaultLimitNOFILE=65536:1048576
        '';

        systemd.settings.Manager = {
          DefaultLimitNOFILE = lib.mkDefault "65536:1048576";
        }
        // lib.optionalAttrs cfg.watchdog (
          {
            RuntimeWatchdogSec = "30s";
            RebootWatchdogSec = "10min";
          }
          // lib.optionalAttrs pinned {
            # systemd opens it once udev has made the link, if it's not there yet.
            WatchdogDevice = device;
          }
        );
        # And in a systemd initrd, so a hang before the system is up resets too
        # (the driver has to be in boot.initrd.kernelModules for that).
        boot.initrd.systemd.settings.Manager =
          lib.mkIf (cfg.watchdog && config.boot.initrd.systemd.enable)
            (
              {
                RuntimeWatchdogSec = "30s";
              }
              // lib.optionalAttrs pinned { WatchdogDevice = device; }
            );
        services.udev.extraRules = lib.mkIf pinned rule;
        boot.initrd.services.udev.rules = lib.mkIf (pinned && config.boot.initrd.systemd.enable) rule;
        # A switch that brings the rule only reloads udev's rules, and the link
        # would wait for the next boot: make it now. Bounded, well inside any
        # confirm window: activation waits for it while holding the lock the
        # switch's revert needs, so a stalled udev must fail it, not hang it.
        systemd.services.burrow-hardware-watchdog-link = lib.mkIf pinned {
          description = "Name the board's watchdog for systemd";
          wantedBy = [ "multi-user.target" ];
          after = [ "systemd-udevd.service" ];
          restartTriggers = [ rule ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            TimeoutStartSec = "60s";
            ExecStart = [
              "${config.systemd.package}/bin/udevadm control --reload"
              "${config.systemd.package}/bin/udevadm trigger --subsystem-match=watchdog --action=change"
              "${config.systemd.package}/bin/udevadm settle --timeout=30"
            ];
          };
        };
        # The device systemd pets is the board's own, and armed. Found through
        # its major:minor, as systemd finds it, so any name for it works.
        burrow.health.checks = {
          watchdog = lib.mkIf pinned ''
            dev=$(readlink -f "$(systemctl show -p WatchdogDevice --value)")
            [ -c "$dev" ] || { echo "systemd's watchdog device isn't there"; exit 1; }
            sys=/sys/dev/char/$(stat -c '%Hr:%Lr' "$dev")
            id=$(cat "$sys/identity") && state=$(cat "$sys/state") || exit 1
            [ "$id" = ${lib.escapeShellArg cfg.watchdogIdentity} ] || { echo "systemd pets $dev ($id), not ${cfg.watchdogIdentity}"; exit 1; }
            [ "$state" = active ] || { echo "$dev ($id) isn't armed"; exit 1; }
          '';
          watchdog-runtime = lib.mkIf (cfg.watchdog && !pinned) ''
            wd=$(systemctl show -p RuntimeWatchdogUSec --value)
            case "$wd" in
              ""|0|infinity) echo "RuntimeWatchdogUSec is disabled ($wd)" >&2; exit 1 ;;
            esac
            active=0
            for dir in /sys/class/watchdog/watchdog*; do
              [ -r "$dir/state" ] || continue
              [ "$(cat "$dir/state" 2>/dev/null)" = "active" ] || continue
              id=$(cat "$dir/identity" 2>/dev/null || true)
              if [ -n "$id" ] && [ "$id" != "Software Watchdog" ]; then
                active=1
                break
              fi
            done
            [ "$active" -eq 1 ] || { echo "no active hardware watchdog in /sys/class/watchdog" >&2; exit 1; }
            panic=$(cat /proc/sys/kernel/panic 2>/dev/null || echo 0)
            [ "$panic" -gt 0 ] || { echo "kernel.panic is $panic" >&2; exit 1; }
          '';
          oomd = lib.mkIf cfg.oomd "systemctl -q is-active systemd-oomd.service";
          watchers = ''
            w=$(cat /proc/sys/fs/inotify/max_user_watches 2>/dev/null || echo 0)
            [ "$w" -ge 524288 ] || { echo "fs.inotify.max_user_watches is $w (< 524288)" >&2; exit 1; }
          '';
          kvm = lib.mkIf hasKvmGroup ''
            [ -c /dev/kvm ] || exit 0
            kvm_gid=$(stat -c '%g' /dev/kvm)
            uid=$(id -u ${lib.escapeShellArg user}) || exit 1
            if ! id -G ${lib.escapeShellArg user} | tr ' ' '\n' | grep -qx "$kvm_gid"; then
              echo "${user} is not in /dev/kvm group $kvm_gid" >&2
              exit 1
            fi
            if systemctl -q is-active "user@$uid.service"; then
              pid=$(systemctl show -p MainPID --value "user@$uid.service")
              if [ -n "$pid" ] && [ "$pid" -gt 0 ] && [ -r "/proc/$pid/status" ]; then
                groups=$(awk '/^Groups:/ { $1=""; print }' "/proc/$pid/status")
                if ! printf '%s\n' "$groups" | tr ' ' '\n' | grep -qx "$kvm_gid"; then
                  echo "user@$uid.service predates kvm group $kvm_gid (restart user manager or reboot)" >&2
                  exit 1
                fi
              fi
            fi
          '';
        };

        # Pressure is watched on every slice except root, user.slice, user-.slice,
        # system-systemd\x2dzram\x2dsetup.slice (swap.target cycle at boot), and
        # in a user's manager its root and app.slice.
        # oomd honours a user's unit's ManagedOOMPreference only for a watch on
        # a cgroup that user owns.
        systemd.oomd = lib.mkIf cfg.oomd {
          enable = true;
          settings.OOM.DefaultMemoryPressureLimit = "80%";
        };
        systemd.slices."-".sliceConfig.ManagedOOMSwap = lib.mkIf cfg.oomd "kill";
        systemd.packages = lib.mkIf cfg.oomd (
          [
            (pressure "system" "slice" "kill")
            (pressure "system" "session-.scope" "kill")
            (pressure "user" "slice" "kill")
          ]
          ++ map (unit: pressure "system" unit "auto") [
            "-.slice"
            "user.slice"
            "user-.slice"
            "system-systemd\\x2dzram\\x2dsetup.slice"
          ]
          ++ map (unit: pressure "user" unit "auto") [
            "-.slice"
            "app.slice"
          ]
        );
        # The ways in. openssh always has sshd@ (each connection's sshd, with
        # startWhenNeeded) and has sshd only without it; naming a unit it doesn't
        # have would make a stub of it.
        systemd.services."sshd@" = lib.mkIf (cfg.oomd && config.services.openssh.enable) omit;
        systemd.services.sshd = lib.mkIf (
          cfg.oomd && config.services.openssh.enable && !config.services.openssh.startWhenNeeded
        ) omit;
        systemd.services.tailscaled = lib.mkIf (cfg.oomd && config.services.tailscale.enable) omit;

        services.fwupd.enable = true;
        services.smartd.enable = true;
      }
      (lib.mkIf cfg.protect {
        # What the ways in keep back, and system.slice, above them, all of it:
        # a cgroup keeps no more than its parent does.
        systemd.services = lib.mapAttrs' (
          unit: _:
          lib.nameValuePair (lib.removeSuffix ".service" unit) {
            serviceConfig.MemoryLow = "${toString kept}M";
          }
        ) (lib.filterAttrs (unit: _: lib.hasSuffix ".service" unit) keeping);
        systemd.slices = {
          system.sliceConfig.MemoryLow = "${toString (kept * builtins.length (builtins.attrNames keeping))}M";
        }
        // lib.mapAttrs' (
          unit: _:
          lib.nameValuePair (lib.removeSuffix ".slice" unit) { sliceConfig.MemoryLow = "${toString kept}M"; }
        ) (lib.filterAttrs (unit: _: lib.hasSuffix ".slice" unit) keeping);
      })
    ]
  );
}
