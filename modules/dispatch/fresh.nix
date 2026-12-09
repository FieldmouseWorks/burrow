# Runners started fresh for one job each (burrow-dispatch's fresh.rs): for a
# job whose evidence has to be the job's own. A runner that takes job after
# job runs each as the same user, so any job before one, such as one a PR's
# own workflow adds, can leave a process behind that reads the next job's
# OIDC token request credentials and asks for a token in its name, or read
# the runner's own credentials and take its jobs. Each of these is
# registered for one job (GitHub's JIT config, which the machinery's App
# asks for with the organization's Self-hosted runners permission, or the
# steward's Administration permission for a discovered private repo) and runs
# as a unit of its own, `burrow-fresh-runner@INSTANCE`, as a user and in a
# state directory nothing ran as or in before, removed when it stops. The
# dispatcher starts one for each job queued for their label that none idle
# is there to take, and stops one left idle. tests/fresh-runner.nix boots
# one.
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.dispatch.fresh;
  inherit (lib) mkOption types;
  inherit (config.burrow) user;
  inherit (cfg) template configs;
  state = lib.removeSuffix "@" template;
  # Its state directory by its real path. A DynamicUser's /var/lib/NAME is a
  # symlink into /var/lib/private, and a runner rooted at the symlink hands
  # its jobs a workspace path that isn't its own real one. git matches an
  # `includeIf.gitdir:` against the real path, so the credentials
  # actions/checkout includes that way never apply, and a private repo's
  # fetch asks for a password.
  root = "/var/lib/private/${state}/%i";
  start = pkgs.writeShellScript "burrow-fresh-runner" ''
    set -eu
    # The runner takes its arguments from ACTIONS_RUNNER_INPUT_* too, and
    # drops them from its environment before any job's step runs: on its
    # command line, the registration would be anyone's to read in /proc.
    ACTIONS_RUNNER_INPUT_JITCONFIG=$(<"$CREDENTIALS_DIRECTORY/jit")
    export ACTIONS_RUNNER_INPUT_JITCONFIG
    exec ${cfg.package}/bin/Runner.Listener run
  '';
  # Removes what it's given as root, from the host's mount namespace. A `+`
  # command still finds a DynamicUser's state an idmapped mount it can't
  # write (systemd 260, remi#438), and under a ProtectSystem the unit's /run
  # is read-only.
  remove = "+${pkgs.util-linux}/bin/nsenter -t 1 -m -- ${pkgs.coreutils}/bin/rm -rf";
in
{
  options.burrow.dispatch.fresh = {
    enable = lib.mkEnableOption ''
      runners started fresh for one job each, for the jobs that ask for
      their label: the machinery's App (burrow.github.machinery) needs the
      organization's Self-hosted runners permission, read and write, for
      org runners. Private repos of dispatch.privateOwners use the steward
      App's Administration: write permission and repo-scoped registration
    '';

    owner = mkOption {
      type = types.str;
      example = "sam-org";
      description = "The organization they're registered with. Only its repos' jobs reach them.";
    };

    group = mkOption {
      type = types.ints.positive;
      default = 1;
      description = "The organization's runner group they join: 1 is its Default group.";
    };

    repos = mkOption {
      type = types.listOf types.str;
      example = [ "sam-org/homelab" ];
      description = "OWNER/REPO, whose queued jobs the dispatcher reads for their label, and whose evidence counts these runners' results (burrow.ledger.freshRunners), as a discovered private repo's does when its trainFresh setting says so.";
    };

    label = mkOption {
      type = types.str;
      default = "fresh-${config.networking.hostName}";
      defaultText = lib.literalExpression ''"fresh-''${config.networking.hostName}"'';
      description = ''
        The one label each is registered with. A job that asks for it and
        nothing else (`runs-on: LABEL`) is theirs.
      '';
    };

    prefix = mkOption {
      type = types.str;
      readOnly = true;
      default = "${cfg.label}-";
      defaultText = lib.literalExpression ''"''${label}-"'';
      description = ''
        What each one's name starts with, then its instance. GitHub's record
        of a job names the runner that took it, so a check that a job ran on
        one of these asks for this: burrow.ledger hands it to Conary's train
        as CONARY_FRESH_RUNNERS.
      '';
    };

    most = mkOption {
      type = types.ints.positive;
      default = 2;
      description = "The most there are at once.";
    };

    idle = mkOption {
      type = types.ints.unsigned;
      default = 0;
      description = ''
        How many are kept started and waiting for a job before one is
        queued, among `most`. A job then starts within seconds, rather than
        after the dispatcher's next pass and a runner's start, each up to a
        couple of minutes. Each one kept is a runner process waiting, and
        one that was kept is still started fresh: nothing ran on it before
        its job.
      '';
    };

    package = mkOption {
      type = types.package;
      default = pkgs.github-runner;
      defaultText = lib.literalExpression "pkgs.github-runner";
      description = "The Actions runner.";
    };

    packages = mkOption {
      type = types.listOf types.package;
      default = [ ];
      description = "What their jobs find on PATH, beside git, Nix, the basics, the jq, gh and curl burrow's shared CI calls, and the system's packages.";
    };

    template = mkOption {
      type = types.str;
      internal = true;
      readOnly = true;
      default = "burrow-fresh-runner@";
      description = "Their unit's template: each one is TEMPLATEINSTANCE.service.";
    };

    configs = mkOption {
      type = types.str;
      internal = true;
      readOnly = true;
      default = "/run/burrow-fresh";
      description = "Where a JIT config waits for its unit to load it: the dispatcher's user's alone.";
    };
  };

  config = lib.mkIf (config.burrow.dispatch.enable && cfg.enable) {
    burrow.evalReserve.enable = true;
    assertions = [{
      assertion = cfg.idle <= cfg.most;
      message = "burrow.dispatch.fresh.idle (${toString cfg.idle}) is more than there may be at once (most, ${toString cfg.most}).";
    }];

    systemd.services.${template} = {
      burrow.pipeline.layer = "essential";
      description = "GitHub Actions runner %i, started fresh for one job";
      after = [ "network-online.target" "burrow-eval-reserve.service" ];
      wants = [ "network-online.target" "burrow-eval-reserve.service" ];
      # A switch never cuts a job short; the next one starts from the new
      # unit.
      restartIfChanged = false;
      stopIfChanged = false;
      # A failed one is gone too, not left loaded for the dispatcher to
      # count, or for a switch's health check to find newly failed.
      unitConfig.CollectMode = "inactive-or-failed";
      # The basics, and what burrow's shared CI (flake-check.yml) calls, the
      # job these are for: jq, gh and curl. Then what any job on the
      # machine finds: the system's packages, such as awk and the slots a
      # gate takes (heavy). Without them a gate here would fail, or run
      # outside the machine's slots.
      path = with pkgs; [ bash coreutils findutils gnugrep gnused gnutar gzip config.programs.git.package config.nix.package curl gh jq ] ++ cfg.packages
        ++ [ "/run/current-system/sw" ];
      environment = {
        RUNNER_ROOT = root;
        HOME = root;
        # Its jobs are CI someone waits on to merge: their heavy runs wait
        # in line ahead of ordinary ones (crates/burrow-heavy's line.rs),
        # and still behind --first and --all.
        HEAVY_DEFAULT_CLASS = "gate";
      };
      serviceConfig = {
        # Started once its runner is: its credential is loaded by then.
        Type = "exec";
        DynamicUser = true;
        StateDirectory = "${state}/%i";
        WorkingDirectory = root;
        # systemd mounts idmapped DynamicUser state directories noexec.
        # Jobs build and execute programs in this runner's workspace; opt
        # only its own state into execution, retaining the private UID and
        # mount plus the nosuid/nodev protections.
        ExecPaths = [ root ];
        # The dispatcher queues the start and leaves the file to the unit,
        # which removes it once its runner has it, or as it stops if it
        # never got that far.
        LoadCredential = "jit:${configs}/%i";
        ExecStart = start;
        ExecStartPost = "${remove} ${configs}/%i";
        # Nothing it leaves is any later job's.
        ExecStopPost = "${remove} ${configs}/%i ${root} /var/lib/${state}/%i";
        Restart = "no";
        KillMode = "control-group";
        # Past a cap the kernel kills a job's biggest process, which fails
        # that step, rather than the runner.
        OOMPolicy = "continue";
        NoNewPrivileges = true;
        ProtectHome = true;
        InaccessiblePaths = [ "-/data" ];
        PrivateTmp = true;
      };
    };

    systemd.tmpfiles.settings.burrow-fresh.${configs}.d = {
      mode = "0700";
      inherit user;
      group = config.users.users.${user}.group;
    };

    # The dispatcher starts and stops them, and nothing else.
    security.polkit.enable = true;
    security.polkit.extraConfig = ''
      polkit.addRule(function(action, subject) {
        if (action.id != "org.freedesktop.systemd1.manage-units" || subject.user != "${user}") return polkit.Result.NOT_HANDLED;
        var verb = action.lookup("verb");
        if (verb != "start" && verb != "stop") return polkit.Result.NOT_HANDLED;
        var unit = action.lookup("unit");
        return /^${template}([0-9]+-)?[0-9]+-[0-9]+\.service$/.test(unit) ? polkit.Result.YES : polkit.Result.NOT_HANDLED;
      });
    '';
  };
}
