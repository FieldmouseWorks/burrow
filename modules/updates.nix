# Staying current, top to bottom, without anyone asking.
#
#   - HOST-update: on each push to the flake's main (a merged PR) or to an
#     input it watches, and hourly for the ones that send no event (nixpkgs,
#     Claude Code), bump the flake's inputs and Claude Code, build, VM-test,
#     switch with the dead man's switch, health-check, confirm, push to main.
#     Breakage reverts itself and goes to a Claude job.
#   - Renovate: dependency PRs for every repo you own, merged on green CI
#     where conaryd doesn't land (docs/CANON.md, "Landing ownership");
#     renovate-sweep gives the stuck ones to a Claude job. A repo's push to
#     its default branch, or its Renovate PRs moving or finishing CI, start
#     both for that repo (burrow.events); all of them go hourly, for the
#     releases upstream that send no event.
#   - advisory-watch: new CVEs in what the box and its projects run, hourly,
#     each one handed to a Claude job the same hour.
#   - firmware-check: firmware on offer goes to the owner (flashing is theirs).
#   - rustup: the user's Rust toolchains, daily.
#
# Kernels get their own trial boot: burrow.switch.trialBoot.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.updates;
  inherit (config.burrow) prefix user stateDir tools;
  inherit (config.burrow.github) machineApp machineGh;
  account = config.users.users.${user};
  system = pkgs.stdenv.hostPlatform.system;
  update = "${prefix}-update";
  project = baseNameOf config.burrow.flake;
  # The origin's parts, as git reads a URL: scheme://[user@]host[:port]/path,
  # or scp-style [user@]host:path. Its host is compared as DNS compares one
  # (any case, a trailing dot or not) and its port only when it isn't the
  # scheme's default. OWNER/NAME, when the flake lives on GitHub over HTTPS or
  # SSH (either form), with or without .git and a trailing slash. An origin
  # whose host is github.com, or anything under it, and that isn't read here
  # is refused (the assertion below): a repo's train is never off only because
  # its URL was spelled another way.
  origin =
    let
      o = cfg.origin;
      url = builtins.match "([A-Za-z][A-Za-z0-9+.-]*)://([^/]*)(/(.*))?" o;
      scp = builtins.match "([^/:]*):(.*)" o;
      parts =
        if url != null then { scheme = lib.toLower (lib.elemAt url 0); authority = lib.elemAt url 1; path = toString (lib.elemAt url 3); }
        else if scp != null then { scheme = "scp"; authority = lib.elemAt scp 0; path = lib.elemAt scp 1; }
        else null;
      a = builtins.match "(([^@]*)@)?([^:]*)(:([0-9]*))?" parts.authority;
      host = lib.removeSuffix "." (lib.toLower (lib.elemAt a 2));
      user = lib.elemAt a 1;
      port = lib.elemAt a 4;
      default = { https = "443"; ssh = "22"; }.${parts.scheme} or null;
      name = builtins.match "([^/]+/[^/]+)" (lib.removeSuffix ".git" (lib.removeSuffix "/" parts.path));
      read = a != null && host == "github.com" && name != null
        && (port == null || port == default)
        && (if parts.scheme == "https" then user == null else builtins.elem parts.scheme [ "ssh" "scp" ] && user == "git");
    in {
      onGithub = parts != null && a != null && (host == "github.com" || lib.hasSuffix ".github.com" host);
      repo = if parts != null && read then lib.elemAt name 0 else null;
    };
  githubRepo = origin.repo;
  # Its PRs land through its merge train (burrow.autoland's `train`): then
  # nothing here pushes to its main, and what would goes up as a PR. GitHub
  # reads names whatever their case, so autoland's repos are matched that way.
  autoland = lib.attrByPath [ "burrow" "autoland" ] { } config;
  ledger = lib.attrByPath [ "burrow" "ledger" ] { } config;
  autolandRepo = lib.findFirst (n: githubRepo != null && lib.toLower n == lib.toLower githubRepo) null
    (lib.attrNames (autoland.repos or { }));
  train = cfg.enable && autolandRepo != null && (autoland.enable or false)
    && (autoland.repos.${autolandRepo}.train or false);

  # How long a run of HOST-update has to work in (seconds), what it waits
  # for heavy slots aside (crates/burrow-update's limit.rs).
  updateWorkFor = 4 * 3600;
  # Its handler's wake file, in its state dir: a run GitHub's rate limit
  # held off books itself there for when it lifts (crates/burrow-update's
  # train.rs), and burrow-events starts it then.
  updateWake = "${stateDir}/update-wake.json";

  vars = {
    HOST = config.networking.hostName;
    DIR = stateDir;
    CHANNEL = "nixos-${config.system.nixos.release}";
    BOOT = if config.burrow.switch.trialBoot.enable then "${prefix}-boot" else "";
    NOTIFY = "${prefix}-notify";
    # The autoland steward's commit status, which renovate-sweep doesn't count as CI.
    SETTLED = config.burrow.autoland.context or "review-settled";
  };

  # HOST-update (crates/burrow-update, whose config.rs says what each of
  # these is), with its config built in. What it runs as root it runs by
  # path; what it runs as the user (git, gh, nix, proj, Claude Code) goes
  # through runuser, on a PATH of its own.
  updateConfig = pkgs.writeText "update.json" (builtins.toJSON {
    inherit update user system project;
    host = vars.HOST;
    state = vars.DIR;
    work = "${config.burrow.scratchDir}/${update}";
    inherit (account) home uid group;
    runuser = "${pkgs.util-linux}/bin/runuser";
    path = lib.makeBinPath [ pkgs.coreutils config.programs.git.package config.nix.package machineGh tools.proj ]
      + ":/run/current-system/sw/bin";
    configuration = config.burrow.switch.configName;
    # burrow.cpu's slots, which the VM tests wait for where the machine has
    # them, ahead of other work.
    heavy = if config.burrow.cpu.enable then "${tools.heavy}/bin/heavy" else null;
    # Itself, unwrapped: what a VM test runs in its slot to look at main
    # once more before it starts.
    program = "${inputs.self.packages.${system}.burrow-update}/bin/burrow-update";
    app = if machineApp == null then null else machineApp.name;
    train = if train then {
      repo = githubRepo; branch = update; settled = vars.SETTLED;
      context = config.burrow.ledger.trainContext; steward = autoland.app.slug;
      # Its PR is how pipeline fixes reach the machine: first in the line.
      first = autoland.labels.first;
    } else null;
    covers = if cfg.trustTrainChecks
      && githubRepo != null
      && (ledger.enable or false)
      && (ledger.gateReuse.enable or false)
    then {
      cn = "${ledger.package}/bin/cn";
      config = "${ledger.gateReuse.configFile}";
      ledger = ledger.dir;
      repo = githubRepo;
    } else null;
    inherit (cfg) origin checks pins;
    flake = config.burrow.flake;
    owner = config.burrow.owner;
    manifest = cfg.claudeManifest;
    releases = "https://downloads.claude.ai/claude-code-releases";
    within = cfg.confirmWithin;
    switchState = "/run/${prefix}-switch";
    currentSystem = "/run/current-system";
    lock = "/run/${update}.lock";
    wake = updateWake;
    timers = [ "burrow-events-catch-up.timer" ] ++ lib.optional (tools ? boot) "${tools.boot.meta.mainProgram}-trial.timer";
    tools = {
      sudo = "${config.security.wrapperDir}/sudo";
      switch = lib.getExe tools.switch;
      confirm = lib.getExe tools.confirm;
      boot = if tools ? boot then lib.getExe tools.boot else null;
      # After activation, compare with the health runner and required checks
      # of the system now live, rather than this updater's old store closure.
      health = cfg.healthRunner;
      notify = lib.getExe tools.notify;
      vulnix = lib.getExe pkgs.vulnix;
      curl = lib.getExe pkgs.curl;
      install = "${pkgs.coreutils}/bin/install";
      logger = "${config.systemd.package}/bin/systemd-cat";
      systemctl = "${config.systemd.package}/bin/systemctl";
    };
  });
  updateTool = pkgs.runCommand update {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = update;
  } ''
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-update}/bin/burrow-update $out/bin/${update} \
      --add-flags ${updateConfig}
  '';
  # advisory-watch (crates/burrow-deps), with what a pass is told built in.
  advisoryConfig = pkgs.writeText "advisory-watch.json" (builtins.toJSON {
    state = "${stateDir}/advisories";
    src = config.burrow.projectsDir;
    inherit user project system train;
    host = config.networking.hostName;
    channel = vars.CHANNEL;
    inherit update;
    flake = config.burrow.flake;
    owner = config.burrow.owner;
    notify = vars.NOTIFY;
    boot = if vars.BOOT == "" then null else vars.BOOT;
    inherit (cfg) checks;
    app = if machineApp == null then null else machineApp.name;
    notAffected = cfg.advisories.notAffected;
    # CISA's own copy on GitHub second: cisa.gov refuses some hosting
    # providers' addresses.
    kev = [
      "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json"
      "https://raw.githubusercontent.com/cisagov/kev-data/develop/known_exploited_vulnerabilities.json"
    ];
    tools = {
      sudo = "${config.security.wrapperDir}/sudo";
      runuser = "${pkgs.util-linux}/bin/runuser";
      nixStore = "${config.nix.package}/bin/nix-store";
      vulnix = lib.getExe pkgs.vulnix;
      osvScanner = lib.getExe pkgs.osv-scanner;
      cargo = "${pkgs.cargo}/bin/cargo";
      proj = "${tools.proj}/bin/proj";
    };
  });
  # Built only when advisory-watch reads its config: a notAffected entry
  # with a version in its name, no CVEs or no reason fails the build.
  advisoryWatch = pkgs.runCommand "advisory-watch" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "advisory-watch";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-deps}/bin/advisory-watch \
      $out/bin/advisory-watch --add-flags ${advisoryConfig}
    $out/bin/advisory-watch not-affected >/dev/null
  '';
  # firmware-check (crates/burrow-ops), with its config built in.
  firmwareConfig = pkgs.writeText "firmware.json" (builtins.toJSON {
    name = "firmware-check";
    host = vars.HOST;
    offered = "${stateDir}/firmware-offered";
    inherit user project;
    app = if machineApp == null then null else machineApp.name;
    owner = config.burrow.owner;
    notify = vars.NOTIFY;
    inherit (cfg.firmware) reviewHints;
    cpuinfo = "/proc/cpuinfo";
    tools = {
      sudo = "${config.security.wrapperDir}/sudo";
      notify = lib.getExe tools.notify;
      fwupdmgr = lib.getExe' config.services.fwupd.package "fwupdmgr";
      dmidecode = lib.getExe' pkgs.dmidecode "dmidecode";
      nvme = lib.getExe' pkgs.nvme-cli "nvme";
      runuser = "${pkgs.util-linux}/bin/runuser";
      proj = "${tools.proj}/bin/proj";
    };
  });
  firmwareCheck = pkgs.runCommand "firmware-check" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "firmware-check";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-ops}/bin/burrow-firmware \
      $out/bin/firmware-check --add-flags ${firmwareConfig}
  '';

  online = {
    after = [ "network-online.target" ];
    wants = [ "network-online.target" ];
  };
in
{
  imports = [
    { key = "burrow/health"; imports = [ (import ./health.nix inputs) ]; }
    (import ./common.nix inputs)
    ./updates/pins.nix
    (import ./updates/renovate.nix inputs)
    (import ./updates/follow.nix inputs)
    { key = "burrow/cpu"; imports = [ (import ./cpu.nix inputs) ]; }
    { key = "burrow/notify"; imports = [ (import ./notify.nix inputs) ]; }
    { key = "burrow/switch"; imports = [ (import ./switch.nix inputs) ]; }
    { key = "burrow/proj"; imports = [ (import ./proj.nix inputs) ]; }
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
    { key = "burrow/github"; imports = [ (import ./github.nix inputs) ]; }
  ];

  options.burrow.updates = {
    enable = lib.mkEnableOption "HOST-update and the rest of the update pipeline";

    repo = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      readOnly = true;
      default = githubRepo;
      defaultText = lib.literalMD "OWNER/NAME of `origin`, when it's on GitHub";
      description = "The flake's repo on GitHub (OWNER/NAME); null when `origin` isn't there.";
    };

    origin = lib.mkOption {
      type = lib.types.str;
      example = "https://github.com/sam/homelab";
      description = ''
        Where the machine's flake lives (git URL; on GitHub, any of the forms
        GitHub gives: HTTPS, `git@github.com:` or `ssh://`). HOST-update
        deploys its main branch and pushes the bumps it tested back there, with
        the user's git login: as a PR from its own branch, HOST-update, when
        the repo's PRs land through its merge train (`throughTrain`).
      '';
    };

    throughTrain = lib.mkOption {
      type = lib.types.bool;
      readOnly = true;
      default = train;
      defaultText = lib.literalMD "whether `origin`'s repo has `train` on in burrow.autoland.repos";
      description = ''
        Whether the flake's main moves only through its merge train, so
        nothing on the machine pushes to it: what would goes up as a PR.
      '';
    };

    checks = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "rehearsal" ];
      description = ''
        The flake's checks (VM tests) an update must pass before it goes live.
        A test that fails and then passes on the same tree counts as flaky: the
        update goes ahead and a Claude job fixes the test. One that fails on
        main as well holds updates back unless they fix a CVSS 7+ vulnerability
        in what runs now; those go live under the switch and health check.
      '';
    };

    trustTrainChecks = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Ask `cn gate-reuse covers` whether the merge train already attested a
        passing gate covering the configured VM checks on the exact tree,
        skipping covered checks before switching (burrow#1686). Off by default;
        turn on only once no local user can plant a VM test output in the Nix
        store and burrow.ledger.gateReuse is enabled for the flake's repo.
      '';
    };

    confirmWithin = lib.mkOption {
      type = lib.types.str;
      default = "15min";
      description = "The dead man's switch window for an update (it health-checks for up to 3 minutes in it).";
    };

    watch = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = lib.optional (githubRepo != null) githubRepo;
      defaultText = lib.literalExpression "[ OWNER/NAME of origin, when it's on GitHub ]";
      example = [ "sam/homelab" "sam/burrow" ];
      description = ''
        GitHub repos whose pushes to their default branch start HOST-update
        (burrow.events, which needs their webhooks, as autoland keeps them):
        the flake's own, so a merged PR goes live at once, and the inputs
        that live on GitHub. Everything else (nixpkgs, Claude Code) it looks
        for hourly, in burrow-events' catch-up.
      '';
    };

    claudeManifest = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "claude-code.json";
      description = ''
        burrow.claude.manifest's path inside the flake's checkout. HOST-update
        bumps it to Claude Code's newest release along with the flake inputs.
        null: Claude Code comes with nixpkgs-unstable.
      '';
    };

    advisories.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "advisory-watch: new CVEs (CISA KEV, vulnix, osv-scanner) go to Claude jobs, hourly.";
    };

    advisories.notAffected = lib.mkOption {
      type = lib.types.listOf (lib.types.submodule {
        options = {
          package = lib.mkOption {
            type = lib.types.str;
            example = "gizmo";
            description = ''
              The package's name as vulnix reads it from a store path, without
              its version: letters, digits, `_`, `.` and `-`, and no `-` before
              a digit (vulnix reads what follows as the version).
            '';
          };
          cves = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            example = [ "CVE-2099-0001" ];
            description = "The CVEs (CVE-YYYY-NNNN) that are another product's; at least one.";
          };
          reason = lib.mkOption {
            type = lib.types.str;
            example = "a web app's plugin that shares the name";
            description = "Why they're another product's, not this package's.";
          };
        };
      });
      default = [ ];
      example = lib.literalExpression ''
        [ { package = "gizmo"; cves = [ "CVE-2099-0001" ]; reason = "a web app's plugin that shares the name"; } ]
      '';
      description = ''
        What vulnix matches on a package's name alone and is another product's
        (a plugin, a library in another language, that shares the name),
        handed to vulnix as its whitelist so no version of the package brings
        it back to a job (crates/burrow-deps/src/advisory_watch/not_affected.rs). Only a
        verdict that holds for the name belongs here: one that holds for a
        version (fixed in it, affected but below the bar) must be judged again
        when the version moves. advisory-watch refuses an entry with a version
        in its name, no CVEs or no reason, and the build with it.
      '';
    };

    firmware = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "firmware-check: what fwupd offers goes to the owner daily, plus a monthly Claude review.";
      };
      reviewHints = lib.mkOption {
        type = lib.types.str;
        default = "the board vendor's support page, the NVMe vendor's, Intel's or AMD's security advisories for the ME or PSP and microcode";
        example = "Gigabyte's page for the board, Samsung's for the 990 PRO, AMD's advisories for the PSP and microcode";
        description = "Where the monthly review should look for firmware LVFS doesn't carry.";
      };
    };

    rustup.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "`rustup update` daily for the user, when they have toolchains in ~/.rustup.";
    };
  };

  config = lib.mkMerge [
  (lib.mkIf cfg.enable (lib.mkMerge [
    {
      assertions = [
        {
          assertion = (cfg.claudeManifest == null) == (config.burrow.claude.manifest == null);
          message = "Set burrow.updates.claudeManifest and burrow.claude.manifest together (the same file).";
        }
        {
          assertion = origin.onGithub -> githubRepo != null;
          message = "burrow.updates.origin (${cfg.origin}) is on GitHub, but not as https://github.com/OWNER/NAME, git@github.com:OWNER/NAME or ssh://git@github.com/OWNER/NAME, so which repo it is (and whether its PRs land through a train) can't be read.";
        }
        {
          assertion = cfg.trustTrainChecks -> (githubRepo != null && (ledger.enable or false) && (ledger.gateReuse.enable or false));
          message = "burrow.updates.trustTrainChecks needs burrow.updates.origin on GitHub and burrow.ledger.gateReuse enabled.";
        }
      ];

      # It deploys through the switch, hands problems to proj jobs and tells
      # the owner through notify.
      burrow.switch.enable = true;
      burrow.proj.enable = true;
      burrow.notify.enable = true;

      # The update pipeline's own checks; the host's are HOST-health's own
      # (health.nix), installed with updates off too.
      burrow.updates.health = lib.mapAttrs (_: lib.mkDefault) ({
        proj-config = let proj = "${config.burrow.tools.proj}/bin/proj"; in ''
          if [ "$(id -un)" = ${user} ]; then ${proj} check-config
          else runuser -u ${user} -- env HOME=${account.home} ${proj} check-config; fi
        '';
      } // lib.optionalAttrs config.burrow.events.enable {
        # What starts every handler's pass: required while the train layer is
        # on, and the switch daemon itself must stay up at every level.
        events = let
          settings = "${config.burrow.settings.command} ${config.burrow.settings.file}";
        in ''
          systemctl -q is-active burrow-pipeline.service || exit 1
          status=$(${settings} pipeline status) || exit 1
          layers=''${status##*$'\n'}
          case "$layers" in
            "Layers: train on,"*) systemctl -q is-active burrow-events.service ;;
            "Layers: train off,"*) ;;
            *) exit 1 ;;
          esac
        '';
      } // lib.optionalAttrs (config.burrow.claude.enable or false) {
        # As the user, the way the operator runs it (runuser is root's only).
        claude = ''
          if [ "$(id -un)" = ${user} ]; then claude --version
          else runuser -u ${user} -- env HOME=${account.home} claude --version; fi
        '';
        # Whether Claude Code can authenticate: a live reading of its usage
        # meter, which only an answer from its endpoint is (burrow-claude-login,
        # of crates/burrow-engine-anthropic; no model call, and the token never
        # leaves Claude Code). An expired login fails every job turn at once,
        # so this names it rather than its symptoms. The probe says why it
        # failed, and alone knows whether that takes logging in again.
        claude-login = let
          probe = "${inputs.self.packages.${system}.burrow-engine-anthropic}/bin/burrow-claude-login";
          claude = lib.getExe' config.burrow.claude.package "claude";
        in ''
          if [ "$(id -un)" = ${user} ]; then ${probe} ${claude} ${user}
          else runuser -u ${user} -- env HOME=${account.home} ${probe} ${claude} ${user}; fi
        '';
      });

      environment.systemPackages = [ updateTool tools.health ];
      burrow.tools.update = updateTool;

      # VM tests run in the Nix build sandbox, as nixbld users; let them at KVM.
      services.udev.extraRules = ''
        KERNEL=="kvm", GROUP="kvm", MODE="0666"
      '';

      systemd.services.${update} = {
        # Automatic runs belong to the train layer so lowering the pipeline
        # stops an in-flight run and blocks queued starts; the hand-run
        # HOST-update command stays essential.
        burrow.pipeline.layer = "train";
        after = online.after ++ lib.optionals config.burrow.evalReserve.enable [ "burrow-eval-reserve.service" ];
        wants = online.wants ++ lib.optionals config.burrow.evalReserve.enable [ "burrow-eval-reserve.service" ];
        description = "Update the system: bump, build, test, switch, confirm";
        # Its own switch must not stop it halfway.
        restartIfChanged = false;
        # The system's tools, on the PATH of what it runs as root: the switch,
        # and the activation that runs.
        path = [ "/run/current-system/sw" ];
        environment.BURROW_UPDATE_WORK_LIMIT = toString updateWorkFor;
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${updateTool}/bin/${update}";
          # A tree whose VM test or activation failed is a verdict (crates/burrow-update's
          # VERDICT), kept as the unit's success: burrow-events would retry a failed
          # unit on the same trees, and burrow-units hand it to a second job.
          SuccessExitStatus = "3";
          # The run keeps its own limit, and is killed (SIGKILL) past it:
          # systemd forgets an extended timeout at each daemon-reload, the
          # run's own switch's included (tests/update-limit.nix).
          TimeoutStartSec = "infinity";
          # Bound stopping an in-flight run when lowering the pipeline below train.
          TimeoutStopSec = "30s";
          Nice = 10;
        };
      };
      # A push to the flake's main or a watched input's default branch starts
      # a run within seconds; burrow-events' catch-up starts one when it
      # starts and hourly, for upstreams that send no event.
      burrow.events.handlers.update = {
        events = [ "push" ];
        unit = update;
        perRepo = false;
        repos = cfg.watch;
        pushes = "default";
        wake = updateWake;
      };

      systemd.tmpfiles.settings.burrow = {
        ${stateDir}.d = { mode = "0755"; user = "root"; group = "root"; };
        ${config.burrow.scratchDir}.d = { mode = "0755"; inherit user; group = account.group; };
      };

      burrow.claude.referenceMd = lib.mkOrder 950 (''
        ## Updates

        ${config.networking.hostName} keeps itself current; nobody runs updates by hand.

        - `${update}` (on each push to main or a watched input, and hourly) bumps every flake input${lib.optionalString (cfg.claudeManifest != null) " and Claude Code"},
          ${if train then "builds and runs the VM tests, then puts it up as a PR from its branch `${update}`, which the merge train lands (while that's open it brings in nothing newer, unless a check fails on it, a finding on it is left open or it stops merging into main: then a fresh bump replaces its head). A bump is never switched to before it lands: only main goes live, so a pin goes live after it lands, like any other change" else "builds, runs the VM tests, switches, checks health, confirms and pushes to main"}.
          It deploys main, so a merged PR goes live the same way, switched with the dead man's switch and a health check. It
          holds off while a switch is pending or while ${config.networking.hostName} runs changes that
          aren't on main, so ${if train then "put what you switch to up as a PR: only the merge train moves main" else "commit and push what you switch to"}.
        - `${update} status` says what the last run did. When ${config.burrow.owner} asks how
          updates are going, start there${lib.optionalString (vars.BOOT != "") ", plus `${vars.BOOT} status`"}.
      '' + lib.optionalString cfg.renovate.enable ''
        - Renovate opens dependency PRs in every repo, and merges them where
          conaryd doesn't land (where it does, conaryd lands them); renovate-sweep
          hands the stuck ones to Claude jobs.
      '' + lib.optionalString cfg.advisories.enable ''
        - advisory-watch hands new CVEs to Claude jobs. Jobs from it show up in
          `proj status`.
      '' + ''
        - Things ${config.burrow.owner} must know go to ${if config.burrow.notify.repo == null then "the journal" else "issues labelled `${config.burrow.notify.label}` in ${config.burrow.notify.repo}"}
          (`${vars.NOTIFY}`).${lib.optionalString cfg.firmware.enable " Flashing firmware stays their call."}
      '');
    }

    (lib.mkIf cfg.advisories.enable {
      environment.systemPackages = [ advisoryWatch pkgs.vulnix pkgs.osv-scanner ];
      systemd.services.advisory-watch = online // {
        burrow.pipeline.layer = "jobs";
        description = "Look for new vulnerabilities in what the system and its projects run";
        # A switch leaves a running one be (see burrow.switch's check).
        restartIfChanged = false;
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${advisoryWatch}/bin/advisory-watch";
          TimeoutStartSec = "1h";
          Nice = 10;
        };
      };
      burrow.timerReason.advisory-watch = "advisories are published elsewhere, with no event that reaches this machine";
      systemd.timers.advisory-watch = {
        burrow.pipeline.layer = "jobs";
        wantedBy = [ "timers.target" ];
        timerConfig = {
          OnBootSec = "20min";
          OnCalendar = "hourly";
          RandomizedDelaySec = "10min";
        };
      };
    })

    (lib.mkIf cfg.firmware.enable {
      environment.systemPackages = [ firmwareCheck ];
      services.fwupd.enable = true;
      systemd.services.firmware-check = online // {
        burrow.pipeline.layer = "essential";
        description = "Look for firmware updates (installing them is the owner's call)";
        serviceConfig = {
          Type = "oneshot";
          ExecStart = lib.getExe firmwareCheck;
        };
      };
      burrow.timerReason.firmware-check = "vendors publish firmware with no event that reaches this machine";
      systemd.timers.firmware-check = {
        burrow.pipeline.layer = "essential";
        wantedBy = [ "timers.target" ];
        timerConfig = {
          OnCalendar = "daily";
          Persistent = true;
          RandomizedDelaySec = "1h";
        };
      };
      systemd.services.firmware-review = {
        burrow.pipeline.layer = "jobs";
        description = "Monthly look at vendor firmware that LVFS doesn't carry";
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${lib.getExe firmwareCheck} --review";
        };
      };
      burrow.timerReason.firmware-review = "a review of what the daily check found, on a day the owner chose";
      systemd.timers.firmware-review = {
        burrow.pipeline.layer = "jobs";
        wantedBy = [ "timers.target" ];
        timerConfig = {
          OnCalendar = "monthly";
          Persistent = true;
        };
      };
    })

    (lib.mkIf cfg.rustup.enable {
      # Rust toolchains live in ~/.rustup, outside Nix; keep them current.
      systemd.services.rustup-update = online // {
        burrow.pipeline.layer = "jobs";
        description = "rustup update";
        unitConfig.ConditionPathIsDirectory = "${account.home}/.rustup/toolchains";
        path = [ pkgs.rustup ];
        serviceConfig = {
          Type = "oneshot";
          User = user;
          ExecStart = "${pkgs.rustup}/bin/rustup update";
          Nice = 10;
          TimeoutStopSec = "30s";
        };
      };
      burrow.timerReason.rustup-update = "rustup publishes toolchains upstream with no event that reaches this machine";
      systemd.timers.rustup-update = {
        burrow.pipeline.layer = "jobs";
        wantedBy = [ "timers.target" ];
        timerConfig = {
          OnCalendar = "daily";
          Persistent = true;
          RandomizedDelaySec = "1h";
        };
      };
    })
  ]))
  ];
}
