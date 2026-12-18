# ledger: Conary's ledger of every PR on the machine's repos (its `cn`): who
# made each change and why, its revisions, the checks and reviews on them,
# and where it landed. `burrow-ledger.timer` triggers full passes over
# `owners`. It reads GitHub, and writes only the ledger's anchor (a ref in
# `anchorRepo` holding the log's head, so a log that loses ops is refused)
# and each repo's notes (`refs/notes/conary`, a landed change's public-safe
# slice on its trunk commit). `cn why FILE:LINE` in a checkout answers from
# the ledger here, and from the notes in any other clone; `cn verify` checks
# the ledger against the anchor. With `daemon`, conaryd serves the ledger's
# calls on a socket for everything else on the machine: read-only, as a user
# of its own, with no network and no git. With `gateReuse`, a conaryd of its
# own answers CI's gate-reuse lookups over HTTP (Conary's docs/gate-reuse.md),
# apart from the socket's.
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
  # Blank entries fail Config::check(); non-train contexts turn on steward-gated landings.
  blankOwnContexts = lib.filter (c: builtins.match "[[:space:]]*" c != null) cfg.ownContexts;
  stewardContexts = lib.filter (
    c: c != "conary/train" && builtins.match "[[:space:]]*" c == null
  ) cfg.ownContexts;
  # Where conaryd listens. Its directory is conaryd's own (RuntimeDirectory).
  socket = "/run/conary/conaryd.sock";
  syncCache = "${cfg.cacheDir}/sync";
  access = lib.escapeShellArgs [
    "${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-conary}/bin/burrow-ledger-access"
    cfg.dir
    user
  ];
  # Conary's class policy set by hand beside burrow.ledger.policy's rendered
  # file: a copy in the machine's or a unit's environment would be a second copy
  # of the settings.
  handWritten =
    let
      rendered = {
        CONARY_POLICY = p: p == cfg.env.CONARY_POLICY;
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

  # Where the ledger's GitHub tokens come from: the machine's own App's, a
  # repo's from its owner's installation (the repo is the last argument),
  # else the user's own gh login, the same for every repo.
  appToken = "${config.burrow.tools.gh-token}/bin/gh-token get";
  userToken = "gh auth token";

  # How a writer of the ledger asks GitHub, and what it tells cn.
  writer =
    (
      if machineApp == null then
        ''
          # The user's own gh login reads GitHub and writes the anchor and notes.
          GH_TOKEN=$(${userToken})
          export GH_TOKEN
        ''
      else
        ''
          # The machine's own App reads GitHub and writes the anchor and notes: each
          # repo's token from its owner's installation, asked for each repo.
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
    '';

  # cn, as a writer of the ledger (burrow.ledger.writer).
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

  # The pass (crates/burrow-conary, ledger_sync.rs), as a writer of the
  # ledger: every owner's repos, or the one it's given, in one `cn sync`.
  syncConfig = pkgs.writeText "burrow-ledger-sync.json" (
    builtins.toJSON {
      inherit (cfg) owners;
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
      key = "burrow/github";
      imports = [ (import ./github.nix inputs) ];
    }
  ];

  options.burrow.ledger = {
    enable = lib.mkEnableOption "Conary's ledger of every PR, synced on `syncInterval`";

    syncInterval = mkOption {
      type = types.str;
      default = "15min";
      description = "How long after a ledger sync pass completes before the timer runs the next pass.";
    };

    package = mkOption {
      type = types.package;
      default = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.conary.override {
        git = config.programs.git.package;
      };
      defaultText = lib.literalExpression "burrow.packages.\${system}.conary.override { git = config.programs.git.package; }";
      description = ''
        Conary, whose `cn` keeps the ledger. By default it's built at the rev
        burrow's crates link (`burrow.lib.conary`, read from crates/Cargo.lock),
        and one that says another `passthru.rev` fails the build. It must carry
        its runtime tools, including git; units do not supply them.
      '';
    };

    dir = mkOption {
      type = types.str;
      default = "${config.burrow.stateDir}/conary";
      defaultText = lib.literalExpression ''"''${config.burrow.stateDir}/conary"'';
      description = ''
        The ledger: its op log, readable by everyone, and its signing key,
        readable by burrow.user only. Persist it if / is ephemeral: a ledger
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
        The one workflow whose jobs' attestations count, at a commit on its
        repo's default branch, as OWNER/NAME/PATH (Conary's
        docs/ci-attestation.md, rule 2): burrow's shared CI, which every
        project's gate calls.
      '';
    };

    owners = mkOption {
      type = types.listOf types.str;
      default = [ ];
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
              r2 = paths "that make a change R2";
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
        copies included. `cn class` reads it (CONARY_POLICY).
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
      machine. They can already read the op log, so it shows them nothing new.
      The package must have conaryd and conary-mcp (Conary from
      FieldmouseWorks/Conary#19)
    '';

    reviewers = mkOption {
      type = types.listOf githubAuthor;
      default = [ ];
      description = ''
        App bot accounts whose statuses settle landings when `ownContexts` names a
        steward status context and whose reviews count as reviewer reviews, each
        matched by numeric id. Each must be a GitHub App bot account
        (SLUG[bot]), and can be left empty when `ownContexts` is empty and PRs
        merge directly on GitHub.
      '';
    };

    reviewAuthors = mkOption {
      type = types.listOf githubAuthor;
      default = [ ];
      description = ''
        Accounts whose posts on a PR are recorded as unattested `review`
        results in the ledger, matched by numeric id (SLUG[bot]).
      '';
    };

    reviewAdapter = mkOption {
      type = types.enum [
        "codex"
        "conary"
      ];
      default = "conary";
      description = ''
        The protocol `reviewAuthors` speak (Conary's review adapter): how
        verdicts and findings are read and named in the ledger
        (CONARY_REVIEW_ADAPTER).
      '';
    };

    ownContexts = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = ''
        Commit status contexts that aren't checks: excluded from evidence
        tracking in the ledger. When non-empty (aside from `conary/train`),
        `cn` requires a matching `"success"` status from `reviewers` to record
        a `land`; when empty, directly merged GitHub PRs record a `land` with
        `merge` authority.
      '';
    };

    env = mkOption {
      type = types.attrsOf types.str;
      readOnly = true;
      default = {
        CONARY_LEDGER = cfg.dir;
        CONARY_ANCHOR_REPO = cfg.anchorRepo;
        CONARY_REVIEWERS = accountList cfg.reviewers;
        CONARY_REVIEW_AUTHORS = accountList cfg.reviewAuthors;
        CONARY_REVIEW_ADAPTER = cfg.reviewAdapter;
        CONARY_OWN_CONTEXTS = lib.concatStringsSep "," cfg.ownContexts;
        CONARY_SESSION_LINKS = lib.concatStringsSep "," cfg.sessionLinks;
        CONARY_SIGNER_WORKFLOW = cfg.signerWorkflow;
        # Checked by the machine's own cn as it's built (`cn policy`) so an
        # incompatible Conary fails the build rather than at runtime.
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
      };
      defaultText = lib.literalExpression "{ CONARY_LEDGER = dir; CONARY_ANCHOR_REPO = anchorRepo; ... }";
      description = ''
        What every writer of the ledger tells `cn` about it.
      '';
    };

    writer = mkOption {
      type = types.package;
      readOnly = true;
      default = writerCn;
      defaultText = lib.literalMD "`cn` as the ledger's writers run it";
      description = ''
        `cn` as a writer of the ledger (burrow-ledger-cn): as the machine's
        App where there is one, else the user's gh login, told about the
        ledger as `env` says.
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = (cfg.package.rev or null) == null || cfg.package.rev == conary.rev;
        message = "burrow.ledger.package is Conary at ${cfg.package.rev or ""}, but burrow's crates link Conary at ${conary.rev} (crates/Cargo.lock). Leave burrow.ledger.package at its default, which builds that rev, or build it from that rev.";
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
            ++ lib.optional (cfg.daemon || cfg.gateReuse.enable) "conaryd"
            ++ lib.optional cfg.daemon "conary-mcp";
          in
          lib.all (b: lib.elem b (cfg.package.binaries or req)) req;
        message = "burrow.ledger.package does not declare all required Conary binaries in passthru.binaries.";
      }
      {
        assertion = handWritten == [ ];
        message = "burrow.ledger: ${lib.concatStringsSep ", " handWritten} set by hand. burrow renders Conary's class policy from burrow.ledger.policy: change that instead.";
      }
      {
        assertion = blankOwnContexts == [ ];
        message = "burrow.ledger.ownContexts: entries must be non-empty status context names.";
      }
      {
        assertion = stewardContexts == [ ] || cfg.reviewers != [ ];
        message = "burrow.ledger.reviewers: name at least one App bot account (its SLUG[bot]) when burrow.ledger.ownContexts sets a steward status context (${lib.concatStringsSep ", " stewardContexts}).";
      }
      {
        assertion = notBots == [ ];
        message = "burrow.ledger: ${lib.concatStringsSep ", " notBots} in reviewers or reviewAuthors isn't a GitHub App's bot (SLUG[bot]).";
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
      ${cfg.dir}.d = {
        mode = "0755";
        inherit user;
        group = config.users.users.${user}.group;
      };
      # Root-private lock directory for serializing burrow-ledger-access runs
      # outside the world-readable ledger directory.
      "/run/burrow-ledger-access".d = {
        mode = "0700";
        user = "root";
        group = "root";
      };
    };

    # Started once the first sync has set the ledger up, and kept running.
    systemd.paths.conaryd = lib.mkIf cfg.daemon {
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "${cfg.dir}/key.pub";
    };

    systemd.timers.burrow-ledger = {
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "2min";
        OnUnitInactiveSec = cfg.syncInterval;
        Persistent = true;
      };
    };

    systemd.services =
      lib.genAttrs [ "burrow-ledger" "burrow-ledger@" ] (name: {
        description =
          if name == "burrow-ledger" then
            "ledger: record every repo's PRs in Conary's ledger"
          else
            "ledger: record %I's PRs in Conary's ledger";
        # GitHub being unavailable isn't a failure (crates/burrow-conary, ledger_sync.rs);
        # the timer retries on `syncInterval`.
        after = [
          "network-online.target"
          "burrow-ledger-access.service"
        ];
        wants = [ "network-online.target" ];
        restartIfChanged = false;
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
        # Normalize permissions/ACLs in the ledger directory at boot and switch.
        burrow-ledger-access = {
          description = "ledger: set the ledger directory's access";
          wantedBy = [ "multi-user.target" ];
          after = [ "systemd-tmpfiles-setup.service" ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            ExecStart = access;
          };
        };

        conaryd = lib.mkIf cfg.daemon {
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
      };
  };
}
