# Pin files regenerated onto HOST-update's bump commits before VM tests run
# (crates/burrow-update's pins.rs), so bump PRs moving a pinned surface carry
# the regenerated pin diff and classify cleanly on the train.
{ config, lib, ... }:
let
  cfg = config.burrow.updates;
  inherit (lib) mkOption types;

  checkPin = path: output:
    let
      segments = lib.splitString "/" path;
      hasCtrl = s: builtins.match ".*[[:cntrl:]].*" s != null;
      badPath = path == ""
        || lib.hasPrefix "/" path
        || hasCtrl path
        || lib.any (s: s == "" || s == "." || s == ".." || s == ".git") segments
        || path == "flake.lock"
        || (cfg.claudeManifest != null && path == cfg.claudeManifest);
      badOutput = output == ""
        || lib.hasPrefix "-" output
        || builtins.match ".*([[:space:]]|[[:cntrl:]]|#).*" output != null;
    in [
      {
        assertion = !badPath;
        message = "burrow.updates.pins: invalid pin path ${builtins.toJSON path} (must be a relative path without empty/./.. segments, control characters, .git, flake.lock, or claudeManifest).";
      }
      {
        assertion = !badOutput;
        message = "burrow.updates.pins: invalid flake output attribute ${builtins.toJSON output} for ${builtins.toJSON path} (must be non-empty, not start with '-', and contain no whitespace, '#', or control characters).";
      }
    ];
in
{
  options.burrow.updates.pins = mkOption {
    type = types.attrsOf types.str;
    default = { };
    example = { "tests/secrets.json" = "legacyPackages.x86_64-linux.pins.secrets"; };
    description = ''
      Map from each repo-relative pin file path to the flake output attribute
      that builds it, so pin checks and HOST-update regeneration read one
      derivation's output. HOST-update rebuilds configured outputs onto its bump
      commit before running `checks` and amends any changed files onto that
      commit.
    '';
  };

  config.assertions = lib.concatLists (lib.mapAttrsToList checkPin cfg.pins);
}
