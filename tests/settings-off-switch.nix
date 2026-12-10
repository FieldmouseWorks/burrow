# The off switch with the pipeline stopped (burrow#723): on a machine whose
# pipeline is `off`, so the switch itself, not a test's masks, has the inbox,
# its events and the watch down, the settings door alone still runs; a pause
# filed through it is kept in the overlay; and once the pipeline is turned
# back on, the inbox leaves the paused repo's issue and takes the allowed
# one's. The paused repo is allowed in the tracked settings, so an inbox that
# read those and not the overlay would take its issue.
{ self, pkgs }:
let
  stand-ins = import ./proj/stand-ins.nix { inherit pkgs; filterLabels = true; };
  # The door's GitHub: one request in its repository, `pause o/web`, by an
  # author it trusts, once /var/lib/settings-fixture/pause exists.
  door = pkgs.writeShellScriptBin "gh" ''
    printf 'HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n\r\n'
    case "$*" in
      *graphql*)
        cat >/dev/null
        if [ -e /var/lib/settings-fixture/pause ]; then
          cat <<'JSON'
    {"data":{"repository":{"issue":{"id":"one","author":{"login":"sam","databaseId":1},"title":"settings","body":"pause o/web","openCycle":{"nodes":[]},"userContentEdits":{"totalCount":0,"nodes":[]},"timelineItems":{"totalCount":0,"nodes":[]}}}}}
    JSON
        else
          printf '{}'
        fi
        ;;
      *comments*) cat >/dev/null; printf '{}' ;;
      *issues/1*) cat >/dev/null; printf '{}' ;;
      *issues*)
        if [ -e /var/lib/settings-fixture/pause ]; then
          printf '[{"number":1,"user":{"login":"sam","id":1}}]'
        else printf '[]'; fi
        ;;
      *) printf '[]' ;;
    esac
  '';
in pkgs.testers.runNixOSTest {
  name = "settings-off-switch";
  nodes.machine = { config, lib, ... }: {
    # No pipeline-on.nix: the switch was never set, so the machine is `off`.
    imports = [ self.nixosModules.proj ((import ../examples/machine.nix { inherit lib; }) // { nixpkgs = { }; boot = { }; fileSystems = { }; }) ];
    burrow = {
      authors = [ { login = "sam"; id = 1; } ];
      claude.package = stand-ins.claude;
      settings = {
        allowed = [ "o/r" "o/web" ];
        door = { enable = true; repo = "o/box"; gh = door; };
      };
      github = {
        apps.workers = { id = 7; accountId = 8; slug = "test-workers"; keyFile = "/run/keys/workers.pem"; users = [ "dev" ]; };
        machinery = "workers";
      };
      proj = {
        enable = true;
        claude.enable = true;
        inherit (stand-ins) gh;
        maxJobs = 1; pipelineSlots = 0; minFreeMemory = 0;
        inbox = { enable = true; planning = false; };
      };
    };
    environment.etc."settings-tracked".source = config.burrow.settings.file;
    environment.systemPackages = [ pkgs.git self.packages.${pkgs.stdenv.hostPlatform.system}.burrow-settings ];
    systemd.tmpfiles.rules = [
      "d /var/lib/settings-fixture 0755 dev dev -"
      "d /data/dev/src/r 0755 dev dev -"
      "d /data/dev/src/web 0755 dev dev -"
    ];
  };
  testScript = ''
    import json, shlex

    def dev(cmd):
        return machine.succeed("runuser -u dev -- bash -lc " + shlex.quote(cmd)).strip()

    def data(endpoint, value):
        path = "/tmp/gh/" + endpoint.replace("/", "_")
        machine.succeed("mkdir -p /tmp/gh && printf %s " + shlex.quote(json.dumps(value)) + " >" + path + "; chmod -R a+rwX /tmp/gh")

    def issue(repo, n):
        # Keep the stand-in job on `proj ask` rather than `inbox-done`: once the
        # pipeline turns back on, burrow-events runs its own catch-up proj-inbox
        # pass concurrently, and an `inbox-done` job finishing before a later
        # pass would close the issue and remove its inbox `job` record before
        # `taken()` checks it.
        found = {"number": n, "user": {"login": "sam", "id": 1, "type": "User"},
                 "html_url": f"https://github.com/{repo}/issues/{n}",
                 "repository_url": f"https://api.github.com/repos/{repo}",
                 "title": "fixture", "body": "fixture", "state": "open",
                 "labels": [{"name": "claude"}], "created_at": "2026-01-01T00:00:00Z"}
        data(f"repos/{repo}/issues", [found])
        data(f"repos/{repo}/issues/{n}", found)
        data(f"repos/{repo}/issues/{n}/comments", [])

    def taken(repo, n):
        # The inbox's record of the job it handed the issue to.
        return machine.execute(f"test -e /var/lib/burrow/proj-inbox/{repo.replace('/', '_')}-{n}/job")[0] == 0

    pipeline = ["proj-inbox.service", "proj-inbox-drain.service", "proj-watch.service", "burrow-events.service"]

    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("burrow-pipeline.service")
    for name, remote in [("r", "o/r"), ("web", "o/web")]:
        dev(f"git -C /data/dev/src/{name} init -q && git -C /data/dev/src/{name} -c user.name=Fixture -c user.email=fixture@example.org commit -q --allow-empty -m initial")
        dev(f"git -C /data/dev/src/{name} remote add origin https://github.com/{remote}")
    issue("o/r", 31)
    issue("o/web", 30)
    machine.succeed("touch /tmp/gh/calls; chmod a+rw /tmp/gh/calls")

    with subtest("the pipeline is off: its units are down, the settings door is up"):
        assert "never set" in dev("settings pipeline status")
        for unit in pipeline:
            machine.fail(f"systemctl is-active --quiet {unit}")
        machine.succeed("systemctl is-active --quiet burrow-settings-door.timer")
        # Below jobs, an inbox run by hand takes nothing either.
        dev("proj-inbox o/r")
        assert not taken("o/r", 31)

    with subtest("a pause filed through the door is kept with the pipeline off"):
        machine.succeed("touch /var/lib/settings-fixture/pause")
        # Wait for any timer-triggered pass started before the fixture file
        # existed so `systemctl start` cannot join an older pass that missed it.
        machine.wait_until_succeeds(
            'test "$(systemctl show -P ActiveState burrow-settings-door.service)" = inactive',
            timeout=30,
        )
        machine.succeed("systemctl start burrow-settings-door.service")
        machine.succeed("test $(systemctl show -P Result burrow-settings-door.service) = success")
        shown = dev("settings show")
        assert "paused: o/web;" in shown and "allowed: o/r;" in shown, shown
        # The tracked settings still allow it: the pause is the overlay's.
        assert "o/web" in machine.succeed("cat /etc/settings-tracked")
        for unit in pipeline:
            machine.fail(f"systemctl is-active --quiet {unit}")

    with subtest("turned back on, the inbox leaves the paused repo's issue and takes the allowed one's"):
        dev("settings pipeline jobs --why the pause is in")
        machine.wait_until_succeeds("test -e /run/burrow/layer-jobs", timeout=120)
        machine.succeed("burrow-settings /etc/settings-tracked allows o/r")
        machine.fail("burrow-settings /etc/settings-tracked allows o/web")
        dev("proj-inbox o/web")
        assert not taken("o/web", 30)
        dev("proj-inbox o/r")
        assert taken("o/r", 31)
        # Even after the job's turn finishes and another pass runs (the exact
        # interleaving burrow-events' catch-up pass can produce), the inbox
        # keeps o/r#31's record and leaves the paused o/web#30 untouched.
        job = machine.succeed("cat /var/lib/burrow/proj-inbox/o_r-31/job").strip()
        machine.wait_until_succeeds(
            f"runuser -u dev -- bash -lc 'proj state {shlex.quote(job)}' | grep -x done",
            timeout=120,
        )
        dev("proj-inbox o/r")
        assert taken("o/r", 31)
        assert not taken("o/web", 30)
  '';
}
