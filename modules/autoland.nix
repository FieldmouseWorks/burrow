# autoland: what Conary's landing flow (conaryd, autoland/landing.nix) lands
# each repo with: the App it acts as, the repos' settings rendered into each
# flow configuration (autoland/shadow.nix), the plugins and producers that
# fix, judge and prove (autoland/{fix,judge,proof}.nix), the owner's review
# door (autoland/review-ask.nix), the stage labels (autoland/labels.nix), and
# burrow-upkeep's config, whose `token --bare` is the App's token for conaryd
# and `cn`.
#
#   ready -> Codex reviews it, through its GitHub connector (the ChatGPT
#            Codex Connector, on the owner's ChatGPT account, every push;
#            a late one is asked for as the owner: askAsOwner)
#         -> a fix job fixes or answers every finding
#         -> it finds nothing in the head's own change, CI green on the head
#         -> (R2 by Conary's class policy, no CI: a judge decides)
#         -> `review-settled` status -> merged at that head -> branch deleted
#            (a repo with `train` on: into its merge train instead, which
#            lands it once CI passes it merged onto trunk with the PRs ahead
#            of it)
#
# A repo conaryd isn't given (burrow.landing.conaryd and its live setting)
# is landed by nobody. The steward that landed them before conaryd, and its
# upkeep passes, are gone (FieldmouseWorks/burrow#1310).
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.autoland;
  inherit (config.burrow) user stateDir;
  inherit (config.burrow.github) machineApp;
  account = config.users.users.${user};
  inherit (lib) mkOption types;
  # burrow-upkeep: the App's token, and each repo's upkeep as a library.
  burrowUpkeep = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-upkeep;

  # Who Renovate is (updates/renovate-identity.nix): the App it acts as, or
  # null for the user. The email it commits as, when it has one of its own:
  # any other author on a Renovate branch is someone editing it (the flow's
  # renovate_email). Without one, Renovate commits as the user, like the
  # fixes, and nothing tells them apart.
  renovateApp = config.burrow.updates.renovate.actor;
  # An account as the flow matches it (Conary's account::Account): its
  # login, a label, and the numeric id GitHub gave it, which is what
  # matches. An App's bot's is its accountId, never its App id.
  githubAccount = login: id: { inherit login id; };
  appBot = app: githubAccount "${app.slug}[bot]" app.accountId;
  # The bots on every repo, by REST's login and their GitHub ids.
  dependabot = githubAccount "dependabot[bot]" 49699333;
  renovateBot = githubAccount "renovate[bot]" 29139614;
  renovateAuthor = config.burrow.updates.renovate.gitAuthor;
  renovateMatch = if renovateAuthor == null then null else builtins.match ".*<([^>]*)>.*" renovateAuthor;

  # renovate-sweep runs here: its verdicts on majors count.
  sweeping = (config.burrow.updates.enable or false) && (config.burrow.updates.renovate.enable or false);
  ledger = config.burrow.ledger;
  # The repos whose PRs land through their merge train.
  trains = lib.attrNames (lib.filterAttrs (_: r: r.train or false) cfg.repos);
  # REPO's CHECK, for each check in both of a repo's proofBuilds and proofRuns.
  both = lib.concatLists (lib.mapAttrsToList (repo: rc: map (c: "${repo}'s ${c}")
    (lib.filter (c: lib.elem (lib.toLower c) (map lib.toLower (lib.attrNames (rc.proofBuilds or { }))))
      (lib.attrNames (rc.proofRuns or { })))) cfg.repos);
  # Every setting a repo in `repos` may have: the defaults, and the settings
  # read only where they're set (branch cleanup and proof limits).
  known = lib.attrNames settings.defaults ++ [ "keepBranches" "proofSlots" "proofTimeoutMinutes" "proofToolsRef" ];
  # "REPO".SETTING, for each setting a repo has that isn't one of those.
  unknown = lib.concatLists (lib.mapAttrsToList (repo: rc: map (k: "\"${repo}\".${k}")
    (lib.filter (k: !lib.elem k known) (lib.attrNames rc))) cfg.repos);

  # The title Renovate gives each repo's dashboard (its
  # dependencyDashboardTitle default): the issue burrow-upkeep reads.
  dashboardTitle = "Dependency Dashboard";
  # What the flow configurations (autoland/shadow.nix) and burrow-upkeep's
  # config are rendered from.
  settings = {
    renovateEmail = if renovateMatch == null then null else lib.head renovateMatch;
    # The address Dependabot commits as, on every repo: a commit by anyone
    # else on its branch is someone editing it (autoland/shadow.nix).
    dependabotEmail = "${toString dependabot.id}+${dependabot.login}@users.noreply.github.com";
    inherit (cfg) context rulesets;
    app = { inherit (cfg.app) id slug; };
    # burrow-upkeep's: the authors by login.
    authors = map (a: a.login) cfg.authors;
    # The accounts the flow's settings name, each matched by its id
    # (autoland/shadow.nix): the steward's App's bot, the machinery's and
    # Renovate's (null without an App of their own), the bots whose PRs land
    # on their own, and the authors.
    accounts = {
      steward = appBot cfg.app;
      # The machinery's App's bot, as GitHub's record of a branch's pushes
      # gives it, which tells a fix job's own push from anyone else's (the
      # flow's job_login).
      machinery = if machineApp == null then null else appBot machineApp;
      renovate = if renovateApp == null then null else githubAccount renovateApp.login renovateApp.accountId;
      bots = lib.unique ([ dependabot renovateBot ]
        ++ lib.optional (machineApp != null) (appBot machineApp)
        ++ lib.optional (renovateApp != null) (githubAccount renovateApp.login renovateApp.accountId));
      authors = map (a: githubAccount a.login a.id) cfg.authors;
    };
    # The bots whose PRs and comments are the authors' too, by their Apps'
    # slugs: GraphQL's logins for them, REST's without "[bot]". The
    # machinery's App posts and pushes the pipeline's Claude jobs' work,
    # and Renovate's App, when it's another, opens its PRs.
    bots = lib.unique ([ "dependabot" "renovate" ] ++ lib.optional (machineApp != null) machineApp.slug
      ++ lib.optional (renovateApp != null) renovateApp.slug);
    stateDir = "${stateDir}/autoland";
    # The key renovate-sweep seals its verdicts on majors with, when it
    # runs here; without it, none counts.
    majorKey = if sweeping then "${stateDir}/renovate-sweep/verdict.key" else null;
    projectsDir = config.burrow.projectsDir;
    proj = "${config.burrow.tools.proj}/bin/proj";
    jobTimeout = cfg.jobTimeoutMinutes;
    # The shell a proofRuns command runs in.
    bash = "${pkgs.bash}/bin/bash";
    owner = config.burrow.owner;
    labels = { inherit (cfg.labels) hold owner first batch waiting; };
    # Whose login Renovate runs as: its App's bot (burrow.updates.renovate.app),
    # else the user (null: one of `authors`). Its PRs and dashboards are by it.
    renovate = if renovateApp == null then null else renovateApp.login;
    defaults = {
      inherit (cfg) rounds;
      handoffAfter = cfg.handoffAfterMinutes;
      sessionHandoffAfter = cfg.sessionHandoffAfterMinutes;
      settleDelay = cfg.settleDelayMinutes;
      stallAfter = cfg.stallAfterMinutes;
      holdStallAfter = cfg.holdStallAfterMinutes;
      renovateMergeAfter = cfg.renovateMergeAfterMinutes;
      directPush = false;
      ruleset = true;
      requireCi = true;
      proofJobs = { };
      proofBuilds = { };
      proofRuns = { };
      review = "connector";
      train = false;
      trainSize = 8;
      trainRequire = [ ];
      trainNegative = null;
      trainFresh = false;
      trainStallAfter = cfg.trainStallAfterMinutes;
    };
    # The merge train's status, which a repo's baseline requires while its
    # train is on and gives up once it's off, the ledger on or not.
    trainContext = ledger.trainContext;
  };
  # Conary's token command, wherever it runs as the App (conaryd and the
  # train's `cn`): burrow-upkeep's `token --bare`, which mints
  # the App's token for the repo Conary adds last, with the App's key
  # (systemd's credential app-key, which each of those units is given).
  tokenCommand = "${burrowUpkeep}/bin/burrow-upkeep ${upkeepConfig} token --bare";

  # burrow-upkeep's (crates/burrow-upkeep/src/config.rs): the settings it
  # shares with the flow, a repo's settings, and its branch watch and two
  # parts, each null when it's off.
  upkeepConfig = pkgs.writeText "burrow-upkeep.json" (builtins.toJSON {
    inherit (settings) stateDir owner proj projectsDir authors bots app jobTimeout renovate;
    # GitHub's REST API, where the App's own calls go: its tokens
    # (token.rs) and its webhook (hook.rs).
    api = "https://api.github.com";
    # Every hook to burrow-events (hook.rs), and what a repo's sends: what
    # each of its handlers takes.
    webhook = {
      inherit (config.burrow.events) url;
      events = config.burrow.events.hookEvents;
    };
    # Renovate's dashboards, and where a job that ticks a box on one kicks
    # Renovate to read it.
    dashboard = if cfg.dashboard.enable then {
      inherit (cfg.dashboard) waitDays errorDays;
      title = dashboardTitle;
      renovateKick = if config.burrow.updates.renovate.enable or false then "${config.burrow.events.kick}/renovate" else null;
      # When Renovate's runs ended (renovate-run's `runs`,
      # crates/burrow-renovate), for an error's two runs.
      renovateRuns = if config.burrow.updates.renovate.enable or false then "${config.burrow.updates.renovate.dir}/runs" else null;
    } else null;
    # Quarantined flaky tests, each to a Claude job: the issues titled
    # `flaky: TEST` (docs/CANON.md#flaky-tests).
    flaky = if cfg.flaky.enable then { jobTimeout = cfg.flaky.jobTimeoutMinutes; } else null;
    # What each repo's labels say and its rules require: the flow's
    # status and the train's, from its App alone, and each repo's own
    # directPush, ruleset and train over the defaults.
    settle = {
      inherit (settings) context trainContext rulesets labels;
      defaults = { inherit (settings.defaults) directPush ruleset train; };
      repos = lib.filterAttrs (_: r: r != { })
        (lib.mapAttrs (_: builtins.intersectAttrs { directPush = null; ruleset = null; train = null; }) cfg.repos);
    };
    # The branches never deleted: the machine's globs, each repo's own on
    # top, and the train's candidates' (cn's to make and delete) in a repo
    # whose train is on.
    branches = if cfg.cleanBranches then {
      keep = cfg.keepBranches;
      repos = lib.filterAttrs (_: k: k != [ ]) (lib.mapAttrs (_: r: r.keepBranches or [ ]) cfg.repos);
      train = "conary/*";
    } else null;
  });
  # The hooks' secret and the App's key, which burrow-upkeep reads (hook.rs,
  # token.rs), and so Conary's token command (tokenCommand).
  credentials = [ "webhook:${config.burrow.events.secretFile}" "app-key:${cfg.app.keyFile}" ];
  # Each shadowed repo's flow configuration, its renderer and the flow's
  # seal keys (autoland/shadow.nix).
  shadow = import ./autoland/shadow.nix {
    inherit lib pkgs cfg settings ledger config;
    flowFiles = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-flow-files;
  };
in
{
  imports = [
    (import ./common.nix inputs)
    (import ./autoland/fix.nix inputs)
    (import ./autoland/judge.nix inputs)
    (import ./autoland/proof.nix inputs)
    (import ./updates/renovate-identity.nix inputs)
    ./autoland/labels.nix
    ./autoland/red-fix.nix
    (import ./autoland/review-ask.nix inputs)
    (import ./autoland/reviewer.nix inputs)
    (import ./autoland/landing.nix inputs)
    { key = "burrow/notify"; imports = [ (import ./notify.nix inputs) ]; }
    # The heavy slots its proof builds take, where the machine has them.
    { key = "burrow/cpu"; imports = [ (import ./cpu.nix inputs) ]; }
    { key = "burrow/proj"; imports = [ (import ./proj.nix inputs) ]; }
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
    { key = "burrow/github"; imports = [ (import ./github.nix inputs) ]; }
    # The train's: its status's name, whether the ledger is on or not.
    { key = "burrow/ledger"; imports = [ (import ./ledger.nix inputs) ]; }
    { key = "burrow/watchdog/sources"; imports = [ ./watchdog/sources.nix ]; }
  ];

  options.burrow.autoland = {
    enable = lib.mkEnableOption "autoland, what Conary's landing flow lands every repo you own with";

    owners = mkOption {
      type = types.listOf types.str;
      example = [ "sam" "sams-org" ];
      description = "GitHub users and orgs whose repos it covers (every non-archived, non-fork repo, new ones included).";
    };

    app = {
      id = mkOption {
        type = types.ints.positive;
        example = 123456;
        description = ''
          The ID of the GitHub App the steward acts as, installed on every
          one of `owners` for all their repos. It needs read and write on
          administration, actions (to run a workflow run again), contents,
          issues, pull requests, commit statuses, webhooks and workflows,
          and read on checks. Everything the steward does on GitHub,
          it does as the App, never as the machine user's own login, which
          its Claude jobs and every Claude session share: so only the App
          can post its `context` status or its reviewers' reviews.
        '';
      };
      accountId = mkOption {
        type = types.ints.positive;
        description = "The steward bot account’s numeric user ID, distinct from the App ID.";
      };
      slug = mkOption {
        type = types.strMatching "[a-z0-9][a-z0-9-]*";
        example = "sams-steward";
        description = "The App's slug: it posts as SLUG[bot].";
      };
      keyFile = mkOption {
        type = types.str;
        example = "/run/secrets/autoland-app-key";
        description = ''
          The App's private key (PEM), in a file only root can read, outside
          the store: a sops secret, say. Each pass is given it as a systemd
          credential, and mints the App's tokens from it, in memory only. No
          sandbox, and no Claude elsewhere holding the owner's GitHub token,
          can act as the App; a Claude on this machine running as
          burrow.user, with its sudo, still can.
        '';
      };
    };

    authors = mkOption {
      type = types.listOf (import ../lib/github-author.nix { inherit lib; });
      example = [ { login = "sam"; id = 583231; } ];
      description = ''
        Whose PRs merge themselves once settled: you, and so your Claude
        sessions, which push as you, each a GitHub account with its numeric
        id, which is what the flow matches (a login is a label anyone may
        take once it's free). Dependabot's and Renovate's Apps are added,
        and the machinery's (burrow.github.machinery), which the steward's
        own Claude jobs act as. Anyone else's PR gets reviewed the same way
        and then waits for you.
      '';
    };

    exclude = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "sam/scratch-*" ];
      description = "Repos to leave alone (OWNER/NAME globs).";
    };

    pipelineRepos = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "sam/burrow" "sam/box" ];
      description = ''
        The repos whose PRs work on this pipeline itself (OWNER/NAMEs, any
        case): the steward, its reviewers, the machine they run on. Their
        reviews take a reviewer's next free place before anyone else's, and
        the Claude jobs in their projects that the steward and proj-inbox
        start (`proj run --pipeline`) go ahead of everything, in proj's
        `pipelineSlots`, so the work queued behind them gets the speedup
        sooner. The steward's jobs in any other repo go ahead of the line as
        well, but within that project's `maxJobsPerProject`, so one repo's
        PRs can't fill the machine; its other jobs leave them the last slot of that.
      '';
    };

    leadRepos = mkOption {
      type = types.listOf types.str;
      default = [ ];
      example = [ "sam/burrow" ];
      description = ''
        The repos the pipeline itself is built from (OWNER/NAMEs, any case),
        whose work goes first of all: ahead of everyone else's, the rest of
        `pipelineRepos` included. Their reviews take a reviewer's next free
        place first, and proj puts their pipeline jobs (the steward's Claude
        jobs, proj-inbox's issues) first in its line. A lead repo is
        pipeline work whether or not `pipelineRepos` lists it.
      '';
    };

    rounds = mkOption {
      type = types.ints.positive;
      default = 5;
      description = "Review rounds with findings (one reviewer's, whichever has had more) before its reviewers stop looking: a Claude job then fixes or answers what's left, and a judge decides whether it lands.";
    };

    handoffAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 10;
      description = ''
        How long open findings or red CI sit with nobody pushing or replying
        before a Claude job on this machine takes them.
      '';
    };

    sessionHandoffAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 30;
      description = ''
        The same wait for a PR whose body links the Claude session that
        opened it (`https://claude.ai/code/session_…`). That session hears of
        every finding and red check and fixes them itself, so a job on this
        machine only takes over once it has been quiet this long, in case
        it's gone; sooner, the two push over each other.
      '';
    };

    settleDelayMinutes = mkOption {
      type = types.ints.positive;
      default = 1;
      description = "How long a new head sits still before the reviewers are asked, so a burst of pushes gets one review.";
    };

    stallAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 120;
      description = ''
        How long a PR may wait on one thing (its status's description: a
        review, CI, a Claude job, a merge) before the stall watchdog, when
        it's on, takes it: kicks its pass, then hands it to a Claude job.
      '';
    };

    trainStallAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 240;
      description = ''
        The same for a PR in its repo's merge train, while one candidate is
        in flight (its own, or the one ahead of it): long enough for that
        candidate's CI, a second try of a test that failed, and its PRs'
        merges.
      '';
    };

    holdStallAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 480;
      description = ''
        The same for a PR on hold: a Claude job then finds out what it waits
        on, and moves one that waits on the owner's word to the owner label.
      '';
    };

    renovateMergeAfterMinutes = mkOption {
      type = types.ints.positive;
      default = 60;
      description = ''
        How long a Renovate PR with automerge on may sit settled and green
        before the stall watchdog takes it: a Renovate run on its repo, which
        merges it, then a Claude job.
      '';
    };

    jobTimeoutMinutes = mkOption {
      type = types.ints.positive;
      default = 60;
      description = ''
        How long each turn of a Claude job the steward starts (a fix, a
        judge, a proof run) may run before proj stops it. Its end, however
        it ends, starts the repo's pass, and the steward books one for this
        deadline too in case that doesn't get through: a job that ended
        without its answer is started once more, and a second is a failed
        status on the PR.
      '';
    };

    proofTimeoutMinutes = mkOption {
      type = types.ints.positive;
      default = 180;
      description = ''
        How long a proof build or run the steward does itself (a repo's
        proofBuilds or proofRuns) may take, a build's wait for a heavy slot
        included, before it's stopped and started again: long enough for a
        NixOS test's own hour (its driver's globalTimeout) after a slot has
        come free. A repo may override this with its own proofTimeoutMinutes.
      '';
    };

    jobIdleMinutes = mkOption {
      type = types.ints.positive;
      default = 20;
      description = ''
        A turn of one of those jobs whose stream has said nothing this long
        is stuck, and proj stops it then, however long its work may take: one
        at work says something at least each time Claude's Bash tool stops a
        command, ten minutes at most. It ends as one past jobTimeout does.
      '';
    };

    context = mkOption {
      type = types.str;
      default = "review-settled";
      description = "The commit status it posts, and that the baseline ruleset requires.";
    };

    rulesets = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Give every repo whose plan allows it a `baseline` ruleset on its default
        branch: no force pushes or deleting it, PRs only, review threads
        resolved, the status required, CODEOWNERS honoured, and repo admins
        (you) can merge past it. Only added when missing; never edited.
      '';
    };

    cleanBranches = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Delete branches whose tip is already in the default branch or is a
        closed PR's head (no open PR, and an hour at that tip). Other
        unmerged ones with no commit for 3 days (not a bot's) are kept at
        refs/archive/BRANCH/SHA, then deleted (`gh api
        repos/OWNER/REPO/git/refs -f ref=refs/heads/BRANCH -f sha=SHA`
        restores one). A push to a branch, a PR of its closing, the
        default branch moving or that wait ending starts the look.
      '';
    };

    dashboard = {
      enable = mkOption {
        type = types.bool;
        default = (config.burrow.updates.enable or false) && (config.burrow.updates.renovate.enable or false);
        defaultText = lib.literalExpression "burrow.updates.renovate.enable";
        description = ''
          Watch each repo's Renovate Dependency Dashboard (crates/burrow-upkeep):
          an update that sits on it too long without a PR goes to a Claude job,
          and one still there a day after that job to the stuck issue. Its
          job reads Renovate's journal, so it wants Renovate on this machine.
        '';
      };
      waitDays = mkOption {
        type = types.ints.positive;
        default = 4;
        description = ''
          How long an update waiting on something (a release's soak, its
          schedule, a rate limit, an approval) sits on the dashboard before
          it's stuck. Keep it a day past the soak Renovate gives a release
          (minimumReleaseAge, burrow.updates), or every soak is stuck.
        '';
      };
      errorDays = mkOption {
        type = types.ints.positive;
        default = 1;
        description = ''
          How long an error, a problem with the repo or a failed lookup sits on
          the dashboard before it's stuck, at most: with Renovate on this
          machine, one still there after two of Renovate's runs on the repo
          is stuck then.
        '';
      };
    };

    flaky.enable = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Send each repo's quarantined flaky tests (open issues titled `flaky:
        TEST`, labelled `flaky`, that its gate files: docs/CANON.md#flaky-tests) to a
        Claude job that fixes them, and one still open a day after that job to
        the stuck issue (crates/burrow-upkeep).
      '';
    };

    flaky.jobTimeoutMinutes = mkOption {
      type = types.ints.positive;
      default = 240;
      description = ''
        How long a flaky test's Claude job may run. It builds the project,
        makes the test fail under its gate's load, fixes it and runs it enough
        times to show the fix holds, on a machine whose gates are busy too:
        far more than a PR's fix, so it's project work, not the pipeline's,
        and doesn't hold the slot kept for that.
      '';
    };

    keepBranches = mkOption {
      type = types.listOf types.str;
      default = [ "gh-pages" "release/*" "releases/*" ];
      description = "Branch globs the cleanup never touches.";
    };

    baselineJobs = mkOption {
      type = types.bool;
      default = true;
      description = ''
        Every repo gets one Claude job (a few per pass, the first time it's seen,
        existing repos included) that opens a PR bringing its files up to
        the baseline, if they aren't already.
      '';
    };

    baselinePerPass = mkOption {
      type = types.ints.positive;
      default = 2;
      description = "At most this many baseline jobs start in one pass (the first pass would otherwise start one per repo).";
    };

    shadow = mkOption {
      type = types.listOf (types.strMatching "[^/]+/[^/]+");
      default = [ ];
      example = [ "sam/homelab" ];
      description = ''
        Repos (OWNER/NAME) that get a flow configuration of their own,
        rendered from their settings here (autoland/shadow.nix): the one
        conaryd lands each with. A repo in burrow.landing.conaryd must be
        one of them.
      '';
    };

    flowConfigs = mkOption {
      type = types.str;
      readOnly = true;
      internal = true;
      default = shadow.live;
      defaultText = lib.literalMD "the shadow's live configurations";
      description = ''
        Each shadowed repo's flow configuration, at OWNER/NAME.json lowercased,
        as the machine renders it (autoland/shadow.nix): the flow's only
        one, where its plugins read its settings. One set by hand
        (CONARY_FLOW_CONFIG) is refused (burrow.ledger).
      '';
    };

    flow = mkOption {
      type = types.lazyAttrsOf types.raw;
      readOnly = true;
      internal = true;
      default = {
        inherit credentials;
        token = tokenCommand;
        config = shadow.liveFile;
        inherit (shadow) needs judgeKey render base file;
      };
      description = ''
        What runs Conary's flow as the steward's App (autoland/landing.nix):
        the credentials its token reads, the token's command, each
        shadowed repo's flow configuration by name (live, and as built),
        the units a flow's unit requires, the judge's key file, and the
        unit rendering the configs (autoland/shadow.nix).
      '';
    };

    repos = mkOption {
      type = types.attrsOf types.attrs;
      default = { };
      example = lib.literalExpression ''
        {
          # Its update pipeline pushes to main: rules stop force pushes and deletion only.
          "sam/homelab".directPush = true;
          "sam/website".rounds = 3;
          "sam/firmware".proofJobs.hil = "Run `just hil` on the bench box and post its result as the `hil` commit status.";
        }
      '';
      description = ''
        Per-repo overrides (OWNER/NAME): any of rounds,
        handoffAfter, sessionHandoffAfter, settleDelay, stallAfter,
        holdStallAfter, renovateMergeAfter (minutes), directPush,
        ruleset (false: no baseline ruleset), requireCi (false: a PR with no
        checks at all counts as green, for a repo with nothing to test; by
        default a Claude job judges a settled PR in a repo with no CI,
        building and testing it itself), proofJobs (checks that run on a
        machine rather than in CI, `{ "<check>" = "<how to run it and record
        its verdict>"; }`: once a settled PR waits on nothing else, one
        Claude job a head runs them on that commit and records each verdict,
        a failure as a failure; none on a head the shared CI took in its docs
        lane, its flake-check.yml's docs-paths, for the PR's base and the
        commit it leaves that base at; a new head stops the last head's job,
        unless it's building what the new head's proof wants), proofBuilds
        (checks that are a build and nothing more: `{ "<check>" =
        "checks.x86_64-linux.<name>"; }`, the flake attribute whose build is
        the check's verdict. The steward builds them itself, ahead of the
        proofJobs and with no Claude job, once the PR is settled, while its
        CI still runs rather than after it passes: it works out the attribute's
        derivation at that commit and runs `nix-store --realise` on it in a
        heavy slot, in a unit of its user's own (proofTimeoutMinutes), and
        posts each check as its build passed or failed, a failure with its
        log's end on the PR. One whose outputs are all in the store
        isn't built again, its verdict taken from the store, saying so and
        naming the derivation; one whose outputs are being built by a proof
        already running skips the line and holds no slot. A check named in
        both is a build; none is built on a head in the docs lane),
        proofRuns (checks that are a command's exit and nothing more:
        `{ "<check>" = "<command>"; }`. The steward runs them itself, after
        the proofBuilds and ahead of the proofJobs, with no Claude job, in a
        unit of the machine user's own (crates/burrow-proof): the command,
        in bash, in a fresh worktree of the repo's checkout in projectsDir
        at the PR's head, with what the user's own units start with (its
        PATH) and PROOF_REPO, PROOF_NUMBER, PROOF_HEAD and PROOF_CHECK set.
        Only the head is fetched by default: a run proves the commit,
        whatever the PR targets. proofToolsRef can supply a managed trusted
        tools checkout; a command needing other refs fetches those itself.
        Exit 0 posts the check as
        passed, 1 to 125 as failed; anything else (a signal, a command not
        found, past proofTimeoutMinutes, which bounds the whole run) is the
        machine failing, and it runs again later. Each command runs in a
        cgroup of its own, and whatever it leaves running is killed before
        its worktree goes; a stop or a timeout ends all of it. What it
        prints stays in its log on the machine: only what it writes to the
        file PROOF_SUMMARY names goes on the PR, as a comment, pass or fail.
        It takes no heavy slot of its own, so a command takes the locks it
        needs (`heavy --`, a gate's own). A check can't be in both
        proofBuilds and proofRuns; one in proofRuns and proofJobs is a run;
        none runs on a head in the docs lane),
        proofToolsRef (an optional origin branch such as "refs/heads/main":
        command proofs get a separate clean checkout of that branch in
        PROOF_TOOLS, fetched independently of the head and removed with the
        run's other worktrees; unset, no tools checkout),
        proofTimeoutMinutes (a positive integer, overriding the machine's
        proofTimeoutMinutes for this repo's builds and runs, independently
        of jobTimeoutMinutes; long serial replays need not extend agent turns),
        proofSlots (how many of those proofs, jobs, builds and runs, the repo may
        have building at once, for proofs that take the whole machine: the rest
        wait their turn, those labelled `labels.first` first, then the oldest PR
        first, among those due the steward's look in the same round; a job
        running a check without a build of its own holds a slot of its own; a
        build first builds what its derivations are built from, in a heavy slot
        but outside the line, so a slot is held only while those derivations
        themselves build, a VM test's run say; unset, no limit), keepBranches
        (more branch globs the cleanup never touches in this repo, on top of
        the machine's, for branches a repo keeps as evidence), review (who
        reviews its PRs, as the flow waits for and reads them: "connector",
        Codex's GitHub connector, the default; "none", nobody, so nothing
        settles a PR but the owner; "machine", the machine's own reviewer
        (burrow.autoland.reviewer), whose posts as its App the flow reads in
        Conary's own reviewer protocol. Until the reviewer's service is on
        the machine, nothing answers the ask the flow posts in a "machine"
        repo, and its heads stay unreviewed: no repo is set to "machine"
        before then), train
        (true: a PR it settles goes into the repo's merge train, Conary's
        `cn train`, instead of being merged: the train merges the PRs in it
        onto the default branch together, has CI run on that on a
        `conary/train/` branch, lands them in order once it's green, and
        splits a red one to find the PR that broke it. An R2 PR
        (burrow.ledger.policy) rides alone, landing only while the default branch is
        still the base its CI ran on. CI on the PRs themselves is optional:
        with none, a reviewed PR goes straight in. It needs burrow.ledger
        and isn't directPush. A proof runs on each PR's head before it joins), trainSize (the
        most PRs a candidate holds, 8), trainRequire (checks the train's CI
        waits for even before they report, when more than one workflow
        runs there), trainNegative (the check run of the repo's CI that runs
        a PR's new tests on its base's code, burrow's shared CI's `negative`
        under its caller's job, such as "check / negative": a PR joins the
        train only once that run's attested result on the head it joins at
        is that the tests failed there, or that it adds none to code: the
        flow's evidence `negative`. Unset, none is asked for),
        trainFresh (true: the train's evidence counts the results of the
        machine's runners started fresh for one job, burrow.dispatch.fresh,
        beside GitHub-hosted ones, as a private repo's CI on the runners
        dispatch registers for it needs; a repo in burrow.dispatch.fresh.repos
        counts them anyway, and every other counts GitHub-hosted ones only),
        trainStallAfter (minutes, trainStallAfterMinutes). Any
        other setting is refused, a typo or a newer burrow's alike, rather
        than doing nothing.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    # GitHub's contexts ignore case, and so does a check's match here.
    warnings = lib.concatLists (lib.mapAttrsToList (repo: rc: let
      names = kind: map lib.toLower (lib.attrNames (rc.${kind} or { }));
      shadowed = kind: does: map
        (c: "burrow.autoland.repos.\"${repo}\".proofJobs.${c} is never used: ${c} is in its ${kind}, so the flow's proof plugin ${does} it itself.")
        (lib.filter (c: lib.elem (lib.toLower c) (names kind)) (lib.attrNames (rc.proofJobs or { })));
    in shadowed "proofBuilds" "builds" ++ shadowed "proofRuns" "runs") cfg.repos);
    assertions = [{
      assertion = lib.all (rc: !(rc ? proofToolsRef) || rc.proofToolsRef == null ||
        (builtins.isString rc.proofToolsRef && builtins.match "refs/heads/[A-Za-z0-9/._+@=,-]+" rc.proofToolsRef != null)) (lib.attrValues cfg.repos);
      message = "burrow.autoland.repos: proofToolsRef must name a branch under refs/heads/.";
    } {
      assertion = lib.all (rc: !(rc ? proofTimeoutMinutes) ||
        (builtins.isInt rc.proofTimeoutMinutes && rc.proofTimeoutMinutes > 0)) (lib.attrValues cfg.repos);
      message = "burrow.autoland.repos: proofTimeoutMinutes must be a positive integer.";
    } {
      # It keeps every repo's hook, which GitHub's deliveries come in on.
      assertion = config.burrow.events.host != null;
      message = "burrow.autoland needs burrow.events.host and .secretFile: GitHub's events reach its passes through them.";
    } {
      # Each PR's class is Conary's, and the merge train is on its log.
      assertion = ledger.enable;
      message = "burrow.autoland needs burrow.ledger: each PR's class comes from Conary's policy (burrow.ledger.policy).";
    } {
      # A check is a build or a run, never both: GitHub's contexts ignore case.
      assertion = both == [ ];
      message = "burrow.autoland: a check can't be in both a repo's proofBuilds and its proofRuns: ${lib.concatStringsSep ", " both}.";
    } {
      # One nothing reads does nothing, without a word: a typo, or
      # a setting a machine takes up before its burrow has it, which drops
      # whatever it replaces (a check's proof) until the burrow catches up.
      assertion = unknown == [ ];
      message = "burrow.autoland.repos: no such setting: ${lib.concatStringsSep ", " unknown}. A repo's settings are the ones the option's description lists; a newer burrow's need that burrow.";
    } {
      # Without them (burrow.dispatch and its fresh runners) there's no prefix
      # to count, and its evidence would count GitHub-hosted ones, silently.
      assertion = lib.all (r: !(cfg.repos.${r}.trainFresh or false) || ledger.freshRunners r != null) (lib.attrNames cfg.repos);
      message = "burrow.autoland.repos: trainFresh counts the machine's fresh runners, and burrow.dispatch with its fresh runners isn't enabled.";
    } {
      # Its rules are what keep anything but the train off its default branch.
      assertion = trains == [ ] || cfg.rulesets && lib.all (r: !(cfg.repos.${r}.directPush or false) && (cfg.repos.${r}.ruleset or true)) trains;
      message = "burrow.autoland: a repo with its train on needs its baseline ruleset (rulesets, and the repo's ruleset) and can't be directPush: only the train may move its default branch.";
    }];

    burrow.proj.enable = true;
    burrow.notify.enable = true;
    burrow.evalReserve.enable = true;
    # What the pipeline is stuck on goes to the inbox as an issue the App
    # opens.
    burrow.proj.inbox.authors = [ settings.accounts.steward ];

    systemd.services = shadow.keys.services // shadow.renderer.services;
    systemd.paths = shadow.renderer.paths // shadow.keys.paths;
    users = shadow.renderer.users;
    # burrow-upkeep's state. What the retired review service kept (its
    # queue, answers, sessions and snapshots) is removed.
    systemd.tmpfiles.settings.burrow = let
      dir = mode: group: { d = { inherit mode user group; }; };
    in {
      "${stateDir}/autoland" = dir "0755" account.group;
      "${stateDir}/autoland/review".R = { };
      "/var/cache/autoland".R = { };
    } // shadow.renderer.tmpfiles;

    burrow.claude.referenceMd = lib.mkOrder 1050 ''
      ## Pull requests

      The repos `settings show` says conaryd lands merge their PRs on their own, through Conary's
      landing flow (conaryd, on every change to a PR); a repo it doesn't land, nothing lands. Open PRs
      ready for review, never as drafts (a draft is left alone until it's ready), then leave them be:

      - Codex reviews every push through its GitHub connector
        (chatgpt-codex-connector[bot]): findings come as review threads, and a
        summary comment says which commit it reviewed. Fix or answer every finding
        (reply on the thread, push the fix) and resolve the thread; a push gets a new
        review. With none, ${if cfg.askAsOwner.repos == [ ] then "the flow can't ask for one: the connector takes that ask from no App" else "in ${lib.concatStringsSep ", " cfg.askAsOwner.repos} the flow asks for one as ${config.burrow.owner} (the bare `@codex review`, once a head), since the connector takes that ask from no App. It posts it through burrow-review-ask, its one door that acts as ${config.burrow.owner}, and the only thing it ever does as them"}.
      - Once it finds nothing on the head, every thread is
        resolved and CI is green on the head, it posts `${cfg.context}` and merges it, `.github/` changes included; the
        branch goes too.${lib.optionalString (trains != [ ]) ''
          In ${lib.concatStringsSep ", " trains} it goes into the repo's merge train
          instead, which lands it once CI is green on it merged onto the default branch with
          the PRs ahead of it (`cn train show OWNER/REPO` says where it is). A `${ledger.trainContext}`
          failure on its head means it broke that merge alone: a Claude job fixes it.''}
      - A settled PR that touches a one-way path (secrets, CODEOWNERS), or
        a repo with no CI, gets a judge: it lands what a revert or a
        follow-up can undo, and sends ${config.burrow.owner} only what can't be undone or is theirs to decide.
        The judge doesn't merge: the flow lands the PR on its verdict.
      - In a repo conaryd lands, only conaryd merges: no session, person or Renovate merges a PR there,
        whatever else here says may.
      - ${config.burrow.owner}'s standing authority: merges, GitHub settings changes and cleanup
        are pre-approved. Take the judgment call first; only a genuine one-way door
        you can't decide waits for them, labelled `${cfg.labels.owner}`. A PR past ${toString cfg.rounds} review rounds isn't theirs:
        its last findings are fixed or answered, and a judge decides.
        `${cfg.labels.hold}` keeps the flow off a PR while it waits on something else (another
        PR, a deploy); one waiting on ${config.burrow.owner}'s OK gets `${cfg.labels.owner}` instead.
        The flow's own labels (${lib.concatMapStringsSep ", " (x: "`${x.name}`") (lib.attrValues cfg.labels.waiting)})
        say which stage of the pipeline a PR is at, one at a time, as its status does: leave them to it.
      - A PR in a repo whose automated work is paused waits with it: `settings allow OWNER/REPO`
        lets its PRs land again where conaryd lands the repo. Never merge one yourself or have
        anyone else do it instead.
      - `sudo -u ${config.burrow.ledger.flow.user} cn flow status OWNER/REPO --data ${config.burrow.ledger.flow.data} --config ${cfg.flowConfigs}/owner/repo.json`
        (lowercased) shows where each open PR of a repo conaryd lands stands, changing nothing:
        the flow's state is its user's to read.
    '';
  };
}
