# Engine plugin wiring for proj: host Claude/Claude-API wrappers, Antigravity
# host & VM plugins, sandbox-only plugins from burrow.agents.engines, and
# verified extra plugins from burrow.proj.plugins.
{ inputs, config, lib, pkgs }:
let
  cfg = config.burrow.proj;
  inherit (config.burrow) stateDir;

  creditFile = "${stateDir}/settings/overlay.credit.json";
  anthropicCfg = config.burrow.claude;
  claudeHostEnabled = cfg.claude.enable;
  apiModels = if anthropicCfg.api.models != null then anthropicCfg.api.models else anthropicCfg.plugin.models;
  apiDefaultModel = if anthropicCfg.api.defaultModel != null then anthropicCfg.api.defaultModel else anthropicCfg.plugin.defaultModel;
  apiDefaultEffort = if anthropicCfg.api.defaultEffort != null then anthropicCfg.api.defaultEffort else anthropicCfg.plugin.defaultEffort;
  apiKeyFile = if claudeHostEnabled then anthropicCfg.api.resolvedKeyFile else null;
  hostClaudePlugin = import ../engines/anthropic/plugin.nix {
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
  hostClaudeApiPlugin = import ../engines/anthropic/plugin.nix {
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
    && !(claudeHostEnabled && (name == "claude" || name == "claude-api"))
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
    // lib.optionalAttrs claudeHostEnabled {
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
in
{
  inherit
    claudeHostEnabled
    antigravityHostEnabled
    apiKeyFile
    hostPlugins
    sandboxPluginCapabilities
    vmPlugins
    replacedPlugins
    ;
}
