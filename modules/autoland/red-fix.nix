# The branch a red default branch's fix comes from (burrow.autoland
# .redFixBranch): the flow's red_fix_branch is rendered from it
# (autoland/shadow.nix). Part of burrow.autoland, which imports it.
{ lib, ... }:
let
  inherit (lib) mkOption types;
in
{
  options.burrow.autoland.redFixBranch = mkOption {
    type = types.strMatching "[^/[:space:]][^[:space:]]*";
    default = "autoland/red-";
    description = ''
      The prefix of the branch a fix for a red default branch comes from,
      followed by the red commit: a fix from one of the authors on it goes
      first, and Conary's flow knows it by it (red_fix_branch).
    '';
  };
}
