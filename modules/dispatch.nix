# dispatch: what every PR waits on together, the machine's Actions runners and
# its deploy, keeps moving (crates/burrow-dispatch). The steward sees to each
# PR and the stall watchdog to each wait past its deadline; the dispatcher
# restarts a runner that has stopped taking the jobs queued for it, starts a
# runner fresh for one job for each job that asks for one (dispatch/fresh.nix),
# cancels a push run on a default branch that a later one has made moot before
# it starts, and watches what the machine hasn't put live yet. Cancelling takes
# Actions: read and write on the machinery's App (or the user's own gh
# login, without one). What it waits on is one of the
# watchdog's sources, so a move that didn't help goes up the watchdog's ladder
# like any other stall. It's a burrow-events handler: a runner repo's job
# events, a watched repo's push, HOST-update starting and ending, and its own
# wake-ups start its passes. No timer.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.dispatch;
  inherit (lib) mkOption types;
  inherit (config.burrow) user prefix;
  inherit (cfg) dir;
  updates = config.burrow.updates.enable or false;
  update = "${prefix}-update";
  kick = "${config.burrow.events.kick}/dispatch";
  # Seconds burrow-events holds the handler's passes apart. A pass reads
  # every runner repo's live runs and their jobs, some fifteen calls, and a
  # busy repo's job events come seconds apart: one every two minutes at most
  # keeps it to a few hundred calls an hour, out of the hourly budget the
  # machinery's App shares with Renovate and the rest.
  gap = 120;
  # The gap a runner's wait allows for: the handler's as it ends up, which a
  # machine may override. One that turns the handlers off runs no passes,
  # and its settings still evaluate.
  passGap = config.burrow.events.handlers.dispatch.gap or gap;

  # The commit of each watched input the running system was built from, as
  # the flake's flake.lock pins it (one that follows another's isn't a repo
  # of its own). The flake's own repo is compared at the commit of main
  # HOST-update last found in what runs (its live.json), which a pass reads
  # as it starts: its own rev in here would make a build from a dirty tree
  # and the same tree committed two systems, and HOST-update would hold on
  # the one it couldn't match.
  flakeInputs = config.burrow.switch.flakeInputs;
  # Read where it is: a flake given as a path (a checkout) isn't copied to
  # the store, which a read-only evaluation (`nix flake check --no-build`)
  # can't do.
  lock = lib.importJSON (flakeInputs.self.outPath + "/flake.lock");
  lockedRepo = import ../lib/locked-repo.nix { inherit lib; };
  same = a: b: a != null && lib.toLower a == lib.toLower b;
  roots = lib.filterAttrs (_: lib.isString) lock.nodes.${lock.root}.inputs;
  # The flake's input that is the repo, by the name the flake gives it.
  inputOf = repo: lib.findFirst (name: same (lockedRepo (lock.nodes.${roots.${name}}.locked or { })) repo) null (lib.attrNames roots);
  runningOf = repo: let name = inputOf repo; in if name == null then null else flakeInputs.${name}.rev or null;
  # One the flake itself holds at a commit (its input names a `rev`, as the
  # lock's `original` keeps it): HOST-update's bump leaves it there, so what
  # its default branch has since isn't on its way live, and no run of
  # HOST-update could bring it. It's held until the flake lets go, which
  # `status` says; it isn't a wait.
  heldOf = repo: (lock.nodes.${roots.${inputOf repo}}.original or { }) ? rev;
  own = lib.findFirst (same config.burrow.updates.repo) null config.burrow.updates.watch;
  locked = lib.filter (r: !same config.burrow.updates.repo r && runningOf r != null) config.burrow.updates.watch;
  held = lib.filter heldOf locked;
  pinned = lib.subtractLists held locked;
  watched = lib.optional (own != null) own ++ pinned;
  deploying = updates && flakeInputs ? self;

  # GitHub's labels for this machine's runners, but for their own: what
  # config.sh gives every one unless it's told not to.
  arch = let p = pkgs.stdenv.hostPlatform; in
    if p.isx86_64 then "X64" else if p.isAarch64 then "ARM64" else if p.isAarch32 then "ARM"
    else throw "burrow.dispatch: GitHub's runners don't run on ${p.system}";

  configFile = pkgs.writeText "burrow-dispatch.json" (builtins.toJSON cfg.settings);
  # The command, with this machine's config, so anyone can ask for its status
  # from any shell.
  dispatch = pkgs.writeShellScriptBin "burrow-dispatch" ''
    export DISPATCH_CONFIG=''${DISPATCH_CONFIG:-${configFile}}
    exec ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-dispatch}/bin/burrow-dispatch "$@"
  '';
  kickScript = pkgs.writeShellScript "burrow-dispatch-kick" ''
    ${pkgs.curl}/bin/curl -fsS -m 10 -d "" ${kick} >/dev/null || echo "couldn't kick dispatch" >&2
  '';
in
{
  imports = [
    (import ./common.nix inputs)
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
    { key = "burrow/github"; imports = [ (import ./github.nix inputs) ]; }
    { key = "burrow/switch"; imports = [ (import ./switch.nix inputs) ]; }
    { key = "burrow/watchdog/sources"; imports = [ ./watchdog/sources.nix ]; }
    ./dispatch/fresh.nix
  ];

  options.burrow.dispatch = {
    enable = lib.mkEnableOption ''
      the pipeline dispatcher: a runner that has stopped taking the jobs
      queued for it is restarted, a push run a later one has made moot is
      cancelled before it starts, and what the machine hasn't put live yet
      is watched, as stall watchdog sources
    '';

    dir = mkOption {
      type = types.str;
      default = "${config.burrow.stateDir}/dispatch";
      defaultText = lib.literalExpression ''"''${config.burrow.stateDir}/dispatch"'';
      readOnly = true;
      description = "Its state, its watch file and its wake-ups.";
    };

    runners = mkOption {
      default = { };
      example = { ci-runner = { repo = "sam/homelab"; labels = [ "homelab" ]; }; };
      description = ''
        The machine's self-hosted Actions runners, by unit: the repo each
        takes jobs for, and the labels it was registered with. A job only it
        could take, queued while it sits idle, is what it watches.
      '';
      type = types.attrsOf (types.submodule {
        options = {
          repo = mkOption {
            type = types.str;
            description = "OWNER/REPO.";
          };
          labels = mkOption {
            type = types.listOf types.str;
            description = "Its own labels, as `config.sh --labels` registered them.";
          };
          defaultLabels = mkOption {
            type = types.bool;
            default = true;
            description = ''
              Whether it has GitHub's default labels too (self-hosted, Linux
              and the machine's architecture): false for one registered with
              `config.sh --no-default-labels`.
            '';
          };
          registration = mkOption {
            type = types.nullOr types.str;
            default = null;
            example = "/var/lib/ci/runner/.runner";
            description = ''
              Its `.runner`, as `config.sh` wrote it. With it, a runner whose
              registration GitHub has deleted (one GitHub's list of runners
              where it was registered no longer has) is told apart from an
              idle one: it's never restarted, its wait says its registration
              is gone, and it and the path unit of its own name that starts
              it again (`UNIT.path`) are stopped, since it exits as it starts
              and loops. It's registered again by hand. Reading that list takes
              Administration: read on the repo (an organization's runner:
              Self-hosted runners: read) on the machinery's App.
            '';
          };
        };
      });
    };

    privateOwners = mkOption {
      type = types.listOf types.str;
      default = if config.burrow.autoland.enable or false then config.burrow.autoland.owners else [ ];
      defaultText = lib.literalExpression "burrow.autoland.owners, when autoland is enabled";
      description = "Owners whose private repositories get repo-scoped one-job runners automatically, using the steward App's Administration: write permission. Requires fresh.enable.";
    };

    settings = mkOption {
      type = types.attrs;
      internal = true;
      readOnly = true;
      default = {
        stateDir = dir;
        inherit (config.burrow.events) kick;
        watchdog = if config.burrow.watchdog.enable or false then "watchdog" else null;
        handler = "dispatch";
        runners = lib.mapAttrs (_: r: {
          inherit (r) repo registration;
          labels = lib.optionals r.defaultLabels [ "self-hosted" "Linux" arch ] ++ r.labels;
        }) cfg.runners;
        quiet = cfg.quietMinutes * 60;
        gap = passGap;
        deploy = if !deploying then null else {
          unit = update;
          handler = "update";
          status = "${config.burrow.stateDir}/status.json";
          logs = "${config.burrow.stateDir}/logs";
          inherit own;
          live = "${config.burrow.stateDir}/live.json";
          running = lib.genAttrs pinned runningOf;
          held = lib.genAttrs held runningOf;
          after = cfg.deploy.afterMinutes * 60;
          run = cfg.deploy.runMinutes * 60;
          ride = cfg.deploy.rideMinutes * 60;
        };
        switch = if config.burrow.switch.enable or false
          then { state = "/run/${prefix}-switch"; revert = "${prefix}-revert"; } else null;
        private = if !cfg.fresh.enable || cfg.privateOwners == [ ] then null else {
          owners = cfg.privateOwners;
          gh = "${pkgs.gh}/bin/gh";
          app = config.burrow.autoland.app.id;
        };
        fresh = if !cfg.fresh.enable then null else {
          inherit (cfg.fresh) owner group repos label prefix most idle template configs;
        };
      };
      description = "What burrow-dispatch reads (DISPATCH_CONFIG), as this machine has it.";
    };

    quietMinutes = mkOption {
      type = types.ints.positive;
      default = 5;
      description = ''
        How long a runner may sit idle with jobs queued for it before it's
        restarted: one that has lost its connection to GitHub takes nothing
        until then. Its wait goes to the watchdog after two restarts' worth.
      '';
    };

    deploy = {
      afterMinutes = mkOption {
        type = types.ints.positive;
        default = 30;
        description = ''
          How long a commit on a repo HOST-update watches (burrow.updates.watch)
          may wait to go live before it's a stall: the watchdog kicks
          HOST-update, then hands it to a Claude job. A run of HOST-update
          at work isn't one, whether it has the commit or started before it.
        '';
      };
      runMinutes = mkOption {
        type = types.ints.positive;
        default = 90;
        description = ''
          How long a run of HOST-update a commit waits on or behind may go without
          writing to its logs (a build's or a VM test's output) before that's
          a stall: a long build is a run at work, one gone quiet isn't.
        '';
      };
      rideMinutes = mkOption {
        type = types.ints.positive;
        default = 300;
        description = ''
          How long a commit may wait while HOST-update's own open PR is ahead of
          it: it brings in nothing newer until that lands, and the steward
          already watches that PR.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable (lib.mkMerge [ {
    environment.systemPackages = [ dispatch ];

    burrow.events.handlers.dispatch = {
      # A runner repo's jobs queued, started and done; a watched repo's main
      # moving.
      events = [ "workflow_job" "push" "repository" ];
      repos = if cfg.fresh.enable && cfg.privateOwners != [ ] then null else lib.unique (lib.mapAttrsToList (_: r: r.repo) cfg.runners
        ++ lib.optionals cfg.fresh.enable cfg.fresh.repos ++ lib.optionals deploying watched);
      pushes = "default";
      perRepo = false;
      inherit gap;
      unit = "burrow-dispatch";
      wake = "${dir}/wake.json";
    };
    systemd.services.burrow-dispatch = {
      burrow.pipeline.layer = "essential";
      description = "burrow-dispatch: keep the runners and the deploy every PR waits on moving";
      # gh as the machinery's App, or the user's own login without one.
      path = [ config.burrow.github.machineGh config.systemd.package ];
      serviceConfig = {
        Type = "oneshot";
        # The watch files it reads are the user's, and so is the stall
        # watchdog that reads its own.
        User = user;
        ExecStart = "${dispatch}/bin/burrow-dispatch";
        TimeoutStartSec = "5min";
        LoadCredential = lib.optionals (cfg.fresh.enable && cfg.privateOwners != [ ]) [
          "app-key:${config.burrow.autoland.app.keyFile}"
        ];
      };
    };
    systemd.tmpfiles.settings.burrow.${dir}.d = { mode = "0755"; inherit user; group = config.users.users.${user}.group; };

    # It restarts and starts the runners, and stops one GitHub has deleted
    # the registration of, with the path unit that starts it again, and
    # nothing else.
    security.polkit.enable = true;
    security.polkit.extraConfig = ''
      polkit.addRule(function(action, subject) {
        if (action.id != "org.freedesktop.systemd1.manage-units" || subject.user != "${user}") return polkit.Result.NOT_HANDLED;
        var verb = action.lookup("verb");
        var unit = action.lookup("unit");
        var units = ${builtins.toJSON (map (u: "${u}.service") (lib.attrNames cfg.runners))};
        var paths = ${builtins.toJSON (map (u: "${u}.path") (lib.attrNames (lib.filterAttrs (_: r: r.registration != null) cfg.runners)))};
        if ((verb == "restart" || verb == "start") && units.indexOf(unit) >= 0) return polkit.Result.YES;
        if (verb == "stop" && (units.indexOf(unit) >= 0 || paths.indexOf(unit) >= 0)) return polkit.Result.YES;
        return polkit.Result.NOT_HANDLED;
      });
    '';

    burrow.watchdog.sources.dispatch = {
      file = "${dir}/watch.json";
      about = "The pipeline dispatcher (burrow-dispatch)";
      look = "`burrow-dispatch status` shows each runner, the jobs queued for it and whether it's at one, each watched repo's commits not yet live, and the moves it has made; `journalctl -u burrow-dispatch`, `journalctl -u RUNNER` and `${update} status` say more.";
      kick = "dispatch";
      # It writes on every pass, and has one at least hourly (burrow-events'
      # catch-up).
      staleMinutes = 120;
    };

    burrow.claude.referenceMd = lib.mkOrder 1065 (''
      ## Runners and deploys

      `burrow-dispatch` restarts an Actions runner (${lib.concatStringsSep ", " (lib.attrNames cfg.runners)}) that sits idle
      with jobs queued for it, at most twice in six hours (one whose registration GitHub has deleted it never restarts: it stops it and
      its path unit, and its wait says to register it again); cancels a push run on a default branch that hasn't
      finished, started or not, once a later one of its workflow is live; and watches commits ${config.networking.hostName} hasn't put live yet.
      The waits go to the stall watchdog when they last. `burrow-dispatch status` shows what it sees and did.
      An input the flake holds at a `rev` isn't on its way live: status names it as held, and nothing waits on it.
    '' + lib.optionalString cfg.fresh.enable ''
      For each job queued that asks for `${cfg.fresh.label}`, it starts a runner registered for that one job,
      `${cfg.fresh.template}INSTANCE` (named `${cfg.fresh.prefix}INSTANCE`, ${toString cfg.fresh.most} at most), keeps ${toString cfg.fresh.idle}
      started and waiting for jobs to come, and stops any other left idle.
    '' + lib.optionalString (cfg.fresh.enable && cfg.privateOwners != [ ]) ''
      Private repos of ${lib.concatStringsSep ", " cfg.privateOwners} are discovered automatically.
      `burrow-dispatch status` reads the service's last timestamped snapshot; the App key stays in the service.
    '');
  } (lib.mkIf deploying {
    # HOST-update starting and ending moves what the deploy waits on.
    systemd.services.${update}.serviceConfig = {
      ExecStartPre = [ "-${kickScript}" ];
      ExecStopPost = [ "-${kickScript}" ];
    };
  }) ]);
}
