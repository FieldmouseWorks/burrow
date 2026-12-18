# lib/project.nix's alignment check over burrow itself (AGENTS.md house:*
# blocks stay synced with house/*.md).
{ self, pkgs, ... }:
self.lib.burrowAlignmentCheck pkgs self
