# Off-site backups: HOST-backup sends each new snapshot of the datasets worth
# keeping to a restic repository through rclone (Google Drive, S3, another box
# over SFTP: anything rclone reaches). Restic deduplicates and compresses
# (zstd), so after the first run each one sends only what changed, and
# encrypts before anything leaves, with a password the box and its owner hold.
#
# The snapshots are yours (sanoid or similar, as for undo); a backup pass runs
# when the units in `after` finish, so each new snapshot is off the box
# minutes after it's taken, and once a day regardless, in case they stop.
# Once a day it also forgets what `keep` doesn't keep, reads a share of the
# repository back, checks the newest backup holds everything its snapshot
# had, and restores a few paths to compare byte for byte (crates/burrow-backup).
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.backup;
  inherit (config.burrow) prefix tools;
  name = "${prefix}-backup";

  # HOST-backup (crates/burrow-backup), with its config built in.
  backupConfig = pkgs.writeText "${name}.json" (builtins.toJSON {
    inherit name;
    host = config.networking.hostName;
    state = "${config.burrow.stateDir}/backup";
    inherit (cfg) repository passwordFile rcloneConfigFile snapshots datasets drill keep verifyDays packSize staleAfter commandTimeoutSecs transferTimeoutSecs pipelineFile;
    excludeFile = pkgs.writeText "${name}-exclude" (lib.concatLines cfg.exclude);
    scratch = config.burrow.scratchDir;
    proj = if tools ? proj then "${tools.proj}/bin/proj" else null;
    project = baseNameOf config.burrow.flake;
    inherit (config.burrow) owner user;
    notify = "${tools.notify}/bin/${prefix}-notify";
    sudo = "${config.security.wrapperDir}/sudo";
    # What it runs by name, and what those run: restic's rclone, mount's
    # mount.zfs.
    path = lib.makeBinPath (with pkgs; [ restic rclone util-linux config.boot.zfs.package ]);
  });

  # Full daily pass budget: 7 transfer-timeout commands (backup, forget --prune,
  # up to 2 check --read-data-subset runs [today + 1 prior damaged share], drill
  # probe backup, restore, __compare) plus up to 12 metadata/overhead command
  # budgets (unlock, cat config, init, drill latest, pre/post probe
  # snapshots/forget, 3 ls listings, ZFS/notify overhead).
  effectiveTimeoutStartSec =
    if cfg.timeoutStartSec != null then cfg.timeoutStartSec
    else "${toString (7 * cfg.transferTimeoutSecs + 12 * cfg.commandTimeoutSecs)}s";

  backup = pkgs.runCommand name {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = name;
  } ''
    makeBinaryWrapper ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-backup}/bin/burrow-backup $out/bin/${name} \
      --add-flags ${backupConfig}
  '';
in
{
  imports = [
    (import ./common.nix inputs)
    ./updates/health-options.nix
    { key = "burrow/notify"; imports = [ (import ./notify.nix inputs) ]; }
  ];

  options.burrow.backup = with lib; {
    enable = mkEnableOption "HOST-backup, each new snapshot of burrow.backup.datasets off the box";

    repository = mkOption {
      type = types.str;
      example = "rclone:gdrive:backups/mybox";
      description = ''
        The restic repository, usually `rclone:REMOTE:PATH` for one of
        rclone's remotes. Created on the first run.
      '';
    };

    passwordFile = mkOption {
      type = types.str;
      example = "/run/secrets/backup-password";
      description = ''
        The repository's password, readable by root (a sops-nix secret, say).
        It's the key to everything in the repository, and the box holds the
        only copy: keep another one somewhere that doesn't go down with it.
      '';
    };

    rcloneConfigFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/run/secrets/backup-rclone";
      description = ''
        An rclone config with the remote the repository names; an `rclone:`
        repository needs one, since rclone's default config may sit in a
        dataset the backup reads a snapshot of. Each run works on a copy of
        its own, so the refreshed tokens rclone writes back never touch it.
      '';
    };

    datasets = mkOption {
      type = types.listOf types.str;
      example = [ "rpool/safe/persist" "rpool/safe/home" "rpool/safe/data" ];
      description = ''
        The ZFS datasets to back up, each at the path it's mounted on. Child
        datasets aren't included: list them too. None may be mounted at /, or
        over /nix/store or /run, which the backup runs from.
      '';
    };

    snapshots = mkOption {
      type = types.str;
      default = "autosnap_*_hourly";
      description = ''
        Which of the datasets' snapshots get backed up, as a glob on the
        snapshot's name; the default is sanoid's hourly ones. Every dataset
        needs one of the same name, which one `zfs snapshot` of them all
        gives: sanoid's `recursive = "zfs"` does, but its `recursive = true`
        names each dataset's own by the second it took it. Each pass takes
        the newest one there is and holds it with the ZFS hold
        `burrow-backup` until the next is off the box.
      '';
    };

    after = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "sanoid.service" ];
      description = "Units whose every run is followed by a backup pass: whatever takes the snapshots.";
    };

    backstop = mkOption {
      type = types.str;
      default = "daily";
      description = ''
        When a pass runs regardless (systemd's OnCalendar), so a box whose
        snapshots stopped still hears about it.
      '';
    };

    exclude = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "/data/scratch" "/home/*/.cache" "node_modules" ];
      description = ''
        restic exclude patterns, as the paths are on the box. Folders with a
        CACHEDIR.TAG (cargo's target, for one) or a `.nobackup` file are left
        out anyway.
      '';
    };

    keep = mkOption {
      type = types.attrsOf types.ints.positive;
      default = {
        hourly = 48;
        daily = 30;
        weekly = 12;
        monthly = 24;
        yearly = 10;
      };
      description = "How many backups to keep, as restic's `--keep-NAME N`.";
    };

    verifyDays = mkOption {
      type = types.ints.between 1 256;
      default = 30;
      description = ''
        Each day reads the next 1/verifyDays of the repository back and
        checks it, in turn, so all of it is read back over that many days
        (256 at most: restic splits the repository by a byte of each pack's
        ID). A share found damaged is read again each day until it reads
        back whole, and reported until then.
      '';
    };

    drill = mkOption {
      type = types.listOf types.str;
      default = [ config.burrow.flake ];
      defaultText = literalExpression "[ config.burrow.flake ]";
      description = ''
        What the daily drill restores from the newest backup and compares
        with the snapshot it was read from, entry for entry and byte for
        byte: directories, files or symlinks. Before that, the drill checks
        the backup holds everything the snapshot had (what the backup's own
        rules leave out aside) by backing the snapshot up again and comparing
        the two listings: a backup pass, forgotten after, not a restore.
        `HOST-backup drill PATH` drills anything else.
      '';
    };

    staleAfter = mkOption {
      type = types.ints.positive;
      default = 6;
      description = ''
        Hours the newest copy off the box may age before the owner hears
        about it. Failures before that go to a Claude job, with proj.
      '';
    };

    packSize = mkOption {
      type = types.ints.positive;
      default = 64;
      description = "restic's pack size in MiB: bigger means fewer files on the remote.";
    };

    commandTimeoutSecs = mkOption {
      type = types.ints.positive;
      default = 600;
      description = ''
        Timeout in seconds for restic metadata commands (`unlock`, `cat config`,
        `init`, `snapshots`, `ls`, `stats`, probe `forget`).
      '';
    };

    transferTimeoutSecs = mkOption {
      type = types.ints.positive;
      default = 3600;
      description = ''
        Timeout in seconds for restic data transfer/maintenance commands
        (`backup`, `forget --prune`, `check --read-data-subset`, `restore`).
        Raise for large initial backups or slow links.
      '';
    };

    timeoutStartSec = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = ''
        Optional systemd `TimeoutStartSec` override for `${name}.service`.
        When `null`, defaults to `"${toString (7 * cfg.transferTimeoutSecs + 12 * cfg.commandTimeoutSecs)}s"`
        (`7 * transferTimeoutSecs + 12 * commandTimeoutSecs`, i.e., `"32400s"`
        at default timeouts) to cover a full daily pass.
      '';
    };

    pipelineFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = ''
        Optional path to the persisted pipeline level file (`pipeline.json`).
        When set, backup failures spawn a `proj` Claude job only when this
        file reads as `jobs`; missing, unreadable, malformed or lower levels
        fall back to notify-only. When `null`, failures follow `burrow.proj`
        directly until the pipeline switch configures this option.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.datasets != [ ];
        message = "burrow.backup: set burrow.backup.datasets to the datasets to back up.";
      }
      {
        assertion = lib.hasPrefix "rclone:" cfg.repository -> cfg.rcloneConfigFile != null;
        message = "burrow.backup: an rclone repository needs burrow.backup.rcloneConfigFile.";
      }
    ];

    environment.systemPackages = [ backup ];

    systemd.services.${name} = {
      burrow.pipeline.layer = "essential";
      description = "Back up the newest snapshot of ${lib.concatStringsSep ", " cfg.datasets} off the box";
      wantedBy = cfg.after;
      after = cfg.after ++ [ "network-online.target" "zfs-mount.service" ];
      wants = [ "network-online.target" ];
      # A switch never starts it: only what takes snapshots and the backstop do.
      restartIfChanged = false;
      # Every start is a pass something asked for (a snapshot, the backstop,
      # someone at the box), and a pass with nothing new to send is over in a
      # second: none is dropped for coming soon after the last.
      startLimitIntervalSec = 0;
      serviceConfig = {
        Type = "oneshot";
        TimeoutStartSec = effectiveTimeoutStartSec;
        ExecStart = "${backup}/bin/${name}";
        Nice = 10;
        IOSchedulingClass = "idle";
        CPUSchedulingPolicy = "batch";
      };
    };
    burrow.timerReason.${name} = "a backstop: a backup a day even when no snapshot event started one";
    systemd.timers.${name} = {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = cfg.backstop;
        Persistent = true;
        RandomizedDelaySec = "30m";
      };
    };

    # Passes before the first backup completes or fails so enabling backup on
    # a host without state/backup/last.json does not fail HOST-update's compare.
    burrow.updates.health.backup-age = "${backup}/bin/${name} check-age";

    burrow.claude.referenceMd = lib.mkOrder 1150 ''
      ## Off-site backups

      Each new snapshot (`${cfg.snapshots}`) of ${lib.concatStringsSep ", " cfg.datasets}
      goes to restic at `${cfg.repository}` within minutes (`${name}`, after
      ${if cfg.after == [ ] then "the daily backstop" else lib.concatStringsSep ", " cfg.after}).
      `${name} status` says where it stands; `${name} drill PATH` restores
      PATH from the newest backup to scratch and checks it against its
      snapshot; `${name} restic ...` is restic on that repository (restore
      with `restic restore latest --target DIR --include PATH`). Never forget,
      prune or delete in it by hand: it's the only copy off the box.
    '';
  };
}
