# burrow-health: the machine's health checks and the runner that reads them
# (crates/burrow-health). Built and installed wherever a module that runs or
# adds checks imports it (heartbeat, ops).
#
# Its own checks are the host's: the nix daemon, DNS, GitHub, and the
# user's manager, sshd, tailscale and ZFS where the machine has them. Modules
# add theirs to burrow.health.checks (health-options.nix holds the contract).
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.health;
  inherit (config.burrow) user;
  account = config.users.users.${user} or null;
  system = pkgs.stdenv.hostPlatform.system;
  health = "burrow-health";

  # burrow-health, with its config built in. Its checks are in /etc/HEALTHD,
  # one for each of burrow.health.checks.
  healthD = "burrow/health.d";
  healthRunner = "burrow/health";
  healthConfig = pkgs.writeText "health.json" (
    builtins.toJSON {
      name = health;
      dir = "/etc/${healthD}";
      required = cfg.required;
      explains = cfg.explains;
      checkTimeouts = cfg.checkTimeouts;
      inherit user;
      systemctl = lib.getExe' config.systemd.package "systemctl";
      checkTimeout = 90;
      settle = 20;
    }
  );
  healthTool =
    pkgs.runCommand health
      {
        nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
        meta.mainProgram = health;
      }
      ''
        makeBinaryWrapper ${
          inputs.self.packages.${system}.burrow-health
        }/bin/burrow-health $out/bin/${health} \
          --add-flags ${healthConfig}
      '';

  # The ZFS pools the machine needs imported, as NixOS's zfs module decides
  # it: the ones its file systems mount from (a pool only noauto mounts use
  # can be away), and the ones it imports besides, by name or GUID. ZFS support
  # alone, with none, has none to check.
  zfsPools = lib.unique (
    map (fs: lib.head (lib.splitString "/" fs.device)) (
      lib.filter (fs: fs.fsType == "zfs" && !lib.elem "noauto" fs.options) config.system.build.fileSystems
    )
    ++ config.boot.zfs.extraPools
  );

  pseudoFsTypes = [
    "proc"
    "sysfs"
    "devtmpfs"
    "devpts"
    "tmpfs"
    "ramfs"
    "cgroup"
    "cgroup2"
    "securityfs"
    "debugfs"
    "tracefs"
    "pstore"
    "efivarfs"
    "configfs"
    "fusectl"
    "mqueue"
    "hugetlbfs"
    "autofs"
    "binfmt_misc"
    "rpc_pipefs"
    "bpf"
    "nsfs"
    "swap"
  ];

  requiredMounts =
    if cfg.mounts != null then
      cfg.mounts
    else
      lib.unique (
        map (fs: fs.mountPoint) (
          lib.filter (
            fs: fs.mountPoint != "/" && !(lib.elem "noauto" fs.options) && !(lib.elem fs.fsType pseudoFsTypes)
          ) config.system.build.fileSystems
        )
      );

  # What the health checks may call, beyond the system's own PATH.
  checkPath = lib.makeBinPath (
    (with pkgs; [
      coreutils
      systemd
      curl
      jq
      getent
      util-linux
      gnugrep
      gnused
      gawk
      findutils
      pciutils
    ])
    ++ lib.optional config.services.tailscale.enable config.services.tailscale.package
    ++ lib.optional (zfsPools != [ ]) config.boot.zfs.package
  );
in
{
  imports = [
    ./health-options.nix
    (import ./common.nix inputs)
  ];

  options.burrow.health.runner = lib.mkOption {
    type = lib.types.str;
    internal = true;
    readOnly = true;
    default = "/etc/${healthRunner}";
    description = ''
      burrow-health as the live system has it: stable across hostname changes.
    '';
  };

  config = {
    burrow.tools.health = healthTool;
    environment.systemPackages = [ healthTool ];
    environment.etc = {
      "${healthRunner}".source = lib.getExe healthTool;
    }
    // lib.mapAttrs' (
      name: cmd:
      lib.nameValuePair "${healthD}/${name}" {
        source = pkgs.writeShellScript "health-${name}" ''
          export PATH=${checkPath}:/run/wrappers/bin:/run/current-system/sw/bin
          ${cmd}
        '';
      }
    ) cfg.checks;

    burrow.health.explains = lib.optionalAttrs (cfg.clock.enable && cfg.clock.urls != [ ]) {
      clock = lib.mkDefault [ "check:github" ];
    };

    burrow.health.checks = lib.mapAttrs (_: lib.mkDefault) (
      {
        nix-daemon = "systemctl -q is-active nix-daemon.socket";
        dns = "getent hosts github.com";
        github = "curl -fsS -o /dev/null --max-time 15 https://github.com";
        kernel-crash = ''
          pstore="''${BURROW_PSTORE_DIR:-/var/lib/systemd/pstore}"
          [ -d "$pstore" ] || exit 0
          kernel=$(uname -r)
          found=0
          while IFS= read -r log; do
            [ -f "$log" ] || continue
            if grep -qE "ainted.* ''${kernel//./[.]}($| )" "$log"; then
              rel="''${log#"$pstore/"}"
              ts="''${rel%%/*}"
              what=$(grep -m1 -oE '(Kernel panic|BUG:|Oops:).*' "$log" | cut -c1-120 || true)
              echo "kernel $kernel crashed ($ts): ''${what:-unknown crash}" >&2
              found=1
              break
            fi
          done < <(find "$pstore" -mindepth 2 -maxdepth 3 -name dmesg.txt 2>/dev/null | sort -r)
          [ "$found" -eq 0 ]
        '';
        network-driver = ''
          pci="''${BURROW_PCI_DIR:-/sys/bus/pci/devices}"
          [ -d "$pci" ] || exit 0
          bad=0
          for dev in "$pci"/*; do
            [ -e "$dev/class" ] || continue
            case "$(cat "$dev/class" 2>/dev/null)" in
              0x02*)
                if [ ! -e "$dev/driver" ]; then
                  slot=$(basename "$dev")
                  desc=$(lspci -s "$slot" 2>/dev/null | cut -d' ' -f2- | cut -c1-80 || true)
                  echo "no driver for ''${desc:-network device $slot}" >&2
                  bad=1
                fi
                ;;
            esac
          done
          [ "$bad" -eq 0 ]
        '';
      }
      // lib.optionalAttrs (requiredMounts != [ ]) {
        mounts = ''
          missing=()
          for mp in ${lib.concatMapStringsSep " " lib.escapeShellArg requiredMounts}; do
            findmnt --mountpoint "$mp" >/dev/null 2>&1 || missing+=("$mp")
          done
          if [ "''${#missing[@]}" -gt 0 ]; then
            echo "not mounted: ''${missing[*]}" >&2
            exit 1
          fi
        '';
      }
      // lib.optionalAttrs (cfg.clock.enable && cfg.clock.urls != [ ]) {
        # Fails only on measured clock skew so explains.clock -> check:github
        # cannot excuse a broken GitHub check merely because references are unreachable.
        # Bound total probe time inside the check's configured timeout so
        # burrow-health never kills it as a timeout failure.
        clock =
          let
            checkTimeout = cfg.checkTimeouts.clock or 90;
            totalBudget = checkTimeout - 2;
            urlCount = builtins.length cfg.clock.urls;
            perUrl = lib.max 1 (lib.min 8 (totalBudget / urlCount));
          in
          if totalBudget < 1 then
            "exit 0"
          else
            ''
              max=${toString cfg.clock.maxSkewSeconds}
              per_url=${toString perUrl}
              deadline=$(( $(date -u +%s) + ${toString totalBudget} ))
              for url in ${lib.concatMapStringsSep " " lib.escapeShellArg cfg.clock.urls}; do
                now=$(date -u +%s)
                rem=$(( deadline - now ))
                [ "$rem" -gt 0 ] || break
                t="$per_url"
                [ "$rem" -lt "$t" ] && t="$rem"
                before=$(date -u +%s.%N)
                out=$(curl -fsSI --max-time "$t" -w '\n__TIMING__ %{time_appconnect} %{time_starttransfer}\n' "$url" 2>/dev/null) || continue
                date_hdr=$(printf '%s\n' "$out" | grep -i '^date:' | head -n1 | sed -E 's/^[Dd][Aa][Tt][Ee]:[[:space:]]*//; s/\r$//')
                [ -n "$date_hdr" ] || continue
                remote=$(date -u -d "$date_hdr" +%s 2>/dev/null) || continue
                timing=$(printf '%s\n' "$out" | awk '/^__TIMING__/ {print $2, $3; exit}')
                app=$(printf '%s' "$timing" | awk '{print $1}')
                ttfb=$(printf '%s' "$timing" | awk '{print $2}')
                skew=$(awk -v b="$before" -v a="''${app:-0}" -v t="''${ttfb:-0}" -v r="$remote" 'BEGIN {
                  mid = b + (a + t) / 2.0;
                  printf "%d", (mid - r >= 0) ? int(mid - r + 0.5) : int(mid - r - 0.5);
                }')
                abs=''${skew#-}
                if [ "$abs" -gt "$max" ]; then
                  echo "clock skew ''${skew}s vs $url (limit ''${max}s)" >&2
                  exit 1
                fi
                exit 0
              done
              exit 0
            '';
      }
      // lib.optionalAttrs (account != null && (account.linger or null) == true) {
        # Up with no one logged in only while the user lingers.
        # By the uid the user has when it runs: NixOS needn't be told one.
        user-manager = "systemctl -q is-active \"user@$(id -u ${lib.escapeShellArg user}).service\"";
      }
      // lib.optionalAttrs config.services.openssh.enable {
        sshd = "systemctl -q is-active sshd.service";
      }
      // lib.optionalAttrs config.services.tailscale.enable {
        tailscale = "tailscale status --json | jq -e '.BackendState == \"Running\"'";
      }
      // lib.optionalAttrs (zfsPools != [ ]) {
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
        ''
        + lib.concatMapStrings (
          p:
          if builtins.match "[0-9]+" p != null then
            "name=$(named ${p}) && healthy \"$name\" || exit 1\n"
          else
            "healthy ${lib.escapeShellArg p} || exit 1\n"
        ) zfsPools;
      }
    );
  };
}
