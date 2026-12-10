# Agent sandboxes: a microVM per task, each on its own ZFS clone of the data
# dataset, driven by `agent` (crates/burrow-agent). Opt-in: the project sessions
# and proj jobs keep running on the host unless someone asks for a VM (`agent
# new`, `proj run --vm`). The VM image is agents/guest.nix. With the defaults:
#
#   /agents/ID           rpool/agents/ID: the VM's directory (runner link,
#                        sockets, its writable nix store, metadata)
#   /agents/ID/data      rpool/agents/ID/data: a clone of rpool/safe/data at
#                        the moment the VM was made
#   /agents/ID/home      the VM's home (Claude's sessions and history)
#
# Each engine (burrow.agents.engines, agents/engines.nix) gets an image of its
# own (engines that would be the same build share one), with its packages alone, and a filtered proxy of its own. Egress goes
# through tinyproxy on 127.0.0.1: an engine's proxyPort allows
# burrow.agents.allowlist, extraAllow and that engine's hosts, 3129 (`agent
# new --open`) allows anything. Nothing else leaves a VM.
#
# An engine's plugin (burrow.agents.engines.NAME.plugin) runs in a VM of the
# same guest made narrower, one per call, with its grants and nothing else
# (agents/plugins.nix).
inputs:
let
  # Every guest's package set, by system: nixpkgs as it is, with unfree
  # packages allowed (the guests' one setting of their own), and never the
  # host's, whose overlays and settings are its alone. Made here, outside
  # the module, so every guest of every machine in one evaluation shares it
  # (flake.nix gives this file its inputs once): a guest whose nixpkgs
  # module made its own spent a whole package set on each of them. A guest
  # module's overlay still applies, at the cost of a set for that guest;
  # nixpkgs refuses one that sets nixpkgs.config.
  guestPkgs = inputs.nixpkgs.lib.genAttrs inputs.nixpkgs.lib.systems.flakeExposed (system:
    import inputs.nixpkgs {
      inherit system;
      config.allowUnfree = true;
      # Given, so nixpkgs never looks for the evaluating user's own.
      overlays = [ ];
    });
in
{ config, lib, pkgs, ... }:
let
  cfg = config.burrow.agents;
  zfs = config.boot.zfs.package;
  inherit (config.burrow) user projectsDir;
  account = config.users.users.${user};
  gid = config.users.groups.${account.group}.gid;
  system = pkgs.stdenv.hostPlatform.system;

  # A guest: the shared one with an engine's packages, login variable and
  # modules, and nobody else's. `program`, when it's given, makes it that
  # plugin's (agents/plugin-guest.nix).
  guest = { packages, credentialEnv, guestModules, program ? null }: inputs.nixpkgs.lib.nixosSystem {
    modules = [
      (import ./agents/guest.nix inputs)
      {
        _file = "burrow:agents-shared-guest-pkgs";
        nixpkgs.pkgs = guestPkgs.${system};
      }
      {
        nixpkgs.hostPlatform = system;
        time.timeZone = config.time.timeZone;
        burrow.user = user;
        burrow.agentGuest = {
          inherit (account) uid group home;
          inherit gid packages credentialEnv;
        };
        microvm.mem = cfg.memory;
        microvm.vcpu = cfg.vcpus;
      }
    ] ++ guestModules ++ cfg.guestModules
      ++ lib.optional (program != null) (import ./agents/plugin-guest.nix { package = inputs.self.packages.${system}.burrow-agent; inherit program; });
  };

  # Each engine's guests: its runner's and, with a plugin, its plugin's.
  # Engines that bring no modules of their own and the same packages and
  # login variable are the same build, so they get one guest between them
  # (a plugin's, one per program). Modules can't be compared, so an engine
  # with its own always gets its own.
  guestOf = name: engine: program: {
    fields = { inherit (engine) packages credentialEnv guestModules; inherit program; };
    key = builtins.unsafeDiscardStringContext (builtins.toJSON (if engine.guestModules == [ ] then {
      packages = map toString engine.packages;
      inherit (engine) credentialEnv;
      inherit program;
    } else {
      engine = name;
      inherit program;
    }));
  };
  wanted = lib.concatLists (lib.mapAttrsToList (name: engine:
    [ (guestOf name engine null) ]
    ++ lib.optional (engine.plugin != null) (guestOf name engine (lib.getExe engine.plugin))) cfg.engines);
  guests = lib.listToAttrs (map (g: lib.nameValuePair g.key (guest g.fields)) wanted);
  systemOf = name: engine: program: guests.${(guestOf name engine program).key};
  runner = name: engine: (systemOf name engine null).config.microvm.declaredRunner;
  plugins = import ./agents/plugins.nix { inherit config lib pkgs; guest = systemOf; };

  # An engine's filter: the shared list and its own hosts, never another
  # engine's.
  allow = name: engine: pkgs.writeText "agent-allow-${name}.txt"
    (builtins.readFile cfg.allowlist + lib.concatMapStrings (h: "${h}\n") (cfg.extraAllow ++ engine.hosts));

  # QEMU starts one of these per connection a VM opens to its proxy address.
  forward = port: pkgs.writeShellScript "agent-proxy-${toString port}" ''
    exec ${pkgs.socat}/bin/socat - TCP:127.0.0.1:${toString port}
  '';

  # filter: the allowlist file, or null for the open proxy.
  proxy = { port, what, filter }: {
    burrow.pipeline.layer = "essential";
    description = "Egress proxy for agent sandboxes (${what})";
    wantedBy = [ "multi-user.target" ];
    after = [ "network.target" ];
    serviceConfig = {
      ExecStart = "${pkgs.tinyproxy}/bin/tinyproxy -d -c ${pkgs.writeText "agent-proxy-${toString port}.conf" (''
        Port ${toString port}
        Listen 127.0.0.1
        Allow 127.0.0.1
        Timeout 600
        MaxClients 256
        DisableViaHeader Yes
        LogLevel Connect
        ConnectPort 443
      '' + lib.optionalString (filter != null) ''
        Filter "${filter}"
        FilterType fnmatch
        FilterDefaultDeny Yes
      '')}";
      DynamicUser = true;
      Restart = "always";
    };
  };

  # One virtiofsd per share in ./shares (tag, path on the host, path in the VM).
  # Whatever uid the VM writes as, the file is the user's on the host: no root-owned
  # leftovers. virtiofsd exits when QEMU goes away, so each one is respawned
  # for the VM's next boot.
  shares = pkgs.writeShellApplication {
    name = "agent-shares";
    runtimeInputs = [ pkgs.virtiofsd pkgs.coreutils pkgs.systemd ];
    text = ''
      trap 'trap - TERM; kill 0' TERM
      serve() {
        while :; do
          rm -f "$1.sock"
          virtiofsd --socket-path="$1.sock" --socket-group=kvm --shared-dir="$2" \
            --cache=auto --inode-file-handles=prefer \
            --translate-uid squash-guest:0:${toString account.uid}:4294967295 \
            --translate-gid squash-guest:0:${toString gid}:4294967295 || sleep 1
        done
      }
      tags=()
      while IFS=$'\t' read -r tag dir _; do
        serve "$tag" "$dir" &
        tags+=("$tag")
      done <shares
      for tag in "''${tags[@]}"; do
        until [ -S "$tag.sock" ]; do sleep 0.1; done
      done
      systemd-notify --ready
      wait
    '';
  };

  # The binary with its config; it reads every field, and refuses one it
  # doesn't know.
  agentConfig = pkgs.writeText "agent.json" (builtins.toJSON {
    engines = lib.mapAttrs (name: engine: {
      runner = runner name engine;
      plugin = plugins.engine name engine;
      forward = forward engine.proxyPort;
      inherit (engine) credentialFile capabilities mcpServers;
    }) cfg.engines;
    # What a plugin could be granted of each server. Never its envVars or
    # host paths, which are a host job's.
    mcpServers = lib.mapAttrs (_: server: {
      inherit (server) command args env actsAsOwner;
    }) config.burrow.mcpServers;
    inherit (cfg) defaultEngine;
    forwardOpen = forward 3129;
    root = cfg.stateDir;
    src = projectsDir;
    data = cfg.dataMountpoint;
    inherit (cfg) dataDataset dataset;
    inherit user;
    inherit (account) uid group home;
    inherit gid;
    plugins = plugins.host;
    inherit (cfg) memory maxMemory maxVms;
    evalReserveSocket =
      if config.burrow.evalReserve.enable or false
      then "/run/burrow-eval/reserve.sock"
      else null;
    admissionDir = "/run/burrow-agent";
    sudo = "${config.security.wrapperDir}/sudo";
    path = lib.makeBinPath [
      zfs
      pkgs.coreutils
      pkgs.util-linux
      config.programs.git.package
      pkgs.openssh
      pkgs.socat
      pkgs.systemd
      pkgs.bubblewrap
    ];
  });
  agent = pkgs.runCommand "agent" {
    nativeBuildInputs = [ pkgs.makeBinaryWrapper ];
    meta.mainProgram = "agent";
    passthru.config = agentConfig;
  } ''
    makeBinaryWrapper ${inputs.self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-agent}/bin/burrow-agent \
      $out/bin/agent --add-flags ${agentConfig}
  '';
in
{
  imports = [ (import ./common.nix inputs) inputs.microvm.nixosModules.host ];

  options.burrow.agents = {
    enable = lib.mkEnableOption "agent sandboxes, a microVM per task (`agent`)";

    package = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = agent;
      description = "The configured `agent` wrapper, for modules that stop and start sandboxes.";
    };

    plugins = lib.mkOption {
      type = lib.types.attrsOf lib.types.package;
      readOnly = true;
      default = plugins.executables agent;
      defaultText = lib.literalMD "agent-plugin-NAME for each engine with a plugin";
      description = ''
        By engine, the executable to give a Conary plugin runner: it takes no
        arguments and runs that engine's plugin in the sandbox, with its
        grants (docs/CANON.md, "A plugin's sandbox").
      '';
    };

    guests = lib.mkOption {
      type = lib.types.lazyAttrsOf lib.types.raw;
      readOnly = true;
      internal = true;
      default = guests;
      defaultText = lib.literalMD "one per distinct guest build the engines need";
      description = "The guest systems the engines' sandboxes are built from, one per distinct build, for checks/proofs-evaluate.nix to count.";
    };

    dataDataset = lib.mkOption {
      type = lib.types.str;
      default = "rpool/safe/data";
      description = "The ZFS dataset each sandbox gets a clone of. burrow.projectsDir must be on it.";
    };
    dataMountpoint = lib.mkOption {
      type = lib.types.str;
      default = "/data";
      description = "Where dataDataset is mounted. Also the only place `agent new --with` takes paths from.";
    };
    dataset = lib.mkOption {
      type = lib.types.str;
      default = "rpool/agents";
      description = "Created on first boot; one child per sandbox.";
    };
    stateDir = lib.mkOption {
      type = lib.types.str;
      default = "/agents";
      description = "Where dataset is mounted.";
    };
    allowlist = lib.mkOption {
      type = lib.types.path;
      default = ./agents/allow.txt;
      description = "Hosts every sandbox may reach (tinyproxy fnmatch patterns, one per line); an engine's own are its entry's hosts.";
    };
    extraAllow = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "*.example.com" ];
      description = "More hosts for the allowlist, on top of allowlist.";
    };

    memory = lib.mkOption {
      type = lib.types.int;
      default = 8192;
      description = "MiB of RAM per sandbox (never exactly 2048: QEMU's microvm machine hangs).";
    };
    maxMemory = lib.mkOption {
      type = lib.types.nullOr lib.types.int;
      default = null;
      description = ''
        MiB of host RAM all concurrent sandboxes and plugin microVMs may hold
        at once. When null, burrow-agent bounds concurrent VMs to 60% of host
        MemTotal (leaving at least 2 GiB for the host).
      '';
    };
    maxVms = lib.mkOption {
      type = lib.types.nullOr lib.types.int;
      default = null;
      description = ''
        Maximum number of concurrent microVMs (interactive sandboxes and plugin
        VMs together). When null, bounded by the host memory budget alone.
      '';
    };
    vcpus = lib.mkOption {
      type = lib.types.int;
      default = 4;
      description = "CPUs per sandbox.";
    };
    guestModules = lib.mkOption {
      type = lib.types.listOf lib.types.deferredModule;
      default = [ ];
      description = ''
        Extra NixOS modules for the sandbox image (agents/guest.nix). Every
        guest shares one package set (nixpkgs, unfree allowed): a module may
        add an overlay, which gives that guest a package set of its own, but
        not set `nixpkgs.config`, which nixpkgs refuses for a set made
        outside the guest.
      '';
    };
  };

  config = lib.mkIf cfg.enable (lib.mkMerge [
  # Each engine's filtered proxy, agent-proxy-NAME.
  {
    systemd.services = lib.mapAttrs' (name: engine: lib.nameValuePair "agent-proxy-${name}"
      (proxy { port = engine.proxyPort; what = "${name}'s allowlist"; filter = allow name engine; })) cfg.engines;
  }
  # Each engine's plugin: its socket, a service per call, and its executable.
  {
    systemd.sockets = plugins.sockets;
    systemd.services = plugins.services agent;
    environment.systemPackages = lib.attrValues cfg.plugins;
  }
  {
    assertions = [
      {
        assertion = lib.hasPrefix "${cfg.dataMountpoint}/" projectsDir;
        message = "burrow.agents: burrow.projectsDir (${projectsDir}) must be under burrow.agents.dataMountpoint (${cfg.dataMountpoint}), or the sandboxes can't clone it.";
      }
      {
        assertion = account.uid != null && gid != null;
        message = "burrow.agents: give ${user} a fixed uid and its group a fixed gid; the sandboxes use the same ones.";
      }
      {
        assertion = lib.all (n: builtins.match "[a-z0-9][a-z0-9-]*" n != null && n != "open") (lib.attrNames cfg.engines);
        message = "burrow.agents.engines: name each engine in lowercase letters, digits and dashes, and not `open` (its proxy is agent-proxy-NAME).";
      }
      {
        assertion = let ports = lib.mapAttrsToList (_: e: e.proxyPort) cfg.engines;
          in lib.unique ports == ports && !(lib.elem 3129 ports);
        message = "burrow.agents.engines: give each engine a proxyPort of its own, not 3129 (the open proxy's).";
      }
      {
        assertion = cfg.defaultEngine == null || cfg.engines ? ${cfg.defaultEngine};
        message = "burrow.agents.defaultEngine: ${toString cfg.defaultEngine} isn't in burrow.agents.engines.";
      }
      {
        assertion = cfg.memory > 0;
        message = "burrow.agents.memory: must be positive.";
      }
      {
        assertion = cfg.maxMemory == null || cfg.maxMemory >= cfg.memory;
        message = "burrow.agents.maxMemory (${toString cfg.maxMemory}) must be at least burrow.agents.memory (${toString cfg.memory}).";
      }
      {
        assertion = cfg.maxVms == null || cfg.maxVms >= 1;
        message = "burrow.agents.maxVms must be at least 1 when set.";
      }
    ];

    burrow.evalReserve.enable = true;
    systemd.tmpfiles.rules = [
      "d /run/burrow-agent 0700 root root -"
    ];
    microvm.stateDir = cfg.stateDir;
    # The sandboxes' directories are microvm:kvm, and the user works in them.
    users.users.${user}.extraGroups = [ "kvm" ];

    environment.systemPackages = [ agent ];
    boot.kernelModules = [ "vhost_vsock" ];

    systemd.services.agents-dataset = {
      burrow.pipeline.layer = "essential";
      description = "Create ${cfg.dataset} for agent sandboxes";
      wantedBy = [ "multi-user.target" ];
      after = [ "zfs-mount.service" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      path = [ zfs ];
      script = ''
        zfs list -H ${cfg.dataset} >/dev/null 2>&1 ||
          zfs create -o mountpoint=${cfg.stateDir} -o com.sun:auto-snapshot=false ${cfg.dataset}
        chown microvm:kvm ${cfg.stateDir}
        chmod 0775 ${cfg.stateDir}
      '';
    };

    # Every microvm@ here is a sandbox; give it its shares.
    systemd.services."microvm@" = {
      burrow.pipeline.layer = "essential";
      requires = [ "agent-shares@%i.service" ];
      wants = [ "burrow-eval-reserve.service" ];
      after = [ "agent-shares@%i.service" "agents-dataset.service" "burrow-eval-reserve.service" ];
    };
    systemd.services."agent-shares@" = {
      burrow.pipeline.layer = "essential";
      description = "Shared folders for agent sandbox %i";
      before = [ "microvm@%i.service" ];
      partOf = [ "microvm@%i.service" ];
      restartIfChanged = false;
      unitConfig.ConditionPathExists = "${cfg.stateDir}/%i/shares";
      serviceConfig = {
        Type = "notify";
        NotifyAccess = "all";
        WorkingDirectory = "${cfg.stateDir}/%i";
        ExecStart = "${shares}/bin/agent-shares";
        LimitNOFILE = 1048576;
        SyslogIdentifier = "agent-shares@%i";
      };
    };

    systemd.services.agent-proxy-open = proxy { port = 3129; what = "open"; filter = null; };

    # Stop sandboxes nobody has used for a day; save and delete the ones past
    # their expiry; destroy what no sandbox claims in ZFS, as a make or a
    # delete that died halfway leaves it (crates/burrow-agent, zfs.rs).
    systemd.services.agent-gc = {
      burrow.pipeline.layer = "essential";
      description = "Stop idle agent sandboxes, delete expired ones";
      after = [ "agents-dataset.service" ];
      serviceConfig.Type = "oneshot";
      script = "${agent}/bin/agent gc";
    };
    burrow.timerReason.agent-gc = "a sandbox idles out with time; no event says it went idle";
    systemd.timers.agent-gc = {
      burrow.pipeline.layer = "essential";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnCalendar = "hourly";
        Persistent = true;
      };
    };

    # Undo inside a sandbox: its clone is snapshotted like everything else, but
    # only kept for a day (the sandbox itself rarely lives longer).
    services.sanoid = {
      enable = lib.mkDefault true;
      templates.agents = {
        frequently = 8;
        hourly = 24;
        daily = 0;
        monthly = 0;
        yearly = 0;
        autosnap = true;
        autoprune = true;
      };
      datasets.${cfg.dataset} = {
        useTemplate = [ "agents" ];
        recursive = true;
      };
    };

    burrow.claude.referenceMd = lib.mkOrder 800 ''
      ## Sandboxes, when a task wants one

      Any task can run in its own microVM instead: on a ZFS clone of the project,
      with Claude's permissions bypassed and nothing on the R2 list, because the VM
      is the boundary. Reach for it for risky or sprawling changes, untrusted input
      (someone else's PR, scraped content), or several attempts in parallel. Nothing
      moves into a VM unless someone asks: project sessions and plain proj jobs
      still run on ${config.networking.hostName} itself.

          agent new web                     a fresh sandbox; prints its id (~10s)
          agent claude ID                   Claude inside it, in the project
          agent sh ID [command]             a shell, or one command
          agent fetch ID                    its branches and uncommitted work, into
                                            the real repo under refs/agents/ID/
          agent ls | stop | start | rm | keep
          proj run --vm web "the task"      a proj job inside a fresh sandbox

      A sandbox sees its project (a clone: the real folder never changes), its own
      home, and any `--with ${cfg.dataMountpoint}/...` paths (clones too, e.g. a project's VM
      images; it has KVM). It holds no GitHub token: bring the work back with
      `agent fetch`, then merge and push from ${config.networking.hostName}. Its network goes through
      a proxy that allows the package registries, GitHub and its engine's own hosts
      (burrow.agents.allowlist, and the engine's); `agent new --open` lifts that for one sandbox,
      and adding the host to burrow.agents.extraAllow in the flake is the better
      fix when a project needs a new one. A sandbox unused for a day is stopped;
      after a week its work is fetched and it's deleted. `agent rm` deletes after
      a day, and `agent keep` undoes it.
    '';
  }
  ]);
}
