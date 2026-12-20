"""CLI client for burrow-gate (talks strictly to agent.sock)."""

import argparse
import http.client
import json
import os
import socket
import sys
import time
import urllib.parse

AGENT_SOCKET = os.environ.get("BURROW_GATE_SOCKET", "/run/burrow-gate/agent.sock")


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, sock_path: str, timeout: float = 30.0):
        super().__init__("localhost", timeout=timeout)
        self.sock_path = sock_path

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.sock_path)


def request_json(method: str, path: str, body=None):
    conn = UnixHTTPConnection(AGENT_SOCKET)
    headers = {"Accept": "application/json"}
    raw = None
    if body is not None:
        raw = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = "application/json"
    try:
        conn.request(method, path, body=raw, headers=headers)
        resp = conn.getresponse()
        data = resp.read().decode("utf-8", errors="replace")
    except OSError as e:
        sys.exit(f"burrow-gate: cannot reach {AGENT_SOCKET}: {e}")
    finally:
        conn.close()
    try:
        parsed = json.loads(data) if data.strip() else {}
    except Exception:
        parsed = {"raw": data}
    if resp.status >= 400:
        msg = parsed.get("error", data.strip()) if isinstance(parsed, dict) else data.strip()
        sys.exit(f"burrow-gate: HTTP {resp.status}: {msg}")
    return parsed


def main():
    p = argparse.ArgumentParser(prog="burrow-gate", description="Propose and track human-gated outbound actions")
    sub = p.add_subparsers(dest="cmd", required=True)

    sub.add_parser("actions", help="List available gated actions and their required fields")

    pr = sub.add_parser("propose", help="Submit an outbound action for human approval")
    pr.add_argument("action", help="Registered gated action name")
    pr.add_argument("--title", required=True, help="Short human-readable title shown in push and approval card")
    pr.add_argument("--reason", default="", help="Why this action is being requested")
    pr.add_argument("--json", dest="json_payload", default="", help="JSON object payload")
    pr.add_argument("--stdin", action="store_true", help="Read JSON object payload from stdin")
    pr.add_argument("--field", action="append", default=[], help="Set payload key=value (repeatable)")
    pr.add_argument("--wait", action="store_true", help="Wait until the owner approves, rejects, or timeout elapses")
    pr.add_argument("--timeout", type=int, default=600, help="Wait timeout in seconds (default 600)")

    st = sub.add_parser("status", help="Inspect one proposal by ID")
    st.add_argument("id")

    ls = sub.add_parser("list", help="List proposals")
    ls.add_argument("--status", default="pending", choices=["pending", "all", "executed", "rejected", "failed", "cancelled", "expired"])
    ls.add_argument("--limit", type=int, default=50)

    cn = sub.add_parser("cancel", help="Cancel a pending proposal")
    cn.add_argument("id")

    pg = sub.add_parser("ping", help="Send a one-way rate-limited notification to the owner's phone")
    pg.add_argument("--title", required=True, help="Notification title")
    pg.add_argument("--message", default="", help="Short notification body")
    pg.add_argument("--url", default="", help="Optional click-through URL (e.g. T3 Code thread link)")
    pg.add_argument("--priority", default="default", choices=["min", "low", "default", "high", "urgent"])

    args = p.parse_args()

    if args.cmd == "actions":
        print(json.dumps(request_json("GET", "/actions"), indent=2))
        return

    if args.cmd == "status":
        print(json.dumps(request_json("GET", f"/proposals/{urllib.parse.quote(args.id)}"), indent=2))
        return

    if args.cmd == "list":
        res = request_json("GET", f"/proposals?status={args.status}&limit={args.limit}")
        print(json.dumps(res, indent=2))
        return

    if args.cmd == "cancel":
        print(json.dumps(request_json("POST", f"/proposals/{urllib.parse.quote(args.id)}/cancel"), indent=2))
        return

    if args.cmd == "ping":
        res = request_json(
            "POST",
            "/ping",
            {
                "title": args.title,
                "message": args.message or args.title,
                "url": args.url,
                "priority": args.priority,
            },
        )
        print(json.dumps(res, indent=2))
        return

    if args.cmd == "propose":
        payload = {}
        if args.stdin:
            payload = json.loads(sys.stdin.read())
        elif args.json_payload:
            payload = json.loads(args.json_payload)
        if not isinstance(payload, dict):
            sys.exit("burrow-gate: payload must be a JSON object")
        for item in args.field:
            if "=" not in item:
                sys.exit(f"burrow-gate: --field expects key=value, got {item!r}")
            k, v = item.split("=", 1)
            payload[k] = v
        prop = request_json(
            "POST",
            "/proposals",
            {"action": args.action, "title": args.title, "reason": args.reason, "payload": payload},
        )
        if not args.wait:
            print(json.dumps(prop, indent=2))
            return

        pid = prop["id"]
        print(
            f"burrow-gate: waiting for approval on {pid} ({prop.get('url', '')})",
            file=sys.stderr,
            flush=True,
        )
        deadline = time.monotonic() + args.timeout
        while time.monotonic() < deadline:
            cur = request_json("GET", f"/proposals/{urllib.parse.quote(pid)}")
            status = cur.get("status")
            if status not in ("pending", "executing"):
                print(json.dumps(cur, indent=2))
                if status == "executed":
                    sys.exit(0)
                if status == "rejected":
                    sys.exit(3)
                if status == "failed":
                    sys.exit(1)
                sys.exit(4)
            time.sleep(1.0)
        cur = request_json("GET", f"/proposals/{urllib.parse.quote(pid)}")
        print(json.dumps(cur, indent=2))
        sys.exit(4)


if __name__ == "__main__":
    main()
