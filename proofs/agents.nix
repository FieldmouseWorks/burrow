# Sandboxes for real: boot two, work in them, break out of nothing; run an
# engine's plugin in one of its own, with its grants and nothing else; and
# hold each engine's plugin to its conformance check there
# (lib/engine-conformance.nix). Nested KVM: run it on a machine that has
# /dev/kvm. A proof, not a check (flake.nix, legacyPackages.SYSTEM.proofs):
# hosted CI neither builds nor evaluates it. One derivation, since a machine
# proves it by this name: an engine's plugin adds its conformance here.
{ self, pkgs, ... }:
let
  example = self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-example-plugin;
  # The example plugin as an engine that needs the network and no MCP server
  # or KVM, so the check sees both halves: what it declares works, and what
  # it doesn't is unavailable however much is approved.
  networked = pkgs.runCommand "example-plugin-networked" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "example-plugin-networked";
  } ''
    makeBinaryWrapper ${pkgs.lib.getExe' example "burrow-example-plugin"} $out/bin/example-plugin-networked \
      --set EXAMPLE_PLUGIN_DECLARES network
  '';
  inherit (import ../tests/agents/capabilities.nix) grantable;
  antigravityStandIn = pkgs.writeShellScriptBin "antigravity" ''exit 0'';
  antigravityConfig = pkgs.writeText "antigravity-conformance.json" (builtins.toJSON {
    binary = pkgs.lib.getExe antigravityStandIn;
    models = [
      {
        id = "test-model";
        efforts = [ "low" "medium" "high" "xhigh" "max" ];
      }
    ];
    default_model = "test-model";
    default_effort = "medium";
    network = true;
    devices = [ ];
    meters = [ "quota" ];
  });
  antigravityPlugin = pkgs.runCommand "antigravity-plugin-conformance" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "burrow-engine-antigravity";
  } ''
    makeBinaryWrapper ${pkgs.lib.getExe' self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engine-antigravity "burrow-engine-antigravity"} \
      $out/bin/burrow-engine-antigravity \
      --set BURROW_ANTIGRAVITY_CONFIG ${antigravityConfig}
  '';
  # Placeholder runtime model/effort configuration for conformance (no real
  # model IDs in tracked files).
  anthropicModels = [
    {
      id = "conformance-model-a";
      efforts = [ "low" "medium" "high" ];
      contextTokens = 200000;
      maxOutputTokens = 16384;
    }
    {
      id = "conformance-model-b";
      efforts = [ "low" "high" ];
    }
  ];
  anthropicPlugin =
    mode: credentialEnv:
    import ../modules/engines/anthropic/plugin.nix {
      inherit
        self
        pkgs
        mode
        credentialEnv
        ;
      models = anthropicModels;
      defaultModel = "conformance-model-a";
      defaultEffort = "medium";
    };
  # burrow-engine-anthropic declares network and mcp, and no devices (no kvm).
  anthropicCapabilities = pkgs.lib.subtractLists [ "kvm" ] grantable;
in
pkgs.linkFarm "agents" {
  sandboxes = import ../tests/agents.nix { inherit self pkgs; };
  plugins = import ../tests/agents-plugins.nix { inherit self pkgs; };
  conformance-example = self.lib.engineConformance {
    inherit pkgs;
    name = "example";
    plugin = networked;
    capabilities = pkgs.lib.subtractLists [ "kvm" "mcp" ] grantable;
  };
  conformance-antigravity = self.lib.engineConformance {
    inherit pkgs;
    name = "antigravity";
    plugin = antigravityPlugin;
    capabilities = pkgs.lib.subtractLists [ "kvm" "mcp" ] grantable;
    engine = {
      packages = [ antigravityStandIn ];
      credentialEnv = "BURROW_ANTIGRAVITY_CREDENTIAL";
    };
  };
  conformance-claude = self.lib.engineConformance {
    inherit pkgs;
    name = "claude";
    plugin = anthropicPlugin "claude" "CLAUDE_CODE_OAUTH_TOKEN";
    capabilities = anthropicCapabilities;
    engine.credentialEnv = "CLAUDE_CODE_OAUTH_TOKEN";
  };
  conformance-claude-api = self.lib.engineConformance {
    inherit pkgs;
    name = "claude-api";
    plugin = anthropicPlugin "claude-api" "ANTHROPIC_API_KEY";
    capabilities = anthropicCapabilities;
    engine.credentialEnv = "ANTHROPIC_API_KEY";
  };
}
