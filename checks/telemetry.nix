# Exercise the patched disk cache with its real client and daemon. A zero
# counter or a count of misses in place of evictions fails on this workload.
{
  self,
  pkgs,
  nixpkgs,
  ...
}:
let
  local =
    enable:
    (nixpkgs.lib.nixosSystem {
      modules = [
        self.nixosModules.telemetry
        ../examples/machine.nix
        { burrow.telemetry.enable = enable; }
      ];
    }).config.systemd;
  cfg = self.nixosConfigurations.example.config;
  inherit (cfg.burrow.tools) sccache;
in
assert !((local false).services ? burrow-telemetry);
assert !((local true).timers ? burrow-telemetry-sync);
assert cfg.systemd.services.burrow-telemetry-sync.serviceConfig.User == cfg.burrow.user;
assert cfg.systemd.services.burrow-telemetry.serviceConfig.PrivateNetwork;
pkgs.runCommandCC "burrow-telemetry-check"
  {
    nativeBuildInputs = [
      sccache
      pkgs.jq
    ];
  }
  ''
    export HOME=$TMPDIR
    export SCCACHE_CONF=$TMPDIR/empty.conf SCCACHE_DIR=$TMPDIR/cache
    export SCCACHE_CACHE_SIZE=2K SCCACHE_SERVER_UDS=$TMPDIR/test.sock
    export SCCACHE_CLIENT_SIDE=1
    touch "$SCCACHE_CONF"
    sccache --start-server
    trap 'sccache --stop-server > /dev/null' EXIT
    for value in 1 1 2 3 4 5; do
      echo "int demo(void) { return $value; }" >demo.c
      sccache "$CC" -c demo.c
    done
    sccache --show-stats --stats-format=json | jq -e '
      (.stats.cache_hits.counts | add) == 1 and
      (.stats.cache_misses.counts | add) == 5 and
      .max_cache_size == 2048 and .cache_size > 0 and
      .evictions > 0 and .evictions < 5
    '
    touch $out
  ''
