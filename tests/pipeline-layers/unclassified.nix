# A burrow-style module's unit and timer that say no layer and no reason:
# what checks/pipeline-layers.nix proves the evaluation refuses.
{
  burrow.pipeline.sources = [ (toString ./.) ];
  systemd.services.burrow-unclassified = {
    description = "A unit that says no layer";
    wantedBy = [ "multi-user.target" ];
    serviceConfig.ExecStart = "/run/current-system/sw/bin/true";
  };
  systemd.timers.burrow-unclassified = {
    burrow.pipeline.layer = "jobs";
    wantedBy = [ "timers.target" ];
    timerConfig.OnCalendar = "daily";
  };
}
