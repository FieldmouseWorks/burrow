# A real user manager, a job slot and the unstick slot. Only engine/GitHub
# replies are fixtures.
{ self, pkgs }:
let
  inherit (import ./proj/stand-ins.nix { inherit pkgs; filterLabels = true; }) gh;
  engine = name: pkgs.writeShellScriptBin name ''
    prompt=$(cat)
    case $prompt in *$'\n## This turn, asked\n'*) prompt=''${prompt##*$'\n## This turn, asked\n\n'} ;; esac
    id="session-$PROJ_JOB"
    printf '{"type":"system","session_id":"%s"}\n' "$id"
    finish() {
      printf '{"type":"result","session_id":"%s","result":"continued","is_error":false}\n' "$id"
    }
    case " $* " in *" --resume "*|*" resume "*) echo resumed >"$PWD/resumed-$PROJ_JOB"; finish; exit 0 ;; esac
    case "$prompt" in
      *fixture-finish*) proj done >/dev/null; finish; exit 0 ;;
      *fixture-ask*) proj ask --default keep >/dev/null; finish; exit 0 ;;
      *fixture-await*) proj await https://github.com/o/r/pull/1 >/dev/null; finish; exit 0 ;;
    esac
    mkdir -p "$PROJ_SCRATCH"
    echo preserved >"$PROJ_SCRATCH/preserved"
    git branch "kept-$PROJ_JOB"
    while [ ! -e /data/finish-held ]; do sleep 0.2; done
    finish
  '';
in pkgs.testers.runNixOSTest {
  name = "settings-vacate";
  nodes.machine = { config, lib, ... }: {
    imports = [ (import ./pipeline-on.nix { }) self.nixosModules.proj self.nixosModules.cpu ((import ../examples/machine.nix { inherit lib; }) // { nixpkgs={}; boot={}; fileSystems={}; })
      # The roles its starts run as, which no burrow code does: the machine's
      # flake declares them, where the option is (the negative tree's base
      # has none).
      ({ options, ... }: {
        config = lib.optionalAttrs (options.burrow.settings ? extraRoles) {
          burrow.settings.extraRoles = [ "testing" "coding" ];
        };
      })
    ];
    burrow = {
      authors = [ { login = "sam"; id = 1; } ];
      claude.package = engine "claude";
      cpu.enable = true;
      settings.allowed = [ "o/r" "o/web" ];
      github = {
        apps.workers = { id=7; accountId=8; slug="test-workers"; keyFile="/run/keys/workers.pem"; users=[ "dev" ]; };
        machinery = "workers";
      };
      proj = {
        enable=true;
        claude.enable=true;
        inherit gh;
        maxJobs=1; pipelineSlots=0; maxJobsPerProject=10; minFreeMemory=0;
        inbox = { enable=true; planning=false; triage = { enable=true; drain="claude"; drainJobs=1; }; };
      };
    };
    environment.systemPackages = [ pkgs.git pkgs.jq ];
    systemd.tmpfiles.rules = [
      "d /data/dev/src/ib 0755 dev dev -"
      "d /data/dev/src/web 0755 dev dev -"
    ];
  };
  testScript = ''
    import json, shlex
    machine.wait_for_unit("user@1001.service")
    machine.succeed('systemctl mask --runtime proj-retry-transfer.service proj-retry-barrier.service burrow-events.service proj-inbox.service proj-inbox@.service proj-watch.service proj-watch@.service')
    # Boot can cancel queued control jobs; require the actual stopped state.
    stopped, output = machine.execute("systemctl stop 'proj-retry*' 'burrow-events.service' 'proj-inbox*' 'proj-watch*'")
    if stopped:
        print(output)
    machine.wait_until_succeeds('test -z "$(systemctl list-units --plain --no-legend --state=active,activating,deactivating \'proj-retry*\' \'burrow-events.service\' \'proj-inbox*\' \'proj-watch*\')"', timeout=30)
    def dev(cmd):
        return machine.succeed("runuser -u dev -- bash -lc " + shlex.quote(cmd)).strip()
    with subtest("a busy policy reader does not hold either service startup"):
        # Reconcile runs on switch via multi-user.target, not a /run/current-system path watch.
        paths = machine.succeed("systemctl show -P Paths burrow-settings-reconcile.path")
        assert "/run/current-system" not in paths, paths
        assert "multi-user.target" in machine.succeed("systemctl show -P WantedBy burrow-settings-reconcile.service").split()
        # No clock runs it (burrow#1693): a settings change leaves a wake the
        # pass removes, so one made as a pass ends starts the next.
        assert "reconcile.wake" in paths, paths
        machine.fail("systemctl cat burrow-settings-reconcile.timer")
        assert "/data/dev/jobs/.policy-wake" in dev("XDG_RUNTIME_DIR=/run/user/1001 systemctl --user show -P Paths proj-policy.path")
        machine.succeed("systemctl stop burrow-settings-reconcile.path burrow-settings-reconcile.service")
        dev("XDG_RUNTIME_DIR=/run/user/1001 systemctl --user stop proj-policy.service")
        machine.succeed("install -d -o dev -g dev /data/dev/jobs")
        machine.succeed("systemd-run --unit=policy-lock --uid=dev -- ${pkgs.util-linux}/bin/flock /data/dev/jobs/.policy.lock ${pkgs.runtimeShell} -c '${pkgs.coreutils}/bin/touch /tmp/policy-locked; exec ${pkgs.coreutils}/bin/sleep infinity'")
        machine.wait_for_file("/tmp/policy-locked")
        # This is the same blocking StartUnit operation activation uses. A
        # oneshot waits for reconciliation and times out against the held lock.
        machine.succeed("timeout 5 systemctl start burrow-settings-reconcile.service")
        machine.succeed("systemctl is-active burrow-settings-reconcile.service")
        dev("XDG_RUNTIME_DIR=/run/user/1001 timeout 5 systemctl --user start proj-policy.service")
        dev("XDG_RUNTIME_DIR=/run/user/1001 systemctl --user is-active proj-policy.service")
        machine.succeed("systemctl stop policy-lock.service")
        machine.wait_until_succeeds("test $(systemctl show -P ActiveState burrow-settings-reconcile.service) = inactive", timeout=30)
        # is-active can report unknown after an inactive user unit is unloaded.
        # show loads its definition again and still distinguishes active/failed.
        machine.wait_until_succeeds("runuser -u dev -- env XDG_RUNTIME_DIR=/run/user/1001 systemctl --user show -P ActiveState proj-policy.service | grep -x inactive", timeout=30)
        machine.succeed("test $(systemctl show -P Result burrow-settings-reconcile.service) = success")
        assert dev("XDG_RUNTIME_DIR=/run/user/1001 systemctl --user show -P Result proj-policy.service") == "success"
        machine.succeed("systemctl start burrow-settings-reconcile.path")
    def state(j):
        return dev("proj state " + j)
    def eventually(j, expected):
        try:
            machine.wait_until_succeeds("runuser -u dev -- proj state " + j + " | grep -x " + expected, timeout=45)
        except Exception:
            print(machine.execute("runuser -u dev -- proj status 100; ls -la /data/dev/jobs/.queue; runuser -u dev -- journalctl --user -n 200 --no-pager")[1])
            print(machine.execute("cat /var/lib/burrow/proj-questions/"+j+"/policy-*; cat /data/dev/jobs/"+j+"/turns; cat /data/dev/jobs/"+j+"/*.outcome; cat /data/dev/jobs/"+j+"/*.result")[1])
            raise
    def data(endpoint, value):
        path="/tmp/gh/"+endpoint.replace("/", "_")
        machine.succeed("mkdir -p /tmp/gh && printf %s " + shlex.quote(json.dumps(value)) + " >" + path + "; chmod -R a+rwX /tmp/gh")
    dev("git -C /data/dev/src/ib init -q && git -C /data/dev/src/ib -c user.name=Fixture -c user.email=fixture@example.org commit -q --allow-empty -m initial")
    dev("git -C /data/dev/src/web init -q && git -C /data/dev/src/web -c user.name=Fixture -c user.email=fixture@example.org commit -q --allow-empty -m initial")
    dev("git -C /data/dev/src/ib remote add origin https://github.com/o/r && git -C /data/dev/src/web remote add origin https://github.com/o/web")
    for path,val in {
      "repos/o/r/issues":[], "repos/o/r/issues/1":{"pull_request":{},"state":"open","comments":0},
      "repos/o/r/pulls/1":{"state":"open","merged":False,"head":{"sha":"a"},"comments":0,"review_comments":0},
      "repos/o/r/pulls/1/reviews":[], "repos/o/r/commits/a/check-runs":{"check_runs":[]},
      "repos/o/r/commits/a/status":{"state":"success","total_count":0}, "repos/o/r/issues/1/comments":[]
    }.items(): data(path,val)
    # Work the machine starts, each start under a key of its own.
    started=[0]
    def baseopts():
      started[0]+=1
      return "--owned --kick proj-inbox/o/r --key vacate/"+str(started[0])+" --join "
    def opts(): return "--role testing "+baseopts()
    ask=dev("proj run "+opts()+"ib fixture-ask")
    eventually(ask,"done")
    aw=dev("proj run "+opts()+"ib fixture-await")
    eventually(aw,"done")
    question=machine.succeed("cat /var/lib/burrow/proj-questions/"+ask+"/question")
    awaiting=machine.succeed("cat /data/dev/jobs/"+aw+"/await").split("\t")
    run=dev("proj run "+opts()+"ib hold")
    eventually(run,"running")
    queued=dev("proj run --first "+opts()+"ib hold")
    eventually(queued,"queued")
    queued_turn=machine.succeed("cat /data/dev/jobs/"+queued+"/turns")
    # The other slot it can run in beside the one that's taken.
    code=dev("proj run --unstick --role coding "+baseopts()+"ib hold")
    eventually(code,"running")
    for j in [run,code]: machine.wait_until_succeeds("test -s /data/dev/jobs/"+j+"/session")
    sessions={j:machine.succeed("cat /data/dev/jobs/"+j+"/session") for j in [run,code]}
    machine.succeed("install -d -o dev -g dev /var/lib/burrow/proj-inbox/o_r-20")
    dev("printf 'o/r#20\\n' >/var/lib/burrow/proj-inbox/o_r-20/drained; printf '%s\\n' "+code+" >/var/lib/burrow/proj-inbox/o_r-20/job")
    permitted=dev("proj run --role testing --owned --kick proj-inbox/o/web --key vacate/permitted --join web fixture-finish")
    eventually(permitted,"queued")
    dev("settings pause o/r")
    for j in [ask,aw,run,queued,code]: eventually(j,"parked")
    eventually(permitted,"done")
    for j in [run,queued,code]:
        machine.fail("runuser -u dev -- systemctl --user is-active 'proj-"+j.replace("-","\\x2d")+".service'")
    for j in [run,code]:
        machine.succeed("test -f /data/dev/scratch/jobs/"+j+"/preserved")
        assert machine.succeed("cat /data/dev/jobs/"+j+"/session")==sessions[j]
    assert machine.succeed("cat /var/lib/burrow/proj-questions/"+ask+"/question")==question
    assert machine.succeed("cat /data/dev/jobs/"+aw+"/await").split("\t")==awaiting
    # A paused drained record no longer reserves the only drain handoff.
    issue={"number":30,"user":{"login":"sam","id":1,"type":"User"},"html_url":"https://github.com/o/web/issues/30","repository_url":"https://api.github.com/repos/o/web","title":"fixture","body":"fixture-finish","state":"open","labels":[{"name":"ready"}],"created_at":"2026-01-01T00:00:00Z"}
    data("repos/o/web/issues",[issue]); data("repos/o/web/issues/30",issue); data("repos/o/web/issues/30/comments",[])
    machine.succeed("touch /tmp/gh/calls; chmod a+rw /tmp/gh/calls")
    dev("proj-inbox o/web")
    machine.succeed("grep -F 'POST repos/o/web/issues/30/labels' /tmp/gh/calls")
    issue["labels"].append({"name":"claude"}); data("repos/o/web/issues",[issue]); data("repos/o/web/issues/30",issue)
    dev("proj-inbox o/web")
    fresh=machine.succeed("cat /var/lib/burrow/proj-inbox/o_web-30/job").strip()
    eventually(fresh,"done")
    dev("proj-inbox o/web")
    machine.succeed("test ! -e /var/lib/burrow/proj-inbox/o_web-30/job")
    # Restore with the conversation and order intact.
    dev("settings allow o/r")
    eventually(queued,"running")
    eventually(run,"queued")
    assert machine.succeed("cat /data/dev/jobs/"+queued+"/turns")==queued_turn
    machine.succeed("touch /data/finish-held")
    eventually(queued,"done")
    for j in [run,code]:
        eventually(j,"done")
        machine.succeed("test -f /data/dev/src/ib/resumed-"+j)
        assert machine.succeed("cat /data/dev/jobs/"+j+"/session")==sessions[j]
    assert dev("proj state "+ask)=="done" and "[asks]" in dev("proj status 100")
    assert machine.succeed("cat /data/dev/jobs/"+aw+"/await").split("\t")[0]==awaiting[0]
    # A scope's end releases what it held with no clock but its own: the
    # one-shot the pass books for it.
    until=int(machine.succeed("date +%s"))+20
    dev("settings pipeline "+str(until))
    scoped=dev("proj run "+opts()+"ib fixture-finish")
    eventually(scoped,"parked")
    machine.succeed("runuser -u dev -- env XDG_RUNTIME_DIR=/run/user/1001 systemctl --user list-timers --all --no-legend 'proj-policy-expiry-*' | grep -q proj-policy-expiry-"+str(until))
    eventually(scoped,"done")
    # Idle, at `jobs` and at `off`: nothing starts either policy unit, and
    # no retry is booked (burrow#1693).
    def starts():
        system = machine.succeed("systemctl show -P ExecMainStartTimestampMonotonic burrow-settings-reconcile.service").strip()
        user = dev("XDG_RUNTIME_DIR=/run/user/1001 systemctl --user show -P ExecMainStartTimestampMonotonic proj-policy.service")
        return (system, user)
    for level in ["jobs", "off"]:
        if level == "off":
            dev("settings pipeline off")
        machine.wait_until_succeeds("test $(systemctl show -P ActiveState burrow-settings-reconcile.service) = inactive", timeout=30)
        machine.wait_until_succeeds("runuser -u dev -- env XDG_RUNTIME_DIR=/run/user/1001 systemctl --user show -P ActiveState proj-policy.service | grep -qx inactive", timeout=30)
        machine.sleep(5)
        before = starts()
        machine.sleep(60)
        assert starts() == before, (level, before, starts())
        machine.fail("runuser -u dev -- env XDG_RUNTIME_DIR=/run/user/1001 systemctl --user list-timers --all --no-legend 'proj-policy-retry-*' | grep -q proj-policy-retry")
  '';
}
