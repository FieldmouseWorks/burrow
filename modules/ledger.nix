# ledger: Conary's ledger of every PR on the machine's repos (its `cn`): who
# made each change and why, its revisions, the checks and reviews on them,
# and where it landed. On each PR event for a repo, burrow-events starts that
# repo's sync, which records what's new; the full pass syncs every repo of
# `owners`. It reads GitHub, and writes only the ledger's anchor (a ref in
# `anchorRepo` holding the log's head, so a log that loses ops is refused)
# and each repo's notes (`refs/notes/conary`, a landed change's public-safe
# slice on its trunk commit). `cn why FILE:LINE` in a checkout answers from
# the ledger here, and from the notes in any other clone; `cn verify` checks
# the ledger against the anchor. With `daemon`, conaryd serves the ledger's
# calls on a socket for everything else on the machine: read-only, as a user
# of its own, with no network and no git. Every Claude of burrow.user gets
# them, and `why`, as the `conary` MCP server (conary-mcp). With `door`, an
# `undo` issue in a repo (the probe's, by default) asks the ledger for an
# undo with no Claude in between (crates/burrow-conary, ledger_door.rs). With
# `gateReuse`, a conaryd of its own answers CI's gate-reuse lookups over
# HTTP (Conary's docs/gate-reuse.md), apart from the socket's.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.ledger;
  # The Conary burrow's crates link: the package is held to it.
  conary = inputs.self.lib.conary;
  inherit (config.burrow) user;
  inherit (config.burrow.github) machineApp;
  inherit (lib) mkOption types;
  githubAuthor = import ../lib/github-author.nix { inherit lib; };
  # Accounts as cn takes them from its environment: LOGIN:ID, comma
  # separated, each matched by its numeric id.
  accountList = lib.concatMapStringsSep "," (a: "${a.login}:${toString a.id}");
  # The reviewers' and review authors' logins that aren't an App's bot.
  notBots = map (a: a.login) (
    lib.filter (a: !(lib.hasSuffix "[bot]" a.login)) (cfg.reviewers ++ cfg.reviewAuthors)
  );
  autoland = lib.attrByPath [ "burrow" "autoland" ] { } config;
  landing = lib.attrByPath [ "burrow" "landing" ] { } config;
  landingRepos = landing.conaryd or [ ];
  hasFlow = (autoland.enable or false) && landingRepos != [ ];
  flowWatchDir = "${config.burrow.stateDir}/ledger-flow-watch";
  flowWatchFile = "${flowWatchDir}/watch.json";
  flowOwnerNoticesFile = "${flowWatchDir}/owner-notices.json";
  landingPkg = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary;
  flowWatchSpec = {
    settings = config.burrow.settings.file;
    inherit data;
    watch = flowWatchFile;
    ownerNotices = flowOwnerNoticesFile;
    kickHandler = "conary-flow";
    watchdogKick =
      if config.burrow.watchdog.enable or false then "${config.burrow.events.kick}/watchdog" else null;
    flowConfigs = autoland.flowConfigs;
  };
  flowWatchConfig = pkgs.writeText "conary-flow-watch.json" (builtins.toJSON flowWatchSpec);
  flowKickConfig = pkgs.writeText "conary-flow-kick.json" (
    builtins.toJSON {
      watch = flowWatchSpec;
      cn = "${cfg.package}/bin/cn";
      events = "${config.burrow.stateDir}/landing/conaryd-events.json";
      policy = cfg.env.CONARY_POLICY;
      anchorRepo = cfg.anchorRepo;
      pipeline = config.burrow.pipeline.file;
    }
  );
  # The machine's runners started fresh for one job each, if it has them.
  fresh = lib.attrByPath [ "burrow" "dispatch" ] { } config;
  # Where conaryd listens. Its directory is conaryd's own (RuntimeDirectory).
  socket = "/run/conary/conaryd.sock";
  # The flow's controller, when it has one of its own (controllerUser):
  # the flow's passes and workers, and so its plugins, run as it, and it
  # alone may ask a producer for work. Each producer listens in a directory
  # of its own under `producers`, which only the controller's group may
  # enter, and checks its peer is the controller too (crates/burrow-producer).
  controller = cfg.controllerUser;
  producers = "/run/conary-producers";
  # The flow's user and group, and per-consumer rebuildable cache/index dirs.
  flowUser = if controller == null then user else controller;
  flowGroup = if controller == null then config.users.users.${user}.group else controller;
  syncCache = "${cfg.cacheDir}/sync";
  flowCache = "${cfg.cacheDir}/flow";
  # What the controller may do in the ledger (cfg.dir), so the flow signs
  # its ops (train join and leave, evidence) as burrow.user's writers do:
  # POSIX ACLs naming the controller user, never its group, which every
  # producer joins (flow.producer). crates/burrow-conary's ledger_access.rs
  # says which (the key read, the files Conary's writer opens in place written, the
  # train locks' directory shared unless its owner kept it private, any
  # cache/index/legacy etags directory in the ledger no one's) and sets them whole, so a controller changed or turned off
  # keeps nothing. It runs as root in a directory the controller may
  # write, so it pins each entry without following a link and sets it
  # through that alone. Run on each boot and switch (burrow-ledger-access),
  # and once the first sync has made the key (burrow-ledger-access-key),
  # which the directory's default entries don't reach.
  access = lib.escapeShellArgs (
    [
      "${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary}/bin/burrow-ledger-access"
      cfg.dir
      user
    ]
    ++ lib.optional (controller != null) controller
  );
  # The flow's mutable state (Conary's docs/flow.md, "State and workers"),
  # private to the controller.
  flowData = "${config.burrow.stateDir}/flow";
  # Where the flow keeps it, as whoever runs the flow now (flow.data): in
  # the ledger's `data` with no controller, as before it had one, and in
  # flowData with one. A switch that turns the controller on, changes it
  # or turns it off carries the state over (burrow-flow-data, below):
  # without that, every PR would start over on the flow's next pass, its
  # reviews asked again, its stall clocks and fix rounds reset and a pause
  # lifted. crates/burrow-conary's ledger_access/flow.rs says how.
  legacyData = "${cfg.dir}/data";
  data = if controller == null then legacyData else flowData;
  carry = lib.escapeShellArgs [
    "${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary}/bin/burrow-flow-data"
    data
    (if controller == null then user else controller)
    (if controller == null then flowData else legacyData)
  ];
  # Units other than the flow's that run as the controller, and users in
  # its group: the controller must be neither's.
  others = lib.attrNames (
    lib.filterAttrs (
      _: s:
      (s.serviceConfig.User or null) == controller && (s.environment.CONARY_DATA or null) != flowData
    ) config.systemd.services
  );
  joined = lib.attrNames (
    lib.filterAttrs (
      n: u: n != controller && lib.elem controller (u.extraGroups or [ ])
    ) config.users.users
  );
  # Conary's files set by hand beside the ones burrow renders: a flow config
  # other than a repo's rendered from the steward's settings (autoland's
  # flowConfigs, autoland/shadow.nix) or a class policy other than
  # burrow.ledger.policy's. cn reads either from its environment, so a copy
  # in the machine's or a unit's would be a second copy of the settings,
  # read by whichever cn found it first.
  handWritten =
    let
      rendered = {
        CONARY_POLICY = p: p == cfg.env.CONARY_POLICY;
        CONARY_FLOW_CONFIG = p: autoland ? flowConfigs && lib.hasPrefix "${autoland.flowConfigs}/" p;
      };
      units =
        kind: lib.mapAttrs' (n: s: lib.nameValuePair "systemd.${kind}.${n}.environment" s.environment);
      scopes = {
        "environment.variables" = config.environment.variables;
        "environment.sessionVariables" = config.environment.sessionVariables;
      }
      // units "services" config.systemd.services
      // units "user.services" config.systemd.user.services;
      set =
        env: lib.filter (v: env ? ${v} && !rendered.${v} (toString env.${v})) (lib.attrNames rendered);
    in
    lib.concatLists (lib.mapAttrsToList (where: env: map (v: "${where}.${v}") (set env)) scopes);

  # The passes' own state: when each repo's next pass is due, for
  # burrow-events ({"OWNER/REPO": epoch}).
  passDir = "${config.burrow.stateDir}/ledger";
  wake = "${passDir}/wake.json";
  doorWake = "${passDir}/door-wake.json";

  # Where the ledger's GitHub tokens come from: the machine's own App's, a
  # repo's from its owner's installation (the repo is the last argument),
  # else the user's own gh login, the same for every repo.
  appToken = "${config.burrow.tools.gh-token}/bin/gh-token get";
  userToken = "gh auth token";

  # How a writer of the ledger asks GitHub, and what it tells cn: the
  # passes' and the door's alike. `dataDir` is the CONARY_DATA passed to cn.
  writerWith =
    dataDir:
    (
      if machineApp == null then
        ''
          # The user's own gh login reads GitHub and writes the anchor, notes and
          # undo PRs.
          GH_TOKEN=$(${userToken})
          export GH_TOKEN
        ''
      else
        ''
          # The machine's own App reads GitHub and writes the anchor, notes and
          # undo PRs: each repo's token from its owner's installation, asked for
          # each repo.
          # shellcheck source=/dev/null
          . ${machineApp.envFile}
          export CONARY_TOKEN_COMMAND=${lib.escapeShellArg appToken}
        ''
    )
    + ''
      # What cn is told about the ledger (env, below).
      ${lib.concatStringsSep "\n" (
        lib.mapAttrsToList (k: v: "export ${k}=${lib.escapeShellArg v}") cfg.env
      )}
      # Rebuildable cache and index, private to burrow.user's writers.
      export CONARY_CACHE_DIR=${lib.escapeShellArg syncCache}
      export CONARY_INDEX_DIR=${lib.escapeShellArg syncCache}
      # And where the flow's pauses are: an undo is refused while the machine
      # or the repo it reverts in is paused, or a pause there can't be read.
      export CONARY_DATA=${lib.escapeShellArg dataDir}
    '';
  writer = writerWith data;

  # cn, as a writer of the ledger: the door's, and the steward's undos (writer).
  writerCn = pkgs.writeShellApplication {
    name = "burrow-ledger-cn";
    runtimeInputs = [
      cfg.package
      cfg.gh
    ];
    text = writer + ''
      exec ${cfg.package}/bin/cn "$@"
    '';
  };

  # When the flow runs as controllerUser, flowData is private (0700) to it,
  # while burrow-ledger-door runs as burrow.user. Root mirrors only the pause
  # files into doorPausesDir before each door pass so cn undo sees pauses
  # without exposing the controller's flow data.
  doorPausesRoot = "/run/burrow-ledger-door";
  doorPausesDir = "${doorPausesRoot}/pauses";
  doorPauses = lib.escapeShellArgs [
    "${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary}/bin/burrow-flow-pauses"
    flowData
    doorPausesDir
    user
    controller
  ];
  doorCn = pkgs.writeShellApplication {
    name = "burrow-ledger-door-cn";
    runtimeInputs = [
      cfg.package
      cfg.gh
    ];
    text = writerWith doorPausesDir + ''
      exec ${cfg.package}/bin/cn "$@"
    '';
  };

  # What burrow-ledger-door reads (crates/burrow-conary: ledger_door.rs's
  # Config).
  doorConfig = pkgs.writeText "burrow-ledger-door.json" (
    builtins.toJSON {
      inherit (cfg.door) repo label;
      inherit (config.burrow) authors;
      host = config.networking.hostName;
      cn = lib.getExe (if controller == null then cfg.writer else doorCn);
      # Below `train` a pass does nothing.
      pipeline = config.burrow.pipeline.file;
    }
  );

  # The pass (crates/burrow-conary, ledger_sync.rs), as a writer of the
  # ledger: every owner's repos, or the one it's given, in one `cn sync`.
  syncConfig = pkgs.writeText "burrow-ledger-sync.json" (
    builtins.toJSON {
      inherit (cfg) owners;
      inherit wake;
    }
  );
  sync = pkgs.writeShellApplication {
    name = "burrow-ledger-sync";
    runtimeInputs = [
      cfg.package
      cfg.gh
    ];
    text = writer + ''
      exec ${
        lib.getExe' inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary
          "burrow-ledger-sync"
      } ${syncConfig} "$@"
    '';
  };
in
{
  imports = [
    (import ./common.nix inputs)
    ./ledger/gate-reuse.nix
    {
      key = "burrow/events";
      imports = [ (import ./events.nix inputs) ];
    }
    {
      key = "burrow/watchdog/sources";
      imports = [ ./watchdog/sources.nix ];
    }
    {
      key = "burrow/github";
      imports = [ (import ./github.nix inputs) ];
    }
  ];

  options.burrow.ledger = {
    enable = lib.mkEnableOption "Conary's ledger of every PR, kept up to date from GitHub's events";

    package = mkOption {
      type = types.package;
      default = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.conary.override {
        git = config.programs.git.package;
      };
      defaultText = lib.literalExpression "burrow.packages.\${system}.conary.override { git = config.programs.git.package; }";
      description = ''
        Conary, whose `cn` keeps the ledger. By default it's built at the rev
        burrow's crates link (`burrow.lib.conary`, read from crates/Cargo.lock),
        so the flow and the judge that checks it compute alike, and a bump of
        that pin moves both. One given instead must be built from that rev
        too: one that says its rev (`passthru.rev`, as a flake's packages from
        burrow's lib.project do) and says another fails the build. It must
        carry its runtime tools, including git; units do not supply them.
      '';
    };

    dir = mkOption {
      type = types.str;
      default = "${config.burrow.stateDir}/conary";
      defaultText = lib.literalExpression ''"''${config.burrow.stateDir}/conary"'';
      description = ''
        The ledger: its op log, readable by everyone, and its signing key,
        readable by burrow.user only, and by the flow's controller when there
        is one (`controllerUser`). Persist it if / is ephemeral: a ledger
        whose key is lost stops until the key is put back.
      '';
    };

    cacheDir = mkOption {
      type = types.str;
      default = "/var/cache/conary";
      description = ''
        Root directory for rebuildable, unsnapshotted per-consumer Conary
        cache (`cache.db`) and index (`ledger-index.db`) directories. Each
        consumer gets its own private `0700` subdirectory owned by its Unix
        user so different users never share SQLite WAL `-shm` files.
      '';
    };

    anchorRepo = mkOption {
      type = types.strMatching "[^/]+/[^/]+";
      example = "sam/homelab";
      description = ''
        The GitHub repository (OWNER/NAME) that keeps the ledger's anchor, at
        `refs/conary/anchor`: one ledger per repository. The machine's own App
        (burrow.github.machinery), else burrow.user's gh login, must be able
        to push to it.
      '';
    };

    signerWorkflow = mkOption {
      type = types.strMatching "[^/]+/[^/]+/\\.github/workflows/[^/@]+";
      default = "FieldmouseWorks/burrow/.github/workflows/flake-check.yml";
      description = ''
        The one workflow whose jobs' attestations the train counts, at a
        commit on its repo's default branch, as OWNER/NAME/PATH (Conary's
        docs/ci-attestation.md, rule 2): burrow's shared CI, which every
        project's gate calls.
      '';
    };

    freshRunners = mkOption {
      type = types.functionTo (types.nullOr types.str);
      readOnly = true;
      internal = true;
      default =
        repo:
        let
          same = r: lib.toLower r == lib.toLower repo;
          # A private repo dispatch discovers (burrow.dispatch.privateOwners)
          # runs on runners it registers for that repo alone, with the same
          # prefix: only its settings can say so as the machine is built.
          declared = lib.any (k: same k && (autoland.repos.${k}.trainFresh or false)) (
            lib.attrNames (autoland.repos or { })
          );
        in
        if
          (fresh.enable or false) && fresh.fresh.enable && (lib.any same fresh.fresh.repos || declared)
        then
          fresh.fresh.prefix
        else
          null;
      defaultText = lib.literalMD "burrow.dispatch.fresh's prefix for its repos and those whose trainFresh is true, null for the rest";
      description = ''
        OWNER/NAME's runners started fresh for one job, as the start of their
        names, whose results its evidence counts beside GitHub-hosted ones
        (its flow configuration's `evidence.fresh`): this machine's
        (burrow.dispatch.fresh) for a repo listed in its `repos` or whose
        burrow.autoland.repos setting `trainFresh` is true (a private repo
        dispatch registers runners for), and null, GitHub-hosted only, for
        every other.
      '';
    };

    owners = mkOption {
      type = types.listOf types.str;
      default = if autoland.enable or false then autoland.owners else [ ];
      defaultText = lib.literalExpression "config.burrow.autoland.owners";
      description = "GitHub users and orgs whose repos the full pass syncs (every non-archived, non-fork repo).";
    };

    gh = mkOption {
      type = types.package;
      default = config.burrow.github.machineGh;
      defaultText = lib.literalExpression "config.burrow.github.machineGh";
      internal = true;
      description = "The gh the ledger's passes ask GitHub with (the test's is a stand-in).";
    };

    policy = mkOption {
      type = types.submodule {
        options =
          let
            paths =
              what:
              mkOption {
                type = types.listOf types.str;
                default = [ ];
                description = "Path regexes ${what}.";
              };
            rules = {
              r2 = paths "that make a change R2: it rides alone, and a Claude job judges it before it lands";
              docs = paths "naming documentation: a change to these alone needs green CI and no review round, unless it's R2";
              notDocs = paths "that are never documentation, whatever `docs` says: a design doc, a page the repo publishes. AGENTS.md, CLAUDE.md and `.github/` never are";
              live = mkOption {
                type = types.nullOr types.bool;
                default = null;
                description = "Whether landing goes live (R1) rather than changing nothing outside the repo (R0); unset, the machine's.";
              };
            };
          in
          rules
          // {
            r2 = rules.r2 // {
              default = [
                "(^|/)CODEOWNERS$"
                "(^|/)secrets?/"
                "(^|/)\\.sops\\.yaml$"
                "\\.sops\\.(ya?ml|json|env)$"
              ];
            };
            repos = mkOption {
              type = types.attrsOf (types.submodule { options = rules; });
              default = { };
              example = lib.literalExpression ''
                { "sam/app" = { r2 = [ "^migrations/" ]; docs = [ "^docs/" ]; live = true; }; }
              '';
              description = "Each repo's (OWNER/NAME) additions: its lists add to the machine's, so no repo takes a path off R2.";
            };
          };
      };
      default = { };
      description = ''
        Conary's class policy (its docs/DESIGN.md, section 4.4): which
        changes are R2, which are documentation only, and which repos go
        live when they land, from the paths a change touches, renames and
        copies included. `cn class` reads it (CONARY_POLICY), and the
        steward asks it for every PR it settles. The machine's R2 paths
        default to CODEOWNERS (who signs off on what) and secrets. The rest
        of `.github/` isn't on it: the reviewers read workflow changes like
        any other, and the steward merges them once settled. Nor are
        database migrations: what undoes a bad one is the backup its deploy
        takes before migrating, not a wait at merge. A repo whose deploy
        takes no such backup puts `(^|/)migrations?/` on its own list.
      '';
    };

    sessionLinks = mkOption {
      type = types.listOf (types.strMatching "[^/]+/[^/]+");
      default = [ ];
      example = [ "sam/homelab" ];
      description = ''
        Repositories (OWNER/NAME) whose notes may link the agent sessions and
        threads their changes came from. Every other repo's notes leave them
        out, so a repo whose rules keep those links out of its history stays
        clean by default.
      '';
    };

    daemon = lib.mkEnableOption ''
      conaryd, which serves the ledger's calls on ${socket} to everyone on the
      machine, and burrow.user's Claude the `conary` MCP server on it. They
      can already read the op log, so it shows them nothing new. The package
      must have conaryd and conary-mcp (Conary from
      FieldmouseWorks/Conary#19)
    '';

    reviewers = mkOption {
      type = types.listOf githubAuthor;
      default = lib.optional (autoland.enable or false) {
        login = "${autoland.app.slug}[bot]";
        id = autoland.app.accountId;
      };
      defaultText = lib.literalExpression ''[ { login = "''${config.burrow.autoland.app.slug}[bot]"; id = config.burrow.autoland.app.accountId; } ]'';
      description = ''
        The steward's accounts, each its login as GitHub's REST API gives
        it and its numeric id, which is what cn matches: only their
        statuses are its landing decision, and only their reviews are its
        reviewers'. A GitHub App's bot each (a login ending in "[bot]",
        which a user's can't), since a status from anyone else's mustn't
        count, the owner's own included.
      '';
    };

    reviewAuthors = mkOption {
      type = types.listOf githubAuthor;
      default = [
        {
          login = "chatgpt-codex-connector[bot]";
          id = 199175422;
        }
      ];
      description = ''
        The accounts whose posts on a PR are the reviewer's word (Codex's
        GitHub connector's bot), each a login and the numeric id cn and
        the flow match: the ledger records each as an unattested `review`
        result, and the flow counts them (review_authors). A GitHub App's
        bot each, as `reviewers` are.
      '';
    };

    reviewAdapter = mkOption {
      type = types.enum [
        "codex"
        "conary"
      ];
      default = "codex";
      description = ''
        The protocol `reviewAuthors` speak (Conary's review adapter): how
        the reviewer is asked, how its verdicts and findings read, and the
        name of its check in the ledger. `codex` is Codex's GitHub
        connector's; `conary` is Conary's own marker protocol. Both `cn`
        (CONARY_REVIEW_ADAPTER) and the flow (review_adapter) take it from
        here.
      '';
    };

    ownContexts = mkOption {
      type = types.listOf types.str;
      default = lib.optional (autoland.enable or false) autoland.context;
      defaultText = lib.literalExpression "[ config.burrow.autoland.context ]";
      description = ''
        Commit status contexts that aren't checks: the steward's own status
        is its landing decision, not evidence about the change.
      '';
    };

    controllerUser = mkOption {
      type = types.nullOr (types.strMatching "[a-z_][a-z0-9_-]*");
      default = null;
      example = "conary-flow";
      description = ''
        A system user of its own, which no authoring job, sandbox or proj
        run shares (and which nothing else on the machine runs as or is in
        the group of), for Conary's flow: its passes and workers, and so the
        plugins they run, run as it, and only it may ask a producer for
        work, both by the producers' socket directory (${producers}, which
        only its group may enter) and by each producer's peer check. Its
        state (`CONARY_DATA`) is its own, in ${flowData}, carried there
        from the ledger's `data` at the switch that turns it on, and back
        or to the next controller at the one that turns it off or changes
        it (`flow.data`). It reads the
        ledger as everyone does, and writes and signs it as burrow.user's
        writers do (a flow with a train or evidence signs its ops), through
        POSIX ACLs on `dir` that name it: that directory's file system must
        support them. A controller changed or turned off keeps none of it.
        Null, the default, runs the flow as burrow.user, as before.
      '';
    };

    flow = mkOption {
      type = types.attrsOf types.anything;
      readOnly = true;
      default = {
        user = flowUser;
        group = flowGroup;
        cache = flowCache;
        # Whom a producer's peer check accepts: the controller, never
        # burrow.user (null with no controller).
        controller = controller;
        # Where producers listen, each in a directory of its own; null
        # with no controller, since a producer would trust burrow.user.
        producers = if controller == null then null else producers;
        env = {
          CONARY_CACHE_DIR = flowCache;
          CONARY_INDEX_DIR = flowCache;
        }
        // lib.optionalAttrs (controller != null) { CONARY_DATA = flowData; };
        # Where the flow's state is (`CONARY_DATA`, or conaryd's `data`),
        # the flow's user's alone.
        inherit data;
        # What every unit that runs the flow, on its state, requires and
        # comes after: the state carried to the flow's user, or refused.
        # One that keeps running (conaryd) is wanted by them too, so it
        # starts with a carry that a worker held off and goes through.
        needs = [ "burrow-flow-data.service" ];
        # A producer unit's serviceConfig for its socket's directory,
        # ${producers}/NAME: the producer is let through the directory only
        # the controller's group may enter, to listen in its own.
        # Refused with no controller: a producer would trust burrow.user.
        producer =
          name:
          lib.throwIf (controller == null)
            "burrow.ledger.controllerUser: a producer needs the flow's controller, or it would trust burrow.user"
            {
              RuntimeDirectory = "${lib.removePrefix "/run/" producers}/${name}";
              RuntimeDirectoryMode = "0755";
              SupplementaryGroups = [ controller ];
            };
      };
      description = ''
        Who runs the flow, the environment it adds, where its state is and
        the units that carry it there, where producers listen, and a
        producer unit's serviceConfig for its socket's directory: for the
        units that run `cn flow` and the producers.
      '';
    };

    env = mkOption {
      type = types.attrsOf types.str;
      readOnly = true;
      default = {
        CONARY_LEDGER = cfg.dir;
        CONARY_ANCHOR_REPO = cfg.anchorRepo;
        # The steward's word (its status, its reviewers' reviews) is only
        # what its App posted.
        CONARY_REVIEWERS = accountList cfg.reviewers;
        # The reviewer's own word, recorded unattested.
        CONARY_REVIEW_AUTHORS = accountList cfg.reviewAuthors;
        # And the protocol it speaks.
        CONARY_REVIEW_ADAPTER = cfg.reviewAdapter;
        CONARY_OWN_CONTEXTS = lib.concatStringsSep "," cfg.ownContexts;
        CONARY_SESSION_LINKS = lib.concatStringsSep "," cfg.sessionLinks;
        # Whose attestations count: a train's gate and a PR's negative.
        CONARY_SIGNER_WORKFLOW = cfg.signerWorkflow;
        # null where unset, which Conary takes as the machine's. Checked by
        # the machine's own cn as it's built (`cn policy`): a cn that doesn't
        # know a key of it (an older Conary than this burrow needs) fails the
        # build, rather than every class the steward asks once it's live,
        # which would stop it landing the bump that fixes it.
        CONARY_POLICY = "${pkgs.runCommand "conary-policy.json"
          {
            policy = builtins.toJSON {
              inherit (cfg.policy)
                r2
                docs
                live
                notDocs
                ;
              repos = lib.mapAttrs (_: r: lib.filterAttrs (_: v: v != null) r) cfg.policy.repos;
            };
            passAsFile = [ "policy" ];
          }
          ''
            ${cfg.package}/bin/cn policy "$policyPath" >/dev/null
            cp "$policyPath" "$out"
          ''
        }";
      }
      // lib.optionalAttrs ((fresh.enable or false) && fresh.fresh.enable) {
        # A self-hosted runner's CI counts only from one started fresh for
        # its job, and only burrow.dispatch.fresh names a runner so
        # (Conary's docs/ci-attestation.md): one that took a job before
        # could have signed in this one's name.
        CONARY_FRESH_RUNNERS = fresh.fresh.prefix;
      };
      defaultText = lib.literalExpression "{ CONARY_LEDGER = dir; CONARY_ANCHOR_REPO = anchorRepo; ... }";
      description = ''
        What every writer of the ledger tells `cn` about it: its passes, and
        the steward's merge train (burrow.autoland's `train`), each with its
        own CONARY_TOKEN_COMMAND, and the workflow whose attestations count.
        On a machine with runners started fresh for one job each
        (burrow.dispatch.fresh), the start of their names.
      '';
    };

    door = {
      enable = lib.mkEnableOption ''
        the undo door: an issue labelled `label` in `repo`, from one of
        `burrow.authors`, asks for one `cn undo` (a PR, a session, or since a time),
        which runs as the ledger's writers do and answers with the undo's PR,
        with no Claude in between. The PR is the steward's to settle like any
        other, and an undo can itself be undone
      '';
      repo = mkOption {
        type = types.nullOr (types.strMatching "[^/]+/[^/]+");
        default = config.burrow.probe.repo or null;
        defaultText = lib.literalExpression "config.burrow.probe.repo";
        description = "OWNER/NAME of the repo whose issues ask for undos: the probe's, by default.";
      };
      label = mkOption {
        type = types.str;
        default = "undo";
        description = "The label that makes an issue an undo request.";
      };
    };

    writer = mkOption {
      type = types.package;
      readOnly = true;
      default = writerCn;
      defaultText = lib.literalMD "`cn` as the ledger's writers run it";
      description = ''
        `cn` as a writer of the ledger (burrow-ledger-cn): as the machine's
        App where there is one, else the user's gh login, told about the
        ledger as `env` says. The undo door runs its undos with it, so an
        undo's PR is the machinery's, like the fixes its jobs open.
      '';
    };

    trainContext = mkOption {
      type = types.str;
      readOnly = true;
      default = "conary/train";
      description = ''
        The commit status `cn train` posts, as the steward's App, on the
        head of each PR it lands or turns away (Conary's docs/DESIGN.md,
        section 4.7), which a train repo's rules require: its word on the
        PR, not a check of it.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = (cfg.package.rev or null) == null || cfg.package.rev == conary.rev;
        message = "burrow.ledger.package is Conary at ${cfg.package.rev or ""}, but burrow's crates link Conary at ${conary.rev} (crates/Cargo.lock), so the judge would refuse what the flow sends it. Leave burrow.ledger.package at its default, which builds that rev, or build it from that rev.";
      }
      {
        assertion =
          (cfg.package.git or null) == null || cfg.package.git.outPath == config.programs.git.package.outPath;
        message = "burrow.ledger.package wraps git ${
          toString (cfg.package.git or "")
        }, not programs.git.package (${toString config.programs.git.package}): leave burrow.ledger.package at its default or override { git = config.programs.git.package; }.";
      }
      {
        assertion =
          let
            req = [
              "cn"
            ]
            ++ lib.optional (cfg.daemon || cfg.gateReuse.enable || hasFlow) "conaryd"
            ++ lib.optional cfg.daemon "conary-mcp";
          in
          lib.all (b: lib.elem b (cfg.package.binaries or req)) req;
        message = "burrow.ledger.package does not declare all required Conary binaries in passthru.binaries.";
      }
      {
        assertion = controller != null -> controller != user && controller != "root";
        message = "burrow.ledger.controllerUser: a user of its own, never burrow.user or root, or a producer would trust every authoring session.";
      }
      {
        # The controller's alone: only the flow's own units (those that run
        # on its state, flow.env) run as it, and no user is in its group.
        assertion = controller == null || (others == [ ] && joined == [ ]);
        message = "burrow.ledger.controllerUser: ${toString controller} is already someone else's: ${
          lib.concatStringsSep ", " (others ++ joined)
        } run as it or join its group, so a producer would trust them.";
      }
      {
        assertion = handWritten == [ ];
        message = "burrow.ledger: ${lib.concatStringsSep ", " handWritten} set by hand. burrow renders Conary's files from its settings, each repo's flow config from the steward's (burrow.autoland, autoland/shadow.nix) and the class policy from burrow.ledger.policy: change those instead.";
      }
      {
        assertion = cfg.reviewers != [ ];
        message = "burrow.ledger.reviewers: name the steward's App (its SLUG[bot]), or no merge could be told from a bypass.";
      }
      {
        assertion = notBots == [ ];
        message = "burrow.ledger: ${lib.concatStringsSep ", " notBots} in reviewers or reviewAuthors isn't a GitHub App's bot (SLUG[bot]).";
      }
      {
        assertion = cfg.door.enable -> config.burrow.authors != [ ];
        message = "burrow.authors: name who may ask for an undo.";
      }
      {
        assertion = cfg.door.enable -> cfg.door.repo != null;
        message = "burrow.ledger.door.repo: name the repo whose issues ask for undos.";
      }
    ];

    # `cn` for everyone, on this ledger.
    environment.systemPackages = [ cfg.package ];
    environment.variables = {
      CONARY_LEDGER = cfg.dir;
      CONARY_ANCHOR_REPO = cfg.anchorRepo;
    }
    // lib.optionalAttrs cfg.daemon { CONARY_SOCKET = socket; };

    systemd.tmpfiles.settings.burrow = {
      ${config.burrow.stateDir}.d = {
        mode = "0755";
        user = "root";
        group = "root";
      };
      # Rebuildable per-consumer caches and ledger indexes: root-owned parent,
      # private 0700 subdirectories per Unix user so WAL -shm is never shared.
      ${cfg.cacheDir}.d = {
        mode = "0755";
        user = "root";
        group = "root";
      };
      ${syncCache}.d = {
        mode = "0700";
        inherit user;
        group = config.users.users.${user}.group;
      };
      ${flowCache}.d = {
        mode = "0700";
        user = flowUser;
        group = flowGroup;
      };
      # With a controller, its mode is set only on creation: a chmod of a
      # directory with an ACL sets its mask, and would take the
      # controller's write away until burrow-ledger-access ran again.
      ${cfg.dir}.d = {
        mode = if controller == null then "0755" else ":0755";
        inherit user;
        group = config.users.users.${user}.group;
      };
      ${passDir}.d = {
        mode = "0755";
        inherit user;
        group = config.users.users.${user}.group;
      };
      # Root-private lock directory for serializing burrow-ledger-access runs
      # outside the world-readable/controller-writable ledger directory.
      "/run/burrow-ledger-access".d = {
        mode = "0700";
        user = "root";
        group = "root";
      };
    }
    // lib.optionalAttrs (controller != null) {
      # Entered, not listed, by the controller's group alone; each producer
      # is let in to make its own directory there (flow.producer).
      ${producers}.d = {
        mode = "0710";
        user = "root";
        group = controller;
      };
    }
    // lib.optionalAttrs (cfg.door.enable && controller != null) {
      # Root writes only the mirrored pause files here for the undo door,
      # keeping the controller's private flow state unreadable to burrow.user.
      ${doorPausesRoot}.d = {
        mode = "0710";
        user = "root";
        group = config.users.users.${user}.group;
      };
    }
    // lib.optionalAttrs hasFlow {
      # Publicly readable projection directory written by the flow's user so
      # burrow-watchdog (burrow.user) reads watch.json and owner-notices.json
      # without ever entering private flowData.
      ${flowWatchDir}.d = {
        mode = "0755";
        user = flowUser;
        group = flowGroup;
      };
    };

    users.users = lib.mkIf (controller != null) {
      ${controller} = {
        isSystemUser = true;
        group = controller;
        description = "Conary's flow, and the only asker of its producers";
      };
    };
    users.groups = lib.mkIf (controller != null) { ${controller} = { }; };

    burrow.events.handlers.ledger = {
      # A PR opened, pushed, retargeted, closed or merged; a review; CI
      # finishing; a commit status.
      events = [
        "pull_request"
        "pull_request_review"
        "check_suite"
        "status"
      ];
      unit = "burrow-ledger";
      # The train's status is no evidence either: cn never records it.
      ownStatuses = cfg.ownContexts ++ [ cfg.trainContext ];
      inherit wake;
    };
    # Only the door repo's issue events: a comment asks nothing (reopen to
    # ask again), and a pass reads every open request anyway.
    burrow.events.handlers.ledger-door = lib.mkIf cfg.door.enable {
      events = [ "issues" ];
      unit = "burrow-ledger-door";
      perRepo = false;
      repos = [ cfg.door.repo ];
      wake = doorWake;
      gap = 2;
    };

    # Written beside the wake file by a pass GitHub's rate limit holds off
    # (burrow-github's deferred); one deferred past its grace is a stall.
    burrow.watchdog.sources.ledger-door = lib.mkIf cfg.door.enable {
      file = "${lib.removeSuffix ".json" doorWake}.watch.json";
      about = "The ledger door";
      look = "journalctl -u burrow-ledger-door: its pass was held off by GitHub's rate limit (`gh api rate_limit` with the workers token says until when). Requests wait meanwhile; cut the other consumers' calls on the installation.";
    };
    # Project conary-flow's per-repo PR waits (overdue_at, pause state, repo
    # kick) and owner notices into the stall watchdog, event-driven from
    # conary-flow's own files and burrow-events (burrow#1306).
    burrow.events.handlers.conary-flow = lib.mkIf hasFlow {
      events = [ ];
      repos = landingRepos;
      perRepo = true;
      unit = "conary-flow-kick";
      layer = "train";
    };
    burrow.watchdog.sources.conary-flow = lib.mkIf hasFlow {
      file = flowWatchFile;
      about = "Conary's landing flow (conary-flow)";
      look = "journalctl -u conary-flow and `cn flow status OWNER/REPO --data ${data} --config ${autoland.flowConfigs}/owner/repo.json` say why the PR waits. Kicking `conary-flow/OWNER/REPO` runs `cn flow kick OWNER/REPO`.";
      kick = "conary-flow";
      staleMinutes = 120;
    };
    burrow.watchdog.ownerNotices.conary-flow = lib.mkIf hasFlow flowOwnerNoticesFile;
    burrow.claude.referenceMd = lib.mkIf cfg.door.enable (
      lib.mkOrder 703 ''
        An undo needs no Claude either: open an issue in ${cfg.door.repo} labelled
        `${cfg.door.label}` (as ${
          lib.concatStringsSep " or " (map (a: a.login) config.burrow.authors)
        }), its body one line:
        `undo OWNER/REPO#N`, `undo --actor SESSION_URL` or
        `undo --since RFC3339_TIME --repo OWNER/REPO`, then `--reason WHY`, which
        the undo keeps for good (no secrets or prompt text). The undo's PR comes
        back as a comment, and the steward settles it like any other.
      ''
    );
    # conary-mcp answers `why` in the session's own checkout, and asks
    # conaryd for the rest. Its own default socket is the user's runtime dir.
    burrow.mcpServers.conary = lib.mkIf cfg.daemon {
      command = "/run/current-system/sw/bin/conary-mcp";
      args = [
        "--socket"
        socket
      ];
      readPaths = [ (builtins.dirOf socket) ];
    };
    # Started once the first sync has set the ledger up, and kept running.
    systemd.paths.conaryd = lib.mkIf cfg.daemon {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "${cfg.dir}/key.pub";
    };
    # The controller's access (`access`) once the first sync has made the
    # key, which boot and switch would otherwise only give it next time.
    systemd.paths.burrow-ledger-access-key = lib.mkIf (controller != null) {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "${cfg.dir}/key";
    };
    # Re-project conary-flow's watch file and owner notices whenever conaryd
    # finishes a pass, a pause file changes, rendered flow configs change,
    # settings change, or repo landing ownership changes (no polling timer).
    # `burrow-landing watch` re-checks input fingerprints after writing so
    # back-to-back writes during an active oneshot run are never missed.
    systemd.paths.conary-flow-watch = lib.mkIf hasFlow {
      burrow.pipeline.layer = "train";
      wantedBy = [ "multi-user.target" ];
      pathConfig.PathChanged = [
        "${data}/events.json"
        "${data}/flow/machine.pause"
        config.burrow.settings.effective.overlay
        landing.record
      ]
      ++ map (r: "${data}/flow/${lib.toLower r}/open") landingRepos
      ++ map (r: "${data}/flow/${lib.toLower r}/pause") landingRepos
      ++ map (r: "${autoland.flowConfigs}/${lib.toLower r}.json") landingRepos;
    };
    systemd.services =
      lib.genAttrs [ "burrow-ledger" "burrow-ledger@" ] (name: {
        burrow.pipeline.layer = "train";
        description =
          if name == "burrow-ledger" then
            "ledger: record every repo's PRs in Conary's ledger"
          else
            "ledger: record %I's PRs in Conary's ledger";
        # GitHub being unavailable isn't a failure: it books the repo's next
        # pass (crates/burrow-conary, ledger_sync.rs). After the ledger's
        # access, so what a first sync makes takes the directory's default
        # entries.
        after = [
          "network-online.target"
          "burrow-ledger-access.service"
        ];
        wants = [ "network-online.target" ];
        serviceConfig = {
          Type = "oneshot";
          User = user;
          # Writers take the ledger's lock in turn, so passes queue on it.
          ExecStart = "${sync}/bin/burrow-ledger-sync" + lib.optionalString (name == "burrow-ledger@") " %I";
          TimeoutStartSec = "30min";
          Nice = 10;
        };
      })
      // {
        # With a controller or without: one turned off or changed keeps
        # nothing. Run again at a switch that changes it.
        burrow-ledger-access = {
          burrow.pipeline.layer = "essential";
          description = "ledger: give the flow's controller, and no one else, the ledger's writing";
          wantedBy = [ "multi-user.target" ];
          after = [ "systemd-tmpfiles-setup.service" ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = access;
          };
        };
        # As root, before every unit that runs the flow (flow.needs), on
        # each boot and at a switch that changes its unit. Refused, it
        # fails, and so does every unit that would have started on no state.
        # One of the flow's processes still running as the user it had (a
        # worker outlives conaryd) holds it off (75) until that has exited:
        # the next start of a unit that requires it (burrow-landing's, every
        # five minutes at most) tries again, and starts conaryd with it. Not
        # Restart=: its tries would each start conaryd, whose start starts
        # it again at once. As the units that run the flow require it, a switch that changes
        # it (who runs the flow, or its package or PATH) stops a running one
        # too, which starts again on its next event.
        burrow-flow-data = {
          burrow.pipeline.layer = "essential";
          description = "ledger: carry the flow's state to whoever runs the flow";
          wantedBy = [ "multi-user.target" ];
          # After the ledger's access, which takes a controller's default
          # entries off the ledger, so nothing made in it names one.
          after = [
            "systemd-tmpfiles-setup.service"
            "burrow-ledger-access.service"
          ];
          requires = [ "burrow-ledger-access.service" ];
          # Each unit that requires it starts it again, as a switch starts
          # them together: the start limit would refuse the next try.
          startLimitIntervalSec = 0;
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = carry;
          };
        };
        burrow-ledger-access-key = lib.mkIf (controller != null) {
          burrow.pipeline.layer = "essential";
          description = "ledger: give the flow's controller the key the first sync made";
          # Only exists to catch the first sync creating `key`; on a switch,
          # burrow-ledger-access.service already re-runs, and stopping this unit
          # while PathExists= is true would let its path unit re-fire it mid-switch.
          stopIfChanged = false;
          restartIfChanged = false;
          after = [ "burrow-ledger-access.service" ];
          serviceConfig = {
            Type = "oneshot";
            # Done once the key is there: a path unit whose service exits
            # would start it again at once.
            RemainAfterExit = true;
            ExecStart = access;
          };
        };
        burrow-ledger-door = lib.mkIf cfg.door.enable {
          burrow.pipeline.layer = "train";
          description = "ledger: answer the undo issues in ${cfg.door.repo}";
          after = [ "network-online.target" ] ++ lib.optionals (controller != null) cfg.flow.needs;
          requires = lib.optionals (controller != null) cfg.flow.needs;
          wants = [ "network-online.target" ];
          path = [ cfg.gh ];
          environment.GH_NO_UPDATE_NOTIFIER = "1";
          environment.BURROW_DOOR_WAKE = doorWake;
          environment.BURROW_DOOR_WATCHDOG_KICK = lib.mkIf (config.burrow.watchdog.enable or false
          ) "${config.burrow.events.kick}/watchdog";
          serviceConfig = {
            Type = "oneshot";
            # burrow.user, whose key signs the ledger's ops; cn takes the
            # ledger's lock, so it queues behind a pass.
            User = user;
            ExecStart = "${
              lib.getExe' inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary
                "burrow-ledger-door"
            } ${doorConfig}";
            TimeoutStartSec = "30min";
          }
          // lib.optionalAttrs (controller != null) {
            ExecStartPre = "+${doorPauses}";
          };
        };
        conary-flow-watch = lib.mkIf hasFlow {
          burrow.pipeline.layer = "train";
          description = "ledger: project conary-flow waits and owner notices for the stall watchdog";
          wantedBy = [ "multi-user.target" ];
          after = cfg.flow.needs ++ autoland.flow.render;
          wants = autoland.flow.render;
          requires = cfg.flow.needs;
          # A switch leaves a running projection pass be; PathChanged picks up
          # the next run on the new config.
          restartIfChanged = false;
          # PathChanged can fire in bursts as conaryd updates events.json and
          # open; it writes nothing it watches, so it cannot loop.
          startLimitIntervalSec = 0;
          environment = cfg.flow.env;
          serviceConfig = {
            Type = "oneshot";
            User = flowUser;
            ExecStart = "${landingPkg}/bin/burrow-landing watch ${flowWatchConfig}";
            TimeoutStartSec = "2min";
            # Only force-restart on exit 75 (EX_TEMPFAIL: watched inputs kept
            # changing across all projection passes), with backoff. Permanent
            # errors (exit 1: malformed or unreadable inputs) fail cleanly without
            # spinning until the next PathChanged event or stale-source wake.
            Restart = "no";
            RestartForceExitStatus = [ 75 ];
            RestartSec = "2s";
            RestartSteps = 5;
            RestartMaxDelaySec = "60s";
          };
        };
        conaryd = lib.mkIf cfg.daemon {
          burrow.pipeline.layer = "essential";
          description = "ledger: serve Conary's ledger on ${socket}";
          wantedBy = [ "multi-user.target" ];
          after = [ "burrow-ledger-access.service" ];
          wants = [ "burrow-ledger-access.service" ];
          # Restart atomically after daemon-reload rather than stopping before
          # reload while conaryd.path's PathExists= would immediately re-start it.
          stopIfChanged = false;
          unitConfig.ConditionPathExists = "${cfg.dir}/key.pub";
          environment = {
            CONARY_LEDGER = cfg.dir;
            CONARY_SOCKET = socket;
            # With DynamicUser = true, systemd's CacheDirectory = "conaryd"
            # makes /var/cache/private/conaryd the real 0700 directory and
            # /var/cache/conaryd a symlink to it; Conary's index.rs rejects
            # a symlinked CONARY_INDEX_DIR.
            CONARY_INDEX_DIR = "/var/cache/private/conaryd";
          };
          serviceConfig = {
            ExecStart = "${cfg.package}/bin/conaryd";
            # It only reads the ledger, which everyone may, so it runs as no one
            # in particular, can write nothing but its socket's directory and its
            # private cache directory, and reaches nothing but Unix sockets.
            DynamicUser = true;
            RuntimeDirectory = "conary";
            RuntimeDirectoryMode = "0755";
            CacheDirectory = "conaryd";
            CacheDirectoryMode = "0700";
            # Everyone may connect: the socket is as open as the log it reads.
            # conaryd keeps its start lock to itself.
            UMask = "0000";
            ProtectHome = true;
            PrivateNetwork = true;
            RestrictAddressFamilies = [ "AF_UNIX" ];
            CapabilityBoundingSet = "";
            Restart = "always";
            RestartSec = 1;
          };
        };
      }
      // lib.genAttrs [ "conary-flow-kick" "conary-flow-kick@" ] (
        name:
        lib.mkIf hasFlow {
          burrow.pipeline.layer = "train";
          description =
            if name == "conary-flow-kick" then
              "ledger: kick conary-flow for every held repo and refresh watchdog projections"
            else
              "ledger: kick conary-flow for %I and refresh watchdog projections";
          after = [ "network-online.target" ] ++ autoland.flow.needs ++ autoland.flow.render;
          wants = [ "network-online.target" ] ++ autoland.flow.render;
          requires = autoland.flow.needs;
          environment =
            cfg.env
            // cfg.flow.env
            // {
              CONARY_TOKEN_COMMAND = autoland.flow.token;
            };
          serviceConfig = {
            Type = "oneshot";
            User = flowUser;
            LoadCredential = [ "app-key:${autoland.app.keyFile}" ];
            ExecStart =
              "${landingPkg}/bin/burrow-landing kick ${flowKickConfig}"
              + lib.optionalString (name == "conary-flow-kick@") " %I";
            TimeoutStartSec = if name == "conary-flow-kick" then "30min" else "15min";
          };
        }
      );
  };
}
