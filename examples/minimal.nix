# The smallest machine with every burrow module on: what the `example` check
# builds. A real one adds its disks, network, boot loader and logins.
{ pkgs, ... }:
{
  imports = [ ./machine.nix ];

  users.users.dev.linger = true;

  burrow = {
    owner = "Sam";
    undo.datasets = [
      "rpool/safe/home"
      "rpool/safe/data"
    ];
    undo.enable = true;
    switch = {
      enable = true;
      trialBoot.enable = true;
    };
    notify = {
      enable = true;
      repo = "sam/homelab";
    };
    toolbox.enable = true;
    rustCache.enable = true;
    telemetry = {
      enable = true;
      owners = [ "sam" ];
    };
    ops.enable = true;
    robot = {
      enable = true;
      serverIp = "203.0.113.7";
    };
    heartbeat.enable = true;
    cpu = {
      enable = true;
      gates.slices = [ "ci" ];
    };
    browser = {
      enable = true;
      autoStart = true;
    };
    agents = {
      enable = true;
      claude.enable = true;
      codex.enable = true;
    };
    desktop = {
      enable = true;
      vncPasswordFile = "/run/secrets/burrow-vnc-password";
    };
    gate = {
      enable = true;
      publicBaseUrl = "https://example.tailnet.ts.net:8445";
    };
    # The App the machine's own jobs act as, rather than as sam.
    github = {
      apps.workers = {
        id = 2;
        accountId = 3;
        slug = "sam-workers";
        keyFile = "/run/secrets/workers-key";
      };
      machinery = "workers";
    };
    backup = {
      enable = true;
      repository = "rclone:offsite:backups/burrow";
      passwordFile = "/run/secrets/backup-password";
      rcloneConfigFile = "/run/secrets/backup-rclone";
      datasets = [
        "rpool/safe/home"
        "rpool/safe/data"
      ];
      after = [ "sanoid.service" ];
    };
  };
}
