# cpu: how the machine shares its CPU between repos and runners. Gates (the
# slices that hold CI runners) get a larger CPUWeight than the Claudes and
# services around them, so a gate keeps its share whatever else runs; and
# `heavy` (crates/burrow-heavy) is one machine-wide set of slots for heavy work (a
# gate, a VM test, a replay, a large build), each with its share of the
# threads for cargo and test runners to size themselves by. A repo's own
# queue (the steward's proof slots, a repo's gate lock) decides which of its
# jobs goes next; heavy decides whether the machine has room for it now,
# and serves who waits for room in the order they came, HOST-update first,
# then CI. When `heavy.timeout` (or `--timeout` / `HEAVY_TIMEOUT`) is set, a run
# holds its slot for at most that many seconds.
inputs:
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.cpu;
  dir = "/run/burrow-heavy";

  # The binary with its config; it reads every field, and refuses one it
  # doesn't know. argv0 stays `heavy`, as callers and `ps` name it.
  heavyConfig = pkgs.writeText "heavy.json" (builtins.toJSON {
    inherit (cfg.heavy) slots grace dir timeout;
    setsid = "${pkgs.util-linux}/bin/setsid";
  });
  heavy = pkgs.runCommand "heavy" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "heavy";
    # The config it's wrapped with, for the check to read.
    passthru.config = heavyConfig;
  } ''
    makeBinaryWrapper ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-heavy}/bin/burrow-heavy \
      $out/bin/heavy --inherit-argv0 --add-flags ${heavyConfig}
  '';
in
{
  imports = [ (import ./common.nix inputs) ];

  options.burrow.cpu = {
    enable = lib.mkEnableOption "CPU sharing: gates' CPU weight and `heavy`, the machine-wide heavy-work slots";

    gates = {
      slices = lib.mkOption {
        # A dash nests a slice (nix-builds.slice is in nix.slice), and a
        # weight only counts against siblings: a nested gate slice would
        # still meet user.slice at its parent's 100.
        type = lib.types.listOf (lib.types.strMatching "[A-Za-z0-9_]+");
        default = [ ];
        example = [ "ci" ];
        description = ''
          The system slices (names without `.slice`) that hold gates: CI
          runners and anything else someone waits on to merge. Each gets
          `gates.weight`. They sit at the top of the tree, beside user.slice
          and system.slice, so a name has no dash.
        '';
      };
      weight = lib.mkOption {
        type = lib.types.ints.between 1 10000;
        default = 400;
        description = ''
          The gate slices' CPUWeight, against systemd's 100 for user.slice
          (every Claude) and system.slice (nix-daemon's builds among them).
          At 400, gates busy together get two thirds of a machine that has
          no CPU to spare, and nothing at all when they're idle.
        '';
      };
    };

    threads = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      description = ''
        Hardware thread count of this host. When set with `burrow.cpu.enable`,
        `burrow.cpu` owns `nix.settings.max-jobs` and `nix.settings.cores` from
        the heavy slot share so unslotted Nix builds stay within host threads
        (burrow#1607).
      '';
    };

    heavy = {
      slots = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2;
        description = ''
          How many heavy runs (`heavy -- COMMAND`) the machine takes at once,
          across every repo and account. Each gets the machine's threads
          divided by this in HEAVY_JOBS, CARGO_BUILD_JOBS and
          RUST_TEST_THREADS. NIX_CONFIG defaults to max-jobs = 1 and cores =
          that share, before any caller settings so those win. These bound
          per-client build concurrency and advertised cores, not a CPU quota.
        '';
      };
      grace = lib.mkOption {
        type = lib.types.ints.positive;
        default = 10;
        internal = true;
        description = "Seconds a cancelled heavy run gets to stop before its processes are killed (the check's is shorter).";
      };
      timeout = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = ''
          Optional machine-wide limit in seconds on how long a heavy run holds
          its slot (every slot, with `--all`), or null for no limit by default.
          When set, a run past it is stopped as a cancelled one is, TERM then
          KILL, and exits 124. A host may opt in here, and individual runs may
          pass `heavy --timeout SECONDS` or `HEAVY_TIMEOUT=SECONDS` (`0`: no
          limit even when `burrow.cpu.heavy.timeout` is set). burrow's own
          long runs opt out so a host-configured ceiling cannot stop them
          inside their own limits: proof and judge builds (`--timeout 0`,
          bounded by their units' timeoutMinutes), HOST-update's builds and VM
          tests (`--timeout 0`, bounded by its work limit), the flake gate's VM
          tests (`HEAVY_TIMEOUT=0`, so hosts with an older heavy still accept
          it; bounded by its run's limit) and a plugin VM's slot (`--timeout 0`,
          bounded by its call).
        '';
      };
      dir = lib.mkOption {
        type = lib.types.str;
        default = dir;
        internal = true;
        description = "Where the slots' lock files are (the check's is a temporary one).";
      };
    };
  };

  config = lib.mkMerge [
    # Always built, so the check can build one of its own.
    { burrow.tools.heavy = heavy; }

    (lib.mkIf cfg.enable (lib.mkMerge [
      {
        burrow.evalReserve.enable = true;
        environment.systemPackages = [ heavy ];
        systemd.slices = lib.genAttrs cfg.gates.slices (_: {
          sliceConfig.CPUWeight = cfg.gates.weight;
        });
        # Read-only to everyone, so runners under ProtectSystem=strict lock them too.
        systemd.tmpfiles.rules = [ "d ${cfg.heavy.dir} 0755 root root -" ]
          ++ map (i: "f ${cfg.heavy.dir}/slot${toString i} 0444 root root -") (lib.range 1 cfg.heavy.slots)
          # The turn a `heavy --all` run holds while it waits for every slot.
          ++ [ "f ${cfg.heavy.dir}/all 0444 root root -" ];

        burrow.claude.machineMd = lib.mkOrder 720 ''
          ## Heavy work

          Wrap multi-core runs (gates, full test suites, VM tests, large builds) in `heavy -- COMMAND...` so jobs share the box cleanly (${toString cfg.heavy.slots} slots; see `/etc/burrow/machine-reference.md` for flags).
        '';

        burrow.claude.referenceMd = lib.mkOrder 720 ''
          ## Heavy work: take a slot

          Wrap anything that keeps several cores busy for minutes (a gate, a
          full test suite, a VM test, a replay, a large build) in `heavy`:

              heavy -- COMMAND...               run it in one of ${toString cfg.heavy.slots} machine-wide slots
              heavy --wait 600 -- COMMAND...    give up (exit 75) after 10 minutes
              heavy --timeout 7200 -- CMD...    hold the slot up to 2 hours (0: no limit; or HEAVY_TIMEOUT)
              heavy --gate -- COMMAND...        CI: in line ahead of ordinary runs
              heavy --all -- COMMAND...         take every slot: the machine to itself
              heavy status                      which slots are busy, who holds them

          It waits in line for a slot (first come, first served, after the
          machine's update, then CI: `--gate`, or HEAVY_DEFAULT_CLASS=gate as
          CI runners set), then runs the command with HEAVY_JOBS (its
          share of the threads), CARGO_BUILD_JOBS and RUST_TEST_THREADS set.
          NIX_CONFIG defaults to max-jobs = 1 and cores = that share
          (`--nix-jobs N`: N derivations at once, the share divided among them),
          before any caller settings so those win (per-client build limits, not a CPU quota):
          size your own parallelism (browser workers, `-j`) from HEAVY_JOBS.
          Calls inside a slot don't take another. ${
            if cfg.heavy.timeout == null then
              "When `--timeout` (or `HEAVY_TIMEOUT`) is set, a run still going past it is stopped and exits 124."
            else
              "A run still going after ${toString cfg.heavy.timeout}s (or its `--timeout` / `HEAVY_TIMEOUT`) is stopped and exits 124."
          } `--all` is for a run that
          has a deadline and must not share the machine (a nightly gate), and
          holds every other heavy run off until it ends, so keep it to those.

          Gates (${
            if cfg.gates.slices == [ ] then "none here yet" else lib.concatMapStringsSep ", " (s: "${s}.slice") cfg.gates.slices
          }) also outweigh every Claude for CPU, so a job's build yields to them.
          A repo's own queue still decides which of its jobs goes next.
        '';
      }
      (lib.mkIf (cfg.threads != null) {
        nix.settings.max-jobs = lib.mkDefault (lib.min cfg.heavy.slots cfg.threads);
        nix.settings.cores = lib.mkDefault (lib.max 1 (cfg.threads / cfg.heavy.slots));
        assertions = [(let
          maxJobs = config.nix.settings.max-jobs or null;
          cores = config.nix.settings.cores or null;
          fmt = v: if v == null then "unset" else toString v;
        in {
          assertion = builtins.isInt maxJobs && builtins.isInt cores && maxJobs >= 1 && cores >= 1 && maxJobs * cores <= cfg.threads;
          message = "burrow.cpu: nix.settings.max-jobs (${fmt maxJobs}) * nix.settings.cores (${fmt cores}) must be positive integers <= burrow.cpu.threads (${toString cfg.threads})";
        })];
      })
    ]))
  ];
}
