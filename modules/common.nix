# Options every burrow module reads: who the operator and units run as, where
# the projects are, and where this machine's own flake is checked out.
# Every module imports it; the key keeps it in only once.
inputs: {
  key = "burrow/common";
  imports = [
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
              One folder per project checkout.
            '';
          };

          flake = mkOption {
            type = types.str;
            default = "${config.burrow.projectsDir}/${config.networking.hostName}";
            defaultText = lib.literalExpression ''"''${config.burrow.projectsDir}/''${config.networking.hostName}"'';
            description = ''
              The checkout of this machine's own flake, which burrow-switch builds
              and the operator works in.
            '';
          };

          stateDir = mkOption {
            type = types.str;
            default = "/var/lib/burrow";
            description = ''
              Where the switch, trial boots, notices, and backups keep what
              must survive a reboot. Persist it if / is ephemeral.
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

        # gh, for the modules that call it and the users who run it
        # (github/gh.nix). github.nix's wrapper of it takes its place there.
        config.burrow.tools.gh = lib.mkDefault (import ./github/gh.nix pkgs);

        # The git the machine and burrow's units run. curl 8.23 strips the
        # credentials from the URL it reports, and git 2.54 takes that for a
        # redirect and forgets them, so a clone with a token-only URL fails.
        # git 2.54 also has a TOCTOU race in parallel submodule cloning where a
        # nested gitdir (a/b) can pass validate_submodule_git_dir() before its
        # sibling (a) writes HEAD, flaking t7450-bad-git-dotfiles.sh test 48
        # (#1568). Drop each patch once nixpkgs' git has it (it then stops
        # applying). Here and not an overlay: that would rebuild all that
        # builds with git.
        # Skip upstream git's ~5.5 min installCheck suite on every uncached
        # rebuild; burrow's own git-token-url check verifies the curl patch.
        config.programs.git.package = lib.mkDefault (
          pkgs.git.overrideAttrs (old: {
            doInstallCheck = false;
            patches = (old.patches or [ ]) ++ [
              ../patches/git-curl-effective-url.patch
              ../patches/git-submodule-parallel-gitdir.patch
            ];
          })
        );

        # Single owner of the machine's git packing bounds (inherited by host
        # and services alike). Unbounded pack-objects uses every core and
        # unbounded delta window memory, which can OOM-kill a shared host.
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
