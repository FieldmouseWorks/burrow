# The signed-in browser, for real: Chromium runs in `--headless=new` with no
# Xvnc/WM/noVNC, both the `burrow-browser` CLI and `burrow-browser-mcp` drive
# it (waking it automatically when asleep), a login (persistent + session
# cookie) outlives restarts, idle auto-stops, and reboots even with a second
# profile beside the pinned one, only burrow.user (and the confined viewer for
# CDP) reaches its ports under both iptables and nftables, the viewer enforces
# strict Origin + frame-ancestors 'none', listens on its Unix socket for
# reverse-proxy HTTPS (`0660`), leaves zero failed units when stopped, and
# shuts down completely when the firewall guard stops.
#
#   nix build .#checks.x86_64-linux.browser -L
{ self, pkgs }:
let
  site = pkgs.writeTextDir "index.html" ''
    <html><head><title>burrow test page</title></head>
    <body>
      <h1>burrow test page</h1>
      <button id="go" onclick="document.title='clicked'">Click me</button>
      <script>document.cookie = "login=yes; max-age=31536000; path=/"; document.cookie = "session=yes; path=/"</script>
    </body></html>
  '';

  # An MCP client, as an agent is one: starts burrow-browser-mcp, gives it the
  # folder it works in as its root, makes the calls it's given and prints text.
  mcp = pkgs.writeText "mcp-call.py" ''
    import json, os, pathlib, subprocess, sys

    p = subprocess.Popen(["burrow-browser-mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    n = 0

    def call(method, params, notify=False):
        global n
        msg = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            n += 1
            msg["id"] = n
        p.stdin.write(json.dumps(msg) + "\n")
        p.stdin.flush()
        while not notify:
            r = json.loads(p.stdout.readline())
            if r.get("method") == "roots/list":
                root = {"uri": pathlib.Path(os.getcwd()).as_uri()}
                p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": r["id"], "result": {"roots": [root]}}) + "\n")
                p.stdin.flush()
            elif r.get("id") == n:
                return r

    call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {"roots": {}}, "clientInfo": {"name": "test", "version": "0"}})
    call("notifications/initialized", {}, notify=True)
    for tool, args in json.loads(sys.argv[1]):
        r = call("tools/call", {"name": tool, "arguments": args})
        if "error" in r or r["result"].get("isError"):
            sys.exit(json.dumps(r))
        print("\n".join(c.get("text", "") for c in r["result"]["content"]))
    p.stdin.close()
    p.wait(timeout=30)
  '';

  # Open the viewer's /ws WebSocket with an optional Origin header and wait for
  # a live screencast frame or tabs message. Exits non-zero if rejected.
  wsProbe = pkgs.writeText "ws-probe.py" ''
    import base64, json, os, socket, struct, sys, time

    host, port = sys.argv[1], int(sys.argv[2])
    origin = f"Origin: {sys.argv[3]}\r\n" if len(sys.argv) > 3 else ""
    deadline = time.monotonic() + 120

    def remaining():
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("timed out waiting for viewer")
        return left

    s = socket.create_connection((host, port), timeout=remaining())
    s.settimeout(remaining())
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((
        f"GET /ws HTTP/1.1\r\nHost: {host}:{port}\r\n{origin}"
        f"Upgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    ).encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        s.settimeout(remaining())
        chunk = s.recv(4096)
        if not chunk:
            break
        buf += chunk
    head, _, rest = buf.partition(b"\r\n\r\n")
    if not head.startswith(b"HTTP/1.1 101"):
        sys.exit(f"refused: {head.splitlines()[:1]}")

    data = bytearray(rest)
    def read_exact(n):
        while len(data) < n:
            s.settimeout(remaining())
            chunk = s.recv(max(4096, n - len(data)))
            if not chunk:
                sys.exit("closed before viewer message")
            data.extend(chunk)
        out = bytes(data[:n])
        del data[:n]
        return out

    while True:
        hdr = read_exact(2)
        op = hdr[0] & 0x0F
        ln = hdr[1] & 0x7F
        if ln == 126:
            ln = struct.unpack("!H", read_exact(2))[0]
        elif ln == 127:
            ln = struct.unpack("!Q", read_exact(8))[0]
        payload = read_exact(ln)
        if op == 1:
            msg = json.loads(payload.decode())
            if msg.get("type") in ("frame", "tabs"):
                print(msg["type"])
                break
    s.close()
  '';

  browserMachine =
    extra:
    { lib, ... }:
    {
      imports = [
        self.nixosModules.browser
        extra
      ];
      burrow.browser = {
        enable = true;
        autoStart = lib.mkDefault true;
        idleTimeout = lib.mkDefault 0;
        viewer.interfaces = [ "eth1" ];
      };
      # eth2 is trusted, as a tailnet often is: the viewer still isn't open there.
      virtualisation.vlans = [
        1
        2
      ];
      networking.firewall.trustedInterfaces = [ "eth2" ];
      virtualisation.memorySize = 2048;

      users.users.dev = {
        isNormalUser = true;
        uid = 1001;
        group = "dev";
        linger = true;
      };
      users.groups.dev.gid = 1001;
      users.users.other = {
        isNormalUser = true;
        group = "users";
      };

      environment.systemPackages = [
        pkgs.python3
        pkgs.curl
        pkgs.jq
        pkgs.iproute2
        pkgs.nftables
      ];

      systemd.services.site = {
        wantedBy = [ "multi-user.target" ];
        serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -m http.server -b 127.0.0.1 -d ${site} 8088";
      };
    };

  onDemandCfg =
    (self.inputs.nixpkgs.lib.nixosSystem {
      modules = [
        self.nixosModules.browser
        ../examples/machine.nix
        { burrow.browser.enable = true; }
      ];
    }).config;
in
assert pkgs.lib.assertMsg
  (
    !onDemandCfg.burrow.browser.autoStart
    && !onDemandCfg.burrow.browser.viewer.autoStart
    && onDemandCfg.systemd.services.burrow-browser.wantedBy == [ ]
    && onDemandCfg.systemd.services.burrow-browser-viewer.wantedBy == [ ]
    && !(onDemandCfg.systemd.services ? burrow-browser-display)
    && !(onDemandCfg.systemd.services ? burrow-browser-wm)
    && pkgs.lib.elem "multi-user.target" onDemandCfg.systemd.services.burrow-browser-guard.wantedBy
  )
  "browser: autoStart must default to false, drop Xvnc/wm units, and keep burrow-browser-guard wanted at boot";
pkgs.testers.runNixOSTest {
  name = "browser";

  nodes = {
    machine = browserMachine { };
    nft = browserMachine { networking.nftables.enable = true; };
    # On-demand + short idleTimeout machine: viewer starts at boot, Chromium wakes on demand and sleeps when idle.
    ondemand = browserMachine {
      burrow.browser = {
        autoStart = false;
        viewer.autoStart = true;
        idleTimeout = 8;
      };
    };
    client = {
      virtualisation.vlans = [
        1
        2
      ];
      environment.systemPackages = [
        pkgs.python3
        pkgs.curl
      ];
    };
  };

  testScript =
    { nodes, ... }:
    let
      guardScript =
        node:
        pkgs.writeShellScript "browser-guard-check-${node.networking.hostName}" ''
          export PATH=${
            pkgs.lib.makeBinPath [
              pkgs.coreutils
              pkgs.systemd
              pkgs.gnugrep
              pkgs.nftables
            ]
          }
          ${node.burrow.health.checks.browser-guard}
        '';
    in
    ''
      import json
      import shlex

      def drive(node, *calls):
          cmd = f"XDG_RUNTIME_DIR=/run/user/1001 python3 ${mcp} {shlex.quote(json.dumps(calls))}"
          return node.succeed(f"su - dev -c {shlex.quote(cmd)}")

      def cli(node, *args):
          cmd = "XDG_RUNTIME_DIR=/run/user/1001 burrow-browser " + " ".join(shlex.quote(a) for a in args)
          return node.succeed(f"su - dev -c {shlex.quote(cmd)}")

      def login_kept(node):
          out = drive(node, ["browser_navigate", {"url": "http://127.0.0.1:8088/other"}],
                      ["browser_evaluate", {"function": "() => document.cookie"}])
          assert "login=yes" in out and "session=yes" in out, out

      probe_timeout = 120
      cdp_url = "http://127.0.0.1:9222/json/version"
      viewer_url = "http://127.0.0.1:6080/"
      cdp = f"curl -fsS --max-time {probe_timeout} {cdp_url}"
      viewer = f"curl -fsS --max-time {probe_timeout} -o /dev/null {viewer_url}"
      cdp_blocked = f"curl -fsS --max-time 5 {cdp_url}"
      viewer_blocked = f"curl -fsS --max-time 5 -o /dev/null {viewer_url}"

      def browser_up(node):
          node.wait_for_unit("burrow-browser.service")
          props = dict(line.split("=", 1) for line in node.succeed(
              "systemctl show -p InactiveExitTimestampMonotonic -p ActiveEnterTimestampMonotonic burrow-browser.service"
          ).split())
          took = (int(props["ActiveEnterTimestampMonotonic"]) - int(props["InactiveExitTimestampMonotonic"])) / 1e6
          node.log(f"burrow-browser.service: DevTools answered {took:.1f}s after the start")
          node.succeed("su dev -c '" + cdp + "'")

      start_all()
      for node in (machine, nft):
          browser_up(node)
          node.wait_for_unit("burrow-browser-viewer.service")
          node.wait_until_succeeds("ss -Hlnt 'sport = :6080' | grep -q .")
          node.wait_for_unit("user@1001.service")

      ondemand.wait_for_unit("burrow-browser-viewer.service")
      ondemand.wait_until_succeeds("ss -Hlnt 'sport = :6080' | grep -q .")
      ondemand.wait_for_unit("user@1001.service")

      with subtest("only burrow.user reaches DevTools and the viewer over TCP"):
          for node in (machine, nft):
              node.succeed("su dev -c '" + viewer + "'")
              for who in ("other", "root"):
                  for check in (cdp_blocked, viewer_blocked):
                      node.fail(f"su {who} -s /bin/sh -c '{check}'")
              ip = node.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
              node.fail(f"su other -s /bin/sh -c 'curl -fsS --max-time 5 -o /dev/null http://{ip}:6080/'")

      with subtest("the viewer Unix socket is confined to burrow.user/burrow-browser and root proxy, refused to other"):
          assert machine.succeed("stat -c '%a %U:%G' /run/burrow-browser/viewer.sock").strip() == "660 dev:burrow-browser"
          machine.succeed("curl -fsS --unix-socket /run/burrow-browser/viewer.sock http://localhost/health | grep -qx ok")
          machine.fail("su other -s /bin/sh -c 'curl -fsS --max-time 5 --unix-socket /run/burrow-browser/viewer.sock http://localhost/health'")

      with subtest("the viewer is open on its interface only, enforces Origin, and refuses framing"):
          for node in (machine, nft):
              name = node.name
              client.wait_until_succeeds(f"curl -fsS --connect-timeout 5 --max-time 30 -o /dev/null http://{name}:6080/", timeout=120)
              kind = client.succeed(f"python3 ${wsProbe} {name} 6080 http://{name}:6080").strip()
              assert kind in ("frame", "tabs"), kind
              for bad in (f"python3 ${wsProbe} {name} 6080 http://evil.example",
                          f"python3 ${wsProbe} {name} 6080"):
                  out = client.fail(f"{bad} 2>&1")
                  assert "HTTP/1.1 403" in out, out
              ip2 = node.succeed("ip -4 -o addr show eth2 | awk '{print $4}' | cut -d/ -f1").strip()
              client.fail(f"curl -fsS --max-time 5 -o /dev/null http://{ip2}:6080/")
              client.fail(f"curl -fsS --max-time 5 http://{name}:9222/json/version")
              head = client.succeed(f"curl -fsSI --max-time {probe_timeout} http://{name}:6080/").lower()
              assert "content-security-policy: frame-ancestors 'none'" in head, head
              assert "x-frame-options: deny" in head, head

      with subtest("a reload of the firewall or the rules keeps the ports shut"):
          machine.succeed("systemctl reload firewall")
          machine.succeed("systemctl reload burrow-browser-guard")
          nft.succeed("systemctl reload nftables")
          for node in (machine, nft):
              node.succeed("su dev -c '" + cdp + "'")
              node.fail("su other -s /bin/sh -c '" + cdp_blocked + "'")
              ip2 = node.succeed("ip -4 -o addr show eth2 | awk '{print $4}' | cut -d/ -f1").strip()
              client.fail(f"curl -fsS --max-time 5 -o /dev/null http://{ip2}:6080/")
          assert machine.succeed("nft list tables | grep -c burrow-browser").strip() == "1"

      with subtest("another manager's accepts ahead of everything don't get past it"):
          accepts = ["INPUT -i eth2 -j ACCEPT", "OUTPUT -o lo -j ACCEPT"]
          for rule in accepts:
              machine.succeed(f"iptables -I {rule} && ip6tables -I {rule}")
          machine.fail("su other -s /bin/sh -c '" + cdp_blocked + "'")
          ip2 = machine.succeed("ip -4 -o addr show eth2 | awk '{print $4}' | cut -d/ -f1").strip()
          client.fail(f"curl -fsS --max-time 5 -o /dev/null http://{ip2}:6080/")
          for rule in accepts:
              machine.succeed(f"iptables -D {rule} && ip6tables -D {rule}")

      with subtest("no Xvnc or display server runs"):
          out = machine.succeed("ss -Hlntp; ss -Hlxp")
          assert "Xvnc" not in out, out
          assert "/tmp/.X11-unix" not in out, out

      with subtest("the profile is the browser's alone"):
          assert machine.succeed("stat -c '%a %U' /var/lib/burrow-browser").strip() == "700 burrow-browser"
          machine.fail("su dev -c 'ls /var/lib/burrow-browser'")

      with subtest("zero-idle-token burrow-browser CLI drives the browser and confines captures"):
          open_out = json.loads(cli(machine, "open", "http://127.0.0.1:8088/"))
          assert open_out["title"] == "burrow test page", open_out
          txt = cli(machine, "text")
          assert "burrow test page" in txt, txt
          snap = json.loads(cli(machine, "snapshot"))
          assert any(i.get("selector") == "button#go" for i in snap["interactive"]), snap
          shot = cli(machine, "screenshot", "cli/shot.png").strip()
          assert shot == "/run/user/1001/burrow-browser/cli/shot.png", shot
          machine.succeed("test -s /run/user/1001/burrow-browser/cli/shot.png")
          machine.fail("test -e /home/dev/cli")

      with subtest("burrow-browser-mcp drives the same browser and confines files to runtime dir"):
          out = drive(machine, ["browser_navigate", {"url": "http://127.0.0.1:8088/"}],
                      ["browser_evaluate", {"function": "() => document.title", "filename": "title.txt"}],
                      ["browser_take_screenshot", {"filename": "shots/page.png"}])
          assert "burrow test page" in out, out
          machine.succeed("grep -q 'burrow test page' /run/user/1001/burrow-browser/title.txt")
          machine.succeed("test -s /run/user/1001/burrow-browser/shots/page.png")
          machine.fail("test -e /home/dev/title.txt")
          machine.fail("test -e /home/dev/shots")

      with subtest("a login outlives restarts and a second profile doesn't hijack it"):
          machine.succeed("systemctl restart burrow-browser.service")
          browser_up(machine)
          login_kept(machine)
          machine.succeed("systemctl stop burrow-browser.service")
          add = ("jq '.profile.info_cache[\"Profile 1\"] = {name: \"Someone\"} | .profile.last_used = \"Profile 1\""
                 " | .profile.last_active_profiles = [\"Profile 1\"]' 'Local State' > new && mv new 'Local State'"
                 " && mkdir -m 700 'Profile 1'")
          machine.succeed(f"cd /var/lib/burrow-browser/profile && runuser -u burrow-browser -- sh -c {shlex.quote(add)}")
          machine.succeed("systemctl start burrow-browser.service")
          browser_up(machine)
          tabs = machine.succeed(f"su dev -c 'curl -fsS --max-time {probe_timeout} http://127.0.0.1:9222/json/list'")
          assert "profile-picker" not in tabs, tabs
          login_kept(machine)

      with subtest("the nftables guard covers forward DNAT and ct original proto-dst, and browser-guard check catches flushed rules"):
          for node in (machine, nft):
              table = node.succeed("nft list table inet burrow-browser")
              assert "chain forward" in table, table
              assert "ct status dnat" in table, table
              assert "ct original proto-dst" in table, table
          machine.succeed("${guardScript nodes.machine}")
          nft.succeed("${guardScript nodes.nft}")
          # Flushing a guard chain must make browser-guard fail; reloading restores it.
          machine.succeed("nft flush chain inet burrow-browser output")
          machine.fail("${guardScript nodes.machine}")
          machine.succeed("systemctl reload burrow-browser-guard")
          machine.succeed("${guardScript nodes.machine}")

      with subtest("on-demand node runs isolated selftest without waking the signed-in browser"):
          assert "state: asleep" in cli(ondemand, "status")
          selftest_out = json.loads(cli(ondemand, "selftest", "--json"))
          assert selftest_out["ok"] is True, selftest_out
          assert "state: asleep" in cli(ondemand, "status")
          ondemand.fail("systemctl is-active -q burrow-browser.service")

      with subtest("on-demand node wakes via viewer or CLI, auto-stops when idle, and keeps logins"):
          assert "state: asleep" in cli(ondemand, "status")
          ondemand.fail("systemctl is-active -q burrow-browser.service")
          # Opening the viewer wakes Chromium automatically without sudo/systemctl.
          kind = client.succeed("python3 ${wsProbe} ondemand 6080 http://ondemand:6080").strip()
          assert kind in ("frame", "tabs"), kind
          browser_up(ondemand)
          # Set both persistent and session cookies via the CLI.
          cli(ondemand, "open", "http://127.0.0.1:8088/")
          # Idle reaper stops Chromium cleanly after 8s, flushing cookies via Browser.close.
          ondemand.wait_until_fails("systemctl is-active -q burrow-browser.service", timeout=60)
          assert ondemand.succeed("systemctl --failed --no-legend").strip() == ""
          # CLI wakes it again automatically and sees the flushed cookies intact.
          cli(ondemand, "open", "http://127.0.0.1:8088/other")
          cookies = json.loads(cli(ondemand, "eval", "document.cookie"))
          assert "login=yes" in cookies and "session=yes" in cookies, cookies

      with subtest("stopping browser and viewer leaves zero failed units"):
          machine.succeed("systemctl stop burrow-browser.service burrow-browser-viewer.service")
          assert machine.succeed("systemctl --failed --no-legend").strip() == ""
          machine.succeed("systemctl start burrow-browser.service burrow-browser-viewer.service")
          browser_up(machine)
          machine.wait_for_unit("burrow-browser-viewer.service")

      with subtest("a reboot keeps logins"):
          machine.shutdown()
          machine.start()
          browser_up(machine)
          machine.wait_for_unit("user@1001.service")
          login_kept(machine)

      with subtest("nothing listens without its rules, and the rules go with it"):
          machine.succeed("systemctl stop burrow-browser-guard")
          nft.succeed("systemctl stop nftables")
          for node in (machine, nft):
              node.wait_until_fails("systemctl is-active -q burrow-browser.service")
              node.wait_until_fails("systemctl is-active -q burrow-browser-viewer.service")
              node.fail("su dev -c '" + cdp_blocked + "'")
              node.fail("su dev -c '" + viewer_blocked + "'")
          tables = machine.succeed("nft list tables")
          assert "burrow-browser" not in tables, tables
    '';
}
