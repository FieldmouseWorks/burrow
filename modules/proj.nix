# proj: the operator hands project work to an agent inside that project, as a
# background job (crates/burrow-proj). Jobs run as burrow.user, in
# burrow.projectsDir/PROJECT, and keep everything they said in jobsDir. Each
# makes its worktrees in a scratch dir of its own under burrow.scratchDir,
# set aside once the job is over (its scratch.rs) and removed by a root-side
# unit (proj/scratch.nix).
# With proj.inbox, issues labelled for an engine in the projects' GitHub repos
# become jobs too (proj-inbox, in the same crate). A job waiting on a PR
# doesn't hold a slot: proj-watch resumes it when the PR changes. Both are
# burrow.events handlers: a repo's webhook deliveries, the end of a turn and
# their own wake-ups start them, never a timer. With the stall watchdog on,
# proj is one of its sources: each job's wait, as of its last change.
inputs:
{ config, lib, pkgs, options, ... }:
let
  cfg = config.burrow.proj;
  # What marks proj-inbox's own comments on an issue: never a reply, never news.
  inboxMark = "<!-- proj-inbox -->";
  inherit (config.burrow) user projectsDir stateDir;
  inherit (config.burrow.github) machineApp;
  watchWake = "${stateDir}/proj-watch/wake.json";
  inboxWake = "${stateDir}/proj-inbox/wake.json";
  inboxDrainWake = "${stateDir}/proj-inbox/drain-wake.json";
  enginesWake = "${stateDir}/engines-door/wake.json";
  # The pipeline's own repos, whose projects' pipeline jobs get its slots,
  # and the lead ones, what it's built from, whose go first of all (pipeline
  # repos whether or not pipelineRepos lists them).
  leadRepos = lib.attrByPath [ "burrow" "autoland" "leadRepos" ] [ ] config;
  pipelineRepos = lib.attrByPath [ "burrow" "autoland" "pipelineRepos" ] [ ] config ++ leadRepos;
  # What each job waits on, for the stall watchdog, when it's on.
  watchdog = config.burrow.watchdog.enable or false;
  waits = "${cfg.jobsDir}/.waits.json";

  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proj;

  # The flake's value of each option in burrow-settings' schema, for `proj
  # settings show`.
  settingsFile = "burrow/settings.json";
  # Where proj's old roles and models files were, which `proj settings
  # migrate` moves into the settings overlay once.
  oldConfig = "${config.users.users.${user}.home}/.config/proj";
  enginesConfig = pkgs.writeText "proj-engines-door.json" (builtins.toJSON {
    inherit (cfg.engines.door) repo label authors;
    state = "${stateDir}/proj-engines";
    settings = config.burrow.settings.effective;
  });

  creditFile = "${stateDir}/settings/overlay.credit.json";
  anthropicCfg = config.burrow.claude;
  apiModels = if anthropicCfg.api.models != null then anthropicCfg.api.models else anthropicCfg.plugin.models;
  apiDefaultModel = if anthropicCfg.api.defaultModel != null then anthropicCfg.api.defaultModel else anthropicCfg.plugin.defaultModel;
  apiDefaultEffort = if anthropicCfg.api.defaultEffort != null then anthropicCfg.api.defaultEffort else anthropicCfg.plugin.defaultEffort;
  apiKeyFile = anthropicCfg.api.resolvedKeyFile;
  hostClaudePlugin = import ./engines/anthropic/plugin.nix {
    inherit (inputs) self;
    inherit pkgs lib;
    mode = "claude";
    hostMode = true;
    program = lib.getExe' anthropicCfg.package "claude";
    models = anthropicCfg.plugin.models;
    defaultModel = anthropicCfg.plugin.defaultModel;
    defaultEffort = anthropicCfg.plugin.defaultEffort;
    appendSystemPrompt = anthropicCfg.plugin.appendSystemPrompt;
  };
  hostClaudeApiPlugin = import ./engines/anthropic/plugin.nix {
    inherit (inputs) self;
    inherit pkgs lib apiKeyFile;
    mode = "claude-api";
    hostMode = true;
    program = lib.getExe' anthropicCfg.package "claude";
    models = apiModels;
    defaultModel = apiDefaultModel;
    defaultEffort = apiDefaultEffort;
    apiBaseUrl = anthropicCfg.api.baseUrl;
    maxBudgetUsd = anthropicCfg.api.maxBudgetUsd;
    credit = {
      inherit creditFile;
      jobsDir = cfg.jobsDir;
    };
    appendSystemPrompt = anthropicCfg.plugin.appendSystemPrompt;
  };
  antigravityCfg = config.burrow.engines.antigravity or { enable = false; };
  antigravityHostEnabled = (antigravityCfg.enable or false) && (antigravityCfg.host.enable or false);
  # Sandbox-only engine plugins (wired from burrow.agents.engines.<name>.plugin,
  # whose contract says they run only inside that engine's sandbox). Listed in
  # `plugins` so a `--vm` turn can run them inside its sandbox over `agent sh`,
  # and carried with their owner-approved `capabilities` in `sandboxPlugins` so
  # host turns refuse them without running them and `--vm` turns enforce the
  # same `burrow-grants` capability boundary before launch.
  sandboxOnlyEngines = lib.filterAttrs (
    name: e:
    (e.plugin or null) != null
    && name != "claude"
    && name != "claude-api"
    && !(antigravityHostEnabled && name == "antigravity")
  ) (config.burrow.agents.engines or { });
  sandboxOnlyPlugins = lib.mapAttrs (_: e: lib.getExe e.plugin) sandboxOnlyEngines;
  sandboxPluginCapabilities = lib.mapAttrs (_: e: e.capabilities or [ ]) sandboxOnlyEngines;
  # Dual-mode engines (host plugin wired in `plugins`, strict sandbox plugin
  # wired in `burrow.agents.engines`): `--vm` turns run the strict sandbox
  # plugin inside the VM and enforce its owner-approved capabilities.
  vmPlugins = lib.optionalAttrs (
    antigravityHostEnabled && ((config.burrow.agents.engines.antigravity.plugin or null) != null)
  ) {
    antigravity = {
      plugin = lib.getExe config.burrow.agents.engines.antigravity.plugin;
      capabilities = config.burrow.agents.engines.antigravity.capabilities or [ ];
    };
  };
  # The engines wired here, which burrow.proj.plugins only adds to: one of
  # its names replacing them (claude-api's credit and key, an engine's
  # sandbox build) is refused by an assertion below.
  wiredPlugins =
    sandboxOnlyPlugins
    // {
      claude = lib.getExe hostClaudePlugin;
      "claude-api" = lib.getExe hostClaudeApiPlugin;
    }
    // lib.optionalAttrs antigravityHostEnabled {
      antigravity = lib.getExe antigravityCfg.hostPluginPackage;
    };
  replacedPlugins = lib.attrNames (builtins.intersectAttrs wiredPlugins cfg.plugins);
  # Extra plugins in `burrow.proj.plugins` run on the host; prove in a pure,
  # networkless Nix build sandbox that each declares a valid `describe` reply
  # and does NOT require a sandbox (`Sandbox::Needs`), so a sandbox-required
  # plugin can never execute on the host service user at turn time.
  verifyHostPlugin =
    name: pkg:
    pkgs.runCommand "proj-host-plugin-${name}"
      {
        nativeBuildInputs = [ pkgs.jq ];
      }
      ''
        exe=${lib.escapeShellArg (lib.getExe pkg)}
        out_json=$(printf '{"contract":"conary-plugin/v5","kind":"describe"}\n' | "$exe") \
          || { echo "burrow.proj.plugins.${name}: describe failed in pure build sandbox" >&2; exit 1; }
        printf '%s' "$out_json" | jq -e --arg engine ${lib.escapeShellArg name} '
          .contract == "conary-plugin/v1"
          and .by.engine == $engine
          and ((.capabilities.sandbox // "none") != "needs")
        ' >/dev/null || {
          echo "burrow.proj.plugins.${name}: plugin requires a sandbox (Sandbox::Needs) or failed describe validation; wire sandbox plugins under burrow.agents.engines.${name}.plugin instead." >&2
          exit 1
        }
        mkdir -p "$out/bin"
        ln -s "$exe" "$out/bin/${name}"
      '';
  extraHostPlugins = lib.mapAttrs (name: pkg: "${verifyHostPlugin name pkg}/bin/${name}") cfg.plugins;
  hostPlugins = wiredPlugins // extraHostPlugins;

  configFile = pkgs.writeText "proj.json" (builtins.toJSON {
    projects = projectsDir;
    jobs = cfg.jobsDir;
    hostState = "${stateDir}/proj-questions";
    stream = "${stateDir}/proj-stream";
    scratch = config.burrow.scratchDir;
    inherit (cfg) slice;
    inherit (cfg) maxJobs pipelineSlots maxJobsPerProject minFreeMemory jobMemoryMax timeout maxWait stallAfterMinutes awaitHours;
    inherit (config.burrow.events) kick;
    askTimeout = cfg.askTimeout;
    waitingOwnerLabel = "waiting: ${config.burrow.owner}";
    needsOwnerLabel = config.burrow.autoland.labels.owner or cfg.inbox.triage.ownerLabel;
    # What a first job's own awaited PR gets (crates/burrow-proj/src/first.rs).
    firstLabel = if config.burrow.autoland.enable or false then config.burrow.autoland.labels.first else null;
    probe = config.burrow.probe.settings;
    unitsClearSocket = if config.burrow.watchdog.units.enable or false
      then config.burrow.watchdog.units.clearSocket else null;
    wake = watchWake;
    waits = if watchdog then waits else null;
    inherit inboxMark pipelineRepos leadRepos;
    inherit (config.burrow) flake;
    deployed = "/run/current-system/sw/bin/proj";
    apps = lib.mapAttrs (_: app: app.envFile) config.burrow.github.apps;
    machinery = if machineApp == null then null else machineApp.name;
    hostGithubApp = cfg.hostGithubApp;
    githubMeters = config.burrow.github.quotaDir;
    stewardAccount = if config.burrow.autoland.enable or false then { login = "${config.burrow.autoland.app.slug}[bot]"; id = config.burrow.autoland.app.accountId; } else null;
    machineryAccount = if machineApp == null then null else { login = "${machineApp.slug}[bot]"; id = machineApp.accountId; };
    notify = if config.burrow.tools ? notify then lib.getExe config.burrow.tools.notify else null;
    # Whether a plugin may have one is burrow-agent's to know: a job on the
    # host has every server.
    mcpServers = lib.mapAttrs (_: server: removeAttrs server [ "actsAsOwner" ]) config.burrow.mcpServers;
    heavyDir = if config.burrow.cpu.enable or false then config.burrow.cpu.heavy.dir else null;
    heavySlots = if config.burrow.cpu.enable or false then config.burrow.cpu.heavy.slots else 0;
    inherit (cfg) meters;
    # The key the host plugin is given, so route readiness sees it too.
    claudeApiKeyFile = apiKeyFile;
    plugins = hostPlugins;
    sandboxPlugins = sandboxPluginCapabilities;
    inherit vmPlugins;
    settings = config.burrow.settings.effective;
    policyUnit = "proj-policy.service";
    inherit (cfg) layerUnits;
    # The configured sandbox wrapper; without sandboxes there are no VM jobs to stop.
    agentTool = if config.burrow.agents.enable or false then lib.getExe config.burrow.agents.package else null;
    usagePaid = cfg.usage.paid;
    usageTrickle = cfg.usageTrickle;
    pruneAfterDays = cfg.pruneAfterDays;
    inherit oldConfig;
    # A path, not the file: the flake's values include ones that run proj
    # (a repo's proofRuns), so proj's config can't hold them.
    trackedSettings = "/etc/${settingsFile}";
    inbox = if cfg.inbox.enable then {
      state = "${stateDir}/proj-inbox";
      inherit (cfg.inbox) labels roles ownerRole unstickLabel authors vm outsideLabel;
      inherit (cfg.inbox) planning;
      host = config.networking.hostName;
      wake = inboxWake;
      drainWake = inboxDrainWake;
      triage = if cfg.inbox.triage.enable || cfg.inbox.planning then {
        inherit (cfg.inbox.triage) ownerLabel owner skip atOnce drain drainJobs;
        sortUnlabelled = cfg.inbox.triage.enable;
      } else null;
    } else null;
    tools = {
      # A login shell's, for the jobs' Claude.
      bash = "${pkgs.bashInteractive}/bin/bash";
      flock = "${pkgs.util-linux}/bin/flock";
      gh = lib.getExe cfg.gh;
      # gh as the jobs run it, for what proj does on GitHub as a job.
      jobGh = lib.getExe config.burrow.tools.gh;
      git = lib.getExe config.programs.git.package;
      systemctl = "${pkgs.systemd}/bin/systemctl";
      systemdRun = "${pkgs.systemd}/bin/systemd-run";
      timeout = "${pkgs.coreutils}/bin/timeout";
    };
  });
  # The command, with this machine's config. Always this one: a turn that
  # outlived a switch runs the binary it started with, and its Claude's proj
  # calls get the new one with its own config, never the old. PROJ_SELF is how
  # it knows which it is: this script, not the binary, since a switch can change
  # the config alone (slot.rs, the hand-over).
  proj = pkgs.writeShellScriptBin "proj" ''
    export PROJ_CONFIG=${configFile} PROJ_SELF=$0
    exec ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proj}/bin/burrow-proj "$@"
  '';

  # Reconciliation can wait for another reader or a large retained queue.
  # Activation waits only for exec, never for that background work to drain.
  policyService = {
    Type = "exec";
    ExecStart = "${proj}/bin/proj _policy";
    Restart = "on-failure";
    RestartSec = "2s";
  };

  # proj-inbox, with the same config, whose inbox part is its own. The turns
  # it starts are proj's (PROJ_SELF), as if a job's Claude had run proj.
  inbox = pkgs.writeShellScriptBin "proj-inbox" ''
    export PROJ_CONFIG=${configFile} PROJ_SELF=${proj}/bin/proj
    exec ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proj}/bin/burrow-proj-inbox "$@"
  '';
  retryServices = {
    # Keep the original census locked across consumer restarts and deployments.
    # The sleeping process owns no job slots; running turns and the separate
    # emergency pool continue. Only the current scheduler uses the new
    # census lock. Type=notify makes the lock, not process startup, readiness.
    proj-retry-barrier = {
      burrow.pipeline.layer = "essential";
      description = "Fence retained proj schedulers during deployment";
      wantedBy = [ "multi-user.target" ];
      restartIfChanged = false;
      serviceConfig = {
        User = user;
        Type = "notify";
        NotifyAccess = "all";
        Restart = "on-failure";
        ExecStart = pkgs.writeShellScript "proj-retry-barrier" ''
          ${pkgs.coreutils}/bin/mkdir -p ${lib.escapeShellArg cfg.jobsDir}/.slots
          exec ${pkgs.util-linux}/bin/flock --exclusive ${lib.escapeShellArg cfg.jobsDir}/.slots/.lock \
            ${pkgs.runtimeShell} -c '${pkgs.systemd}/bin/systemd-notify --ready; exec ${pkgs.coreutils}/bin/sleep infinity'
        '';
      };
    };
    proj-retry-transfer = {
      burrow.pipeline.layer = "essential";
      description = "Transfer retained proj retries to the deployed scheduler";
      wantedBy = [ "multi-user.target" ];
      requires = [ "proj-retry-barrier.service" ];
      after = [ "proj-retry-barrier.service" ];
      serviceConfig = {
        User = user;
        ExecStart = "${proj}/bin/proj _retry-transfer";
        Restart = "on-failure";
        RestartSec = 2;
      };
    };
  };

in
{
  imports = [
    ./updates/health-options.nix
    (import ./common.nix inputs)
    { key = "burrow/settings"; imports = [ (import ./settings.nix inputs) ]; }
    (lib.mkRemovedOptionModule [ "burrow" "proj" "paused" ] "Use burrow.settings.allowed and settings pause OWNER/REPO; runtime pauses need no deploy.")
    { key = "burrow/anthropic"; imports = [ (import ./engines/anthropic.nix inputs) ]; }
    { key = "burrow/events"; imports = [ (import ./events.nix inputs) ]; }
    { key = "burrow/watchdog/sources"; imports = [ ./watchdog/sources.nix ]; }
    { key = "burrow/github"; imports = [ (import ./github.nix inputs) ]; }
    { key = "burrow/probe"; imports = [ (import ./probe.nix inputs) ]; }
    (import ./proj/scratch.nix inputs)
    # Who Renovate is: its App (updates.renovate.app) is one of the settings
    # this module renders for `proj settings show` (settings/tracked.nix),
    # and its default is derived, so it has to be here with proj alone too.
    (import ./updates/renovate-identity.nix inputs)
  ];

  options.burrow.proj = {
    enable = lib.mkEnableOption "proj, background agent jobs in each project";
    slice = lib.mkOption {
      type = lib.types.str;
      default = "claude-jobs.slice";
      internal = true;
      readOnly = true;
      description = "The slice of the user's manager each job's unit runs in.";
    };
    layerUnits = lib.mkOption {
      type = lib.types.attrsOf (lib.types.enum [ "train" "proofs" "review" "jobs" ]);
      default = { };
      internal = true;
      description = ''
        System service units (`NAME.service`) allowed to assign a job's
        pipeline layer via `proj run --layer`, mapped to each unit's own
        `burrow.pipeline.layer` (never below it).
      '';
    };
    usage.paid = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether paid extra usage is enabled. Otherwise usage limits mean waiting for reset, never asking the owner to raise a cap.";
    };

    meters = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Claude's meter from usage-reset (claude.json), which proj reads for its usage hold; null disables it.";
    };

    claudeApi.keyFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/run/secrets/anthropic-api-key";
      description = ''
        A file holding only the Anthropic API key the `claude-api` engine
        runs on, readable by the jobs' user and kept out of the store (a
        sops-nix secret, say). The `claude-api` engine plugin opens it for
        that engine's runs alone; no other turn sees it, and every other
        turn starts with no API credential at all. Null refuses every
        `claude-api` launch. The credit it spends is metered by
        `proj.apiCredit` (docs/settings.md).
      '';
    };
    plugins = lib.mkOption {
      type = lib.types.attrsOf lib.types.package;
      default = { };
      description = ''
        Additional Conary `conary-plugin v5` (`job`) engine plugin packages
        available to host `proj` turns, keyed by engine name. Built-in
        Anthropic plugins (`claude`, `claude-api`) and enabled engine plugins
        registered in `burrow.agents.engines` are wired automatically, and
        this may not name one of them.
      '';
    };
    jobsDir = lib.mkOption {
      type = lib.types.str;
      default = "/data/dev/jobs";
      description = "Where each job's prompts, transcript and answer are kept.";
    };
    maxJobs = lib.mkOption {
      type = lib.types.ints.positive;
      default = 4;
      description = ''
        How many jobs run Claude at once. The rest wait in line (`proj state`
        says queued), so a launcher can hand over as much work as it likes.
        Each headless Claude holds a few GB. One more, run `--unstick` (the
        stuck issue's, `inbox.unstickLabel`), has a slot of its own besides.
      '';
    };
    pruneAfterDays = lib.mkOption {
      type = lib.types.ints.positive;
      default = 14;
      description = ''
        Days after a job ends that its folder, and its control folder, are
        kept. Past them, an ended job that holds nothing open (no question,
        await, transfer or usage reset), that the stall watchdog doesn't
        hold and no inbox record names, is pruned at the next turn's end
        (proj-prune): a line of jobs/.pruned keeps its outcome, link and
        last turn, and `proj lifecycle`, `state`, `find`, `why` and `log`
        answer from it as for the ended job it was. A job with a turn in an
        API credit's current cycle is kept, as its meter counts it.
      '';
    };
    usageTrickle = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2;
      description = ''
        Maximum concurrent ordinary Claude turns while the queue from a usage
        hold drains after its reset. Running turns count towards this limit;
        the usual priority and project limits still apply. The emergency
        --unstick slot is independent. Once no pre-reset turn is
        queued, maxJobs applies again.
      '';
    };
    pipelineSlots = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = if cfg.maxJobs > 1 then 1 else 0;
      defaultText = lib.literalExpression "if maxJobs > 1 then 1 else 0";
      description = ''
        Of the maxJobs slots, how many only pipeline jobs in the pipeline's
        own projects (`proj run --pipeline` in the machine's flake,
        `burrow.flake`, or in a project whose clone's origin is one of
        `burrow.autoland.pipelineRepos` or `leadRepos` on GitHub: the update
        job's fixes, the steward's jobs there, their issues) may take, so
        work on the pipeline itself waits only on other such work, never on
        everyone else's long jobs; a lead repo's go first of all, ahead of
        the other pipeline jobs too, but leave them these slots while one
        waits. All of them leave everyone else one of the other slots while
        one of theirs waits and none runs. A pipeline job in any other project is a
        steward job: ahead of the line, but within its project's cap and
        never in these slots; `proj status` and its turn's journal say so,
        origin and all.
      '';
    };
    maxJobsPerProject = lib.mkOption {
      type = lib.types.ints.positive;
      default = lib.max 1 (cfg.maxJobs - cfg.pipelineSlots - 1);
      defaultText = lib.literalExpression "max 1 (maxJobs - pipelineSlots - 1)";
      description = ''
        The most slots one project's jobs hold at once, the pipeline's own
        repos' pipeline jobs aside.
        Its next one waits, and lets other projects' by meanwhile, so one
        project's jobs never fill the machine. The last of these stays free
        for the project's steward jobs (`proj run --pipeline`, there a pipeline
        job goes within this cap): its other jobs, `--first` ones and ones
        that waited `maxWait` included, hold at most maxJobsPerProject - 1,
        or the one slot when this is 1, so its own lanes can't hold up its
        gates and conflict fixes. Steward jobs may use the whole share.
      '';
    };
    minFreeMemory = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 4096;
      description = ''
        MiB the machine must have to spare (available memory plus what the ZFS
        ARC would give back) before another job starts while one is running.
      '';
    };
    jobMemoryMax = lib.mkOption {
      type = lib.types.str;
      default = "infinity";
      example = "8G";
      description = ''
        The most memory one job may hold (systemd's MemoryMax). None by
        default: a job is the first thing the kernel kills when the machine
        runs short (OOMScoreAdjust 500), and systemd-oomd watches the jobs'
        slice (burrow.ops.oomd), so a cap only kills one while memory sits
        free. With one, past it the kernel kills the job's biggest process,
        usually a build or evaluation it ran, and the job carries on, told
        that command was killed.
      '';
    };
    timeout = lib.mkOption {
      type = lib.types.str;
      default = "4h";
      example = "90m";
      description = ''
        How long one turn may run (coreutils timeout's units) before it's
        stopped, so a stuck job can't hold its place for good. A job can set
        its own (`proj run --timeout`), and stop sooner once it has gone quiet
        (`--idle`), as the steward's do (`burrow.autoland.jobTimeoutMinutes`,
        `jobIdleMinutes`). Time a turn spends waiting in line inside its run
        doesn't count: each turn's commands get PROJ_WAIT_DIR, where one that
        waits for something shared (a machine-wide lock) keeps a file, locked,
        saying what for, while it waits; the stall watchdog holds that wait
        to stallAfterMinutes instead.
      '';
    };
    maxWait = lib.mkOption {
      type = lib.types.ints.positive;
      default = 1800;
      description = ''
        Seconds a queued turn waits before it counts as --first, so --first
        ones can't keep jumping ahead of it.
      '';
    };
    stallAfterMinutes = lib.mkOption {
      type = lib.types.ints.positive;
      default = 120;
      description = ''
        How long a turn may wait in line, for a slot or inside its run (a
        command of its holding a file in its PROJ_WAIT_DIR: its timeout
        stands still meanwhile), before the stall watchdog, when it's on,
        takes it. A turn running past its timeout, one awaiting GitHub past
        awaitHours, or one that ended without saying what comes next, it
        takes then.
      '';
    };
    askTimeout = lib.mkOption {
      type = lib.types.ints.positive;
      default = 21600;
      description = "Seconds before an unanswered question takes its reversible default or releases a one-way decision to the owner.";
    };

    awaitHours = lib.mkOption {
      type = lib.types.ints.positive;
      default = 24;
      description = ''
        How long a job waits on a PR or issue (`proj await`) that doesn't
        change before it's resumed anyway, told so.
      '';
    };
    hostGithubApp = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = if cfg.gh == config.burrow.github.machineGh && machineApp != null then machineApp.name else null;
      defaultText = lib.literalMD "machinery for the default gh; null for an override";
      internal = true;
      description = "The installation App cfg.gh authenticates as; overrides may declare their identity here.";
    };
    gh = lib.mkOption {
      type = lib.types.package;
      default = config.burrow.github.machineGh;
      defaultText = lib.literalExpression "config.burrow.github.machineGh";
      internal = true;
      description = "The gh proj-watch, proj-inbox and the engines door ask GitHub with (the test's is a stand-in).";
    };

    engines.door = {
      enable = lib.mkEnableOption "switching saved engine setups from an author's issue, without an agent";
      repo = lib.mkOption {
        type = lib.types.str;
        example = "sam/homelab";
        description = "OWNER/NAME of the repo whose engines issues switch this machine's saved setups. The machine flake sets it.";
      };
      label = lib.mkOption {
        type = lib.types.str;
        default = "engines";
        description = "The label on an issue asking for list, use NAME or use back.";
      };
      authors = lib.mkOption {
        type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
        default = cfg.inbox.authors;
        defaultText = lib.literalExpression "config.burrow.proj.inbox.authors";
        description = "GitHub accounts, with immutable numeric IDs, whose issues may switch setups. Anyone else's text, including an edit, is ignored.";
      };
    };

    inbox = {
      planning = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Plan inbox tasks on fresh planner-role sessions before implementation.
          Large tasks become ordered child issues, with a durable parent
          checklist. Durable creation receipts admit generated children without
          adding their creator to inbox.authors.
        '';
      };
      enable = lib.mkEnableOption ''
        proj-inbox: an open issue carrying a label in `inbox.labels` in a project's GitHub repo,
        opened by one of `inbox.authors`, becomes a proj job in that project; its
        answers go back as comments and their replies there continue it
      '';
      labels = lib.mkOption {
        type = lib.types.attrsOf (lib.types.strMatching "[a-z0-9][a-z0-9-]*");
        default = { claude = "claude"; };
        description = "Issue labels and the engine each starts. Each label is created in each repo.";
      };
      roles = lib.mkOption {
        type = lib.types.attrsOf (lib.types.strMatching "[a-zA-Z0-9-]+");
        default = {};
        description = "Machine issue labels mapped to roles (for example career-drift), including machines without a GitHub App. The unstick label comes first and uses stuck; other bot issues use machine-inbox. Roles select the engine each turn; engine labels only enroll these issues.";
      };
      ownerRole = lib.mkOption {
        type = lib.types.nullOr (lib.types.strMatching "[a-zA-Z0-9-]+");
        default = null;
        example = "inbox";
        description = "The role the authors' own issues run as when no rule above names one. Roles select the engine each turn; engine labels only enroll these issues. Null keeps label routing alone.";
      };
      unstickLabel = lib.mkOption {
        type = lib.types.str;
        default = "unstick";
        description = ''
          An inbox issue with this label too is about what the pipeline is
          stuck on (the steward's stuck issue has it): its job runs
          `proj run --unstick`, in a slot of its own past maxJobs, so it never
          waits in the line it may be about. Put on an issue whose job is
          still waiting for its first turn, it starts that job over that way.
        '';
      };
      authors = lib.mkOption {
        type = lib.types.listOf (import ../lib/github-author.nix { inherit lib; });
        default = [ ];
        example = [ { login = "octocat"; id = 1; } ];
        description = ''
          GitHub accounts, with immutable numeric IDs, whose issues and replies the agents act on. Anyone else's
          are left alone, labelled or not: an issue is a task given to an agent
          with your logins.
        '';
      };
      vm = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Run issue jobs in Claude agent sandboxes (proj run --vm).";
      };
      outsideLabel = lib.mkOption {
        type = lib.types.str;
        default = "outside text";
        description = ''
          The label on an issue carrying text from outside `authors`, whoever
          filed it: a game server filing its players' reports with an author's
          token, say. It never becomes a job, and is never sorted or handed on.
          Whatever files such issues puts this label on as it opens them.
          Created in each repo; "" turns it off.
        '';
      };
      triage = {
        enable = lib.mkEnableOption ''
          triage: every other open issue one of `inbox.authors` opened in a
          project's repo is sorted by a job of its own (the `triage` role's
          engine), which changes nothing and answers with a verdict the inbox
          carries out: `ready`, `later` or `tracker` as a label, the owner's
          call as `ownerLabel` and an assignment to `owner`, a duplicate or
          something already done closed with why. A finished inbox job's issue
          is closed whether this is on or not
        '';
        ownerLabel = lib.mkOption {
          type = lib.types.str;
          default = lib.attrByPath [ "burrow" "autoland" "labels" "owner" ] "needs-owner" config;
          defaultText = lib.literalExpression ''config.burrow.autoland.labels.owner, or "needs-owner"'';
          description = "The label on an issue only the owner can settle.";
        };
        owner = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = lib.attrByPath [ "burrow" "notify" "assignee" ] null config;
          defaultText = lib.literalExpression "config.burrow.notify.assignee";
          description = "The GitHub login such an issue is assigned to, so GitHub tells them; null assigns nobody.";
        };
        skip = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [ "probe" "undo" "flaky" ];
          apply = names: lib.unique (names ++ lib.optional cfg.engines.door.enable cfg.engines.door.label ++ lib.optional config.burrow.settings.door.enable config.burrow.settings.door.label);
          description = "Labels whose issues other machinery owns: never sorted or handed on. The engines door's configured label always joins them while the door is on.";
        };
        atOnce = lib.mkOption {
          type = lib.types.ints.positive;
          default = 2;
          description = "Sorting jobs at once, across every repo. Each waits in line behind work someone asked for.";
        };
        drain = lib.mkOption {
          type = lib.types.nullOr (lib.types.strMatching "[a-z0-9][a-z0-9-]*");
          default = null;
          example = "claude";
          description = ''
            Hand `ready` issues to this engine's inbox label whenever it has an
            idle slot (usage left, nobody in line and a slot free beyond
            pipelineSlots), one a pass, the
            pipeline's repos first, then the oldest. Null hands none on.
          '';
        };
        drainJobs = lib.mkOption {
          type = lib.types.ints.positive;
          default = 2;
          description = "Handed-on issues with a queued or running turn, plus enrollments awaiting a job, across enabled repos.";
        };
      };
    };
  };

  config = lib.mkIf cfg.enable (lib.mkMerge [ {
    assertions = [{
      assertion = cfg.pipelineSlots < cfg.maxJobs;
      message = "burrow.proj.pipelineSlots: leave other jobs at least one of the maxJobs slots.";
    } {
      assertion = !cfg.inbox.planning || !cfg.inbox.vm;
      message = "burrow.proj.inbox.planning runs its planner jobs on the host; it cannot run inside an agent VM.";
    } {
      assertion = replacedPlugins == [ ];
      message = "burrow.proj.plugins adds engines; ${lib.concatStringsSep ", " replacedPlugins} already has its plugin wired (claude and claude-api, or burrow.agents.engines), which it would replace.";
    }] ++ lib.mapAttrsToList (unit: layer: let
      name = lib.removeSuffix ".service" unit;
      service = config.systemd.services.${name} or null;
    in {
      assertion = lib.hasSuffix ".service" unit
        && service != null
        && (service.enable or false)
        && (service.burrow.pipeline.layer or null) == layer;
      message = "burrow.proj.layerUnits.${unit}: must name an enabled systemd service whose burrow.pipeline.layer is ${layer}.";
    }) cfg.layerUnits;
    # Claude Code too, for when burrow.claude (which also installs it) is off.
    environment.systemPackages = [ proj config.burrow.claude.package ];
    environment.etc.${settingsFile}.text = builtins.toJSON (import ./settings/tracked.nix { inherit lib options; });
    burrow.updates.health.proj-config = ''
      if [ "$(id -un)" = ${lib.escapeShellArg user} ]; then
        exec ${proj}/bin/proj check-config
      else
        exec ${pkgs.util-linux}/bin/runuser -u ${lib.escapeShellArg user} -- ${proj}/bin/proj check-config
      fi
    '';
    burrow.updates.health.proj-role-migration = let check = "${proj}/bin/proj settings _migration-ready"; in ''
      if [ "$(id -un)" = ${lib.escapeShellArg user} ]; then
        exec ${check}
      else
        exec ${pkgs.util-linux}/bin/runuser -u ${lib.escapeShellArg user} -- ${check}
      fi
    '';
    burrow.updates.requiredHealth = [ "proj-config" "proj-retry-transfer" "proj-role-migration" ];
    burrow.updates.health.proj-retry-transfer = ''
      ${pkgs.systemd}/bin/systemctl is-active --quiet proj-retry-barrier.service &&
      ${pkgs.systemd}/bin/systemctl is-active --quiet proj-retry-transfer.service
    '';

    burrow.tools.proj = proj;
    systemd.paths.burrow-settings-reconcile = {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "multi-user.target" ];
      # The level too: below `jobs` every automated job parks, and at it
      # they're released (burrow-proj's policy.rs).
      pathConfig.PathChanged = [ config.burrow.settings.effective.overlay config.burrow.pipeline.file ];
    };
    burrow.timerReason.burrow-settings-reconcile = "a backstop for what its path and wake events miss: a job unit started under an older policy (burrow#1693 traces it to an event)";
    systemd.timers.burrow-settings-reconcile = {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "timers.target" ];
      timerConfig = { OnBootSec = "1s"; OnUnitInactiveSec = "30s"; };
    };
    burrow.timerReason.proj-prune = "ended job folders age out with time even while the pipeline and its events are off; no event says one aged out";
    systemd.timers.proj-prune = {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = "daily";
        Persistent = true;
      };
    };
    systemd.services = {
      # Once: the settings record that they took them. Until then proj
      # refuses role settings, so the units that start or switch turns wait
      # on it; admission's own overlay stays readable throughout.
      proj-settings-migrate = {
        burrow.pipeline.layer = "essential";
        description = "Move proj's old roles and models files into the settings";
        restartIfChanged = false;
        wantedBy = [ "multi-user.target" ];
        before = [
          "burrow-engines-door.service" "proj-inbox.service" "proj-inbox-drain.service"
          "proj-watch.service"
          "proj-retry-transfer.service"
        ];
        serviceConfig = {
          Type = "notify";
          Restart = "on-failure";
          User = user;
          ExecStart = "${proj}/bin/proj settings migrate --fence";
          TimeoutStartSec = "infinity";
        };
      };
      # A finished job's folders, once they've aged out (prune.rs).
      proj-prune = {
        burrow.pipeline.layer = "essential";
        description = "Prune proj jobs that ended more than ${toString cfg.pruneAfterDays} days ago";
        serviceConfig = {
          Type = "oneshot";
          User = user;
          ExecStart = "${proj}/bin/proj _prune";
          Nice = 19;
          IOSchedulingClass = "idle";
        };
      };
      burrow-settings-reconcile = {
        burrow.pipeline.layer = "essential";
        description = "Vacate and restore repository work from live settings";
        # Run at boot and on each switch once multi-user.target starts (after
        # systemd has reloaded and user managers have finished re-executing),
        # rather than from a path watch on /run/current-system that fires mid-switch.
        wantedBy = [ "multi-user.target" ];
        after = [ "linger-users.service" ];
        restartIfChanged = false;
        serviceConfig = policyService // {
          User = user;
        };
      };
    } // lib.genAttrs [ "proj-watch" "proj-watch@" ] (name: {
      burrow.pipeline.layer = "jobs";
      description = "Resume proj jobs whose awaited PRs and issues changed${lib.optionalString (name == "proj-watch@") " in %I"}";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        Type = "oneshot";
        User = user;
        ExecStart = "${proj}/bin/proj _watch${lib.optionalString (name == "proj-watch@") " %I"}";
      };
    }) // retryServices;
    # Jobs are units in the user's systemd manager, so they outlive the session
    # that started them.
    users.users.${user}.linger = lib.mkDefault true;

    # A finished job's folders, once they've aged out (prune.rs): kicked at
    # each turn's end (proj _ended) and by the events catch-up, with
    # proj-prune.timer running daily as an essential backstop while the
    # pipeline and its events service are off.
    burrow.events.handlers.proj-prune = {
      events = [ ];
      repos = [ ];
      perRepo = false;
      unit = "proj-prune";
    };
    # Jobs that ended their turn waiting on GitHub (proj await) get the next
    # one when what they wait on changes, so waiting holds no slot. A PR's or
    # issue's events start the look at its repo (proj-watch@OWNER-REPO), and so
    # does the end of a turn that awaits it; the deadline is booked in its
    # wake file.
    burrow.events.handlers.proj-watch = {
      events = [ "pull_request" "pull_request_review" "pull_request_review_comment" "issue_comment" "issues" "check_suite" "status" ];
      unit = "proj-watch";
      wake = watchWake;
    };
    # The end of each job's turn (proj _ended), which each turn's unit starts
    # as it goes: in a unit of its own, so what kills the turn's whole cgroup
    # (systemd-oomd) leaves it be. The job comes in its environment, from the
    # instance name: a job's id is its project's folder name, spaces, `%` and
    # all.
    systemd.user.services.proj-policy = {
      burrow.pipeline.layer = "essential";
      description = "Reconcile repository work when admission capacity changes";
      restartIfChanged = false;
      unitConfig.ConditionUser = user;
      serviceConfig = policyService;
    };
    systemd.user.services."proj-ended@" = {
      burrow.pipeline.layer = "essential";
      description = "The end of a turn of proj job %I";
      unitConfig.ConditionUser = user;
      environment.PROJ_ENDED = "%I";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${proj}/bin/proj _ended";
      };
    };
    systemd.tmpfiles.rules = [
      "d ${cfg.jobsDir} 0755 ${user} ${config.users.users.${user}.group} -"
      "d ${stateDir}/proj-questions 0700 ${user} ${config.users.users.${user}.group} -"
      # The change stream's subscriber sockets: the user's own readers bind here.
      "d ${stateDir}/proj-stream 0700 ${user} ${config.users.users.${user}.group} -"
      "d ${stateDir}/proj-watch 0755 ${user} ${config.users.users.${user}.group} -"
      # Each job's scratch (burrow-proj's scratch.rs), set aside once the job is
      # over and removed then (proj/scratch.nix): no age here.
      "d ${config.burrow.scratchDir}/jobs 0755 ${user} ${config.users.users.${user}.group} -"
    ];

    # What every job waits on, for the stall watchdog: proj rewrites it, and
    # kicks the watchdog, each time a job's wait changes, so an old file is
    # no news.
    burrow.watchdog.sources.proj = {
      file = waits;
      about = "proj, the machine's Claude jobs";
      look = "`proj status` lists the jobs, and `proj log ID` (with --raw, its whole stream) shows what one did and where it stopped; `proj reply ID \"...\"` gives it its next turn, and `proj stop ID` ends one that's finished or no longer wanted.";
    };

    burrow.claude.referenceMd = lib.mkOrder 700 ''
      ## Projects, from the operator

      ${config.burrow.owner} talks to one chat, the operator, for machine and project work alike. For
      project work, hand it to a Claude inside that project, so it gets the
      project's own instructions and history:

          proj list                         projects in ${projectsDir}
          proj run web "the task"           start a job; prints its id
          proj run --first web "the task"   the same, ahead of the line
          proj run --pipeline burrow "..."  work on the pipeline itself: first of all, in its own slot
          proj run --app NAME web "task"    acting on GitHub as the App NAME
          proj run --role NAME web "task"   on the engine the settings give the role NAME
          proj status                       what's running, what finished
          proj status --line                every turn in line, next first, and its wait
          proj state --json                 the live snapshot: queue, every slot and its holder, meters, holds
          proj log ID                       its answer (--turn N for an earlier one, --raw for everything)
          proj reply ID "follow-up"         continue the same conversation
          proj stop ID                      end it: its running turn, and anything it awaits

      Jobs run in the background and survive this session ending. At most
      ${toString cfg.maxJobs} run at once, ${toString cfg.maxJobsPerProject} from any one project; the rest are queued. Use --first when ${config.burrow.owner} is
      waiting on the answer, and --pipeline for work on the steward, its reviewers, CI or proj${lib.optionalString (leadRepos != [ ]) " (in ${lib.concatStringsSep ", " leadRepos}, what the pipeline is built from, it goes first of all)"}. Check on them,
      relay results to ${config.burrow.owner}, and follow up yourself where the answer is obvious.
      Each turn ends saying what comes next: `proj await PR-URL` when it waits
      on GitHub (CI, a review; it's resumed when the PR changes, holding no slot
      meanwhile), `proj ask --default "TEXT" [--one-way]` when its answer is a question for you to settle or
      relay (`proj status` marks it [asks]; `proj reply` answers; a reversible default runs after ${toString cfg.askTimeout}s without an answer, a one-way default stays open for the owner), `proj done`
      when it's finished. One that won't say is marked [no next step]${lib.optionalString watchdog ", and the stall watchdog takes it"}.
      Check machine facts with `proj probe QUESTION...` before asking anyone; jobs never open probe issues.
      Which engine, model and effort runs each role are settings: `proj settings
      show` has them and their declared defaults, `proj settings role ROLE ENGINE
      [over PCT ENGINE]...` (where its turns go on to when an engine is short),
      `model ROLE ENGINE MODEL|- [EFFORT]` and `offer ENGINE models|efforts ...`
      change them, and `proj engines save|use NAME|use back` keeps named sets of
      them. A model or effort must be one its engine offers. `ROLE@OWNER/REPO`
      beats the bare role in that repo, a named role beats `*`.
      A job can't ask ${config.burrow.owner} anything: R2 commands get refused, so bring those to
      them. ${config.burrow.owner} can also open any project's own session directly from their phone.
      A Claude job has the machine's MCP servers but not the claude.ai connectors
      (mail, calendar, drive) or skills: work that needs those is a session's.
    '';
  }

  (lib.mkIf cfg.engines.door.enable {
    assertions = [{
      assertion = cfg.engines.door.authors != [ ];
      message = "burrow.proj.engines.door.authors: name who may switch this machine's engines.";
    }];
    burrow.events.handlers.engines = {
      events = [ "issues" ];
      unit = "burrow-engines-door";
      perRepo = false;
      repos = [ cfg.engines.door.repo ];
      wake = enginesWake;
      gap = 2;
    };

    # Written beside the wake file by a pass GitHub's rate limit holds off
    # (burrow-github's deferred); one deferred past its grace is a stall.
    burrow.watchdog.sources.engines-door = {
      file = "${lib.removeSuffix ".json" enginesWake}.watch.json";
      about = "The engines door";
      look = "journalctl -u burrow-engines-door: its pass was held off by GitHub's rate limit (`gh api rate_limit` with the workers token says until when). Requests wait meanwhile; cut the other consumers' calls on the installation.";
    };
    systemd.tmpfiles.rules = [
      "d ${stateDir}/proj-engines 0700 ${user} ${config.users.users.${user}.group} -"
      "d ${stateDir}/engines-door 0755 ${user} ${config.users.users.${user}.group} -"
    ];
    systemd.services.burrow-engines-door = {
      burrow.pipeline.layer = "essential";
      description = "Switch saved engine setups from issues in ${cfg.engines.door.repo}";
      requires = [ "proj-settings-migrate.service" ];
      after = [ "network-online.target" "proj-settings-migrate.service" ];
      wants = [ "network-online.target" ];
      path = [ cfg.gh ];
      environment.GH_NO_UPDATE_NOTIFIER = "1";
      environment.BURROW_DOOR_WAKE = enginesWake;
      environment.BURROW_DOOR_WATCHDOG_KICK = lib.mkIf (config.burrow.watchdog.enable or false) "${config.burrow.events.kick}/watchdog";
      serviceConfig = {
        Type = "oneshot";
        User = user;
        ExecStart = "${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engines-door}/bin/burrow-engines-door ${enginesConfig}";
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "full";
        TimeoutStartSec = "5min";
      };
    };
  })

  (lib.mkIf cfg.inbox.enable {
    assertions = [{
      assertion = cfg.inbox.authors != [ ];
      message = "burrow.proj.inbox.authors: name who may hand the agents issues.";
    }];
    environment.systemPackages = [ inbox ];
    # The steward has it forget a repo GitHub's name now means another of.
    burrow.tools.proj-inbox = inbox;
    # A repo's issue events start its look (proj-inbox@OWNER-REPO), and so
    # do the start and end of each of its jobs' turns (proj run --kick): it
    # posts the answer once one has ended.
    burrow.events.handlers.proj-inbox = {
      events = [ "issues" "issue_comment" "pull_request" ];
      unit = "proj-inbox";
      # The inbox reads a PR only when it closes an issue a job holds.
      pullRequestActions = [ "closed" ];
      # An issue's event has its pass look at that issue alone, rather than
      # list every open one (inbox.rs, `Pass::scope`).
      issueNumbers = true;
      wake = inboxWake;
    };
    # The drain's own pass (proj-inbox drain): every turn's end kicks it
    # while a ready issue waits for a slot, and the drain books it in its
    # wake file. It reads the passes' saved ready lists and lists nothing;
    # its kicks within the gap come to one pass.
    burrow.events.handlers.proj-inbox-drain = {
      events = [ ];
      unit = "proj-inbox-drain";
      perRepo = false;
      wake = inboxDrainWake;
    };
    systemd.services = lib.genAttrs [ "proj-inbox" "proj-inbox@" ] (name: {
      burrow.pipeline.layer = "jobs";
      description = "Hand GitHub issues labelled ${lib.concatStringsSep ", " (lib.attrNames cfg.inbox.labels)} to proj jobs${lib.optionalString (name == "proj-inbox@") " in %I"}";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      serviceConfig = {
        Type = "oneshot";
        User = user;
        ExecStart = "${inbox}/bin/proj-inbox${lib.optionalString (name == "proj-inbox@") " %I"}";
      };
    }) // {
      proj-inbox-drain = {
        burrow.pipeline.layer = "jobs";
        description = "Hand a ready GitHub issue to an idle slot (proj-inbox's drain)";
        after = [ "network-online.target" ];
        wants = [ "network-online.target" ];
        serviceConfig = {
          Type = "oneshot";
          User = user;
          ExecStart = "${inbox}/bin/proj-inbox drain";
        };
      };
    };
    systemd.tmpfiles.rules = [ "d ${stateDir}/proj-inbox 0755 ${user} ${config.users.users.${user}.group} -" ];

    burrow.claude.referenceMd = lib.mkOrder 701 ''
      Issues work too: label one `${lib.concatStringsSep "` or `" (lib.attrNames cfg.inbox.labels)}` in a project's GitHub repo
      (opened by ${lib.concatStringsSep " or " (map (a: a.login) cfg.inbox.authors)}) and within seconds it's a job there.
      The answer comes back as a comment, a reply on the issue continues the job,
      and closing it or taking the label off ends it. `proj-inbox status` shows
      which issue is which job.${lib.optionalString (machineApp != null) " A person's issue's job acts on GitHub as
      them; a bot's acts as the App ${machineApp.slug}."}
      A job that ends `proj done` closes its issue; reopen it to pick the work back up.${lib.optionalString cfg.inbox.triage.enable "\nEvery other issue the authors open is sorted on its own (`ready`, `later`, `tracker`, `${cfg.inbox.triage.ownerLabel}`, or closed as a duplicate or done), so file what you find as an issue and leave it: you needn't label it.${lib.optionalString (cfg.inbox.triage.drain != null) " `ready` ones go to ${cfg.inbox.triage.drain} on idle slots."}"}
    '';
  })
  ]);
}
