# lib/project.nix's secrets check fails a project with a token in any
# tracked text file, and its log says where, never what.
{ self, pkgs, ... }:
import ../tests/house-secrets.nix { inherit self pkgs; } // {
  # The test it runs, for the negative run (lib/project.nix's checks).
  testFiles = [ "tests/house-secrets.nix" ];
}
