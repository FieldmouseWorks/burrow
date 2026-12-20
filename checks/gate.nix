{ self, pkgs, ... }:
import ../tests/gate.nix { inherit self pkgs; }
