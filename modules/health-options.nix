# The shared health contract, imported by modules that add checks too.
{ lib, ... }:
{
  options.burrow.health = {
    required = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Health checks that must pass even if they failed before a switch. A missing required check fails too.";
    };
    checks = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        website = "curl -fsS -o /dev/null https://example.com/";
      };
      description = ''
        Shell commands that exit 0 while the machine is healthy, by name.
        burrow-health runs them (and burrow.heartbeat tells the owner about one
        that keeps failing). Failure notices include bounded diagnostics from
        failed checks. burrow adds its own (sshd, the nix daemon, user
        manager, ZFS, DNS, GitHub, and tailscale).
      '';
    };
    explains = lib.mkOption {
      type = lib.types.attrsOf (lib.types.listOf lib.types.str);
      default = { };
      example = {
        dns = [ "check:github" ];
      };
      description = ''
        By health check: what can't pass while it fails, as the report says
        it (`check:NAME`, `unit:NAME` or `user-unit:NAME`, `*` standing for
        any run of characters). While that check fails, matching failures are
        grouped under it; a required check is never excused.
      '';
    };
    checkTimeouts = lib.mkOption {
      type = lib.types.attrsOf lib.types.ints.positive;
      default = { };
      example = {
        backup = 300;
      };
      description = "Per-check timeout overrides in seconds (defaults to 90s).";
    };
    mounts = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = ''
        Mountpoints that must be mounted (`mounts` check). When `null`
        (default), derived automatically from `fileSystems` skipping `/`,
        `noauto`, and virtual kernel filesystems (including bind mounts). Set
        to `[ ]` to disable.
      '';
    };
    clock = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Check system clock skew against HTTPS Date headers (`clock` check).";
      };
      maxSkewSeconds = lib.mkOption {
        type = lib.types.ints.positive;
        default = 30;
        description = "Maximum tolerated clock offset in seconds before the `clock` check fails.";
      };
      urls = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [
          "https://www.cloudflare.com"
          "https://www.google.com"
        ];
        description = "Reference HTTPS URLs queried (in order, stopping on first answer) for the `clock` check.";
      };
    };
  };
}
