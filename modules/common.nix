# Options every burrow module reads: who the agents run as, where the projects
# are, where this machine's own flake is checked out, the Claude Code build and
# the machine CLAUDE.md and MCP servers (mcp.nix) the modules give it, and the
# sandboxes' engines (agents/engines.nix).
# Every module imports it; the key keeps it in only once.
inputs:
{
  key = "burrow/common";
  imports = [
    (import ./pipeline.nix inputs)
    ./mcp.nix
    # So the module that owns an engine can declare its sandbox entry alone.
    ./agents/engines.nix
    ({ config, lib, pkgs, ... }:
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
              PREFIX-confirm, PREFIX-boot, PREFIX-update, PREFIX-health, PREFIX-notify.
            '';
          };

          stateDir = mkOption {
            type = types.str;
            default = "/var/lib/burrow";
            description = ''
              Where the switch, trial boots, notices and the update pipeline keep
              what must survive a reboot. Persist it if / is ephemeral.
            '';
          };

          scratchDir = mkOption {
            type = types.str;
            default = "${dirOf config.burrow.projectsDir}/scratch";
            defaultText = lib.literalExpression ''"''${dirOf config.burrow.projectsDir}/scratch"'';
            description = ''
              Throwaway clones and worktrees: the update pipeline's own clone, and
              each proj job's own dir (jobs/ID), cleared once the job is over.
              Keep it out of rolling snapshots (a dataset of its own on ZFS): build
              output churns through gigabytes, and a snapshot holds on to all of
              it until the snapshot goes.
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
            description = "Who the agents answer to, as the machine's CLAUDE.md names them.";
          };

          authors = mkOption {
            type = types.listOf (import ../lib/github-author.nix { inherit lib; });
            default = [ ];
            example = [ { login = "sam"; id = 1; } ];
            description = ''
              GitHub accounts, with immutable numeric IDs, whose issues, comments
              and edits this machine's issue doors accept (proj inbox, engines
              door, probe, undo door and settings door). Anyone else's text is
              ignored.
            '';
          };

          undo.datasets = mkOption {
            type = types.listOf types.str;
            default = [ ];
            example = [ "rpool/safe/home" "rpool/safe/data" ];
            description = ''
              ZFS datasets the Claude guard snapshots before anything deletes or
              rewrites files (see modules/undo.nix). Empty: no snapshots.
            '';
          };

          claude.manifest = mkOption {
            type = types.nullOr types.path;
            default = null;
            example = lib.literalExpression "./claude-code.json";
            description = ''
              A Claude Code release manifest (from downloads.claude.ai's release
              channel) to build instead of the version nixpkgs-unstable carries.
              burrow.updates keeps it at the newest release.
            '';
          };

          claude.package = mkOption {
            type = types.package;
            default = import ./engines/anthropic/package.nix {
              inherit inputs;
              inherit (config.burrow.claude) manifest;
              system = pkgs.stdenv.hostPlatform.system;
            };
            defaultText = lib.literalMD "Claude Code from burrow's nixpkgs-unstable";
            description = "The Claude Code build, here and in the agent sandboxes.";
          };

          claude.effort = mkOption {
            # What a settings file's effortLevel takes: Claude Code drops max
            # there, so it's no starting point.
            type = types.nullOr (types.enum [ "low" "medium" "high" "xhigh" ]);
            default = null;
            example = "high";
            description = ''
              How hard every Claude session and job thinks, here and in the
              agent sandboxes (Claude Code's `effortLevel`): where each one
              starts, which `/effort` can still move. null leaves each model's
              own default.
            '';
          };

          claude.codeMd = mkOption {
            type = types.lines;
            default = "";
            description = "Instructions only Claude Code can use, appended to its machine CLAUDE.md. Keep shared machine instructions in machineMd.";
          };
          claude.machineMd = mkOption {
            type = types.lines;
            default = "";
            description = ''
              Slim always-loaded machine instructions written to /etc/burrow/AGENTS.md
              for all engines (and /etc/claude-code/CLAUDE.md for Claude Code).
              Keep this short (box identity, authority/safety boundaries, and pointers);
              put detailed per-module operational manuals in referenceMd.
              burrow's modules fill in their sections at lib.mkOrder 600 to 1450;
              put an intro in lib.mkBefore (500) and an ending in lib.mkAfter (1500).
            '';
          };
          claude.referenceMd = mkOption {
            type = types.lines;
            default = "";
            description = ''
              On-demand machine operations reference written to /etc/burrow/machine-reference.md
              and linked from /etc/burrow/AGENTS.md. Modules add their detailed CLI and
              workflow runbooks here so everyday sessions stay slim.
            '';
          };

          evalReserve.enable = lib.mkEnableOption "trusted machine-wide evaluation reservation service (/run/burrow-eval/reserve.sock)" // {
            internal = true;
          };
        };

        config.environment.etc = {
          "burrow/AGENTS.md" = lib.mkIf (config.burrow.claude.machineMd != "") {
            mode = "0444";
            text = config.burrow.claude.machineMd;
          };
          "burrow/machine-reference.md" = lib.mkIf (config.burrow.claude.referenceMd != "") {
            mode = "0444";
            text = config.burrow.claude.referenceMd;
          };
        };

        # The projects' folder, made here and nowhere else: proj and the
        # steward work in it, whichever of them are on. It's the user's, so a
        # machine without that account (one that runs only burrow.ops, say)
        # has no folder to make.
        config.systemd.tmpfiles.rules = lib.optional (config.users.users ? ${config.burrow.user})
          "d ${config.burrow.projectsDir} 0755 ${config.burrow.user} ${config.users.users.${config.burrow.user}.group} -";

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
            ExecStart = "${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-process}/bin/burrow-eval-reserve /run/burrow-eval/reserve.sock /var/lib/burrow-eval";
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

        # tmux for the Claudes that run in one (the usage watcher's Claude
        # Code). Not tmux's usual build: that one moves each pane into a scope
        # of its own, which takes it out of its unit and out from under its
        # cgroup.
        config.burrow.tools.tmux = pkgs.tmux.overrideAttrs (old: {
          configureFlags = old.configureFlags ++ [ "--disable-cgroups" ];
        });

        # Marks folders trusted in the user's Claude Code config, for the
        # Claudes that start in one with nobody at their terminal to answer
        # its question about it (engines/anthropic/trust.sh).
        config.burrow.tools.claude-trust = pkgs.writeShellApplication {
          name = "claude-trust";
          runtimeInputs = [ pkgs.coreutils pkgs.findutils pkgs.jq ];
          text = builtins.readFile ./engines/anthropic/trust.sh;
        };

        # In the user's systemd manager, where proj jobs (claude-jobs.slice)
        # run. No limit of its own: the kernel shares memory out, and the jobs
        # are what it gives up first. A ceiling or a throttle here killed and
        # stalled Claudes on remi while memory sat free (10-30, 10-31).
        config.systemd.user.slices.claude.description = "Every Claude that runs on its own";

        # The git the machine and burrow's units run. curl 8.23 strips the
        # credentials from the URL it reports, and git 2.54 takes that for a
        # redirect and forgets them, so a clone with a token-only URL
        # (Renovate's) fails. git 2.54 also has a TOCTOU race in parallel
        # submodule cloning where a nested gitdir (a/b) can pass
        # validate_submodule_git_dir() before its sibling (a) writes HEAD,
        # flaking t7450-bad-git-dotfiles.sh test 48 (#1568). Drop each patch
        # once nixpkgs' git has it (it then stops applying). Here and not an
        # overlay: that would rebuild all that builds with git.
        config.programs.git.package = lib.mkDefault (pkgs.git.overrideAttrs (old: {
          patches = (old.patches or [ ]) ++ [
            ../patches/git-curl-effective-url.patch
            ../patches/git-submodule-parallel-gitdir.patch
          ];
        }));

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
      })
  ];
}
