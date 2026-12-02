# A VM test's machine with the pipeline switch at a level from its first
# boot (modules/pipeline.nix): at `jobs` unless the test says otherwise,
# so every layer runs as it did before the switch. A machine whose switch
# was never set is `off`, and runs nothing of the pipeline's.
{ level ? "jobs" }:
{ config, ... }:
let
  user = config.burrow.user;
in
{
  systemd.tmpfiles.settings.burrow-pipeline-on.${config.burrow.pipeline.file}.f = {
    user = if config.users.users ? ${user} then user else "root";
    mode = "0644";
    argument = builtins.toJSON {
      layer = level;
      updatedAt = 0;
      actor = "test";
      reason = "the test's first level";
      drain = true;
    };
  };
}
