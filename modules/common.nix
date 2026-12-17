# Options every burrow module reads: who the operator and units run as, where
# the projects are, and where this machine's own flake is checked out.
# Every module imports it; the key keeps it in only once.
inputs: {
  key = "burrow/common";
  imports = [
    (import ./pipeline.nix inputs)
    (
      {
        config,
        lib,
        pkgs,
        ...
      }:
      let
        inherit (lib) mkOption types;
      in
      {
        options.burrow = {
          user = mkOption {
            type = types.str;
            default = "dev";
            description = ''
              The account you and your agents work as. It needs passwordless sudo
              (wheel with `security.sudo.wheelNeedsPassword = false`): undo, not
              prompts, is what keeps it safe.
            '';
          };

          projectsDir = mkOption {
            type = types.str;
            default = "/data/dev/src";
            description = ''
              One folder per project. Jobs run in them (proj), and sandboxes
              clone them (agents), so for those it has to live on
              burrow.agents.dataDataset.
            '';
          };

          flake = mkOption {
            type = types.str;
            default = "${config.burrow.projectsDir}/${config.networking.hostName}";
            defaultText = lib.literalExpression ''"''${config.burrow.projectsDir}/''${config.networking.hostName}"'';
            description = ''
              The checkout of this machine's own flake, which HOST-switch builds
              and the operator works in.
            '';
          };

          prefix = mkOption {
            type = types.str;
            default = config.networking.hostName;
            defaultText = lib.literalExpression "config.networking.hostName";
            description = ''
              Names the machine's own commands and their units: PREFIX-switch,
              PREFIX-confirm, PREFIX-boot, PREFIX-health, PREFIX-notify, PREFIX-backup.
            '';
          };

          stateDir = mkOption {
            type = types.str;
            default = "/var/lib/burrow";
            description = ''
              Where the switch, trial boots, notices, ledger, and backups keep
              what must survive a reboot. Persist it if / is ephemeral.
            '';
          };

          scratchDir = mkOption {
            type = types.str;
            default = "${dirOf config.burrow.projectsDir}/scratch";
            defaultText = lib.literalExpression ''"''${dirOf config.burrow.projectsDir}/scratch"'';
            description = ''
              Throwaway clones, worktrees, and backup restore drills. Keep it out
              of rolling snapshots (a dataset of its own on ZFS): build output
              churns through gigabytes, and a snapshot holds on to all of it
              until the snapshot goes.
            '';
          };

          tools = mkOption {
            type = types.attrsOf types.package;
            default = { };
            internal = true;
            description = "The commands each module builds, for the others to call.";
          };

          owner = mkOption {
            type = types.str;
            default = "the owner";
            example = "Sam";
            description = "Who owns this machine.";
          };

          authors = mkOption {
            type = types.listOf (import ../lib/github-author.nix { inherit lib; });
            default = [ ];
            example = [
              {
                login = "sam";
                id = 1;
              }
            ];
            description = ''
              GitHub accounts, with immutable numeric IDs, whose requests the
              settings door accepts. Anyone else's text is ignored.
            '';
          };

          undo.datasets = mkOption {
            type = types.listOf types.str;
            default = [ ];
            example = [
              "rpool/safe/home"
              "rpool/safe/data"
            ];
            description = ''
              ZFS datasets whose `@pre-*` snapshots `burrow.undo` delegates and
              prunes (see modules/undo.nix). Empty: disabled.
            '';
          };

          evalReserve.enable =
            lib.mkEnableOption "trusted machine-wide evaluation reservation service (/run/burrow-eval/reserve.sock)"
            // {
              internal = true;
            };
        };

        # The projects' and scratch folders, made here and nowhere else. They
        # belong to burrow.user, so a machine without that account (one that
        # runs only burrow.ops, say) has no folder to make.
        config.systemd.tmpfiles.rules =
          lib.optional (config.users.users ? ${config.burrow.user})
            "d ${config.burrow.projectsDir} 0755 ${config.burrow.user} ${
              config.users.users.${config.burrow.user}.group
            } -";

        config.systemd.tmpfiles.settings.burrow =
          lib.optionalAttrs (config.users.users ? ${config.burrow.user})
            {
              ${config.burrow.scratchDir}.d = {
                mode = "0755";
                user = config.burrow.user;
                group = config.users.users.${config.burrow.user}.group;
              };
            };

        config.users.users = lib.mkIf config.burrow.evalReserve.enable {
          burrow-eval = {
            isSystemUser = true;
            group = "burrow-eval";
          };
        };

        config.users.groups = lib.mkIf config.burrow.evalReserve.enable {
          burrow-eval = { };
        };

        config.systemd.services.burrow-eval-reserve = lib.mkIf config.burrow.evalReserve.enable {
          burrow.pipeline.layer = "essential";
          description = "Trusted machine-wide Nix evaluation memory reservation coordinator";
          wantedBy = [ "multi-user.target" ];
          serviceConfig = {
            Type = "notify";
            User = "burrow-eval";
            Group = "burrow-eval";
            RuntimeDirectory = "burrow-eval";
            RuntimeDirectoryMode = "0755";
            StateDirectory = "burrow-eval";
            StateDirectoryMode = "0700";
            ExecStart = "${
              inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-process
            }/bin/burrow-eval-reserve /run/burrow-eval/reserve.sock /var/lib/burrow-eval";
            Restart = "always";
            RestartSec = "1s";
            NoNewPrivileges = true;
            PrivateTmp = true;
            ProtectSystem = "strict";
            ProtectHome = true;
            PrivateDevices = true;
            PrivateNetwork = true;
            UMask = "0077";
          };
        };

        # gh, for the modules that call it and the users who run it
        # (github/gh.nix). github.nix's wrapper of it takes its place there.
        config.burrow.tools.gh = lib.mkDefault (import ./github/gh.nix pkgs);

        # The git the machine and burrow's units run. curl 8.23 strips the
        # credentials from the URL it reports, and git 2.54 takes that for a
        # redirect and forgets them, so a clone with a token-only URL
        # (Renovate's) fails. git 2.54 also has a TOCTOU race in parallel
        # submodule cloning where a nested gitdir (a/b) can pass
        # validate_submodule_git_dir() before its sibling (a) writes HEAD,
        # flaking t7450-bad-git-dotfiles.sh test 48 (#1568). Drop each patch
        # once nixpkgs' git has it (it then stops applying). Here and not an
        # overlay: that would rebuild all that builds with git.
        config.programs.git.package = lib.mkDefault (
          pkgs.git.overrideAttrs (old: {
            patches = (old.patches or [ ]) ++ [
              ../patches/git-curl-effective-url.patch
              ../patches/git-submodule-parallel-gitdir.patch
            ];
          })
        );

        # Single owner of the machine's git packing bounds (inherited by host,
        # services, and microVM sandboxes alike). Unbounded pack-objects uses
        # every core and unbounded delta window memory, which can OOM-kill a
        # shared host. Repos outside proj keep git's own automatic maintenance
        # under these bounds; concurrent proj jobs disable auto-maintenance via
        # their GitMetadata grant and run serialized geometric repacks when
        # finished job worktrees are pruned (crates/burrow-proj/src/scratch.rs).
        config.programs.git.config = {
          pack = {
            threads = lib.mkDefault 2;
            windowMemory = lib.mkDefault "256m";
            packSizeLimit = lib.mkDefault "512m";
          };
        };
      }
    )
  ];
}
