"""burrow-gate: human-in-the-loop outbound approval broker.

Serves two strictly separated Unix sockets:
- agent.sock (0660 burrow-gate:<user-group>): propose, list, inspect, cancel,
  and discover actions. Exposes NO approve or execute endpoints.
- ui.sock (0600 burrow-gate:burrow-gate, proxied by tailscale serve HTTPS):
  mobile- and desktop-first 1-tap approval UI with strict Origin, CSP
  frame-ancestors 'none', optional Tailscale-User-Login check, and atomic
  single-use approval transitions under kernel flock.

Action commands execute with ONLY their declared systemd LoadCredential files
staged into a private 0700 temp dir and scrubbed environment variables.
"""

import argparse
import asyncio
import fcntl
import grp
import hashlib
import hmac
import html
import json
import os
import pathlib
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

MAX_BODY_BYTES = 512 * 1024
MAX_OUTPUT_BYTES = 16 * 1024


def now_ts() -> int:
    return int(time.time())


def atomic_write_json(path: pathlib.Path, data: dict):
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(f".tmp.{os.getpid()}.{secrets.token_hex(4)}")
    raw = (json.dumps(data, indent=2, sort_keys=True) + "\n").encode("utf-8")
    fd = os.open(str(tmp), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        os.write(fd, raw)
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(str(tmp), str(path))


def append_jsonl(path: pathlib.Path, entry: dict):
    path.parent.mkdir(parents=True, exist_ok=True)
    line = (json.dumps(entry, sort_keys=True) + "\n").encode("utf-8")
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    try:
        os.write(fd, line)
        os.fsync(fd)
    finally:
        os.close(fd)


class Store:
    def __init__(self, state_dir: pathlib.Path):
        self.state_dir = state_dir
        self.proposals_dir = state_dir / "proposals"
        self.proposals_dir.mkdir(parents=True, exist_ok=True)
        self.audit_path = state_dir / "audit.jsonl"
        self.lock_path = state_dir / ".lock"

    def _lock(self):
        fd = os.open(str(self.lock_path), os.O_CREAT | os.O_RDWR, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX)
        return fd

    def _unlock(self, fd: int):
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)

    def _path(self, pid: str) -> pathlib.Path:
        if not pid or any(c not in "abcdefghijklmnopqrstuvwxyz0123456789-" for c in pid):
            raise ValueError("invalid proposal id")
        return self.proposals_dir / f"{pid}.json"

    def _maybe_expire(self, p: dict) -> bool:
        if p.get("status") == "pending" and p.get("expiresAt", 0) > 0 and now_ts() >= p["expiresAt"]:
            p["status"] = "expired"
            p["decidedAt"] = now_ts()
            p["decisionNote"] = "proposal expired before approval"
            atomic_write_json(self._path(p["id"]), p)
            append_jsonl(
                self.audit_path,
                {"ts": now_ts(), "event": "expired", "id": p["id"], "action": p["action"]},
            )
            return True
        return False

    def create(self, action: str, title: str, reason: str, payload: dict, ttl: int) -> dict:
        fd = self._lock()
        try:
            ts = now_ts()
            pid = f"g-{secrets.token_hex(4)}"
            while self._path(pid).exists():
                pid = f"g-{secrets.token_hex(4)}"
            proposal = {
                "id": pid,
                "action": action,
                "title": title,
                "reason": reason,
                "payload": payload,
                "status": "pending",
                "createdAt": ts,
                "expiresAt": ts + ttl if ttl > 0 else 0,
                "decidedAt": None,
                "decidedBy": None,
                "decisionNote": "",
                "executedAt": None,
                "exitCode": None,
                "stdout": "",
                "stderr": "",
            }
            atomic_write_json(self._path(pid), proposal)
            append_jsonl(
                self.audit_path,
                {"ts": ts, "event": "proposed", "id": pid, "action": action, "title": title},
            )
            return proposal
        finally:
            self._unlock(fd)

    def get(self, pid: str):
        fd = self._lock()
        try:
            path = self._path(pid)
            if not path.exists():
                return None
            p = json.loads(path.read_text("utf-8"))
            self._maybe_expire(p)
            return p
        except ValueError:
            return None
        finally:
            self._unlock(fd)

    def list_all(self, status_filter: str = "all", limit: int = 50):
        fd = self._lock()
        try:
            items = []
            for fp in self.proposals_dir.glob("g-*.json"):
                try:
                    p = json.loads(fp.read_text("utf-8"))
                except Exception:
                    continue
                self._maybe_expire(p)
                if status_filter != "all" and p.get("status") != status_filter:
                    continue
                items.append(p)
            items.sort(key=lambda x: x.get("createdAt", 0), reverse=True)
            return items[:limit]
        finally:
            self._unlock(fd)

    def cancel(self, pid: str):
        fd = self._lock()
        try:
            path = self._path(pid)
            if not path.exists():
                return None, "not_found"
            p = json.loads(path.read_text("utf-8"))
            self._maybe_expire(p)
            if p["status"] != "pending":
                return p, "conflict"
            p["status"] = "cancelled"
            p["decidedAt"] = now_ts()
            p["decisionNote"] = "cancelled by agent"
            atomic_write_json(path, p)
            append_jsonl(
                self.audit_path,
                {"ts": now_ts(), "event": "cancelled", "id": pid, "action": p["action"]},
            )
            return p, "ok"
        except ValueError:
            return None, "not_found"
        finally:
            self._unlock(fd)

    def reject(self, pid: str, note: str, actor: str):
        fd = self._lock()
        try:
            path = self._path(pid)
            if not path.exists():
                return None, "not_found"
            p = json.loads(path.read_text("utf-8"))
            self._maybe_expire(p)
            if p["status"] != "pending":
                return p, "conflict"
            p["status"] = "rejected"
            p["decidedAt"] = now_ts()
            p["decidedBy"] = actor
            p["decisionNote"] = note.strip()[:2000]
            atomic_write_json(path, p)
            append_jsonl(
                self.audit_path,
                {
                    "ts": now_ts(),
                    "event": "rejected",
                    "id": pid,
                    "action": p["action"],
                    "actor": actor,
                    "note": p["decisionNote"],
                },
            )
            return p, "ok"
        except ValueError:
            return None, "not_found"
        finally:
            self._unlock(fd)

    def claim_for_execution(self, pid: str, note: str, actor: str):
        fd = self._lock()
        try:
            path = self._path(pid)
            if not path.exists():
                return None, "not_found"
            p = json.loads(path.read_text("utf-8"))
            self._maybe_expire(p)
            if p["status"] != "pending":
                return p, "conflict"
            ts = now_ts()
            p["status"] = "executing"
            p["decidedAt"] = ts
            p["decidedBy"] = actor
            p["decisionNote"] = note.strip()[:2000]
            atomic_write_json(path, p)
            append_jsonl(
                self.audit_path,
                {"ts": ts, "event": "approved", "id": pid, "action": p["action"], "actor": actor},
            )
            return p, "ok"
        except ValueError:
            return None, "not_found"
        finally:
            self._unlock(fd)

    def finish_execution(self, pid: str, exit_code: int, stdout: str, stderr: str):
        fd = self._lock()
        try:
            path = self._path(pid)
            p = json.loads(path.read_text("utf-8"))
            ts = now_ts()
            p["status"] = "executed" if exit_code == 0 else "failed"
            p["executedAt"] = ts
            p["exitCode"] = exit_code
            p["stdout"] = stdout[:MAX_OUTPUT_BYTES]
            p["stderr"] = stderr[:MAX_OUTPUT_BYTES]
            atomic_write_json(path, p)
            append_jsonl(
                self.audit_path,
                {
                    "ts": ts,
                    "event": p["status"],
                    "id": pid,
                    "action": p["action"],
                    "exitCode": exit_code,
                },
            )
            return p
        finally:
            self._unlock(fd)


def http_response(
    status: str,
    content_type: str,
    body: bytes,
    extra_headers: list = None,
) -> bytes:
    hdrs = [
        f"HTTP/1.1 {status}",
        f"Content-Type: {content_type}",
        "Content-Security-Policy: frame-ancestors 'none'",
        "X-Frame-Options: DENY",
        "Referrer-Policy: same-origin",
        "Cache-Control: no-store",
        f"Content-Length: {len(body)}",
        "Connection: close",
    ]
    if extra_headers:
        hdrs.extend(extra_headers)
    return ("\r\n".join(hdrs) + "\r\n\r\n").encode("utf-8") + body


async def read_http_request(reader: asyncio.StreamReader):
    raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=15.0)
    lines = raw.decode("latin1").split("\r\n")
    parts = lines[0].split()
    if len(parts) < 2:
        raise ValueError("malformed request line")
    method, target = parts[0].upper(), parts[1]
    headers = {}
    for line in lines[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    clen = int(headers.get("content-length", "0") or "0")
    if clen < 0 or clen > MAX_BODY_BYTES:
        raise ValueError("body too large")
    body = await asyncio.wait_for(reader.readexactly(clen), timeout=15.0) if clen > 0 else b""
    return method, target, headers, body


STYLE = """
* { box-sizing: border-box; }
body { margin: 0; background: #0f1117; color: #e6e8ee; font-family: system-ui, -apple-system, sans-serif; line-height: 1.45; }
.wrap { max-width: 720px; margin: 0 auto; padding: 14px; }
h1 { font-size: 20px; margin: 0 0 12px; display: flex; justify-content: space-between; align-items: center; }
h2 { font-size: 15px; color: #9aa3b2; margin: 20px 0 8px; text-transform: uppercase; letter-spacing: .04em; }
a { color: #7aa7ff; text-decoration: none; }
.card { background: #181c24; border: 1px solid #2a303d; border-radius: 10px; padding: 14px; margin-bottom: 12px; }
.badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 12px; font-weight: 600; }
.b-pending { background: #4a3710; color: #ffd166; }
.b-executing { background: #1c3554; color: #7cc4ff; }
.b-executed { background: #143d27; color: #6ee7a8; }
.b-rejected { background: #4a1c22; color: #ff8b94; }
.b-failed { background: #5a1818; color: #ff7b7b; }
.b-cancelled, .b-expired { background: #2a2f3a; color: #9aa3b2; }
.meta { font-size: 13px; color: #9aa3b2; margin-top: 4px; }
table.kv { width: 100%; border-collapse: collapse; margin: 10px 0; font-size: 14px; }
table.kv th { text-align: left; color: #9aa3b2; width: 110px; padding: 5px 8px 5px 0; vertical-align: top; font-weight: 500; }
table.kv td { padding: 5px 0; word-break: break-word; }
pre.body { background: #101319; border: 1px solid #262c38; border-radius: 8px; padding: 12px; white-space: pre-wrap; word-break: break-word; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 13.5px; max-height: 55vh; overflow: auto; }
textarea { width: 100%; min-height: 68px; padding: 10px; border-radius: 8px; border: 1px solid #353c4c; background: #101319; color: #fff; font-size: 16px; margin: 10px 0; }
.actions { display: flex; gap: 10px; margin-top: 8px; }
button { flex: 1; padding: 13px 14px; border-radius: 9px; border: 0; font-size: 16px; font-weight: 600; cursor: pointer; }
.approve { background: #1f8b4c; color: #fff; }
.approve:active { background: #18703d; }
.reject { background: #8f2630; color: #fff; }
.reject:active { background: #731d25; }
.empty { color: #8c95a6; padding: 24px; text-align: center; }
"""


def fmt_time(ts) -> str:
    if not ts:
        return "-"
    return time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(ts))


class GateDaemon:
    def __init__(self, config: dict):
        self.cfg = config
        self.store = Store(pathlib.Path(config["stateDir"]))
        self.actions = config["actions"]
        self.origins = set(config["ui"]["origins"])
        self.allowed_users = set(config["ui"].get("allowedUsers") or [])
        self.public_base = (config.get("publicBaseUrl") or "").rstrip("/")
        self.creds_dir = pathlib.Path(os.environ.get("CREDENTIALS_DIRECTORY", ""))
        self.csrf_key = secrets.token_bytes(32)
        notify = config.get("notify") or {}
        self.ping_burst = max(1, int(notify.get("pingBurst", 5)))
        self.ping_interval = max(1, int(notify.get("pingInterval", 60)))
        self.ping_tokens = float(self.ping_burst)
        self.ping_last_refill = time.monotonic()

    def _read_cred(self, name: str):
        if not name or not str(self.creds_dir):
            return None
        p = self.creds_dir / name
        if not p.is_file():
            return None
        return p.read_text("utf-8").strip()

    def _notify_endpoint(self):
        notify = self.cfg.get("notify") or {}
        url = notify.get("url") or ""
        if not url and notify.get("urlCredential"):
            url = self._read_cred(notify["urlCredential"]) or ""
        token = self._read_cred(notify.get("tokenCredential") or "")
        return url, token

    def _allow_ping(self) -> bool:
        now = time.monotonic()
        elapsed = max(0.0, now - self.ping_last_refill)
        self.ping_last_refill = now
        self.ping_tokens = min(float(self.ping_burst), self.ping_tokens + elapsed / float(self.ping_interval))
        if self.ping_tokens < 1.0:
            return False
        self.ping_tokens -= 1.0
        return True

    def send_ntfy(self, title: str, message: str, click_url: str = "", priority: str = "default", tags: str = ""):
        url, token = self._notify_endpoint()
        if not url:
            return False, "notify URL not configured"
        headers = {
            "Title": title[:160],
            "Priority": priority if priority in ("min", "low", "default", "high", "urgent") else "default",
        }
        if tags:
            headers["Tags"] = tags
        if click_url:
            headers["Click"] = click_url[:512]
        if token:
            headers["Authorization"] = f"Bearer {token}"
        req = urllib.request.Request(url, data=message[:1000].encode("utf-8"), headers=headers, method="POST")
        try:
            with urllib.request.urlopen(req, timeout=10) as r:
                r.read(256)
            return True, ""
        except Exception as e:
            return False, str(e)

    def send_push(self, proposal: dict):
        action_cfg = self.actions.get(proposal["action"], {})
        summary_parts = []
        payload = proposal.get("payload") or {}
        for k in action_cfg.get("summaryFields") or []:
            v = payload.get(k)
            if v is not None and v != "":
                if isinstance(v, list):
                    v = ", ".join(str(x) for x in v)
                summary_parts.append(f"{k}: {v}")
        # Privacy: send only action, title, and declared summaryFields — never bodyField.
        body_lines = [proposal["title"]]
        if summary_parts:
            body_lines.append(" | ".join(summary_parts))
        click = f"{self.public_base}/p/{proposal['id']}" if self.public_base else ""
        ok, err = self.send_ntfy(
            f"Approve {proposal['action']}",
            "\n".join(body_lines)[:300],
            click_url=click,
            priority="high",
            tags="lock",
        )
        if not ok and err != "notify URL not configured":
            print(f"burrow-gate: notify failed: {err}", file=sys.stderr, flush=True)

    def execute_action_sync(self, proposal: dict):
        action_name = proposal["action"]
        action_cfg = self.actions[action_name]
        timeout = int(action_cfg.get("timeout", 60))
        tmp_dir = tempfile.mkdtemp(prefix="burrow-gate-exec-")
        os.chmod(tmp_dir, 0o700)
        try:
            staged_creds = pathlib.Path(tmp_dir) / "creds"
            staged_creds.mkdir(mode=0o700)
            for key, cred_name in (action_cfg.get("credentialMap") or {}).items():
                src = self.creds_dir / cred_name
                if src.is_file():
                    dst = staged_creds / key
                    shutil.copyfile(src, dst)
                    os.chmod(dst, 0o400)
            env = {
                "PATH": os.environ.get("PATH", "/run/current-system/sw/bin"),
                "HOME": tmp_dir,
                "TMPDIR": tmp_dir,
                "BURROW_GATE_PROPOSAL_ID": proposal["id"],
                "BURROW_GATE_ACTION": action_name,
                "BURROW_GATE_CREDENTIALS_DIR": str(staged_creds),
            }
            payload_bytes = json.dumps(
                {
                    "id": proposal["id"],
                    "action": action_name,
                    "title": proposal["title"],
                    "reason": proposal["reason"],
                    "payload": proposal["payload"],
                    "decidedBy": proposal.get("decidedBy"),
                    "decisionNote": proposal.get("decisionNote", ""),
                }
            ).encode("utf-8")
            try:
                proc = subprocess.run(
                    [action_cfg["command"]],
                    input=payload_bytes,
                    capture_output=True,
                    env=env,
                    timeout=timeout,
                )
                return (
                    proc.returncode,
                    proc.stdout.decode("utf-8", errors="replace"),
                    proc.stderr.decode("utf-8", errors="replace"),
                )
            except subprocess.TimeoutExpired as e:
                out = (e.stdout or b"").decode("utf-8", errors="replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
                err = (e.stderr or b"").decode("utf-8", errors="replace") if isinstance(e.stderr, bytes) else (e.stderr or "")
                return 124, out, (err + f"\naction timed out after {timeout}s").strip()
            except Exception as e:
                return 127, "", f"failed to run action command: {e}"
        finally:
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def _csrf_token(self, pid: str) -> str:
        return hmac.new(self.csrf_key, pid.encode("utf-8"), hashlib.sha256).hexdigest()

    def _proposal_url(self, pid: str) -> str:
        return f"{self.public_base}/p/{pid}" if self.public_base else f"/p/{pid}"

    async def handle_agent(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            method, target, headers, body = await read_http_request(reader)
        except Exception:
            writer.close()
            return

        parsed = urllib.parse.urlsplit(target)
        path = parsed.path
        qs = urllib.parse.parse_qs(parsed.query)

        def send_json(status: str, obj: dict):
            raw = (json.dumps(obj) + "\n").encode("utf-8")
            writer.write(http_response(status, "application/json", raw))

        try:
            if method == "GET" and path == "/health":
                writer.write(http_response("200 OK", "text/plain; charset=utf-8", b"ok\n"))
            elif method == "GET" and path == "/actions":
                info = {
                    name: {
                        "description": a["description"],
                        "requiredFields": a.get("requiredFields", []),
                        "summaryFields": a.get("summaryFields", []),
                        "bodyField": a.get("bodyField"),
                    }
                    for name, a in self.actions.items()
                }
                send_json("200 OK", {"actions": info})
            elif method == "GET" and path == "/proposals":
                status_filter = qs.get("status", ["all"])[0]
                limit = min(200, max(1, int(qs.get("limit", ["50"])[0])))
                items = self.store.list_all(status_filter, limit)
                for p in items:
                    p["url"] = self._proposal_url(p["id"])
                send_json("200 OK", {"proposals": items})
            elif method == "POST" and path == "/ping":
                try:
                    req = json.loads(body.decode("utf-8"))
                except Exception:
                    send_json("400 Bad Request", {"error": "invalid JSON body"})
                    await writer.drain()
                    return
                title = str(req.get("title") or "").strip()[:160]
                message = str(req.get("message") or title).strip()[:1000]
                click_url = str(req.get("url") or "").strip()[:512]
                priority = str(req.get("priority") or "default").strip()
                if not title:
                    send_json("400 Bad Request", {"error": "title is required"})
                    await writer.drain()
                    return
                if not self._allow_ping():
                    send_json("429 Too Many Requests", {"error": "ping rate limit exceeded"})
                    await writer.drain()
                    return
                ok, err = await asyncio.to_thread(self.send_ntfy, title, message, click_url, priority, "bell")
                append_jsonl(
                    self.store.audit_path,
                    {"ts": now_ts(), "event": "ping", "title": title, "ok": ok},
                )
                if not ok:
                    send_json("502 Bad Gateway", {"error": err})
                else:
                    send_json("200 OK", {"sent": True, "title": title})
            elif method == "POST" and path == "/proposals":
                try:
                    req = json.loads(body.decode("utf-8"))
                except Exception:
                    send_json("400 Bad Request", {"error": "invalid JSON body"})
                    await writer.drain()
                    return
                action = req.get("action", "")
                if action not in self.actions:
                    send_json("400 Bad Request", {"error": f"unknown action: {action!r}"})
                    await writer.drain()
                    return
                payload = req.get("payload")
                if not isinstance(payload, dict):
                    send_json("400 Bad Request", {"error": "payload must be a JSON object"})
                    await writer.drain()
                    return
                action_cfg = self.actions[action]
                missing = [
                    f for f in action_cfg.get("requiredFields", [])
                    if f not in payload or payload[f] in (None, "", [])
                ]
                if missing:
                    send_json("400 Bad Request", {"error": f"missing required fields: {', '.join(missing)}"})
                    await writer.drain()
                    return
                title = str(req.get("title") or f"{action} request").strip()[:200]
                reason = str(req.get("reason") or "").strip()[:2000]
                ttl = int(self.cfg.get("defaultTtl", 86400))
                proposal = self.store.create(action, title, reason, payload, ttl)
                await asyncio.to_thread(self.send_push, proposal)
                proposal["url"] = self._proposal_url(proposal["id"])
                send_json("201 Created", proposal)
            elif method == "GET" and path.startswith("/proposals/"):
                pid = path.split("/", 2)[2]
                p = self.store.get(pid)
                if not p:
                    send_json("404 Not Found", {"error": "proposal not found"})
                else:
                    p["url"] = self._proposal_url(p["id"])
                    send_json("200 OK", p)
            elif method == "POST" and path.startswith("/proposals/") and path.endswith("/cancel"):
                pid = path[len("/proposals/") : -len("/cancel")]
                p, state = self.store.cancel(pid)
                if state == "not_found":
                    send_json("404 Not Found", {"error": "proposal not found"})
                elif state == "conflict":
                    send_json("409 Conflict", {"error": f"proposal is already {p['status']}", "proposal": p})
                else:
                    p["url"] = self._proposal_url(p["id"])
                    send_json("200 OK", p)
            else:
                # Explicitly never exposes /approve or /reject on agent.sock.
                send_json("404 Not Found", {"error": "not found"})
            await writer.drain()
        finally:
            writer.close()

    def _render_index(self) -> bytes:
        pending = self.store.list_all("pending", 50)
        recent = [p for p in self.store.list_all("all", 30) if p["status"] != "pending"][:20]

        def card(p):
            st = html.escape(p["status"])
            return (
                f'<div class="card">'
                f'<a href="/p/{html.escape(p["id"])}"><strong>{html.escape(p["title"])}</strong></a>'
                f' <span class="badge b-{st}">{st}</span>'
                f'<div class="meta">{html.escape(p["action"])} &middot; {html.escape(p["id"])} &middot; {fmt_time(p["createdAt"])}</div>'
                f"</div>"
            )

        pend_html = "".join(card(p) for p in pending) or '<div class="card empty">No pending approvals.</div>'
        rec_html = "".join(card(p) for p in recent) or '<div class="card empty">No recent history.</div>'
        page = (
            f"<!doctype html><html><head><meta charset='utf-8'>"
            f"<meta name='viewport' content='width=device-width,initial-scale=1'>"
            f"<title>burrow-gate approvals</title><style>{STYLE}</style></head><body><div class='wrap'>"
            f"<h1>burrow-gate <span class='badge b-pending'>{len(pending)} pending</span></h1>"
            f"<h2>Pending approval</h2>{pend_html}"
            f"<h2>Recent</h2>{rec_html}"
            f"</div></body></html>"
        )
        return page.encode("utf-8")

    def _render_detail(self, p: dict) -> bytes:
        action_cfg = self.actions.get(p["action"], {})
        payload = p.get("payload") or {}
        body_field = action_cfg.get("bodyField")
        summary_fields = list(action_cfg.get("summaryFields") or [])
        extra_keys = [k for k in payload.keys() if k not in summary_fields and k != body_field]
        rows = []
        for k in summary_fields + extra_keys:
            if k not in payload:
                continue
            v = payload[k]
            if isinstance(v, (dict, list)):
                v_str = json.dumps(v, indent=2)
            else:
                v_str = str(v)
            rows.append(f"<tr><th>{html.escape(str(k))}</th><td>{html.escape(v_str)}</td></tr>")
        kv_html = f"<table class='kv'>{''.join(rows)}</table>" if rows else ""
        body_html = ""
        if body_field and body_field in payload:
            body_html = f"<h2>{html.escape(body_field)}</h2><pre class='body'>{html.escape(str(payload[body_field]))}</pre>"
        reason_html = ""
        if p.get("reason"):
            reason_html = f"<div class='meta'><strong>Reason:</strong> {html.escape(p['reason'])}</div>"

        st = html.escape(p["status"])
        controls = ""
        if p["status"] == "pending":
            pid_e = html.escape(p["id"])
            csrf_e = html.escape(self._csrf_token(p["id"]))
            controls = (
                f"<form method='post' action='/p/{pid_e}/approve'>"
                f"<input type='hidden' name='csrf' value='{csrf_e}'>"
                f"<textarea name='note' placeholder='Optional note (or revision feedback if rejecting)'></textarea>"
                f"<div class='actions'>"
                f"<button class='approve' type='submit'>Approve &amp; Run</button>"
                f"<button class='reject' type='submit' formaction='/p/{pid_e}/reject'>Reject</button>"
                f"</div></form>"
            )
        else:
            out_block = ""
            if p.get("decisionNote"):
                out_block += f"<div class='meta'><strong>Note:</strong> {html.escape(p['decisionNote'])}</div>"
            if p.get("exitCode") is not None:
                out_block += f"<div class='meta'><strong>Exit code:</strong> {p['exitCode']}</div>"
            if p.get("stdout"):
                out_block += f"<h2>Output</h2><pre class='body'>{html.escape(p['stdout'])}</pre>"
            if p.get("stderr"):
                out_block += f"<h2>Errors</h2><pre class='body'>{html.escape(p['stderr'])}</pre>"
            controls = out_block

        desc = html.escape(action_cfg.get("description", ""))
        page = (
            f"<!doctype html><html><head><meta charset='utf-8'>"
            f"<meta name='viewport' content='width=device-width,initial-scale=1'>"
            f"<title>{html.escape(p['title'])} — burrow-gate</title><style>{STYLE}</style></head>"
            f"<body><div class='wrap'>"
            f"<div class='meta'><a href='/'>&larr; All approvals</a></div>"
            f"<div class='card' style='margin-top:10px'>"
            f"<h1>{html.escape(p['title'])} <span class='badge b-{st}'>{st}</span></h1>"
            f"<div class='meta'><strong>{html.escape(p['action'])}</strong>"
            f"{(' — ' + desc) if desc else ''} &middot; {html.escape(p['id'])} &middot; {fmt_time(p['createdAt'])}</div>"
            f"{reason_html}{kv_html}{body_html}{controls}"
            f"</div></div></body></html>"
        )
        return page.encode("utf-8")

    async def handle_ui(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            method, target, headers, body = await read_http_request(reader)
        except Exception:
            writer.close()
            return

        parsed = urllib.parse.urlsplit(target)
        path = parsed.path

        try:
            if method in ("GET", "HEAD") and path == "/health":
                b = b"ok\n"
                writer.write(http_response("200 OK", "text/plain; charset=utf-8", b if method == "GET" else b""))
                await writer.drain()
                return

            if self.allowed_users:
                actor = headers.get("tailscale-user-login", "")
                if actor not in self.allowed_users:
                    writer.write(http_response("403 Forbidden", "text/plain; charset=utf-8", b"Forbidden user\n"))
                    await writer.drain()
                    return
            else:
                actor = headers.get("tailscale-user-login", "owner")

            if method in ("GET", "HEAD") and path == "/":
                page = self._render_index()
                writer.write(http_response("200 OK", "text/html; charset=utf-8", page if method == "GET" else b""))
            elif method in ("GET", "HEAD") and path.startswith("/p/"):
                pid = path[len("/p/") :].strip("/")
                p = self.store.get(pid)
                if not p:
                    writer.write(http_response("404 Not Found", "text/plain; charset=utf-8", b"Not Found\n"))
                else:
                    page = self._render_detail(p)
                    writer.write(http_response("200 OK", "text/html; charset=utf-8", page if method == "GET" else b""))
            elif method == "POST" and path.startswith("/p/") and (path.endswith("/approve") or path.endswith("/reject")):
                is_approve = path.endswith("/approve")
                suffix = "/approve" if is_approve else "/reject"
                pid = path[len("/p/") : -len(suffix)]
                ctype = headers.get("content-type", "")
                note = ""
                form_csrf = ""
                if "application/json" in ctype:
                    try:
                        parsed_body = json.loads(body.decode("utf-8"))
                        note = str(parsed_body.get("note", ""))
                        form_csrf = str(parsed_body.get("csrf", ""))
                    except Exception:
                        note = ""
                else:
                    form = urllib.parse.parse_qs(body.decode("utf-8", errors="replace"))
                    note = form.get("note", [""])[0]
                    form_csrf = form.get("csrf", [""])[0]

                origin = headers.get("origin", "").strip()
                if origin and origin != "null":
                    if origin not in self.origins:
                        writer.write(http_response("403 Forbidden", "text/plain; charset=utf-8", b"Forbidden origin\n"))
                        await writer.drain()
                        return
                else:
                    # Safari/WebKit may send `Origin: null` or omit `Origin` on
                    # same-origin HTML form POSTs; require our HMAC form token.
                    expected_csrf = self._csrf_token(pid)
                    if not form_csrf or not hmac.compare_digest(form_csrf, expected_csrf):
                        writer.write(http_response("403 Forbidden", "text/plain; charset=utf-8", b"Forbidden origin\n"))
                        await writer.drain()
                        return

                if is_approve:
                    p, state = self.store.claim_for_execution(pid, note, actor)
                    if state == "not_found":
                        writer.write(http_response("404 Not Found", "text/plain; charset=utf-8", b"Not Found\n"))
                        await writer.drain()
                        return
                    if state == "conflict":
                        writer.write(http_response("409 Conflict", "text/plain; charset=utf-8", f"Already {p['status']}\n".encode()))
                        await writer.drain()
                        return
                    rc, out, err = await asyncio.to_thread(self.execute_action_sync, p)
                    p = self.store.finish_execution(pid, rc, out, err)
                else:
                    p, state = self.store.reject(pid, note, actor)
                    if state == "not_found":
                        writer.write(http_response("404 Not Found", "text/plain; charset=utf-8", b"Not Found\n"))
                        await writer.drain()
                        return
                    if state == "conflict":
                        writer.write(http_response("409 Conflict", "text/plain; charset=utf-8", f"Already {p['status']}\n".encode()))
                        await writer.drain()
                        return

                if "application/json" in headers.get("accept", "") or "application/json" in ctype:
                    raw = (json.dumps(p) + "\n").encode("utf-8")
                    writer.write(http_response("200 OK", "application/json", raw))
                else:
                    writer.write(http_response("303 See Other", "text/plain; charset=utf-8", b"", [f"Location: /p/{pid}"]))
            else:
                writer.write(http_response("404 Not Found", "text/plain; charset=utf-8", b"Not Found\n"))
            await writer.drain()
        finally:
            writer.close()


async def run_daemon(config_path: str):
    cfg = json.loads(pathlib.Path(config_path).read_text("utf-8"))
    daemon = GateDaemon(cfg)

    agent_sock = cfg["agentSocket"]
    ui_sock = cfg["ui"]["socketPath"]
    user_group = cfg["agentGroup"]

    for s in (agent_sock, ui_sock):
        try:
            os.unlink(s)
        except FileNotFoundError:
            pass

    old_umask = os.umask(0o117)
    try:
        agent_srv = await asyncio.start_unix_server(daemon.handle_agent, path=agent_sock, limit=MAX_BODY_BYTES)
    finally:
        os.umask(old_umask)
    gid = grp.getgrnam(user_group).gr_gid
    os.chown(agent_sock, -1, gid)
    os.chmod(agent_sock, 0o660)

    old_umask = os.umask(0o177)
    try:
        ui_srv = await asyncio.start_unix_server(daemon.handle_ui, path=ui_sock, limit=MAX_BODY_BYTES)
    finally:
        os.umask(old_umask)
    os.chmod(ui_sock, 0o600)

    notify_sock = os.environ.get("NOTIFY_SOCKET")
    if notify_sock:
        addr = "\0" + notify_sock[1:] if notify_sock.startswith("@") else notify_sock
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as ns:
            ns.sendto(b"READY=1", addr)

    stop_ev = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, stop_ev.set)

    try:
        await stop_ev.wait()
    finally:
        for srv in (agent_srv, ui_srv):
            srv.close()
            await srv.wait_closed()
        for s in (agent_sock, ui_sock):
            try:
                os.unlink(s)
            except FileNotFoundError:
                pass


def main():
    p = argparse.ArgumentParser(description="burrow-gate daemon")
    p.add_argument("--config", required=True)
    args = p.parse_args()
    asyncio.run(run_daemon(args.config))


if __name__ == "__main__":
    main()
