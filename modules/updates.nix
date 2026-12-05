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
  # The App Renovate acts as (updates/renovate-identity.nix), and gh as it:
  # its own, which needn't be the machinery's, else the user's login.
  renovateApp = cfg.renovate.actor;
  renovateGh = if renovateApp == null then pkgs.gh else renovateApp.gh;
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
  # Every repo whose PRs land through its train: Renovate merges none there.
  trainRepos = lib.optionals (autoland.enable or false)
    (lib.attrNames (lib.filterAttrs (_: r: r.train or false) (autoland.repos or { })));

  # The longest a Renovate run goes on (seconds): renovate-sweep waits that
  # long after taking a refresh request back before a job may push.
  renovateRunFor = 2 * 3600;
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
    inherit (cfg) origin checks;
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
  # advisory-watch (crates/advisory-watch), with what a pass is told built in.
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
    makeBinaryWrapper ${inputs.self.packages.${system}.advisory-watch}/bin/advisory-watch \
      $out/bin/advisory-watch --add-flags ${advisoryConfig}
    $out/bin/advisory-watch not-affected >/dev/null
  '';
  # firmware-check (crates/burrow-firmware), with its config built in.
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
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-firmware}/bin/burrow-firmware \
      $out/bin/firmware-check --add-flags ${firmwareConfig}
  '';
  # What runs Renovate here is this one (updates/renovate-package.nix).
  renovatePackage = import ./updates/renovate-package.nix pkgs;
  # Every release age a Renovate config sets, its presets resolved by
  # Renovate's own code (updates/release-ages.mjs).
  releaseAges = pkgs.writeShellScriptBin "release-ages" ''
    exec ${lib.getExe pkgs.nodejs_24} ${./updates/release-ages.mjs} ${renovatePackage}
  '';
  # lock-age holds Cargo and npm refreshes to the longest age the machine's
  # policy and the repo's own config set, presets and all. It takes the
  # policy from the store, so the command Renovate runs has only the branch
  # the refresh is for, which Renovate fills in: a ref name has no spaces,
  # and one with anything but these characters isn't allowed to run
  # (crates/lock-age).
  lockAge = pkgs.writeShellScriptBin "lock-age" ''
    exec ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.lock-age}/bin/lock-age \
      ${pkgs.writeText "lock-age-policy.json" (builtins.toJSON renovatePolicy)} ${releaseAges}/bin/release-ages "$@"
  '';
  lockAgeCommand = "${lockAge}/bin/lock-age {{{baseBranch}}}";
  lockAgeAllowed = "^${lib.escapeRegex "${lockAge}/bin/lock-age"} [A-Za-z0-9._/+-]+$";
  # Cargo's and npm's lock file refreshes resolve to registry releases, with
  # no cutoff Renovate keeps (cargo has none; npm's --before is dropped
  # whenever it fails to resolve). lock-age holds them to the age itself:
  # each release a refresh brings in is taken back to one old enough, or the
  # refresh fails as an artifact error and doesn't merge (burrow#82). So
  # the stability check needn't wait for a timestamp they don't have. Last,
  # so no rule in settings undoes it.
  lockAgeRule = {
    matchUpdateTypes = [ "lockFileMaintenance" ];
    matchManagers = [ "cargo" "npm" ];
    minimumReleaseAgeBehaviour = "timestamp-optional";
    postUpgradeTasks = {
      commands = [ lockAgeCommand ];
      fileFilters = [ "**/Cargo.lock" "**/package-lock.json" ];
      executionMode = "branch";
    };
  };
  # Who lands each repo and its flow configs (autoland/{landing,shadow}.nix);
  # none without autoland.
  landingRecord = if autoland.enable or false then lib.attrByPath [ "burrow" "landing" "record" ] null config else null;
  flowConfigs = if autoland.enable or false then autoland.flowConfigs or null else null;
  flowRender = lib.optionals (autoland.enable or false) (autoland.flow.render or [ ]);
  # renovate-run (crates/burrow-renovate), with its config built in.
  renovateWake = "${cfg.renovate.dir}/wake.json";
  renovateRunConfig = pkgs.writeText "renovate-run.json" (builtins.toJSON {
    name = "renovate-run";
    runLock = cfg.renovate.runLock;
    runs = "${cfg.renovate.dir}/runs";
    # The renovate handler's: what GitHub's rate limit holds off is booked
    # again there for when it lifts.
    wake = renovateWake;
    app = if renovateApp == null then null else {
      inherit (renovateApp) env;
      inherit (cfg.renovate) owners;
      ghToken = "${tools.gh-token}/bin/gh-token";
    };
    # Renovate merges only where the record names the steward.
    landing = landingRecord;
    # Below `jobs` a run does nothing.
    pipeline = config.burrow.pipeline.file;
    # A full run as the user leaves out the repos it may not merge in.
    inherit (renovateSettings) autodiscoverFilter;
    tools = {
      gh = "${renovateGh}/bin/gh";
      renovate = "${renovatePackage}/bin/renovate";
      covers = "${coversTool}";
    };
  });
  renovateRun = pkgs.runCommand "renovate-run" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "renovate-run";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-renovate}/bin/burrow-renovate \
      $out/bin/renovate-run --add-flags ${renovateRunConfig}
  '';
  # renovate-sweep (crates/burrow-renovate), with its config built in.
  renovateSweepConfig = pkgs.writeText "renovate-sweep.json" (builtins.toJSON {
    name = "renovate-sweep";
    state = "${stateDir}/renovate-sweep";
    projects = config.burrow.projectsDir;
    owner = config.burrow.owner;
    settled = vars.SETTLED;
    # Nothing writes the steward's repos.json now it's gone (burrow#1310):
    # a repo conaryd doesn't hold is landed by nobody. N3 drops the reader.
    steward = null;
    landing = landingRecord;
    pipeline = config.burrow.pipeline.file;
    flow = flowConfigs;
    # The App the jobs it starts act as (proj run --app), and its bot as
    # GraphQL names it: none without burrow.github.machinery.
    app = if machineApp == null then null else { inherit (machineApp) name; bot = machineApp.slug; };
    # Who Renovate comments as, as REST spells it: its own App's bot; null
    # when it runs as the user.
    renovate = if renovateApp == null then null else renovateApp.login;
    renovateRun = renovateRunFor;
    # The labels that keep the steward off a PR, which keep the sweep off
    # it too: none without the steward's module.
    held = let a = config.burrow.autoland or { }; in
      lib.optionals (a ? labels) [ a.labels.hold a.labels.owner ];
    tools = {
      gh = "${machineGh}/bin/gh";
      git = lib.getExe config.programs.git.package;
      proj = "${tools.proj}/bin/proj";
      notify = lib.getExe tools.notify;
    };
  });
  renovateSweep = pkgs.runCommand "renovate-sweep" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "renovate-sweep";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${system}.burrow-renovate}/bin/burrow-renovate-sweep \
      $out/bin/renovate-sweep --add-flags ${renovateSweepConfig}
  '';

  # Renovate's settings for every repo (a repo's own renovate.json can add to
  # them). Checked by renovate-config-validator at build time.
  rcfg = cfg.renovate;
  # Renovate takes a branch with a commit by anyone but its gitAuthor as edited
  # by hand, and leaves it alone. With the user's own email, the fixes Claude
  # pushes to its branches (as the user) look like Renovate's, and its next
  # rebase drops them.
  gitConfigs = let c = config.programs.git.config; in if builtins.isList c then c else [ c ];
  userEmails = lib.concatMap (c: lib.optional (c ? user && c.user ? email) c.user.email) gitConfigs;
  renovateEmail = let m = if rcfg.gitAuthor == null then null else builtins.match ".*<([^>]*)>.*" rcfg.gitAuthor;
    in if m == null then null else lib.head m;
  # Renovate's policy, settings included, before lock-age goes in
  # (renovateSettings).
  renovatePolicy = import ./updates/renovate-policy.nix {
    inherit lib rcfg githubRepo;
    # The steward lands the batched PRs it finds this label on.
    batchLabel = if autoland.enable or false then autoland.labels.batch else null;
  };
  renovateSettings = renovatePolicy // lib.optionalAttrs (trainRepos != [ ]) {
    # A PR in a train has the steward's label saying so, and Renovate pushes
    # nothing to it then (rebase or newer release alike): a new head would
    # throw away the candidate it rides in, gate and all. A newer release
    # comes in its own PR once it has landed.
    stopUpdatingLabel = autoland.labels.waiting.train.name;
  } // {
    # The one command a repo's refresh may run after it (lock-age).
    allowedCommands = (renovatePolicy.allowedCommands or [ ]) ++ [ lockAgeAllowed ];
    packageRules = (renovatePolicy.packageRules or [ ]) ++ [ lockAgeRule ] ++ lib.optional (trainRepos != [ ]) {
      # The steward merges these, through the train onto the default branch,
      # and the rules there refuse anyone else's merge: Renovate only opens them. Last, so it has the
      # final word over every rule above. A security fix keeps its own
      # automerge (Renovate applies vulnerabilityAlerts after every package
      # rule), and the same rules refuse it.
      matchRepositories = trainRepos;
      automerge = false;
    };
  };

  # Whether Renovate's autodiscoverFilter takes a repo, by Renovate's own code
  # (updates/renovate-covers.mjs), on the node it runs on.
  coversTool = pkgs.writeShellScript "renovate-covers" ''
    exec ${lib.escapeShellArgs [
      (lib.getExe pkgs.nodejs_24) "${./updates/renovate-covers.mjs}" "${renovatePackage}" (builtins.toJSON renovateSettings.autodiscoverFilter)
    ]} "$@"
  '';

  renovateConfig = pkgs.runCommand "renovate-config.json"
    {
      nativeBuildInputs = [ pkgs.jq renovatePackage ];
      value = builtins.toJSON renovateSettings;
      passAsFile = [ "value" ];
      preferLocalBuild = true;
    }
    ''
      jq . "$valuePath" > $out
      renovate-config-validator $out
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
    (import ./updates/renovate-identity.nix inputs)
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
        it back to a job (crates/advisory-watch/src/not_affected.rs). Only a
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

    renovate = {
      enable = lib.mkEnableOption ''
        a self-hosted Renovate for every repo it can see: as `app`, else as
        the user, with gh's login'';
      autodiscoverFilter = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        example = [ "sam/*" ];
        description = "Which repos Renovate covers (new ones included).";
      };
      owners = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = lib.optionals (config.burrow.autoland.enable or false) config.burrow.autoland.owners;
        defaultText = lib.literalExpression "burrow.autoland.owners, when autoland is on";
        example = [ "sam" "sams-org" ];
        description = ''
          As `app`: the GitHub users and orgs its installations are on, whose
          repos a full pass looks through (autodiscoverFilter still says
          which it covers). An App's token is one installation's,
          so each repo's run gets its owner's.
        '';
      };
      trustedOwners = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = lib.optionals (config.burrow.autoland.enable or false) config.burrow.autoland.owners;
        defaultText = lib.literalExpression "burrow.autoland.owners, when autoland is on";
        example = [ "sam" "sams-org" ];
        description = ''
          GitHub users and orgs whose repos are yours: an update to one of
          their repos on github.com (a pinned action or workflow, a git
          dependency) goes ahead without the three days' soak other releases
          get.
        '';
      };
      followOnly = lib.mkOption {
        type = lib.types.listOf (lib.types.strMatching "[^/]+/[^/]+");
        default = [ ];
        example = [ "sam/legacy" ];
        description = ''
          Repos (OWNER/NAME, as GitHub spells them) whose own dependencies
          another bot keeps, Dependabot say. There Renovate moves only the
          pins on a branch of trustedOwners' repos (a shared workflow, an
          action, a flake input pinned by commit), which that bot can't
          follow, and opens nothing else: no other update, no lock file
          refresh. autodiscoverFilter still has to take them.
        '';
      };
      timezone = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = config.time.timeZone;
        defaultText = lib.literalExpression "config.time.timeZone";
        description = "For Renovate's schedules.";
      };
      dir = lib.mkOption {
        type = lib.types.str;
        default = "/var/cache/renovate";
        description = "Renovate's clones and caches.";
      };
      runLock = lib.mkOption {
        type = lib.types.str;
        readOnly = true;
        default = "${cfg.renovate.dir}/run.lock";
        defaultText = lib.literalExpression ''"''${config.burrow.updates.renovate.dir}/run.lock"'';
        description = "The lock each run of Renovate holds, from before it reads who lands each repo until it has exited (crates/burrow-renovate): burrow-landing gives a repo conaryd doesn't hold, where Renovate merges, to conaryd only while none holds it.";
      };
      settings = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        description = "Merged into burrow's Renovate settings; its author is `gitAuthor`, and a different one here fails evaluation.";
      };
      path = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        # Node 24 for npm 11: npm 10's arborist crashes resolving deep
        # optional-peer chains (vite 7 -> @vitejs/devtools -> vitest).
        default = with pkgs; [ cargo rustc nodejs_24 pnpm python3 uv go ];
        defaultText = lib.literalExpression "with pkgs; [ cargo rustc nodejs_24 pnpm python3 uv go ]";
        description = "Toolchains Renovate runs to refresh lockfiles.";
      };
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
        # of crates/burrow-usage-reset; no model call, and the token never
        # leaves Claude Code). An expired login fails every job turn at once,
        # so this names it rather than its symptoms. The probe says why it
        # failed, and alone knows whether that takes logging in again.
        claude-login = let
          probe = "${inputs.self.packages.${system}.burrow-usage-reset}/bin/burrow-claude-login";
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
      '' + lib.optionalString rcfg.enable ''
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

    (lib.mkIf rcfg.enable {
      assertions = [{
        # renovate-policy.nix merges settings over gitAuthor, so a gitAuthor
        # there would be the author Renovate commits as while the steward
        # (and renovate-identity.nix's checks) go by the option's: the
        # option is its one home.
        assertion = !(rcfg.settings ? gitAuthor) || rcfg.settings.gitAuthor == rcfg.gitAuthor;
        message = ''
          burrow.updates.renovate.settings.gitAuthor is ${builtins.toJSON rcfg.settings.gitAuthor or null},
          but burrow.updates.renovate.gitAuthor, who the steward knows Renovate's
          commits by, is ${builtins.toJSON rcfg.gitAuthor}. Set it through
          burrow.updates.renovate.gitAuthor instead.'';
      } {
        assertion = renovateApp == null || rcfg.owners != [ ];
        message = "burrow.updates.renovate.owners: name the accounts the App ${renovateApp.slug or ""} is installed on, whose repos Renovate looks through.";
      } {
        # renovate-sweep's gh is the machinery's App's, which can't learn the
        # user's login to tell Renovate's comments by.
        assertion = renovateApp != null || machineApp == null;
        message = ''
          burrow.updates.renovate.app is null, so Renovate acts as the user, but
          burrow.github.machinery is ${machineApp.name or ""}: renovate-sweep, as that App, can't tell
          Renovate's comments. Give Renovate an App (the machinery's, or its own).'';
      } {
        assertion = renovateEmail == null || !(lib.elem renovateEmail userEmails);
        message = ''
          burrow.updates.renovate.gitAuthor uses ${renovateEmail}, the email the
          user's own commits are made with. Renovate then can't tell a fix pushed
          to its branch from its own commits, and rebases it away. Give Renovate
          an email of its own.'';
      }];
      environment.systemPackages = [ renovateSweep renovatePackage ];

      # What moves a repo's Renovate PRs (burrow.events): its default branch
      # (to rebase on, or a dependency changed), and its Renovate PRs being
      # opened, edited or closed, or their CI finishing (Renovate merges a
      # green one on its next run). Each starts Renovate on that repo, and
      # renovate-sweep for its stuck PRs. Both full passes, every repo and the
      # owner's notices, are burrow-events' catch-up, when it starts and
      # hourly: new releases upstream send no event.
      burrow.events.handlers = {
        renovate = {
          events = [ "push" "pull_request" "check_suite" "status" ];
          unit = "renovate";
          wake = renovateWake;
          pushes = "default";
          branches = [ "renovate/*" ];
        };
        renovate-sweep = {
          events = [ "pull_request" "check_suite" "status" ];
          unit = "renovate-sweep";
          wake = "${stateDir}/renovate-sweep/wake.json";
          branches = [ "renovate/*" ];
        };
      };

      # Renovate as its App (renovate.app, the machinery's unless it has one
      # of its own), or as the user with gh's login: every repo it covers, or
      # (renovate@) the one its instance names. One at a time, however
      # started: they share the clones.
      systemd.services = lib.genAttrs [ "renovate" "renovate@" ] (name: online // {
        burrow.pipeline.layer = "jobs";
        description = if name == "renovate" then "Renovate: dependency PRs for every repo" else "Renovate: dependency PRs for %I";
        environment = {
          RENOVATE_CONFIG_FILE = renovateConfig;
          LOG_LEVEL = "info";
        };
        # Renovate's own git, and the toolchains it refreshes lockfiles with.
        path = [ config.programs.git.package pkgs.openssh config.nix.package ] ++ rcfg.path;
        serviceConfig = {
          Type = "oneshot";
          User = user;
          ExecStart = "${lib.getExe renovateRun}${lib.optionalString (name == "renovate@") " %I"}";
          TimeoutStartSec = renovateRunFor;
          Nice = 10;
        };
      }) // lib.genAttrs [ "renovate-sweep" "renovate-sweep@" ] (name: {
        burrow.pipeline.layer = "jobs";
        description = "Hand stuck Renovate PRs to a Claude job${lib.optionalString (name == "renovate-sweep@") " (%I)"}";
        # The full one sees what the full Renovate pass left; both read the
        # flow's live configs for repos conaryd lands.
        after = lib.optional (name == "renovate-sweep") "renovate.service" ++ flowRender;
        wants = flowRender;
        serviceConfig = {
          Type = "oneshot";
          User = user;
          ExecStart = "${renovateSweep}/bin/renovate-sweep${lib.optionalString (name == "renovate-sweep@") " %I"}";
        };
      }) // {
        # The key it seals majors' verdicts with, made as its first seal
        # would make it (or a new one, for one that isn't a key), so it's
        # there for the flow's keys unit, which takes it as a credential
        # (autoland/shadow.nix) and runs this each time it starts. Not
        # RemainAfterExit: a key deleted since is made again.
        renovate-sweep-key = {
          burrow.pipeline.layer = "train";
          description = "Make renovate-sweep's seal key, if it has none";
          serviceConfig = {
            Type = "oneshot";
            User = user;
            ExecStart = "${renovateSweep}/bin/renovate-sweep --key";
          };
        };
      };

      systemd.tmpfiles.settings.burrow = {
        ${rcfg.dir}.d = { mode = "0755"; inherit user; group = account.group; };
        # Readable by burrow-landing, which runs as the flow's user.
        ${rcfg.runLock}.f = { mode = "0644"; inherit user; group = account.group; };
        "${stateDir}/renovate-sweep".d = { mode = "0755"; inherit user; group = account.group; };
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
