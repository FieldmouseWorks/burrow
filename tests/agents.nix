# The agent sandboxes, for real: a host VM (a user, a pool laid out like the
# defaults, the agents and proj modules) boots sandboxes inside itself (nested
# KVM) and checks what they promise. Run it on a machine with /dev/kvm:
#
#   nix build .#legacyPackages.x86_64-linux.proofs.agents -L
{ self, pkgs }:
let
  # How long burrow-agent itself gives a sandbox to answer, booting or
  # running: BOOT (crates/burrow-agent/src/ssh.rs). A command that boots
  # one gets BOOT for it to come up, then BOOT again for its own banner.
  # The test waits on a nested boot as long as the agent does, never less:
  # on a loaded machine one takes minutes, and a shorter wait only fails
  # the test for it.
  agentSecs = name: pkgs.lib.toInt (builtins.head (builtins.match
    ".*pub const ${name}: Duration = Duration::from_secs\\(([0-9]+)\\);.*"
    (builtins.readFile ../crates/burrow-agent/src/ssh.rs)));
  boot = 2 * agentSecs "BOOT";
in
pkgs.testers.runNixOSTest {
  name = "agents";

  nodes.host = { lib, pkgs, ... }: let
    inherit (import ./proj/stand-ins.nix { inherit pkgs; }) gh;
    # No login or network: exercise the actual guest proj and host lifecycle.
    vmClaude = pkgs.runCommand "vm-claude" { nativeBuildInputs = [ pkgs.rustc pkgs.stdenv.cc ]; } ''
      mkdir -p $out/bin
      rustc --edition=2024 ${./agents/claude.rs} -o $out/bin/claude
    '';
    # A second engine, beside Claude: its own command, login and host.
    otherEngine = pkgs.writeShellScriptBin "other-engine" "echo other";
    # The test commits, on the host and in the sandboxes.
    identity.programs.git.config.user = {
      name = "Test";
      email = "test@example.com";
    };
    # While its home has .slow-banner, a sandbox's sshd sends its banner as
    # many seconds late as the file says, as one on a loaded machine did.
    slowBanner = { pkgs, ... }: {
      systemd.services."sshd-vsock@" = {
        overrideStrategy = "asDropin";
        serviceConfig.ExecStartPre = "${pkgs.bash}/bin/bash -c 'for h in /home/*; do [ ! -e \"$$h/.slow-banner\" ] || exec sleep \"$$(cat \"$$h/.slow-banner\")\"; done'";
      };
    };
  in {
    imports = [ (import ./pipeline-on.nix { }) self.nixosModules.default identity ./agents/host.nix ];
    burrow = {
      claude.enable = true;
      claude.effort = "high";
      proj.enable = true;
      proj.gh = gh;
      probe.repo = "o/machine";
      claude.package = vmClaude;
      agents.enable = true;
      # Each engine's login, which the test writes before any sandbox starts.
      agents.engines.claude.credentialFile = "/run/keys/claude-token";
      # This test calls no engine's plugin (../agents-plugins.nix does), so
      # Anthropic's two aren't built.
      agents.engines.claude.plugin = null;
      agents.engines.claude-api.plugin = null;
      agents.engines.other = {
        packages = [ otherEngine ];
        credentialFile = "/run/keys/other-token";
        credentialEnv = "OTHER_ENGINE_TOKEN";
        hosts = [ "other-engine.example" ];
        proxyPort = 3130;
        capabilities = [ "workspace" ];
      };
      toolbox.enable = true;
      # Small sandboxes, so two fit (and not 2048: QEMU's microvm machine hangs).
      agents.memory = 1536;
      agents.vcpus = 2;
      # Everything the sandboxes log lands in this test's output.
      agents.guestModules = [ { burrow.agentGuest.consoleLevel = "info"; } identity slowBanner ];
    };
  };

  testScript = ''
    import json, time

    # The longest the agent waits for one sandbox to boot and answer.
    BOOT = ${toString boot}

    host.wait_for_unit("multi-user.target")
    host.wait_for_unit("agents-dataset.service")
    # proj alone runs burrow-events with no host or secret: kicks and
    # wake-ups only.
    host.wait_for_unit("burrow-events.service")
    host.succeed("mountpoint /agents")
    for unit in ["agent-proxy-claude.service", "agent-proxy-other.service", "agent-proxy-open.service"]:
        host.wait_for_unit(unit)
    assert "agent-gc" in host.succeed("systemctl list-timers --all")

    def dev(cmd, check=True):
        f = host.succeed if check else host.execute
        return f(f"su - dev -c {json.dumps(cmd)}")

    def vm(agent, cmd):
        # One command in the sandbox, quoted for agent sh.
        return dev(f"agent sh {agent} bash -c {json.dumps(cmd)} </dev/null")

    def connect(agent, url, extra=""):
        # What the sandbox's proxy answered a CONNECT to url with: 403 when
        # it refused, anything else (it tried, and with no internet in a
        # test, failed upstream) when it allowed it.
        return vm(agent, f"curl -s -o /dev/null --max-time 10 -w '%{{http_connect}}' {extra} {url} || true").strip()

    def allowed(agent, url):
        got = connect(agent, url)
        assert got not in ("403", "000"), f"{agent} refused {url}: {got}"

    def refused(agent, url):
        got = connect(agent, url)
        assert got == "403", f"{agent} reached {url}: {got}"

    host.succeed("mkdir -p /run/keys && printf claude-secret >/run/keys/claude-token && printf other-secret >/run/keys/other-token")

    dev("cd /data/dev/src && mkdir demo && cd demo && git init -q -b main && echo one >a && git add a && git commit -qm one")
    dev("echo lab >/data/lab/disk.img")

    dev("mkdir -p ~/.claude")
    dev("echo '{\"model\":\"sandbox-test-id\",\"hooks\":{\"unsafe\":true}}' > ~/.claude/settings.json")

    with subtest("one command gives a running sandbox"):
        t = time.time()
        status, out = host.execute("su - dev -c 'agent new demo --with /data/lab' 2>&1")
        if status != 0:
            print(out)
            print(host.execute("ls -lanR /agents/demo-1/home; journalctl --no-pager -u microvm@demo-1 -u agent-shares@demo-1 | tail -n 300")[1])
            raise Exception("agent new failed")
        a = out.strip().splitlines()[-1]
        print(f"agent new took {time.time() - t:.1f}s (nested, inside a test VM)")
        assert a == "demo-1", a
        assert "running" in dev("agent ls")
        assert vm(a, "hostname").strip() == a

    with subtest("it sees its project and --with paths, and nothing else of /data"):
        assert vm(a, "pwd").strip() == "/data/dev/src/demo"
        assert vm(a, "cat a").strip() == "one"
        assert vm(a, "cat /data/lab/disk.img").strip() == "lab"
        assert vm(a, "ls /data/dev/src").split() == ["demo"]

    with subtest("its writes are dev's on the host, root's too, and stay in the clone"):
        vm(a, "echo vm >b && sudo touch c && sudo mkdir d && echo changed >/data/lab/disk.img")
        clone = dev(f"agent path {a}").strip()
        assert clone == "/agents/demo-1/data/dev/src/demo", clone
        for f in ["b", "c", "d"]:
            assert dev(f"stat -c %U:%G {clone}/{f}").strip() == "dev:dev", f
        host.fail("test -e /data/dev/src/demo/b")
        assert dev("cat /data/lab/disk.img").strip() == "lab"

    with subtest("Claude is there and never asks"):
        vm(a, "claude --version")
        assert json.loads(vm(a, "cat ~/.claude/settings.json")) == {"model": "sandbox-test-id"}
        vm(a, "test ! -L /etc/claude-code/managed-settings.json")
        settings = json.loads(vm(a, "cat /etc/claude-code/managed-settings.json"))
        assert settings["permissions"]["defaultMode"] == "bypassPermissions"
        assert settings["skipDangerousModePermissionPrompt"] is True
        # The host's effort, which sessions and `proj run --vm` jobs start at.
        assert settings["effortLevel"] == "high", settings
        assert json.loads(vm(a, "cat ~/.claude.json"))["projects"]["/data/dev/src/demo"]["hasTrustDialogAccepted"]

    with subtest("it gets its engine's login and packages, and not another engine's"):
        assert vm(a, "printenv CLAUDE_CODE_OAUTH_TOKEN").strip() == "claude-secret"
        vm(a, "! command -v other-engine")
        vm(a, "! printenv OTHER_ENGINE_TOKEN")
        vm(a, "! sudo grep -rqs other-secret /run/agent /run/credentials /etc /home")

    with subtest("it has KVM of its own, for projects with VMs"):
        vm(a, "test -c /dev/kvm && test -w /dev/kvm")

    with subtest("a sandbox slow to answer, as on a loaded machine, is waited for, and brought up"):
        # Running, it answers 75s late: past the 60s the agent once gave a
        # running sandbox's banner, which a stalled nested one overran.
        vm(a, "echo 75 >~/.slow-banner")
        assert vm(a, "echo up").strip() == "up"
        # Stopped, agent sh starts it again and waits for it to be ready.
        # (Its home, from the host: through the sandbox would wait 75s more.)
        host.succeed(f"echo 15 >/agents/{a}/home/.slow-banner")
        dev(f"agent stop {a}")
        assert vm(a, "echo up").strip() == "up"
        vm(a, "rm ~/.slow-banner")

    with subtest("egress: the allowlist through the proxy, and nothing else"):
        # Refused by the proxy itself.
        refused(a, "https://example.com/")
        # Allowed: the shared list, and its own engine's hosts.
        allowed(a, "https://github.com/")
        allowed(a, "https://api.anthropic.com/")
        # Another engine's hosts are that engine's alone.
        refused(a, "https://other-engine.example/")
        # Around the proxy: no route out, and no way to the host's own ports.
        vm(a, "! curl -s --noproxy '*' --max-time 5 http://1.1.1.1/")
        vm(a, "! curl -s --noproxy '*' --max-time 5 http://10.0.2.2:3129/")
        vm(a, "! getent hosts github.com")

    with subtest("--open lifts the allowlist"):
        dev("echo '{}' > ~/.claude/settings.json")
        o = dev("agent new demo --open").strip()
        assert json.loads(vm(o, "cat ~/.claude/settings.json")) == {}
        assert connect(o, "https://example.com/") != "403"

    with subtest("a second sandbox costs only its own changes"):
        used = int(host.succeed(f"zfs get -Hp -o value used rpool/agents/{o}"))
        print(f"{o} uses {used} bytes")
        assert used < 256 * 1024 * 1024, used

    with subtest("a sandbox for another engine gets its packages, login and hosts, and none of Claude's"):
        # Two running fit; this one needs o's room.
        dev(f"agent stop {o}")
        e = dev("agent new demo --engine other").strip()
        assert e == "demo-3", e
        assert host.succeed(f"cat /agents/{e}/engine").strip() == "other"
        assert vm(e, "other-engine").strip() == "other"
        vm(e, "! command -v claude")
        assert vm(e, "printenv OTHER_ENGINE_TOKEN").strip() == "other-secret"
        vm(e, "! printenv CLAUDE_CODE_OAUTH_TOKEN")
        vm(e, "! sudo grep -rqs claude-secret /run/agent /run/credentials /etc /home")
        allowed(e, "https://github.com/")
        allowed(e, "https://other-engine.example/")
        refused(e, "https://api.anthropic.com/")
        refused(e, "https://claude.ai/")
        dev(f"agent stop {e}")

    with subtest("killing a VM changes nothing outside it"):
        host.succeed(f"systemctl kill -s KILL microvm@{a}.service")
        host.succeed("test \"$(cat /data/dev/src/demo/a)\" = one")
        host.fail("test -e /data/dev/src/demo/b")
        host.succeed(f"test -e {clone}/b")
        # And it comes back by itself, however long a loaded machine takes
        # to boot it.
        host.wait_until_succeeds(f"su - dev -c 'agent sh {a} true </dev/null'", timeout=BOOT)

    with subtest("fetch brings its work back as refs, without running its git config"):
        vm(a, "git checkout -qb feat && echo two >a && git commit -qam two && echo wip >e")
        # A sandbox can plant anything in its repo's config; the host must not run it.
        vm(a, "git config core.fsmonitor 'touch /tmp/pwned-fsmonitor' && git config filter.x.clean 'touch /tmp/pwned-filter' && echo '* filter=x' >.gitattributes")
        out = dev(f"agent fetch {a}")
        print(out)
        repo = "git -C /data/dev/src/demo"
        assert dev(f"{repo} show refs/agents/{a}/heads/feat:a").strip() == "two"
        assert dev(f"{repo} show refs/agents/{a}/worktree:e").strip() == "wip"
        assert dev(f"{repo} show refs/agents/{a}/worktree:b").strip() == "vm"
        host.fail("test -e /tmp/pwned-fsmonitor")
        host.fail("test -e /tmp/pwned-filter")
        # The real project's branches and files didn't move.
        assert dev(f"{repo} rev-parse --abbrev-ref HEAD").strip() == "main"
        host.fail("test -e /data/dev/src/demo/e")

    with subtest("proj runs a job inside a sandbox"):
        # What only a sandbox shows, since each run of a turn boots one: the
        # guest's proj declares, the host reads it before stopping the VM and
        # reads GitHub itself, a silent run is told once in a VM booted again
        # for it, and the next turn boots it once more. What each end means
        # (ask, a stall, news) is the host's alone: proj.nix, proj-github.nix
        # and guest.rs's tests.
        host.succeed("mkdir -p /tmp/gh; echo '{\"state\":\"open\"}' >/tmp/gh/repos_o_r_issues_1; echo '[]' >/tmp/gh/repos_o_r_issues_1_comments")
        job = dev("proj run --vm demo silent").strip()
        sandbox = host.succeed(f"cat /data/dev/jobs/{job}/agent").strip()
        assert sandbox == "demo-4", sandbox
        assert "[vm demo-4]" in dev("proj status")
        # A turn ends once every sandbox it boots has booted, so it gets the
        # agent's wait for each of them.
        def ended(job, turn=1, boots=1):
            host.wait_until_succeeds(f"su - dev -c 'proj state {job}' | grep -x done", timeout=boots * BOOT)
            return host.succeed(f"cat /data/dev/jobs/{job}/{turn}.end").strip()

        # Told once, in the same turn and conversation, it awaits an issue:
        # the declaration holds its URL, and the host reads the issue. The
        # turn boots twice: the silent run's sandbox, then the nudge's.
        assert ended(job, boots=2) == "await"
        nudge = host.succeed(f"cat /data/dev/jobs/{job}/1.cut")
        assert "Your answer didn't say what comes next" in nudge
        assert all(x in nudge for x in ["proj await URL", "proj ask", "proj done"])
        stream = host.succeed(f"cat /data/dev/jobs/{job}/1.jsonl")
        assert sum(json.loads(l).get("type") == "result" for l in stream.splitlines()) == 2
        baseline = host.succeed(f"cat /data/dev/jobs/{job}/await")
        assert baseline.startswith("o/r#1\t") and '"state":"open"' in baseline
        # News is its next turn, in the sandbox again, which says it's done.
        host.succeed("echo '[{\"body\":\"news\"}]' >/tmp/gh/repos_o_r_issues_1_comments")
        dev("proj _watch o/r")
        assert ended(job, 2) == "done"
        assert "[no next step]" not in dev("proj status")
        assert host.succeed(f"cat /data/dev/jobs/{job}/turns").strip() == "2"

    with subtest("a sandboxed job gets the host deployed answer"):
        probe_job = dev("proj run --vm demo probe").strip()
        assert ended(probe_job) == "done"
        answer = dev(f"proj log {probe_job}")
        assert "Running:" in answer
        assert host.succeed("readlink /run/current-system").strip() in answer

    with subtest("rm stops and saves, keep undoes it, gc deletes once expired"):
        dev(f"agent rm {o}")
        assert "removed" in dev("agent ls")
        dev(f"agent keep {o}")
        assert "removed" not in dev("agent ls")
        dev(f"agent rm {o}")
        host.succeed(f"touch -d '2 days ago' /agents/{o}/removed")
        host.succeed("systemctl start agent-gc.service")
        host.fail(f"zfs list rpool/agents/{o}")
        host.fail(f"zfs list rpool/safe/data@agent-{o}")
        host.fail(f"test -e /agents/{o}")

    with subtest("gc stops a sandbox unused for a day, and saves and deletes it after a week"):
        host.succeed(f"touch -d '2 days ago' /agents/{a}/last-used")
        host.succeed("systemctl start agent-gc.service")
        host.fail(f"systemctl is-active microvm@{a}.service")
        host.succeed(f"zfs list rpool/agents/{a}")
        host.succeed(f"touch -d '8 days ago' /agents/{a}/last-used")
        host.succeed("systemctl start agent-gc.service")
        host.fail(f"zfs list rpool/agents/{a}")
        # Its work outlives it.
        assert dev(f"git -C /data/dev/src/demo show refs/agents/{a}/heads/feat:a").strip() == "two"

    with subtest("a stopped sandbox comes back on use"):
        dev("agent stop demo-4")
        assert "stopped" in dev("agent ls")
        assert vm("demo-4", "hostname").strip() == "demo-4"

    with subtest("gc destroys what no sandbox claims in ZFS, an hour after it was made"):
        # What a make killed after its clone leaves (no project claims it),
        # and what a delete that stopped halfway does (its snapshot alone).
        host.succeed("zfs snapshot rpool/safe/data@agent-demo-90")
        host.succeed("zfs create rpool/agents/demo-90")
        host.succeed("zfs clone rpool/safe/data@agent-demo-90 rpool/agents/demo-90/data")
        host.succeed("zfs snapshot rpool/safe/data@agent-demo-91")
        # Nobody's here: never touched.
        host.succeed("zfs snapshot rpool/safe/data@kept")
        host.succeed("zfs create rpool/agents/notes")
        left = "rpool/agents/demo-90 rpool/safe/data@agent-demo-90 rpool/safe/data@agent-demo-91"
        host.succeed("systemctl start agent-gc.service")
        host.succeed(f"zfs list {left}")
        host.succeed("date -s '+2 hours'")
        host.succeed("systemctl start agent-gc.service")
        for name in left.split():
            host.fail(f"zfs list {name}")
        host.fail("test -e /agents/demo-90")
        host.succeed("zfs list rpool/safe/data@kept rpool/agents/notes rpool/agents/demo-4")
        assert vm("demo-4", "hostname").strip() == "demo-4"
  '';
}
