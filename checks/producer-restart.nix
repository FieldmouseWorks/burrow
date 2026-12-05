# Producer restart re-adoption, judge pause vacating, and heavy-slotted judge
# builds on real systemd units, polkit rules, DynamicUser looks/workers, and
# burrow-settings (VM test).
{ self, pkgs, ... }:
import ../tests/producer-restart.nix { inherit self pkgs; }
