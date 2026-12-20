# The snapshot side of "instant undo": the guard (engines/anthropic.nix), Claude Code's
# hook, takes an `@pre-*` snapshot of burrow.undo.datasets before anything deletes or rewrites
# files. This lets the user take them without sudo, and prunes them.
#
# Rolling snapshots (sanoid or similar) are yours to set up; they're what makes
# undo reach back further than the last guarded command.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.undo;
  zfs = config.boot.zfs.package;
  undoCli = pkgs.writeShellApplication {
    name = "burrow-undo";
    runtimeInputs = [
      zfs
      pkgs.coreutils
      pkgs.gawk
      pkgs.gnused
    ];
    text = ''
      set -euo pipefail
      datasets=(${lib.escapeShellArgs cfg.datasets})
      cmd="''${1:-}"
      case "$cmd" in
        snap)
          label="''${2:-manual}"
          clean=$(printf '%s' "$label" | sed 's/[^a-zA-Z0-9._-]/-/g; s/^-*//; s/-*$//' | cut -c1-48)
          clean="''${clean:-manual}"
          tag="pre-''${clean}-$(date -u +%Y%m%d-%H%M%S)"
          for ds in "''${datasets[@]}"; do
            zfs snapshot "''${ds}@''${tag}"
            printf '%s@%s\n' "$ds" "$tag"
          done
          ;;
        list)
          zfs list -H -t snapshot -o name,creation,used -r "''${datasets[@]}" \
            | awk '$1 ~ /@pre-/'
          ;;
        path)
          snap="''${2:-}"
          [ -n "$snap" ] || { echo "usage: burrow-undo path <pre-...>" >&2; exit 2; }
          snap="''${snap#*@}"
          for ds in "''${datasets[@]}"; do
            mp=$(zfs list -H -o mountpoint "$ds")
            if [ -n "$mp" ] && [ "$mp" != "none" ] && [ "$mp" != "legacy" ]; then
              printf '%s/.zfs/snapshot/%s\n' "$mp" "$snap"
            else
              mp=$(awk -v d="$ds" '$1 == d { print $2; exit }' /proc/mounts)
              [ -n "$mp" ] && printf '%s/.zfs/snapshot/%s\n' "$mp" "$snap"
            fi
          done
          ;;
        *)
          echo "usage: burrow-undo snap [LABEL] | list | path <SNAP>" >&2
          exit 2
          ;;
      esac
    '';
  };
in
{
  imports = [ (import ./common.nix inputs) ];

  options.burrow.undo = {
    enable = lib.mkEnableOption "guard snapshots of burrow.undo.datasets, delegated and pruned";
    keepDays = lib.mkOption {
      type = lib.types.ints.positive;
      default = 3;
      description = "How long a guard snapshot is kept.";
    };
  };

  config = lib.mkIf cfg.enable {
    # With no datasets, `zfs list -r` would list every snapshot on the box and
    # the prune would reach far beyond the guard's.
    assertions = [
      {
        assertion = cfg.datasets != [ ];
        message = "burrow.undo: set burrow.undo.datasets to the datasets the guard should snapshot.";
      }
    ];

    environment.systemPackages = [ undoCli ];

    systemd.services.burrow-undo-prune = {
      description = "Drop guard-hook snapshots older than ${toString cfg.keepDays} days";
      serviceConfig.Type = "oneshot";
      path = [
        zfs
        pkgs.gawk
        pkgs.coreutils
      ];
      script = ''
        cutoff=$(( $(date +%s) - ${toString cfg.keepDays} * 86400 ))
        zfs list -H -p -t snapshot -o name,creation -r ${lib.escapeShellArgs cfg.datasets} \
          | awk -v c="$cutoff" '$1 ~ /@pre-/ && $2 < c { print $1 }' \
          | while read -r snap; do zfs destroy "$snap"; done
      '';
    };
    systemd.timers.burrow-undo-prune = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = "hourly";
        Persistent = true;
      };
    };

    # Let the user snapshot (but not destroy) these datasets without sudo, so
    # the guard hook never needs a password or a prompt.
    systemd.services.burrow-undo-delegate = {
      description = "Delegate ZFS snapshot rights to ${config.burrow.user}";
      wantedBy = [ "multi-user.target" ];
      after = [ "zfs-mount.service" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      path = [ zfs ];
      script = lib.concatMapStrings (ds: ''
        zfs allow -u ${config.burrow.user} snapshot,mount ${ds}
      '') cfg.datasets;
    };
  };
}
