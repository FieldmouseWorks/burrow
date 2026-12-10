# The signed-in browser, for real: Claude's MCP server drives the one browser
# the owner sees, a login (a cookie) outlives a restart of the browser, even
# once there's a second profile beside the one it's in, only
# burrow.user on the machine reaches its DevTools port and its viewer (under
# iptables and under nftables), the viewer is open on the interface it's given
# and speaks VNC there, the screen listens on no TCP or abstract socket, the
# profile is the browser's alone, no other site can frame the viewer, Claude
# gets the MCP server as soon as it has a config and loses it when the browser
# is turned off, what the MCP server saves (even a file Claude names) lands in
# the user's runtime dir and not the folder Claude works in, no other firewall
# manager's accepts get past its rules, and under iptables the rules leave
# with the module.
#
#   nix build .#checks.x86_64-linux.browser -L
{ self, pkgs }:
let
  # A site with a login: the page sets a cookie that lasts a year, and one
  # with no expiry date, as many sites keep a login in.
  site = pkgs.writeTextDir "index.html" ''
    <html><head><title>burrow test page</title></head>
    <body><script>document.cookie = "login=yes; max-age=31536000; path=/"; document.cookie = "session=yes; path=/"</script></body></html>
  '';

  # An MCP client, as Claude is one: starts burrow-browser-mcp, gives it the
  # folder it works in as its root, as Claude does, makes the calls it's given
  # (a JSON list of [tool, arguments]) in one session and prints their text.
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

  # The first thing noVNC gets through the viewer's WebSocket, opened from a
  # page at ORIGIN (or none): the screen's RFB greeting. Exits 1 if the
  # viewer refuses the WebSocket.
  rfb = pkgs.writeText "rfb-greeting.py" ''
    import base64, os, socket, sys, time

    host, port = sys.argv[1], int(sys.argv[2])
    origin = f"Origin: {sys.argv[3]}\r\n" if len(sys.argv) > 3 else ""
    deadline = time.monotonic() + 120

    def remaining():
        left = deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("timed out waiting for viewer response")
        return left

    s = socket.create_connection((host, port), timeout=remaining())
    s.settimeout(remaining())
    key = base64.b64encode(os.urandom(16)).decode()
    s.sendall((f"GET /websockify HTTP/1.1\r\nHost: {host}:{port}\r\n{origin}Upgrade: websocket\r\n"
               f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
               "Sec-WebSocket-Protocol: binary\r\n\r\n").encode())
    data = b""
    while b"\r\n\r\n" not in data:
        s.settimeout(remaining())
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    head, _, rest = data.partition(b"\r\n\r\n")
    if not head.startswith(b"HTTP/1.1 101"):
        sys.exit(f"refused: {head.splitlines()[:1]}")
    while len(rest) < 2 + 12:
        s.settimeout(remaining())
        chunk = s.recv(4096)
        if not chunk:
            sys.exit("closed before RFB greeting")
        rest += chunk
    print(rest[2:14].decode().strip())
  '';

  browserMachine = extra: { lib, ... }: {
    imports = [ (import ./pipeline-on.nix { }) self.nixosModules.browser self.nixosModules.anthropic extra ];
    burrow.claude.enable = true;
    burrow.browser = {
      enable = true;
      viewer.interfaces = [ "eth1" ];
    };
    # eth2 is trusted, as a tailnet often is: the viewer still isn't open there.
    virtualisation.vlans = [ 1 2 ];
    networking.firewall.trustedInterfaces = [ "eth2" ];
    virtualisation.memorySize = 2048;

    users.users.dev = {
      isNormalUser = true;
      uid = 1001;
      group = "dev";
      # As on a real machine: its runtime dir is where the MCP server writes.
      linger = true;
    };
    users.groups.dev.gid = 1001;
    # Anyone else on the machine: a sandbox's proxy, a reviewer, CI.
    users.users.other = {
      isNormalUser = true;
      group = "users";
    };

    environment.systemPackages = [ pkgs.python3 pkgs.curl pkgs.jq pkgs.iproute2 pkgs.nftables ];

    systemd.services.site = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -m http.server -b 127.0.0.1 -d ${site} 8088";
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "browser";

  nodes = {
    machine = browserMachine { };
    # The same, with the firewall on nftables.
    nft = browserMachine { networking.nftables.enable = true; };
    client = {
      virtualisation.vlans = [ 1 2 ];
      environment.systemPackages = [ pkgs.python3 pkgs.curl ];
    };
  };

  testScript = ''
    import json
    import shlex

    def drive(node, *calls):
        cmd = f"XDG_RUNTIME_DIR=/run/user/1001 python3 ${mcp} {shlex.quote(json.dumps(calls))}"
        return node.succeed(f"su - dev -c {shlex.quote(cmd)}")

    def login_kept(node):
        # Another page of the site, which sets nothing: the cookie is the old one.
        out = drive(node, ["browser_navigate", {"url": "http://127.0.0.1:8088/other"}],
                    ["browser_evaluate", {"function": "() => document.cookie"}])
        assert "login=yes" in out and "session=yes" in out, out

    probe_timeout = 120
    cdp_url = "http://127.0.0.1:9222/json/version"
    viewer_url = "http://127.0.0.1:6080/vnc.html"
    # Positive checks keep a generous finite deadline (120s): under load a
    # 1-vCPU VM can take more than 5s to answer DevTools or noVNC even once up,
    # while a stalled response still terminates instead of blocking the test.
    # Blocked checks keep --max-time 5 so a DROP rule doesn't stall for the
    # kernel's TCP SYN timeout.
    cdp = f"curl -fsS --max-time {probe_timeout} {cdp_url}"
    viewer = f"curl -fsS --max-time {probe_timeout} -o /dev/null {viewer_url}"
    cdp_blocked = f"curl -fsS --max-time 5 {cdp_url}"
    viewer_blocked = f"curl -fsS --max-time 5 -o /dev/null {viewer_url}"

    def browser_up(node):
        # The unit is started only once DevTools answers dev, so waiting on
        # it (or a systemctl start or restart, which waits for it) is the
        # wait for the browser.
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
        # wait_for_open_port connects as root, which the firewall rejects;
        # check the listening socket directly so the viewer check below can't
        # race a Type=simple start.
        node.wait_until_succeeds("ss -Hlnt 'sport = :6080' | grep -q .")
        node.wait_for_unit("user@1001.service")

    with subtest("only burrow.user reaches the DevTools port and the viewer"):
        for node in (machine, nft):
            node.succeed("su dev -c '" + viewer + "'")
            for who in ("other", "root"):
                for check in (cdp_blocked, viewer_blocked):
                    node.fail(f"su {who} -s /bin/sh -c '{check}'")
            # The machine's own outside address goes through lo too.
            ip = node.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
            node.fail(f"su other -s /bin/sh -c 'curl -fsS --max-time 5 -o /dev/null http://{ip}:6080/vnc.html'")

    with subtest("the viewer is open on its interface only, and only to its own pages"):
        for node in (machine, nft):
            name = node.name
            client.wait_until_succeeds(f"curl -fsS --connect-timeout 5 --max-time 30 -o /dev/null http://{name}:6080/vnc.html", timeout=120)
            greeting = client.succeed(f"python3 ${rfb} {name} 6080 http://{name}:6080").strip()
            assert greeting.startswith("RFB 003."), greeting
            # Another site's page in the owner's browser, or no page at all.
            for bad in (f"python3 ${rfb} {name} 6080 http://evil.example",
                        f"python3 ${rfb} {name} 6080"):
                out = client.fail(f"{bad} 2>&1")
                assert "HTTP/1.1 403" in out, out
            # Not on eth2, though the firewall trusts it.
            ip2 = node.succeed("ip -4 -o addr show eth2 | awk '{print $4}' | cut -d/ -f1").strip()
            client.fail(f"curl -fsS --max-time 5 -o /dev/null http://{ip2}:6080/vnc.html")
            # Never the DevTools port.
            client.fail(f"curl -fsS --max-time 5 http://{name}:9222/json/version")
            # No other site gets to frame it and lay its own page over the owner's clicks.
            for page in ("vnc.html", "vnc_lite.html"):
                head = client.succeed(f"curl -fsSI --max-time {probe_timeout} http://{name}:6080/{page}").lower()
                assert "content-security-policy: frame-ancestors 'none'" in head, head

    with subtest("a reload of the firewall or the rules keeps the ports shut"):
        machine.succeed("systemctl reload firewall")
        machine.succeed("systemctl reload burrow-browser-guard")
        nft.succeed("systemctl reload nftables")
        for node in (machine, nft):
            node.succeed("su dev -c '" + cdp + "'")
            node.fail("su other -s /bin/sh -c '" + cdp_blocked + "'")
            ip2 = node.succeed("ip -4 -o addr show eth2 | awk '{print $4}' | cut -d/ -f1").strip()
            client.fail(f"curl -fsS --max-time 5 -o /dev/null http://{ip2}:6080/vnc.html")
        # The old table is gone, not left beside the new one.
        assert machine.succeed("nft list tables | grep -c burrow-browser").strip() == "1"

    with subtest("another manager's accepts ahead of everything don't get past it"):
        # As Tailscale does under iptables: its own accepts first in INPUT.
        accepts = ["INPUT -i eth2 -j ACCEPT", "OUTPUT -o lo -j ACCEPT"]
        for rule in accepts:
            machine.succeed(f"iptables -I {rule} && ip6tables -I {rule}")
        machine.fail("su other -s /bin/sh -c '" + cdp_blocked + "'")
        ip2 = machine.succeed("ip -4 -o addr show eth2 | awk '{print $4}' | cut -d/ -f1").strip()
        client.fail(f"curl -fsS --max-time 5 -o /dev/null http://{ip2}:6080/vnc.html")
        for rule in accepts:
            machine.succeed(f"iptables -D {rule} && ip6tables -D {rule}")

    with subtest("the screen listens on no TCP port and no abstract socket"):
        out = machine.succeed("ss -Hlntp; ss -Hlxp")
        assert "Xvnc" not in machine.succeed("ss -Hlntp"), out
        assert "@/tmp/.X11-unix" not in machine.succeed("ss -Hlx"), out

    with subtest("the profile is the browser's alone"):
        assert machine.succeed("stat -c '%a %U' /var/lib/burrow-browser").strip() == "700 burrow-browser"
        machine.fail("su dev -c 'ls /var/lib/burrow-browser'")

    with subtest("Claude gets the MCP server once it has a config, and only then"):
        machine.succeed("systemctl show -p ActiveState --value burrow-claude-mcp.service | grep -qx inactive")
        machine.fail("test -e /home/dev/.claude.json")
        machine.succeed("su dev -c 'echo {} >/home/dev/.claude.json'")
        machine.wait_for_unit("burrow-claude-mcp.service")
        entry = machine.succeed("jq -c .mcpServers.browser /home/dev/.claude.json").strip()
        assert entry == '{"type":"stdio","command":"/run/current-system/sw/bin/burrow-browser-mcp","args":[]}', entry
        # Again, as every boot does: nothing changes.
        before = machine.succeed("stat -c %.9Y /home/dev/.claude.json")
        add = machine.succeed("sed -n 's/^ExecStart=//p' /etc/systemd/system/burrow-claude-mcp.service").strip()
        machine.succeed(f"su dev -c {shlex.quote(add)}")
        assert machine.succeed("stat -c %.9Y /home/dev/.claude.json") == before

    with subtest("Claude drives the browser the owner sees"):
        out = drive(machine, ["browser_navigate", {"url": "http://127.0.0.1:8088/"}])
        assert "burrow test page" in out, out
        tabs = machine.succeed(f"su dev -c 'curl -fsS --max-time {probe_timeout} http://127.0.0.1:9222/json/list'")
        assert "http://127.0.0.1:8088/" in tabs, tabs
        # Snapshots go to the runtime dir, not the folder Claude works in.
        machine.succeed("ls /run/user/1001/burrow-browser/ | grep -q .")

    with subtest("so does a file Claude names, even with no folder in its name"):
        drive(machine, ["browser_navigate", {"url": "http://127.0.0.1:8088/"}],
              ["browser_evaluate", {"function": "() => document.title", "filename": "title.txt"}],
              ["browser_take_screenshot", {"filename": "shots/page.png"}])
        machine.succeed("grep -q 'burrow test page' /run/user/1001/burrow-browser/title.txt")
        machine.succeed("test -s /run/user/1001/burrow-browser/shots/page.png")
        # drive works in dev's home, its root.
        machine.fail("test -e /home/dev/title.txt")
        machine.fail("test -e /home/dev/shots")

    with subtest("a login outlives the browser"):
        machine.succeed("systemctl restart burrow-browser.service")
        browser_up(machine)
        login_kept(machine)

    with subtest("a second profile doesn't come between Claude and the logins"):
        # As when someone adds a person in the viewer and uses it. Unpinned,
        # Chromium then asks which profile at every start, and Claude gets one
        # without the logins, or none at all.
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

    with subtest("a reboot keeps both"):
        machine.shutdown()
        machine.start()
        browser_up(machine)
        machine.wait_for_unit("burrow-claude-mcp.service")
        assert machine.succeed("jq -c .mcpServers.browser /home/dev/.claude.json").strip() == entry
        machine.wait_for_unit("user@1001.service")
        login_kept(machine)

    with subtest("turned off, Claude loses the MCP server"):
        machine.succeed("systemctl stop burrow-claude-mcp.service")
        assert machine.succeed("jq -c .mcpServers.browser /home/dev/.claude.json").strip() == "null"

    with subtest("nothing listens without its rules, and the rules go with it"):
        machine.succeed("systemctl stop burrow-browser-guard")
        nft.succeed("systemctl stop nftables")
        for node in (machine, nft):
            node.wait_until_fails("systemctl is-active -q burrow-browser.service")
            node.fail("systemctl is-active -q burrow-browser-viewer.service")
            node.fail("su dev -c '" + cdp_blocked + "'")
            node.fail("su dev -c '" + viewer_blocked + "'")
        # As when the module is turned off or rolled back: no table left behind.
        tables = machine.succeed("nft list tables")
        assert "burrow-browser" not in tables, tables
  '';
}
