# The smallest machine with every burrow module on: what the `example` check
# builds. A real one adds its disks, network, boot loader and logins.
{ pkgs, ... }:
{
  imports = [ ./machine.nix ];

  burrow = {
    owner = "Sam";
    authors = [ { login = "sam"; id = 1; } ];
    undo.datasets = [ "rpool/safe/home" "rpool/safe/data" ];
    claude.enable = true;
    undo.enable = true;
    switch = {
      enable = true;
      trialBoot.enable = true;
    };
    notify = {
      enable = true;
      repo = "sam/homelab";
    };
    updates = {
      enable = true;
      origin = "https://github.com/sam/homelab";
      renovate = {
        enable = true;
        autodiscoverFilter = [ "sam/*" ];
        # Dependabot keeps this one's own dependencies.
        followOnly = [ "sam/kept" ];
      };
      # Its tools' Cargo pins on another repo's main, as their manifests say.
      follow = {
        enable = true;
        manifests = [{ repo = "sam/homelab"; path = "tools/Cargo.toml"; }];
      };
    };
    proj.enable = true;
    settings = {
      owners = [ { login = "sam"; id = 1; } ];
      plugins.fallback = "claude";
    };
    agents.enable = true;
    toolbox.enable = true;
    rustCache.enable = true;
    ops.enable = true;
    robot = {
      enable = true;
      serverIp = "203.0.113.7";
    };
    heartbeat.enable = true;
    probe = {
      enable = true;
      repo = "sam/homelab";
    };
    autoland = {
      enable = true;
      owners = [ "sam" ];
      authors = [ { login = "sam"; id = 1; } ];
      app = { id = 123456; accountId = 123457; slug = "sams-steward"; keyFile = "/run/secrets/autoland-app-key"; };
      # Its PRs land through its merge train (on the ledger, below).
      repos."sam/homelab".train = true;
    };
    house.enable = true;
    cpu = {
      enable = true;
      gates.slices = [ "ci" ];
    };
    browser.enable = true;
    dashboard = {
      enable = true;
      host = "burrow.tail1234.ts.net";
      owner = { id = 583231; login = "sam"; };
      # A real machine has services.tailscale on and serves it there; the
      # example has no tailnet.
      serve.enable = false;
    };
    # The App the machine's own jobs act as, rather than as sam.
    github = {
      apps.workers = {
        id = 2; accountId = 3;
        slug = "sam-workers";
        keyFile = "/run/secrets/workers-key";
      };
      machinery = "workers";
    };
    watchdog.enable = true;
    watchdog.degradations = {
      enable = true;
      repos."sam/homelab" = [ "flake.yml" ];
    };
    usageReset.enable = true;
    dispatch = {
      enable = true;
      runners.ci-runner = {
        repo = "sam/homelab";
        labels = [ "homelab" ];
      };
    };
    backup = {
      enable = true;
      repository = "rclone:offsite:backups/burrow";
      passwordFile = "/run/secrets/backup-password";
      rcloneConfigFile = "/run/secrets/backup-rclone";
      datasets = [ "rpool/safe/home" "rpool/safe/data" ];
      after = [ "sanoid.service" ];
    };
    ledger = {
      enable = true;
      # A stand-in, so the example builds no Conary: a real machine leaves
      # package at its default, Conary at the rev burrow's crates link.
      # It passes the files the build loads (`cn policy`, the shadow's
      # `cn flow settings`).
      package = pkgs.writeShellScriptBin "cn" ''case "$1 $2" in "policy "*|"flow settings") exit 0;; esac; exit 1'';
      anchorRepo = "sam/homelab";
      daemon = true;
      # A change to docs alone lands on green CI with no review round.
      policy.docs = [ "^docs/" "(^|/)README\\.md$" ];
      # `undo` issues in the probe's repo, from burrow.authors.
      door.enable = true;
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
