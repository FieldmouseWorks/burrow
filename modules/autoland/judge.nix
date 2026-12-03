# The judge plugin and its producer (crates/burrow-judge; Conary's
# docs/m6-plugins.md, J). Conary's flow asks the plugin to judge a PR's
# head, and the plugin forwards each request to the producer,
# autoland-judge: a user of its own, which alone gets the signing key and
# the seal key it shares with the flow, as systemd credentials, and which
# only the flow's controller may ask (its socket's directory and its peer
# check). It reads GitHub and posts its sealed comments and check runs as
# an App (burrow.github.apps).
#
# Each judgment runs in a look of its own, a unit only autoland-judge may
# start and stop (polkit), as a user systemd makes for it and takes back
# after (DynamicUser): the judging engine, Claude Code, in a fresh session,
# reading a checkout of the head the producer fetched itself, which is the
# only part of the producer's state it sees. Its login is its own systemd
# credential (claudeTokenFile), never burrow.user's, and it has no network
# but a gate the producer opens for it to Anthropic's API. Nothing of a
# look is burrow.user's, the user authoring sessions run as, so none of
# them can answer in the judge's place (burrow#1186).
#
# A head no CI reported on is built before it's judged: each of the repo's
# checks the flow gives a program for runs as burrow-proof's worker runs a
# proof, in a build unit of its own the producer alone starts
# (autoland-judge-build@ID), as a user systemd makes for it, on its own
# copy of the producer's mirror, with no network and no Nix daemon, so
# nothing it runs gets past the look's gate. It sees its run's folder and
# nothing else of the producer's, and the look's folder is laid out only
# once it's ended.
#
# Off by default: Conary#314 turns the flow's plugins on, with the
# producer's key, the seal key, the look's login and the producer's line in
# the machine's producers file. Part of burrow.autoland, which imports it.
inputs:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.burrow.autoland.plugins.judge;
  autoland = config.burrow.autoland;
  inherit (config.burrow) stateDir;
  flow = config.burrow.ledger.flow;
  apps = config.burrow.github.apps;
  app = if cfg.app == null then null else apps.${cfg.app} or null;
  package = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-judge;
  producer = "autoland-judge";
  look = "autoland-judge-look";
  build = "autoland-judge-build";
  state = "${stateDir}/${producer}";
  # Null with no controller, which the assertion below refuses.
  socket = if flow.producers == null then null else "${flow.producers}/judge/producer.sock";
  # What prints a repo's token (its last argument) for Conary's reads, as
  # the producer's App.
  producerToken =
    if app == null then
      null
    else
      pkgs.writeShellScript "burrow-judge-token" ''
        GH_TOKEN_SOCKET=${lib.escapeShellArg app.socket} exec ${config.burrow.tools.gh-token}/bin/gh-token get "$1"
      '';
  configFile = pkgs.writeText "burrow-judge.json" (builtins.toJSON cfg.config);
  # Where the plugin reads its config: not the store path itself, since the
  # config names the flow's configs (`flow`), and those name the plugin.
  etcConfig = "burrow/autoland-judge-plugin.json";

  claudeJudgePlugin = import ../engines/anthropic/plugin.nix {
    inherit (inputs) self;
    inherit pkgs lib;
    mode = "claude";
    judgeMode = true;
    program = lib.getExe' config.burrow.claude.package "claude";
  };

  agCfg = config.burrow.engines.antigravity or { enable = false; };
  agBinary =
    if (agCfg.binary or null) != null then
      agCfg.binary
    else if (agCfg.package or null) != null then
      lib.getExe agCfg.package
    else
      null;
  defaultAgJudgeSettingsFile = pkgs.writeText "burrow-antigravity-judge-settings.json" (
    builtins.toJSON {
      toolPermission = "always-proceed";
      permissions = {
        deny = [
          "command(systemctl)"
          "command(sudo systemctl)"
        ];
      };
    }
  );
  agJudgeConfig = pkgs.writeText "burrow-engine-antigravity-judge.json" (
    builtins.toJSON {
      binary = agBinary;
      models = [ ];
      credential_env = agCfg.credentialEnv or "BURROW_ANTIGRAVITY_CREDENTIAL";
      target_credential_env = agCfg.targetCredentialEnv or null;
      credential_mode = agCfg.credentialMode or "home-file";
      credential_home_path =
        agCfg.credentialHomePath or ".gemini/antigravity-cli/antigravity-oauth-token";
      settings_file =
        if (agCfg.settingsFile or null) != null then
          agCfg.settingsFile
        else
          defaultAgJudgeSettingsFile;
      # Headless judge runs disable slash commands (`--mode plan` is ignored
      # with a warning when slash commands are disabled and falls back to
      # `request-review`, which aborts the turn on the first tool call).
      # The look systemd unit itself provides OS-level isolation (`DynamicUser`,
      # `PrivateNetwork`, read-only checkout, no Nix daemon), so Antigravity's
      # nested `--sandbox` (which cannot resolve NixOS `bash` on PATH) is off.
      mode = null;
      dangerously_skip_permissions = false;
      sandbox = false;
      disable_slash_commands = true;
      output_format = "stream-json";
      deadline_secs = cfg.timeoutMinutes * 60;
      network = true;
    }
  );
  agPluginBin = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engine-antigravity;
  agJudgePlugin =
    pkgs.runCommand "burrow-engine-antigravity-judge"
      {
        nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
        meta.mainProgram = "burrow-engine-antigravity-judge";
        passthru.config = agJudgeConfig;
      }
      ''
        makeBinaryWrapper ${lib.getExe' agPluginBin "burrow-engine-antigravity"} \
          $out/bin/burrow-engine-antigravity-judge \
          --set BURROW_ANTIGRAVITY_CONFIG ${agJudgeConfig}
      '';

  wiredEngines =
    lib.optionalAttrs (cfg.claudeTokenFile != null) {
      claude = {
        plugin = claudeJudgePlugin;
        credentialFile = cfg.claudeTokenFile;
        credentialEnv = "CLAUDE_CODE_OAUTH_TOKEN";
        hosts = cfg.hosts;
      };
    }
    //
      lib.optionalAttrs
        ((agCfg.enable or false) && (agCfg.credentialFile or null) != null && agBinary != null)
        {
          antigravity = {
            plugin = agJudgePlugin;
            credentialFile = agCfg.credentialFile;
            credentialEnv = agCfg.credentialEnv;
            hosts = agCfg.hosts;
          };
        };
  allEngines = wiredEngines // cfg.engines;
  validEngineName = name: builtins.match "[a-z0-9][a-z0-9-]*" name != null;
  renderedEngines = lib.mapAttrs (name: eng: {
    plugin = lib.getExe eng.plugin;
    unit = "${look}-${name}";
    credential = "judge-login-${name}";
    credential_env = eng.credentialEnv;
    hosts = eng.hosts;
  }) allEngines;
in
{
  options.burrow.autoland.plugins.judge = {
    enable = lib.mkEnableOption ''
      Conary's judge plugin and its producer, whose judgments each run in
      a look of the producer's own, on the judging role's engine, out of
      authoring sessions' reach, and whose keys seal and sign each. Off
      until Conary#314 turns the flow's plugins on; it needs
      burrow.ledger.controllerUser, an App, a signing key, the flow's seal
      key and a login for the looks'';

    producer = lib.mkOption {
      type = lib.types.strMatching "[A-Za-z0-9._/-]+";
      example = "remi/judge";
      description = ''
        The producer's name, as the machine's producers file
        (burrow.ledger's evidence.producers) names its public key and the
        check it's trusted for: `conary/judgment`.
      '';
    };

    role = lib.mkOption {
      type = lib.types.strMatching "[A-Za-z0-9-]+";
      default = "judge";
      description = ''
        The role a judgment runs as, which picks its engine, model and
        effort (`proj settings role`). The plugin offers what that role's
        engine offers, and Conary refuses an answer from any other engine:
        so the role names its model, and moves to no other engine. A look
        runs Claude, so the role's engine is `claude`.
      '';
    };

    keyFile = lib.mkOption {
      type = lib.types.str;
      example = "/run/secrets/judge-producer-key";
      description = ''
        The producer's Ed25519 secret, its 32 bytes, readable by root: a
        secret, never in the store. The producer alone gets it, as its
        systemd credential.
      '';
    };

    publicKey = lib.mkOption {
      type = lib.types.strMatching "[A-Za-z0-9_-]{43}";
      example = "Mf3hq6hSbtrH0pDB4dPzO2Ff1F6yyhBiR6R-4VYJ8jM";
      description = ''
        The public half of keyFile: the producer's Ed25519 public key, its
        32 bytes in unpadded base64url (Conary's docs/service-attestation.md),
        which the machine's producers file trusts for its judgment check,
        `conary/judgment`. Not a secret,
        so it's kept in the store.
      '';
    };

    sealFile = lib.mkOption {
      type = lib.types.str;
      example = "/run/secrets/judge-seal-key";
      description = ''
        The flow's judge seal key (its `settings.judge_key`), as 64
        lowercase hex characters, readable by root: a secret, never in the
        store. The producer and the flow's controller alone get it, each as
        a systemd credential: the controller's through autoland-flow-keys,
        whose copy the flow configurations name (`judge_key_file`).
      '';
    };

    claudeTokenFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "/run/secrets/judge-claude-token";
      description = ''
        Claude's login for the looks: a token from `claude setup-token`,
        readable by root, a secret never in the store. Each look alone gets
        it, as its systemd credential. Never the host's
        ~/.claude/.credentials.json: its refresh token rotates, and a look
        refreshing it could log out the host's sessions.
      '';
    };

    hosts = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "api.anthropic.com" ];
      description = ''
        The hosts a Claude look's gate lets it reach, on 443, and nothing else:
        Anthropic's API. Other engines declare their own `hosts` under
        `engines.<name>.hosts` (or `burrow.engines.antigravity.hosts`).
      '';
    };

    engines = lib.mkOption {
      default = { };
      description = ''
        Additional or overridden modular Conary v5 engine surfaces for judge
        looks. `claude` (when `claudeTokenFile` is set) and `antigravity`
        (when `burrow.engines.antigravity.enable` and `credentialFile` are set)
        are wired automatically.
      '';
      type = lib.types.attrsOf (
        lib.types.submodule {
          options = {
            plugin = lib.mkOption {
              type = lib.types.package;
              description = "Conary v5 `job` plugin package configured for read-only judge looks.";
            };
            credentialFile = lib.mkOption {
              type = lib.types.str;
              description = "Root-readable isolated login credential file loaded into the look unit.";
            };
            credentialEnv = lib.mkOption {
              type = lib.types.str;
              description = "Environment variable name under which the plugin reads its login.";
            };
            hosts = lib.mkOption {
              type = lib.types.listOf lib.types.str;
              description = "Egress host allowlist on port 443 (exact hosts or leading `*.` wildcards).";
            };
          };
        }
      );
    };

    timeoutMinutes = lib.mkOption {
      type = lib.types.ints.positive;
      default = autoland.jobTimeoutMinutes;
      defaultText = lib.literalExpression "config.burrow.autoland.jobTimeoutMinutes";
      description = "How long a look may run before it's stopped and judges nothing.";
    };

    app = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = config.burrow.github.machinery;
      defaultText = lib.literalExpression "config.burrow.github.machinery";
      description = ''
        The App, one of burrow.github.apps, the producer reads GitHub as and
        posts its sealed comments and check runs as: one the flow reads
        verdicts from (`settings.verdict_authors`). That App isn't the
        trust root: the seal and the signed statement are.
      '';
    };

    config = lib.mkOption {
      type = lib.types.attrs;
      readOnly = true;
      internal = true;
      # What crates/burrow-judge reads (its Config): the plugin, the
      # producer and its looks alike.
      default = {
        inherit socket;
        inherit (flow) controller;
        # Below its layer the producer refuses every request.
        pipeline = config.burrow.pipeline.file;
        inherit (cfg) producer role;
        credential = "judge-key";
        seal = "judge-seal";
        flow = autoland.flowConfigs;
        flow_key = autoland.flow.judgeKey;
        settings = config.burrow.settings.effective;
        owner = config.burrow.owner;
        api = "https://api.github.com";
        token = if producerToken == null then null else "${producerToken}";
        gh = if app == null then null else "${app.gh}/bin/gh";
        git = lib.getExe config.programs.git.package;
        github = "https://github.com";
        inherit state;
        systemctl = "${config.systemd.package}/bin/systemctl";
        timeout = cfg.timeoutMinutes * 60;
        engines = renderedEngines;
        inherit build;
        # The build unit's own /var/tmp (PrivateTmp, which DynamicUser
        # brings), gone when the unit is: a build's clone and its home.
        trees = "/var/tmp";
      };
      description = "What the plugin, the producer and its looks read.";
    };

    plugin = lib.mkOption {
      type = lib.types.path;
      readOnly = true;
      default = pkgs.writeShellScript "burrow-judge-plugin" ''
        exec ${lib.getExe package} plugin /etc/${etcConfig}
      '';
      defaultText = lib.literalExpression "the plugin's executable";
      description = "The executable the flow configuration's `plugins` names for judgments.";
    };

    antigravityPlugin = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      internal = true;
      default = agJudgePlugin;
      description = "The wrapped Antigravity plugin package wired for judge looks.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.burrow.ledger.enable && flow.controller != null;
        message = "burrow.autoland.plugins.judge: only the flow's controller may ask the producer, so it needs burrow.ledger with its controllerUser.";
      }
      {
        assertion = app != null && lib.elem producer app.users;
        message = "burrow.autoland.plugins.judge: the producer acts on GitHub as an App, so it needs burrow.autoland.plugins.judge.app, one of burrow.github.apps, with ${producer} among its users.";
      }
      {
        assertion = allEngines != { };
        message = "burrow.autoland.plugins.judge: configure at least one judge engine (claudeTokenFile, burrow.engines.antigravity, or engines.<name>).";
      }
      {
        assertion = lib.all validEngineName (lib.attrNames allEngines);
        message = "burrow.autoland.plugins.judge: engine names must match [a-z0-9][a-z0-9-]* so each engine gets its own isolated look unit.";
      }
    ];

    environment.etc.${etcConfig}.source = configFile;

    users.users.${producer} = {
      isSystemUser = true;
      group = producer;
    };
    users.groups.${producer} = { };

    # Beside the App's default askers, not instead of them.
    burrow.github.apps = lib.mkIf (cfg.app != null) {
      ${cfg.app}.users = lib.mkOptionDefault [ producer ];
    };

    # Its mirrors and its looks' folders, for each look's user, in its
    # group, to read the one that's its own.
    systemd.tmpfiles.rules = [ "d ${state} 0750 ${producer} ${producer} -" ];

    systemd.services = {
      ${producer} = {
        burrow.pipeline.layer = "review";
        description = "Conary's judge producer: the flow's judgments, sealed and signed";
        wantedBy = [ "multi-user.target" ];
        # After the flow's configs are rendered, which it reads at each
        # request (autoland/shadow.nix).
        after = [ "network-online.target" ] ++ autoland.flow.render;
        wants = [ "network-online.target" ] ++ autoland.flow.render;
        environment = lib.optionalAttrs (app != null) app.env;
        # With no controller, the assertion above says why, rather than
        # flow.producer's throw.
        serviceConfig = lib.optionalAttrs (flow.controller != null) (flow.producer "judge") // {
          User = producer;
          Group = producer;
          ExecStart = "${lib.getExe package} producer ${configFile}";
          LoadCredential = [
            "judge-key:${cfg.keyFile}"
            "judge-seal:${cfg.sealFile}"
          ];
          UMask = "0027";
          # A restart drops its requests, whose plugins see their connections
          # close, and stops their looks; what a crash left is finished at
          # its start.
          Restart = "on-failure";
        };
      };

      # One build of a head no CI reported on: burrow-proof's worker, whose
      # exit, kept until the producer stops it, is how it came out
      # (crates/burrow-judge, build.rs).
      "${build}@" = {
        burrow.pipeline.layer = "review";
        description = "A judge producer's build %i, of a head no CI reported on";
        bindsTo = [ "${producer}.service" ];
        after = [ "${producer}.service" ];
        # Anything but 0 or 1 is no outcome: the unit fails, and goes.
        unitConfig.CollectMode = "inactive-or-failed";
        restartIfChanged = false;
        path = [
          pkgs.bash
          pkgs.coreutils
          config.programs.git.package
        ];
        environment = {
          # Its copy of its repo is the producer's, which git refuses to read
          # unless it's named safe.
          GIT_CONFIG_COUNT = "1";
          GIT_CONFIG_KEY_0 = "safe.directory";
          GIT_CONFIG_VALUE_0 = "${state}/runs/*";
        };
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          # A fail is an outcome too, and so is a check its worker couldn't
          # run (2: a program it needs isn't here, it needed the network, it
          # was killed), which the look is shown as that: each kept as the
          # unit's success. A timeout or a stop is none.
          SuccessExitStatus = "1 2";
          # A user of its own, named for the build, and the producer's group,
          # for its run's folder, the only part of the producer's state it
          # sees: not the mirror, not a look's. Other users' processes it
          # doesn't see.
          DynamicUser = true;
          User = "jbuild-%i";
          ProtectProc = "invisible";
          ProtectHome = true;
          SupplementaryGroups = [ producer ];
          TemporaryFileSystem = [
            "${stateDir}:ro"
            "${config.burrow.projectsDir}:ro"
          ];
          BindPaths = [ "${state}/runs/%i" ];
          # No network, and no Nix daemon, whose fetches would be its way out:
          # nothing it runs gets past the look's gate.
          PrivateNetwork = true;
          InaccessiblePaths = [ "-/nix/var/nix/daemon-socket" ];
          ExecStart = "${lib.getExe package} build ${configFile} %i";
          TimeoutStartSec = cfg.timeoutMinutes * 60;
          # Its cgroup is the build's to fence its command in.
          Delegate = true;
          UMask = "0027";
        };
      };
    }
    // lib.mapAttrs' (
      name: eng:
      # One judgment's look for a single engine: its own template unit so
      # systemd loads only this engine's login credential into the unit.
      lib.nameValuePair "${look}-${name}@" {
        burrow.pipeline.layer = "review";
        description = "A judge producer's ${name} look %i";
        # Its producer, which alone reads what it answers: a look outliving it
        # is no one's.
        bindsTo = [ "${producer}.service" ];
        after = [ "${producer}.service" ];
        unitConfig.CollectMode = "inactive-or-failed";
        # A switch leaves a look be: its producer stops it.
        restartIfChanged = false;
        path = lib.optionals (name == "antigravity") [ pkgs.bash ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          # A user of its own, named for the look, and the producer's group,
          # for its look's folder, the only part of the producer's state it
          # sees. Other users' processes it doesn't see.
          DynamicUser = true;
          User = "judge-%i";
          ProtectProc = "invisible";
          ProtectHome = true;
          SupplementaryGroups = [ producer ];
          # Nothing of burrow's state but its folder, nothing of the
          # projects', and none of the machine's settings for Claude (its
          # managed settings and CLAUDE.md, which are for authoring).
          TemporaryFileSystem = [
            "${stateDir}:ro"
          ]
          ++ lib.optionals (config.burrow.claude.enable or false) [ "/etc/claude-code:ro" ]
          ++ [ "${config.burrow.projectsDir}:ro" ];
          BindPaths = [ "${state}/looks/%i" ];
          # No network of its own: its one way out is its folder's gate, and
          # no Nix daemon whose fetches would be a way out.
          PrivateNetwork = true;
          InaccessiblePaths = [ "-/nix/var/nix/daemon-socket" ];
          LoadCredential = [ "judge-login-${name}:${eng.credentialFile}" ];
          ExecStart = "${lib.getExe package} look ${configFile} %i";
          TimeoutStartSec = cfg.timeoutMinutes * 60;
          UMask = "0077";
        };
      }
    ) allEngines;

    # The producer starts and stops its looks' and builds' units, and
    # nothing else.
    security.polkit.enable = true;
    security.polkit.extraConfig =
      let
        allowedUnits = map (name: "${look}-${name}") (lib.attrNames allEngines) ++ [ build ];
      in
      ''
        polkit.addRule(function(action, subject) {
          if (action.id != "org.freedesktop.systemd1.manage-units" || subject.user != "${producer}") return polkit.Result.NOT_HANDLED;
          var verb = action.lookup("verb");
          if (verb != "start" && verb != "stop") return polkit.Result.NOT_HANDLED;
          return /^(${lib.concatStringsSep "|" allowedUnits})@[0-9a-f]+\.service$/.test(action.lookup("unit")) ? polkit.Result.YES : polkit.Result.NOT_HANDLED;
        });
      '';
  };
}
