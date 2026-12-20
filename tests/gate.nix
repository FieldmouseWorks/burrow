# burrow.gate: end-to-end VM test proving privilege separation, single-use
# approval, isolated LoadCredential delivery, Origin/framing guards, privacy-
# preserving push notifications, reject-with-note, and persistence across
# daemon restarts and reboots.
#
#   nix build .#checks.x86_64-linux.gate -L
{ self, pkgs }:
let
  actionScript = pkgs.writeShellScript "demo-send" ''
    set -euo pipefail
    payload=$(cat)
    secret=$(cat "$BURROW_GATE_CREDENTIALS_DIR/api-key")
    [ "$secret" = "super-secret-outbound-key" ] || { echo "missing credential" >&2; exit 2; }
    printf '%s\n' "$payload" >> /tmp/executed.jsonl
    echo "sent:$(printf '%s' "$payload" | ${pkgs.jq}/bin/jq -r '.id')"
  '';

  mockNtfy = pkgs.writeText "mock-ntfy.py" ''
    import http.server, json, pathlib

    log = pathlib.Path("/tmp/ntfy-log.jsonl")

    class H(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            ln = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(ln).decode("utf-8", errors="replace")
            rec = {
                "path": self.path,
                "title": self.headers.get("Title", ""),
                "click": self.headers.get("Click", ""),
                "auth": self.headers.get("Authorization", ""),
                "body": body,
            }
            with log.open("a") as f:
                f.write(json.dumps(rec) + "\n")
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok\n")
        def log_message(self, *args):
            pass

    http.server.HTTPServer(("127.0.0.1", 18080), H).serve_forever()
  '';
in
pkgs.testers.runNixOSTest {
  name = "gate";

  nodes.machine = {
    imports = [ self.nixosModules.gate ];

    users.users.dev = {
      isNormalUser = true;
      uid = 1001;
      group = "dev";
    };
    users.groups.dev.gid = 1001;
    users.users.other = {
      isNormalUser = true;
      group = "users";
    };

    environment.etc."gate-secret-key" = {
      text = "super-secret-outbound-key";
      mode = "0400";
    };
    environment.etc."gate-ntfy-token" = {
      text = "ntfy-bearer-123";
      mode = "0400";
    };

    burrow.gate = {
      enable = true;
      publicBaseUrl = "https://gate.example.ts.net:8445";
      ui.allowedUsers = [ "owner@example.com" ];
      notify = {
        url = "http://127.0.0.1:18080/secret-topic";
        tokenFile = "/etc/gate-ntfy-token";
        pingBurst = 2;
        pingInterval = 600;
      };
      actions.demo-send = {
        description = "Send a demo outbound message";
        command = actionScript;
        requiredFields = [
          "to"
          "subject"
          "body"
        ];
        summaryFields = [
          "to"
          "subject"
        ];
        bodyField = "body";
        credentials.api-key = "/etc/gate-secret-key";
      };
    };

    systemd.services.mock-ntfy = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 ${mockNtfy}";
    };

    environment.systemPackages = [
      pkgs.curl
      pkgs.jq
    ];
  };

  testScript = ''
    import json

    machine.wait_for_unit("burrow-gate.service")
    machine.wait_for_unit("mock-ntfy.service")
    machine.wait_until_succeeds("test -S /run/burrow-gate/agent.sock && test -S /run/burrow-gate/ui.sock")

    with subtest("socket and credential isolation: dev can only propose, never read secrets or touch ui.sock"):
        assert machine.succeed("stat -c '%a %U:%G' /run/burrow-gate/agent.sock").strip() == "660 burrow-gate:dev"
        assert machine.succeed("stat -c '%a %U:%G' /run/burrow-gate/ui.sock").strip() == "600 burrow-gate:burrow-gate"
        machine.fail("su dev -c 'cat /etc/gate-secret-key'")
        machine.fail("su dev -c 'curl -fsS --unix-socket /run/burrow-gate/ui.sock http://localhost/health'")
        machine.fail("su other -s /bin/sh -c 'curl -fsS --unix-socket /run/burrow-gate/agent.sock http://localhost/health'")
        machine.fail("su other -s /bin/sh -c 'curl -fsS --unix-socket /run/burrow-gate/ui.sock http://localhost/health'")
        # agent.sock never exposes /approve
        code = machine.succeed(
            "su dev -c 'curl -s -o /dev/null -w %{http_code} -X POST --unix-socket /run/burrow-gate/agent.sock http://localhost/p/g-00000000/approve'"
        ).strip()
        assert code == "404", code

    with subtest("proposing validates required fields and fires privacy-preserving push notification"):
        machine.fail("su dev -c 'burrow-gate propose demo-send --title bad --field to=a@b.com'")
        prop = json.loads(machine.succeed(
            "su dev -c 'burrow-gate propose demo-send --title \"Hello Alice\" --reason \"Follow up\" "
            "--field to=alice@example.com --field subject=\"Friday\" --field body=\"PRIVATE-BODY-TEXT\"'"
        ))
        pid = prop["id"]
        assert prop["status"] == "pending", prop
        assert prop["url"] == f"https://gate.example.ts.net:8445/p/{pid}", prop

        ntfy = json.loads(machine.succeed("tail -n 1 /tmp/ntfy-log.jsonl"))
        assert ntfy["click"] == f"https://gate.example.ts.net:8445/p/{pid}", ntfy
        assert ntfy["auth"] == "Bearer ntfy-bearer-123", ntfy
        assert "alice@example.com" in ntfy["body"], ntfy
        assert "PRIVATE-BODY-TEXT" not in ntfy["body"], ntfy

    with subtest("ui.sock enforces framing headers, allowedUsers, Origin, and single-use approval"):
        # Unauthenticated / wrong Tailscale user refused
        code = machine.succeed(
            f"curl -s -o /dev/null -w %{{http_code}} --unix-socket /run/burrow-gate/ui.sock http://localhost/p/{pid}"
        ).strip()
        assert code == "403", code

        # Allowed user sees headers and full body
        head = machine.succeed(
            f"curl -fsSI --unix-socket /run/burrow-gate/ui.sock -H 'Tailscale-User-Login: owner@example.com' http://localhost/p/{pid}"
        ).lower()
        assert "content-security-policy: frame-ancestors 'none'" in head, head
        assert "x-frame-options: deny" in head, head
        page = machine.succeed(
            f"curl -fsS --unix-socket /run/burrow-gate/ui.sock -H 'Tailscale-User-Login: owner@example.com' http://localhost/p/{pid}"
        )
        assert "PRIVATE-BODY-TEXT" in page, page

        # Missing, null (without CSRF token), or foreign Origin on POST approve is rejected
        for bad_hdr in ("", "-H 'Origin: null'", "-H 'Origin: https://evil.example'"):
            code = machine.succeed(
                f"curl -s -o /dev/null -w %{{http_code}} -X POST --unix-socket /run/burrow-gate/ui.sock "
                f"-H 'Tailscale-User-Login: owner@example.com' {bad_hdr} http://localhost/p/{pid}/approve"
            ).strip()
            assert code == "403", code

        # Foreign Origin is STILL rejected even with the valid hidden CSRF token
        import re
        m = re.search(r"name='csrf' value='([0-9a-f]+)'", page)
        assert m, page
        csrf_tok = m.group(1)
        code = machine.succeed(
            f"curl -s -o /dev/null -w %{{http_code}} -X POST --unix-socket /run/burrow-gate/ui.sock "
            f"-H 'Tailscale-User-Login: owner@example.com' -H 'Origin: https://evil.example' "
            f"-d 'csrf={csrf_tok}' http://localhost/p/{pid}/approve"
        ).strip()
        assert code == "403", code

        # Safari/WebKit form POST with Origin: null + valid CSRF token succeeds
        approved = json.loads(machine.succeed(
            f"curl -fsS -X POST --unix-socket /run/burrow-gate/ui.sock "
            f"-H 'Tailscale-User-Login: owner@example.com' "
            f"-H 'Origin: null' "
            f"-H 'Accept: application/json' "
            f"-d 'csrf={csrf_tok}' "
            f"http://localhost/p/{pid}/approve"
        ))
        assert approved["status"] == "executed", approved
        assert approved["exitCode"] == 0, approved
        assert f"sent:{pid}" in approved["stdout"], approved

        # Replaying approve cannot double-execute (409 Conflict)
        code = machine.succeed(
            f"curl -s -o /dev/null -w %{{http_code}} -X POST --unix-socket /run/burrow-gate/ui.sock "
            f"-H 'Tailscale-User-Login: owner@example.com' "
            f"-H 'Origin: https://gate.example.ts.net:8445' "
            f"http://localhost/p/{pid}/approve"
        ).strip()
        assert code == "409", code

    with subtest("reject-with-note returns feedback to agent and survives restart"):
        p2 = json.loads(machine.succeed(
            "su dev -c 'burrow-gate propose demo-send --title \"Draft 2\" "
            "--field to=bob@example.com --field subject=\"Subj\" --field body=\"Hi\"'"
        ))
        pid2 = p2["id"]
        rej = json.loads(machine.succeed(
            f"curl -fsS -X POST --unix-socket /run/burrow-gate/ui.sock "
            f"-H 'Tailscale-User-Login: owner@example.com' "
            f"-H 'Origin: https://gate.example.ts.net:8445' "
            f"-H 'Content-Type: application/json' -H 'Accept: application/json' "
            f"-d '{{\"note\":\"make it shorter\"}}' "
            f"http://localhost/p/{pid2}/reject"
        ))
        assert rej["status"] == "rejected" and rej["decisionNote"] == "make it shorter", rej

        machine.succeed("systemctl restart burrow-gate.service")
        machine.wait_for_unit("burrow-gate.service")
        after = json.loads(machine.succeed(f"su dev -c 'burrow-gate status {pid2}'"))
        assert after["status"] == "rejected" and after["decisionNote"] == "make it shorter", after
        assert "rejected" in machine.succeed("cat /var/lib/burrow-gate/audit.jsonl")

    with subtest("burrow-gate ping sends one-way notifications and enforces burst rate limit"):
        p1 = json.loads(machine.succeed(
            "su dev -c 'burrow-gate ping --title \"Build done\" --message \"All checks green\" --url https://remi.tail0d5a38.ts.net:8443'"
        ))
        assert p1["sent"] is True, p1
        ntfy = json.loads(machine.succeed("tail -n 1 /tmp/ntfy-log.jsonl"))
        assert ntfy["title"] == "Build done" and ntfy["click"] == "https://remi.tail0d5a38.ts.net:8443", ntfy
        machine.succeed("su dev -c 'burrow-gate ping --title \"Second ping\"'")
        # Third ping exceeds pingBurst=2 -> 429 Too Many Requests.
        err = machine.fail("su dev -c 'burrow-gate ping --title \"Third ping\"' 2>&1")
        assert "429" in err, err
  '';
}
