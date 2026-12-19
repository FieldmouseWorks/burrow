# Pure-eval switch checks: locked-repo and running-inputs assertions.
{ self, pkgs, ... }:
assert import ../tests/locked-repo.nix { inherit (pkgs) lib; };
assert import ../tests/running-inputs.nix { inherit self pkgs; };
pkgs.runCommand "switch-eval-check" { } "touch $out"
