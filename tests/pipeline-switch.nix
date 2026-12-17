# The pipeline switch, for real (modules/pipeline.nix, crates/burrow-settings'
# pipeline.rs): a machine whose level was never set runs no layer; each
# level up starts its layer's units, timers and sockets, each level down
# stops them within the canon's 120 s and writes the flow's machine pause
# first, while essentials and the switch's revert timer keep running; below
# its layer no timer, socket or hand start brings a unit up; a level that
# can't be read is `off`; and the level holds across a reboot.
{ self, pkgs }:
let
  # The flow's `cn`, as the switch runs it: it says what it was asked.
  cn = pkgs.writeShellScript "cn" ''echo "$*" >> /tmp/cn.log'';
  sleeper = layer: {
    description = "A ${layer} unit that runs until stopped";
    wantedBy = [ "multi-user.target" ];
    burrow.pipeline.layer = layer;
    # The test turns levels faster than anyone would (seven in a second):
    # systemd's own start limit is not what it tests.
    startLimitIntervalSec = 0;
    serviceConfig.ExecStart = "${pkgs.coreutils}/bin/sleep infinity";
  };
in
pkgs.testers.runNixOSTest {
  name = "pipeline-switch";
  nodes.machine = { lib, ... }: {
    imports = [ self.nixosModules.settings ];
    burrow.timerReason.jobs = "fixture timer verifying the switch stops timers below their layer";
    users.users.dev = {
      isNormalUser = true;
      uid = 1001;
    };
    # The flow, as the switch sees it: its pause written as its user.
    burrow.pipeline.flow = {
      unit = "flow.service";
      user = "dev";
      cn = "${cn}";
      env = { };
    };
    systemd.services = {
      flow = sleeper "train";
      essential = sleeper "essential";
      proofs = sleeper "proofs";
      jobs = sleeper "jobs" // {
        wantedBy = [ ];
      };
      watched = sleeper "train" // {
        wantedBy = [ ];
      };
      pass = {
        description = "A oneshot pass stopped mid-run";
        burrow.pipeline.layer = "jobs";
        wantedBy = [ ];
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${pkgs.coreutils}/bin/sleep 300";
        };
      };
      worker = {
        description = "A retained oneshot worker";
        burrow.pipeline.layer = "proofs";
        wantedBy = [ ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
          SuccessExitStatus = "1 2";
          ExecStart = "${pkgs.coreutils}/bin/true";
        };
      };
      listener = {
        burrow.pipeline.layer = "jobs";
        serviceConfig.ExecStart = "${pkgs.coreutils}/bin/true";
      };
    };
    systemd.paths.watched = {
      description = "A PathExists trigger whose file always exists";
      burrow.pipeline.layer = "train";
      wantedBy = [ "paths.target" ];
      pathConfig.PathExists = "/etc/hostname";
    };
    systemd.timers.jobs = {
      burrow.pipeline.layer = "jobs";
      wantedBy = [ "timers.target" ];
      timerConfig.OnActiveSec = "1h";
    };
    systemd.sockets.listener = {
      burrow.pipeline.layer = "jobs";
      wantedBy = [ "sockets.target" ];
      listenStreams = [ "127.0.0.1:8787" ];
    };
  };

  testScript = ''
    import json

    def settings(words):
        return machine.succeed(f"su - dev -c 'settings pipeline {words}'")

    def active(unit):
        return machine.execute(f"systemctl is-active --quiet {unit}")[0] == 0

    def layers(on, off):
        # Each level's change is applied by burrow-pipeline, which watches
        # it: everything off within the canon's 120 s.
        for unit in on:
            machine.wait_until_succeeds(f"systemctl is-active --quiet {unit}", timeout=120)
        for unit in off:
            machine.wait_until_fails(f"systemctl is-active --quiet {unit}", timeout=120)

    every = ["flow.service", "proofs.service", "jobs.timer", "listener.socket", "watched.path", "watched.service"]

    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("burrow-pipeline.service")

    with subtest("a level never set is off: no layer runs, essentials do"):
        assert "never set" in settings("status")
        assert active("essential.service")
        for unit in every:
            assert not active(unit), unit
        machine.fail("ls /run/burrow/layer-*")

    with subtest("below its layer, no hand start, timer or socket brings a unit up"):
        machine.succeed("systemctl start flow.service jobs.timer listener.socket")
        for unit in every:
            assert not active(unit), unit

    with subtest("jobs turns every layer on"):
        settings("jobs --why turning on")
        layers(every, [])
        machine.succeed("test -e /run/burrow/layer-train -a -e /run/burrow/layer-jobs")
        state = json.loads(machine.succeed("cat /var/lib/burrow/settings/pipeline.json"))
        assert state["layer"] == "jobs" and state["actor"] == "dev" and state["reason"] == "turning on", state
        machine.succeed("systemctl start jobs.service")
        machine.wait_for_unit("jobs.service")

    with subtest("off stops every layer within 120 s, pauses the flow first, and leaves the revert armed"):
        # The switch's revert, armed as burrow-switch arms it: a transient
        # timer, in no layer.
        machine.succeed("systemd-run --on-active=1h --unit=burrow-revert ${pkgs.coreutils}/bin/true")
        machine.succeed("systemctl is-active --quiet burrow-revert.timer")
        machine.succeed("systemctl start --no-block pass.service")
        machine.wait_until_succeeds("test \"$(systemctl show -p ActiveState --value pass.service)\" = activating", timeout=30)
        settings("stop --why fixing the flow")
        layers([], every + ["jobs.service", "pass.service"])
        assert machine.succeed("systemctl show -p ActiveState --value pass.service").strip() == "inactive"
        assert machine.succeed("systemctl show -p ActiveState --value watched.path").strip() == "inactive"
        assert machine.succeed("systemctl --failed --no-legend").strip() == ""
        worker_cat = machine.succeed("systemctl cat worker.service")
        assert "SIGTERM" not in worker_cat, worker_cat
        assert "SuccessExitStatus=1 2" in worker_cat, worker_cat
        assert active("essential.service")
        machine.succeed("systemctl is-active --quiet burrow-revert.timer")
        machine.fail("ls /run/burrow/layer-*")
        asked = machine.succeed("cat /tmp/cn.log")
        assert "flow pause --all --reason burrow pipeline: off, set by dev: fixing the flow" in asked, asked
        machine.succeed("test -s /var/lib/burrow/settings/pipeline.flow-paused")

    with subtest("train turns on the train alone and lifts the flow's pause"):
        machine.succeed("rm /tmp/cn.log")
        settings("start train")
        layers(["flow.service"], ["proofs.service", "jobs.timer", "listener.socket"])
        machine.wait_until_succeeds("grep -q 'flow resume --all' /tmp/cn.log")
        machine.fail("test -e /var/lib/burrow/settings/pipeline.flow-paused")
        machine.succeed("systemctl start jobs.timer listener.socket")
        assert not active("jobs.timer") and not active("listener.socket")

    with subtest("a level that can't be read is off"):
        settings("jobs")
        layers(every, [])
        machine.succeed("echo '{' > /var/lib/burrow/settings/pipeline.json")
        layers([], every)
        assert "can't be read" in settings("status")
        settings("jobs")
        layers(every, [])
        machine.succeed("rm /var/lib/burrow/settings/pipeline.json && mkdir /var/lib/burrow/settings/pipeline.json")
        layers([], every)
        machine.succeed("rmdir /var/lib/burrow/settings/pipeline.json")

    with subtest("changes faster than they're applied: the last one holds, and the switch keeps watching"):
        for level in ["jobs", "off", "review", "train", "jobs", "off", "proofs"]:
            settings(level)
        layers(["flow.service", "proofs.service"], ["jobs.timer", "listener.socket"])
        machine.succeed("systemctl is-active --quiet burrow-pipeline.service")

    with subtest("the level holds across a reboot"):
        settings("proofs")
        layers(["flow.service", "proofs.service"], ["jobs.timer"])
        machine.shutdown()
        machine.start()
        machine.wait_for_unit("multi-user.target")
        layers(["flow.service", "proofs.service"], ["jobs.timer", "listener.socket"])
        assert active("essential.service")

    with subtest("an active layer unit whose target was already inactive is still stopped at off"):
        settings("stop --why testing inactive target")
        layers([], every + ["jobs.service"])
        assert not active("pipeline-train.target")
        machine.succeed("mkdir -p /run/burrow && touch /run/burrow/layer-train")
        machine.succeed("systemctl start watched.path watched.service")
        assert not active("pipeline-train.target")
        assert active("watched.path") and active("watched.service")
        machine.succeed("systemctl restart burrow-pipeline.service")
        layers([], ["watched.path", "watched.service"])
        machine.fail("ls /run/burrow/layer-*")
        assert machine.succeed("systemctl --failed --no-legend").strip() == ""
  '';
}
