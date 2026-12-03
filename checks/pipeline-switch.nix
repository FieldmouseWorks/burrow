# The pipeline switch walked off and on, for real (VM test).
{ self, pkgs, ... }:
import ../tests/pipeline-switch.nix { inherit self pkgs; }
