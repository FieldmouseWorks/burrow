# The machine's own reviewer (crates/burrow-judge, burrow#1602 W2-F):
# its isolated two-pass review service (`autoland-reviewer`), per-engine
# `DynamicUser` + `PrivateNetwork` look units, dedicated GitHub App account,
# `review_ask` door (`burrow-reviewer ask`), and the checks keeping repos
# with `review = "machine"` apart from the connector's.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.burrow.autoland;
  rCfg = cfg.reviewer;
  ledger = config.burrow.ledger;
  flow = ledger.flow;
  inherit (config.burrow) stateDir;
  inherit (config.burrow.github) machineApp apps;
  renovate = config.burrow.updates.renovate.actor;

  # The repos it reviews, by the name `repos` spells them with.
  machine = lib.attrNames (lib.filterAttrs (_: rc: (rc.review or null) == "machine") cfg.repos);
  inherit (rCfg.app) slug accountId;
  login = if slug == null then null else "${slug}[bot]";
  # The Apps the reviewer's must not be, by their bots' ids.
  others = [
    cfg.app.accountId
  ]
  ++ lib.optional (machineApp != null) machineApp.accountId
  ++ lib.optional (renovate != null) renovate.accountId;
  lower = map lib.toLower;

  reviewerUser = "autoland-reviewer";
  lookPrefix = "autoland-reviewer-look";
  state = "${stateDir}/${reviewerUser}";
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge;
  reviewerBin = lib.getExe' package "burrow-reviewer";
  ghApp = if rCfg.githubApp == null then null else apps.${rCfg.githubApp} or null;
  socket = if flow.producers == null then null else "${flow.producers}/reviewer/reviewer.sock";
  configFile = pkgs.writeText "burrow-reviewer.json" (builtins.toJSON rCfg.config);

  lookEnginesLib = import ./look-engines.nix;
  lookEngines = lookEnginesLib.mk {
    inherit
      inputs
      config
      lib
      pkgs
      package
      configFile
      state
      ;
    program = "burrow-reviewer";
    claudeTokenFile = rCfg.claudeTokenFile;
    claudeHosts = rCfg.hosts;
    engines = rCfg.engines;
    timeoutMinutes = rCfg.timeoutMinutes;
    serviceName = reviewerUser;
    lookUnitPrefix = lookPrefix;
    credentialPrefix = "reviewer-login";
    userPrefix = "reviewer";
    antigravityVariant = "reviewer";
    lookDescription = "A machine reviewer's";
    successExitStatus = "2";
  };
in
{
  options.burrow.autoland.reviewer = {
    enable = mkOption {
      type = types.bool;
      default = false;
      description = ''
        Enable the self-hosted two-pass PR reviewer service (`autoland-reviewer`)
        and its `review_ask` socket door for repos with `review = "machine"`.
        Requires `burrow.autoland.enable`, a controller user (`burrow.ledger.controllerUser`),
        a dedicated `burrow.autoland.reviewer.githubApp`, and at least one
        isolated look engine.
      '';
    };

    githubApp = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "reviewer";
      description = ''
        Name of the dedicated `burrow.github.apps` entry that `autoland-reviewer`
        reads PRs and posts reviews/state comments as. Automatically defaults
        `burrow.github.apps.<name>.users = [ "autoland-reviewer" ]` and mirrors
        its `slug` and `accountId` into `burrow.autoland.reviewer.app`.
      '';
    };

    role = mkOption {
      type = types.strMatching "[A-Za-z0-9-]+";
      default = "review";
      description = ''
        Role name resolved fresh per review look in `burrow.settings` (`proj settings role`).
      '';
    };

    parallel = mkOption {
      type = types.ints.positive;
      default = 2;
      description = ''
        Maximum concurrent review looks across repositories (serializing at most
        one active look per PR). Isolated look units run under dedicated system
        users with per-engine credentials (`burrow#1186`) while honoring shared
        S3 usage holds, meters, and settings pause vacating alongside
        `autoland-judge` (`burrow#1605`).
      '';
    };

    timeoutMinutes = mkOption {
      type = types.ints.positive;
      default = cfg.jobTimeoutMinutes;
      defaultText = lib.literalExpression "config.burrow.autoland.jobTimeoutMinutes";
      description = ''
        Maximum wall-clock minutes for one review look before stopping it and
        failing closed without posting.
      '';
    };

    claudeTokenFile = mkOption {
      type = types.nullOr types.str;
      default = null;
      example = "/run/secrets/reviewer-claude-token";
      description = ''
        Optional Claude Code OAuth token file for isolated reviewer looks,
        loaded only into `autoland-reviewer-look-claude@` via systemd credential.
      '';
    };

    hosts = mkOption {
      type = types.listOf types.str;
      default = [ "api.anthropic.com" ];
      description = ''
        Egress host allowlist on port 443 for the built-in `claude` reviewer look
        unit. Other engines declare `hosts` under `engines.<name>.hosts` or
        `burrow.engines.antigravity.hosts`.
      '';
    };

    engines = mkOption {
      default = { };
      description = ''
        Additional or overridden modular Conary v5 engine surfaces for
        reviewer looks. `claude` (when `claudeTokenFile` is set) and
        `antigravity` (when `burrow.engines.antigravity.enable` and
        `credentialFile` are set) are wired automatically.
      '';
      type = lookEnginesLib.engineOptionType {
        inherit lib;
        label = "reviewer";
      };
    };

    skipPaths = mkOption {
      type = types.listOf types.str;
      default = [ ];
      description = ''
        Regular expressions matching repository paths stripped from the checked-out
        look trees and diffs (and listed under Secret files in the brief).
      '';
    };

    # The App by its slug, a label, and its bot's numeric id, which is what
    # the flow matches.
    account = mkOption {
      type = types.nullOr types.attrs;
      readOnly = true;
      internal = true;
      default =
        if slug == null || accountId == null then
          null
        else
          {
            inherit login;
            id = accountId;
          };
      description = "The reviewer App's bot as the flow's settings name it: `{ login, id }`, or null without one.";
    };

    app = {
      slug = mkOption {
        type = types.nullOr (types.strMatching "[a-z0-9][a-z0-9-]*");
        default = null;
        example = "sams-reviewer";
        description = ''
          The slug of the GitHub App the machine's own reviewer posts as:
          its reviews and summary comments are SLUG[bot]'s, and in a repo
          whose `review` is "machine" the flow reads only that account's
          posts as the reviewer's word. An App of its own, never the
          steward's, the machinery's or Renovate's, so no other job on the
          machine can post as the reviewer. Null: no repo can be reviewed by
          it.
        '';
      };
      accountId = mkOption {
        type = types.nullOr types.ints.positive;
        default = null;
        example = 123458;
        description = ''
          The numeric user id of the App's bot (SLUG[bot]), which is what the
          flow matches its posts by, distinct from the App's id. Needed with
          `slug`.
        '';
      };
    };

    # Deliberately independent of `configFile` (`cfg.flowConfigs`) so
    # `autoland/shadow.nix` can read `cfg.reviewer.door` without creating an
    # evaluation cycle.
    door = mkOption {
      type = types.nullOr types.attrs;
      readOnly = true;
      internal = true;
      default =
        if !rCfg.enable || socket == null then
          null
        else
          {
            command = [
              reviewerBin
              "ask"
              socket
            ];
            repos = machine;
            inherit socket;
          };
      description = "The flow's `review_ask` command and repos for `review = \"machine\"`, or null when off.";
    };

    config = mkOption {
      type = types.attrs;
      readOnly = true;
      internal = true;
      default = {
        socket = if socket == null then "" else socket;
        controller = if flow.controller == null then "" else flow.controller;
        pipeline = config.burrow.pipeline.file;
        settings = config.burrow.settings.effective;
        flow = cfg.flowConfigs;
        inherit (rCfg) role parallel;
        owner = config.burrow.owner;
        account_id = if accountId == null then 0 else accountId;
        repos = machine;
        lead_repos = cfg.leadRepos;
        pipeline_repos = cfg.pipelineRepos;
        gh = if ghApp == null then "" else "${ghApp.gh}/bin/gh";
        git = lib.getExe config.programs.git.package;
        github = "https://github.com";
        inherit state;
        systemctl = "${config.systemd.package}/bin/systemctl";
        timeout = rCfg.timeoutMinutes * 60;
        skip_paths = rCfg.skipPaths;
        engines = lookEngines.renderedEngines;
        meters = lib.attrByPath [ "burrow" "proj" "meters" ] null config;
        usage_holds =
          if lib.attrByPath [ "burrow" "proj" "enable" ] false config then
            lib.attrByPath [ "burrow" "proj" "jobsDir" ] null config
          else
            null;
      };
      description = "Runtime configuration JSON read by `burrow-reviewer serve` and `burrow-reviewer look`.";
    };

    antigravityPlugin = mkOption {
      type = types.package;
      readOnly = true;
      internal = true;
      default = lookEngines.antigravityPlugin;
      description = "The wrapped Antigravity plugin package wired for reviewer looks.";
    };
  };

  config = lib.mkMerge [
    (lib.mkIf cfg.enable {
      assertions = [
        {
          assertion = lib.all (
            r:
            lib.elem (cfg.repos.${r}.review or "connector") [
              "connector"
              "machine"
              "none"
            ]
          ) (lib.attrNames cfg.repos);
          message = "burrow.autoland.repos: a repo's review is \"connector\", \"machine\" or \"none\".";
        }
        {
          assertion = machine == [ ] || login != null;
          message = "burrow.autoland.repos: ${lib.concatStringsSep ", " machine} ${
            if lib.length machine == 1 then "is" else "are"
          } reviewed by the machine's own reviewer, and burrow.autoland.reviewer.app.slug names no App for it to post as.";
        }
        {
          assertion = (slug == null) == (accountId == null);
          message = "burrow.autoland.reviewer.app: slug and accountId go together, the App's bot by its login and the numeric id the flow matches it by.";
        }
        {
          # One the steward, a fix job or Renovate posts as could pass its
          # own work as reviewed.
          assertion =
            login == null
            ||
              !(lib.elem login (
                [ "${cfg.app.slug}[bot]" ]
                ++ lib.optional (machineApp != null) "${machineApp.slug}[bot]"
                ++ lib.optional (renovate != null) renovate.login
              ))
              && !(lib.elem accountId others);
          message = "burrow.autoland.reviewer.app.slug is the steward's, the machinery's or Renovate's App: the reviewer needs an App no other job on the machine posts as.";
        }
        {
          # The owner's door asks Codex's connector, as the owner, for a
          # review the flow there doesn't read.
          assertion = lib.intersectLists (lower machine) (lower cfg.askAsOwner.repos) == [ ];
          message = "burrow.autoland.askAsOwner.repos has a repo whose review is \"machine\": the owner's door asks Codex's connector there, whose review the flow doesn't read.";
        }
        {
          # The ledger's own sync reads every repo with one adapter
          # (burrow.ledger.reviewAdapter): Codex's would misread the
          # reviewer's posts. A repo it reviews has them recorded by the flow,
          # with that repo's own adapter.
          assertion =
            accountId == null
            || ledger.reviewAdapter == "conary"
            || !(lib.elem accountId (map (a: a.id) ledger.reviewAuthors));
          message = "burrow.ledger.reviewAuthors has the machine's own reviewer, and burrow.ledger.reviewAdapter is Codex's, which can't read its posts.";
        }
      ];
    })

    (lib.mkIf rCfg.enable {
      burrow.github.apps = lib.optionalAttrs (rCfg.githubApp != null) {
        ${rCfg.githubApp}.users = lib.mkDefault [ reviewerUser ];
      };

      burrow.autoland.reviewer.app = lib.mkIf (ghApp != null) {
        slug = lib.mkDefault ghApp.slug;
        accountId = lib.mkDefault ghApp.accountId;
      };

      assertions = [
        {
          assertion = cfg.enable;
          message = "burrow.autoland.reviewer.enable requires burrow.autoland.enable = true.";
        }
        {
          assertion = ledger.enable && flow.controller != null;
          message = "burrow.autoland.reviewer: only the flow's controller may ask it, so it needs burrow.ledger with controllerUser.";
        }
        {
          assertion = ghApp != null;
          message = "burrow.autoland.reviewer: githubApp must name a configured burrow.github.apps entry.";
        }
        {
          assertion = ghApp == null || ghApp.users == [ reviewerUser ];
          message = "burrow.autoland.reviewer: its GitHub App (${rCfg.githubApp}) must allow only ${reviewerUser} in users so no other job on the machine can mint its token.";
        }
        {
          assertion = ghApp == null || (slug == ghApp.slug && accountId == ghApp.accountId);
          message = "burrow.autoland.reviewer.app must match burrow.github.apps.${rCfg.githubApp}'s slug and accountId.";
        }
        {
          assertion = lookEngines.allEngines != { };
          message = "burrow.autoland.reviewer: configure at least one reviewer engine (claudeTokenFile, burrow.engines.antigravity, or engines.<name>).";
        }
        {
          assertion = lib.all lookEngines.validEngineName (lib.attrNames lookEngines.allEngines);
          message = "burrow.autoland.reviewer: engine names must match [a-z0-9][a-z0-9-]* so each engine gets its own isolated look unit.";
        }
      ];

      users.users.${reviewerUser} = {
        isSystemUser = true;
        group = reviewerUser;
      };
      users.groups.${reviewerUser} = { };

      systemd.tmpfiles.rules = [ "d ${state} 0750 ${reviewerUser} ${reviewerUser} -" ];

      systemd.services = {
        ${reviewerUser} = {
          burrow.pipeline.layer = "review";
          description = "Self-hosted two-pass PR reviewer service and ask door";
          wantedBy = [ "multi-user.target" ];
          after = [ "network-online.target" ] ++ cfg.flow.render;
          wants = [ "network-online.target" ] ++ cfg.flow.render;
          environment = lib.optionalAttrs (ghApp != null) ghApp.env;
          serviceConfig = lib.optionalAttrs (flow.controller != null) (flow.producer "reviewer") // {
            User = reviewerUser;
            Group = reviewerUser;
            ExecStart = "${reviewerBin} serve ${configFile}";
            UMask = "0027";
            TimeoutStopSec = "30s";
            Restart = "on-failure";
          };
        };
      }
      // lookEngines.lookServices;

      security.polkit.enable = true;
      security.polkit.extraConfig = ''
        polkit.addRule(function(action, subject) {
          if (action.id != "org.freedesktop.systemd1.manage-units" || subject.user != "${reviewerUser}") return polkit.Result.NOT_HANDLED;
          var verb = action.lookup("verb");
          if (verb != "start" && verb != "stop") return polkit.Result.NOT_HANDLED;
          return /^(${lib.concatStringsSep "|" lookEngines.lookUnitNames})@[0-9a-f]+\.service$/.test(action.lookup("unit")) ? polkit.Result.YES : polkit.Result.NOT_HANDLED;
        });
      '';
    })
  ];
}
