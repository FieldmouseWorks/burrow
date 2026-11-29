# Renovate: dependency PRs for every repo you own, merged on green CI where
# conaryd doesn't land (docs/landing.md); renovate-sweep gives the stuck ones
# to a Claude job. A repo's push to its default branch, or its Renovate PRs
# moving or finishing CI, start both for that repo (burrow.events); all of them
# go hourly, for the releases upstream that send no event.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.updates;
  rcfg = cfg.renovate;
  inherit (config.burrow) user stateDir tools;
  inherit (config.burrow.github) machineApp machineGh;
  # The App Renovate acts as (updates/renovate-identity.nix), and gh as it:
  # its own, which needn't be the machinery's, else the user's login.
  renovateApp = rcfg.actor;
  renovateGh = if renovateApp == null then pkgs.gh else renovateApp.gh;
  account = config.users.users.${user};
  system = pkgs.stdenv.hostPlatform.system;
  githubRepo = cfg.repo;
  autoland = lib.attrByPath [ "burrow" "autoland" ] { } config;
  # Every repo whose PRs land through its train: Renovate merges none there.
  trainRepos = lib.optionals (autoland.enable or false)
    (lib.attrNames (lib.filterAttrs (_: r: r.train or false) (autoland.repos or { })));
  # The longest a Renovate run goes on (seconds): renovate-sweep waits that
  # long after taking a refresh request back before a job may push.
  renovateRunFor = 2 * 3600;
  # The autoland steward's commit status, which renovate-sweep doesn't count as CI.
  settled = config.burrow.autoland.context or "review-settled";

  # What runs Renovate here is this one (updates/renovate-package.nix).
  renovatePackage = import ./renovate-package.nix pkgs;
  # Every release age a Renovate config sets, its presets resolved by
  # Renovate's own code (updates/release-ages.mjs).
  releaseAges = pkgs.writeShellScriptBin "release-ages" ''
    exec ${lib.getExe pkgs.nodejs_24} ${./release-ages.mjs} ${renovatePackage}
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
  # What reads lock-age's refusal for age in Renovate's comment
  # (autoland/lock_wait.py), linted as it's built. It stays, in place,
  # until burrow#1309 ports it to Rust.
  lockWaitSrc = pkgs.runCommand "lock-wait-src" { nativeBuildInputs = [ pkgs.python3Packages.flake8 ]; } ''
    mkdir $out
    cp ${../autoland/lock_wait.py} $out/lock_wait.py
    flake8 --ignore E501,W503 $out
  '';
  lockWait = pkgs.writeShellScriptBin "lock-wait" ''
    exec ${pkgs.python3}/bin/python3 -I ${lockWaitSrc}/lock_wait.py "$@"
  '';
  # Who lands each repo and its flow configs (autoland/{landing,shadow}.nix);
  # none without autoland.
  landingRecord = if autoland.enable or false then lib.attrByPath [ "burrow" "landing" "record" ] null config else null;
  flowConfigs = if autoland.enable or false then autoland.flowConfigs or null else null;
  flowRender = lib.optionals (autoland.enable or false) (autoland.flow.render or [ ]);
  # renovate-run (crates/burrow-renovate), with its config built in.
  renovateWake = "${rcfg.dir}/wake.json";
  renovateRunConfig = pkgs.writeText "renovate-run.json" (builtins.toJSON {
    name = "renovate-run";
    runLock = rcfg.runLock;
    runs = "${rcfg.dir}/runs";
    # The renovate handler's: what GitHub's rate limit holds off is booked
    # again there for when it lifts.
    wake = renovateWake;
    app = if renovateApp == null then null else {
      inherit (renovateApp) env;
      inherit (rcfg) owners;
      ghToken = "${tools.gh-token}/bin/gh-token";
    };
    # Renovate merges only where conaryd doesn't land.
    landing = landingRecord;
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
    inherit settled;
    # Nothing writes the steward's repos.json now it's gone (burrow#1310):
    # a repo conaryd doesn't hold is landed by nobody. N3 drops the reader.
    steward = null;
    landing = landingRecord;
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
      lockWait = "${lockWait}/bin/lock-wait";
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
  renovatePolicy = import ./renovate-policy.nix {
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
      (lib.getExe pkgs.nodejs_24) "${./renovate-covers.mjs}" "${renovatePackage}" (builtins.toJSON renovateSettings.autodiscoverFilter)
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
    (import ./renovate-identity.nix inputs)
  ];

  options.burrow.updates.renovate = {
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
      default = "${rcfg.dir}/run.lock";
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

  config = lib.mkIf (cfg.enable && rcfg.enable) {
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
  };
}
