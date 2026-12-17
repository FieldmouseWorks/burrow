# The smallest machine with every burrow module on: what the `example` check
# builds. A real one adds its disks, network, boot loader and logins.
{ pkgs, ... }:
{
  imports = [ ./machine.nix ];

  burrow = {
    owner = "Sam";
    authors = [
      {
        login = "sam";
        id = 1;
      }
    ];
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
    settings = {
      owners = [
        {
          login = "sam";
          id = 1;
        }
      ];
      plugins.fallback = "claude";
    };
    toolbox.enable = true;
    rustCache.enable = true;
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
    ledger = {
      enable = true;
      # A stand-in, so the example builds no Conary: a real machine leaves
      # package at its default, Conary at the rev burrow's crates link.
      package = pkgs.writeShellScriptBin "cn" ''[ "$1" = policy ] && exit 0; exit 1'';
      owners = [ "sam" ];
      reviewers = [
        {
          login = "sams-steward[bot]";
          id = 123457;
        }
      ];
      anchorRepo = "sam/homelab";
      daemon = true;
      # A change to docs alone lands on green CI with no review round.
      policy.docs = [
        "^docs/"
        "(^|/)README\\.md$"
      ];
    };
    events = {
      host = "example.org";
      secretFile = "/run/secrets/burrow-webhook";
    };
    # The build store public runs of sam's repos substitute from and write.
    builds = {
      enable = true;
      host = "example.org";
      repos = [ "sam/homelab" ];
    };
  };
}
