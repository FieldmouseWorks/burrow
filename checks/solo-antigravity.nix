# A solo-Antigravity machine (burrow.claude.enable = false) evaluates cleanly,
# drops Claude Code packages and MCP units, preserves /etc/burrow/AGENTS.md and
# Antigravity rules, excludes unconfigured Claude routes/offers, and runs
# `proj check-config`, `proj engines`, and `proj settings show` with `agent`
# as its engine-agnostic inbox label.
{ self, pkgs, ... }:
let
  standIn = pkgs.writeShellScriptBin "antigravity" "exit 0";
  solo = self.nixosConfigurations.example.extendModules {
    modules = [
      {
        burrow.claude.enable = pkgs.lib.mkForce false;
        burrow.usageReset.enable = pkgs.lib.mkForce false;
        burrow.agents.enable = pkgs.lib.mkForce false;
        burrow.settings.plugins.fallback = pkgs.lib.mkForce "antigravity";
        burrow.engines.antigravity = {
          enable = true;
          package = standIn;
          credentialFile = "/run/secrets/antigravity-vm-oauth";
          credentialMode = "home-file";
          host = {
            enable = true;
            credentialFile = "/run/secrets/antigravity-host-oauth";
          };
        };
        burrow.proj.inbox = {
          enable = true;
          authors = [
            {
              login = "octocat";
              id = 1;
            }
          ];
          ownerRole = "inbox";
          triage = {
            enable = true;
            drain = "agent";
          };
        };
        burrow.ledger.controllerUser = "conary-flow";
        burrow.github.apps.reviewer = {
          id = 123459;
          accountId = 123458;
          slug = "sams-reviewer";
          keyFile = "/run/secrets/reviewer-app-key";
        };
        burrow.autoland.reviewer = {
          enable = true;
          githubApp = "reviewer";
        };
        burrow.autoland.plugins.judge = {
          enable = true;
          producer = "sam/judge";
          keyFile = "/run/secrets/judge-key";
          sealFile = "/run/secrets/judge-seal";
          publicKey = "RBb1DHObOnTDtFA1uTBi9xeBGncjjA_H-miBBJmJKaI";
        };
      }
    ];
  };
  withUsageReset = self.nixosConfigurations.example.extendModules {
    modules = [ { burrow.claude.enable = pkgs.lib.mkForce false; } ];
  };
  failing = c: builtins.filter (a: !a.assertion) c.assertions;
  proj = solo.config.burrow.tools.proj;
  tracked = solo.config.environment.etc."burrow/settings.json".source;
  projBin = "${self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-proj}/bin/burrow-proj";
in
assert failing solo.config == [ ];
assert builtins.any (
  a: pkgs.lib.hasInfix "burrow.usageReset watches Claude Code" a.message
) (failing withUsageReset.config);
assert solo.config.environment.etc."burrow/AGENTS.md".text != "";
assert solo.config.environment.etc."burrow/machine-reference.md".text != "";
assert
  solo.config.environment.etc."burrow/antigravity-plugin/rules/AGENTS.md".text
  == solo.config.environment.etc."burrow/AGENTS.md".text;
assert !(solo.config.environment.etc ? "claude-code/CLAUDE.md");
assert !(solo.config.environment.etc ? "claude-code/managed-settings.json");
assert solo.config.environment.etc ? "burrow/antigravity-plugin/hooks.json";
assert solo.config.burrow.tools ? antigravity-guard;
assert !(solo.config.systemd.services ? burrow-claude-mcp);
assert !(solo.config.systemd.paths ? burrow-claude-mcp);
assert solo.config.systemd.services ? "autoland-judge-look-antigravity@";
assert !(solo.config.systemd.services ? "autoland-judge-look-claude@");
assert !(builtins.elem "/etc/claude-code:ro" solo.config.systemd.services."autoland-judge-look-antigravity@".serviceConfig.TemporaryFileSystem);
assert solo.config.systemd.services."autoland-judge-look-antigravity@".serviceConfig ? RootDirectory;
assert solo.config.systemd.services."autoland-judge-look-antigravity@".serviceConfig.MountAPIVFS;
assert solo.config.systemd.services."autoland-judge-look-antigravity@".serviceConfig.TemporaryFileSystem == [
  "${solo.config.burrow.stateDir}/autoland-judge/looks:ro"
];
assert solo.config.systemd.services ? autoland-reviewer;
assert solo.config.systemd.services ? "autoland-reviewer-look-antigravity@";
assert !(solo.config.systemd.services ? "autoland-reviewer-look-claude@");
assert !(builtins.elem "/etc/claude-code:ro" solo.config.systemd.services."autoland-reviewer-look-antigravity@".serviceConfig.TemporaryFileSystem);
assert solo.config.systemd.services."autoland-reviewer-look-antigravity@".serviceConfig ? RootDirectory;
assert solo.config.systemd.services."autoland-reviewer-look-antigravity@".serviceConfig.MountAPIVFS;
assert solo.config.systemd.services."autoland-reviewer-look-antigravity@".serviceConfig.TemporaryFileSystem == [
  "${solo.config.burrow.stateDir}/autoland-reviewer/looks:ro"
];
assert solo.config.burrow.github.apps.reviewer.users == [ "autoland-reviewer" ];
assert solo.config.burrow.agents.engines ? antigravity;
assert !(solo.config.burrow.agents.engines ? claude);
assert !(solo.config.burrow.agents.engines ? claude-api);
assert solo.config.burrow.agents.defaultEngine == "antigravity";
assert solo.config.burrow.proj.inbox.labels == { agent = "antigravity"; };
assert solo.config.burrow.settings.effective.engines == [ "antigravity" ];
assert !(builtins.elem solo.config.burrow.claude.package solo.config.environment.systemPackages);
pkgs.runCommand "solo-antigravity-check" { nativeBuildInputs = [ pkgs.jq pkgs.check-jsonschema ]; } ''
  config=$(grep -o '/nix/store/[^ ]*-proj\.json' ${proj}/bin/proj | head -n1)
  jq -e '
    (.plugins | keys == ["antigravity"])
    and .claudeApiKeyFile == null
    and .inbox.labels == {"agent": "antigravity"}
    and .inbox.triage.drain == "agent"
    and .settings.engines == ["antigravity"]
  ' "$config" >/dev/null || { echo "unexpected solo-antigravity proj.json"; jq '{plugins, claudeApiKeyFile, inbox, settings}' "$config"; exit 1; }

  live=$TMPDIR/live
  mkdir -p "$live/jobs" "$live/config"
  jq --arg live "$live" --arg pwd "$PWD" \
    '.jobs = "\($live)/jobs" | .oldConfig = "\($live)/config" | .settings.overlay = "\($live)/settings/overlay.json" | .trackedSettings = "\($pwd)/settings.json"' \
    "$config" >proj.json
  cp ${tracked} settings.json

  run() { PROJ_CONFIG=$PWD/proj.json PROJ_SELF=${proj}/bin/proj ${projBin} "$@"; }

  run check-config
  run settings schema >schema.json
  run settings show --json >show.json
  check-jsonschema --schemafile schema.json show.json

  jq -e '
    .options["proj.roles"].value == {"*": {"engine": "antigravity"}}
    and .options["proj.models"].value == {"* antigravity": {"model": null, "effort": null}}
    and .options["proj.engineOffers"].value == {"antigravity": {"models": [], "efforts": []}}
    and .options["proj.inbox.triage.drain"].value == "agent"
  ' show.json >/dev/null || { echo "unexpected solo-antigravity settings"; cat show.json; exit 1; }

  engines_out=$(run engines)
  printf '%s' "$engines_out" | grep -Fxq "* antigravity" || { echo "engines missing * antigravity: $engines_out"; exit 1; }
  if printf '%s' "$engines_out" | grep -Fq "* claude"; then
    echo "engines unexpectedly included claude: $engines_out"
    exit 1
  fi

  run settings migrate >/dev/null

  if run settings role fix claude 2>err; then
    echo "expected claude route to be refused when disabled"
    exit 1
  fi
  grep -Fq "unknown engine claude" err || { echo "unexpected error: $(cat err)"; exit 1; }

  run settings offer antigravity models ag-m1 >/dev/null
  run settings offer antigravity efforts high >/dev/null
  run settings model fix antigravity ag-m1 high >/dev/null
  touch $out
''
