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
        HOST-health runs them (and burrow.heartbeat tells the owner about one
        that keeps failing). Failure notices include bounded diagnostics from
        failed checks. burrow adds its own (sshd, the nix daemon, user
        manager, burrow-events, ZFS, DNS, GitHub, and tailscale).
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
  };
}
