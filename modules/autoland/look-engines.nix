# Shared modular look-engine helper for `autoland/judge.nix` and
# `autoland/reviewer.nix`: wires isolated `claude` (restricted) and
# `antigravity` (headless) Conary v5 `job` plugins, custom engine overrides,
# rendered `EngineConfig` entries, and per-engine `DynamicUser` +
# `PrivateNetwork` look systemd template units in pipeline layer `review`.
{
  engineOptionType =
    { lib, label }:
    lib.types.attrsOf (
      lib.types.submodule {
        options = {
          plugin = lib.mkOption {
            type = lib.types.package;
            description = "Conary v5 `job` plugin package configured for read-only ${label} looks.";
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

  mk =
    {
      inputs,
      config,
      lib,
      pkgs,
      package,
      program ? null,
      configFile,
      state,
      claudeTokenFile,
      claudeHosts,
      engines,
      timeoutMinutes,
      serviceName,
      lookUnitPrefix,
      credentialPrefix,
      userPrefix,
      antigravityVariant,
      lookDescription,
      successExitStatus ? null,
      bindsToService ? true,
    }:
    let
      binary = if program == null then lib.getExe package else lib.getExe' package program;
      claudePlugin = import ../engines/anthropic/plugin.nix {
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
      # Isolated PR looks are read-only file inspections (matching Claude's
      # `Read,Grep,Glob` restriction): fail closed on any non-workspace or new
      # tool (`request-review`), deny every command, write, web/URL, and MCP
      # tool so untrusted PR text cannot execute commands or exfiltrate the
      # login through `HTTPS_PROXY`, and deny `read_file` on `/tmp`, `/var/tmp`,
      # and `/run` where the materialized `$HOME` login token and systemd
      # credentials live.
      lookAgSettingsFile = pkgs.writeText "burrow-antigravity-${antigravityVariant}-settings.json" (
        builtins.toJSON {
          toolPermission = "request-review";
          permissions = {
            deny = [
              "command(*)"
              "write_file(*)"
              "read_url(*)"
              "execute_url(*)"
              "mcp(*)"
              "read_file(/tmp)"
              "read_file(/var/tmp)"
              "read_file(/run)"
            ];
          };
        }
      );
      agConfig = pkgs.writeText "burrow-engine-antigravity-${antigravityVariant}.json" (
        builtins.toJSON {
          binary = agBinary;
          models = [ ];
          credential_env = agCfg.credentialEnv or "BURROW_ANTIGRAVITY_CREDENTIAL";
          target_credential_env = agCfg.targetCredentialEnv or null;
          credential_mode = agCfg.credentialMode or "home-file";
          credential_home_path =
            agCfg.credentialHomePath or ".gemini/antigravity-cli/antigravity-oauth-token";
          settings_file = lookAgSettingsFile;
          # Look runs are strictly read-only (`lookAgSettingsFile` denies
          # commands, writes, web/URLs, MCP, and credential-dir reads) and run
          # inside an isolated `RootDirectory`, `DynamicUser`, `PrivateNetwork`,
          # and read-only checkout, so Antigravity's nested `--sandbox` stays off.
          mode = null;
          dangerously_skip_permissions = false;
          sandbox = false;
          disable_slash_commands = true;
          output_format = "stream-json";
          deadline_secs = timeoutMinutes * 60;
          network = true;
        }
      );
      agPluginBin = inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engine-antigravity;
      antigravityPlugin =
        pkgs.runCommand "burrow-engine-antigravity-${antigravityVariant}"
          {
            nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
            meta.mainProgram = "burrow-engine-antigravity-${antigravityVariant}";
            passthru.config = agConfig;
          }
          ''
            makeBinaryWrapper ${lib.getExe' agPluginBin "burrow-engine-antigravity"} \
              $out/bin/burrow-engine-antigravity-${antigravityVariant} \
              --set BURROW_ANTIGRAVITY_CONFIG ${agConfig}
          '';

      wiredEngines =
        lib.optionalAttrs (claudeTokenFile != null) {
          claude = {
            plugin = claudePlugin;
            credentialFile = claudeTokenFile;
            credentialEnv = "CLAUDE_CODE_OAUTH_TOKEN";
            hosts = claudeHosts;
          };
        }
        //
          lib.optionalAttrs
            ((agCfg.enable or false) && (agCfg.credentialFile or null) != null && agBinary != null)
            {
              antigravity = {
                plugin = antigravityPlugin;
                credentialFile = agCfg.credentialFile;
                credentialEnv = agCfg.credentialEnv;
                hosts = agCfg.hosts;
              };
            };

      allEngines = wiredEngines // engines;
      validEngineName = name: builtins.match "[a-z0-9][a-z0-9-]*" name != null;
      renderedEngines = lib.mapAttrs (name: eng: {
        plugin = lib.getExe eng.plugin;
        unit = "${lookUnitPrefix}-${name}";
        credential = "${credentialPrefix}-${name}";
        credential_env = eng.credentialEnv;
        hosts = eng.hosts;
      }) allEngines;
      lookUnitNames = map (name: "${lookUnitPrefix}-${name}") (lib.attrNames allEngines);

      extraRoFiles = lib.optionals (agBinary != null && !(lib.hasPrefix "/nix/store/" agBinary)) [
        agBinary
      ];

      lookRoot = pkgs.runCommand "burrow-look-root-${serviceName}" { } ''
        mkdir -p \
          "$out/bin" \
          "$out/dev" \
          "$out/etc/pki" \
          "$out/etc/ssl" \
          "$out/etc/static/ssl" \
          "$out/etc/zoneinfo" \
          "$out/home" \
          "$out/lib64" \
          "$out/nix/store" \
          "$out/proc" \
          "$out/root" \
          "$out/run" \
          "$out/sys" \
          "$out/tmp" \
          "$out/usr/bin" \
          "$out/var/tmp" \
          "$out${state}/looks"
        printf '127.0.0.1 localhost\n::1 localhost\n' >"$out/etc/hosts"
        printf 'passwd: files systemd\ngroup: files systemd\nhosts: files\n' >"$out/etc/nsswitch.conf"
        printf 'root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/var/empty:/bin/sh\n' >"$out/etc/passwd"
        printf 'root:x:0:\nnogroup:x:65534:\n' >"$out/etc/group"
        touch "$out/etc/localtime" "$out/etc/protocols" "$out/etc/services"
        ${lib.concatMapStringsSep "\n" (p: ''
          mkdir -p "$out$(dirname ${lib.escapeShellArg p})"
          touch "$out${lib.escapeShellArg p}"
        '') extraRoFiles}
      '';

      lookServices = lib.mapAttrs' (
        name: eng:
        lib.nameValuePair "${lookUnitPrefix}-${name}@" {
          burrow.pipeline.layer = "review";
          description = "${lookDescription} ${name} look %i";
          bindsTo = lib.optionals bindsToService [ "${serviceName}.service" ];
          after = lib.optionals bindsToService [ "${serviceName}.service" ];
          unitConfig.CollectMode = "inactive-or-failed";
          restartIfChanged = false;
          path = lib.optionals (name == "antigravity") [ pkgs.bash ];
          serviceConfig = {
            Type = "oneshot";
            RemainAfterExit = true;
            DynamicUser = true;
            User = "${userPrefix}-%i";
            RootDirectory = "${lookRoot}";
            MountAPIVFS = true;
            ProtectProc = "invisible";
            ProtectHome = true;
            PrivateDevices = true;
            SupplementaryGroups = [ serviceName ];
            TemporaryFileSystem = [ "${state}/looks:ro" ];
            BindReadOnlyPaths = [
              "/nix/store"
              "-/bin"
              "-/usr/bin"
              "-/lib64"
              "-/etc/ssl"
              "-/etc/static/ssl"
              "-/etc/pki"
              "-/etc/localtime"
              "-/etc/zoneinfo"
              "-/etc/protocols"
              "-/etc/services"
              "-/run/systemd/userdb"
            ]
            ++ lib.optionals (name == "antigravity") extraRoFiles;
            BindPaths = [ "${state}/looks/%i" ];
            PrivateNetwork = true;
            InaccessiblePaths = [ "-/nix/var/nix/daemon-socket" ];
            LoadCredential = [ "${credentialPrefix}-${name}:${eng.credentialFile}" ];
            ExecStart = "${binary} look ${configFile} %i";
            TimeoutStartSec = timeoutMinutes * 60;
            UMask = "0077";
          }
          // lib.optionalAttrs (successExitStatus != null) {
            SuccessExitStatus = successExitStatus;
          };
        }
      ) allEngines;
    in
    {
      inherit
        antigravityPlugin
        allEngines
        validEngineName
        renderedEngines
        lookUnitNames
        lookServices
        ;
    };
}
