# The PreToolUse guard (crates/burrow-engine-anthropic/src/guard.rs), with this machine's config (its
# src/guard/config.rs), wrapped for Claude Code (../anthropic.nix) and Antigravity
# (../antigravity.nix). A compiled wrapper rather than a script, since it runs
# on every tool call.
{ inputs, pkgs, lib, config }:
let
  # How long the harness gives the hook; past it, the command runs
  # unchecked, so the guard answers before then.
  timeout = 10;

  guardConfig = pkgs.writeText "burrow-guard.json" (builtins.toJSON {
    git = lib.getExe config.programs.git.package;
    zfs = "${config.boot.zfs.package}/bin/zfs";
    snapshotDatasets = lib.optionals (config.burrow.undo.enable or false) config.burrow.undo.datasets;
    askAfterSeconds = timeout - 2;
  });
in
{
  inherit timeout;
  claude = pkgs.runCommand "claude-guard" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "claude-guard";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engine-anthropic}/bin/burrow-guard \
      $out/bin/claude-guard --add-flags ${lib.escapeShellArg "${guardConfig}"}
  '';
  antigravity = pkgs.runCommand "antigravity-guard" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "antigravity-guard";
  } ''
    makeBinaryWrapper ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-engine-anthropic}/bin/burrow-guard \
      $out/bin/antigravity-guard \
      --add-flags --format --add-flags antigravity --add-flags ${lib.escapeShellArg "${guardConfig}"}
  '';
}
