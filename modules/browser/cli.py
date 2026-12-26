"""Zero-idle-token CLI for driving burrow.browser over CDP.

Auto-wakes burrow-browser.service on demand (except `status` and `stop`),
keeps default/relative screenshot paths confined to $XDG_RUNTIME_DIR/burrow-browser,
and uses only Python stdlib.
"""

import argparse
import base64
import json
import os
import pathlib
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

CDP_PORT = int(os.environ.get("BURROW_BROWSER_CDP_PORT", "9222"))
BROWSER_UNIT = os.environ.get("BURROW_BROWSER_UNIT", "burrow-browser.service")
SYSTEMCTL = os.environ.get("BURROW_BROWSER_SYSTEMCTL", "systemctl")
CHROME_BIN = os.environ.get("BURROW_BROWSER_CHROME", "")
SH_BIN = os.environ.get("BURROW_BROWSER_SH", "/bin/sh")


def http_json(path: str, method: str = "GET", timeout: float = 5.0):
    req = urllib.request.Request(f"http://127.0.0.1:{CDP_PORT}{path}", method=method)
    with urllib.request.urlopen(req, timeout=timeout) as r:
        body = r.read().decode("utf-8", errors="replace")
        return json.loads(body) if body.strip().startswith(("{", "[")) else body


def cdp_is_up() -> bool:
    try:
        http_json("/json/version", timeout=1.5)
        return True
    except Exception:
        return False


def ensure_awake(timeout: float = 60.0):
    if cdp_is_up():
        return
    res = subprocess.run(
        [SYSTEMCTL, "start", "--no-ask-password", BROWSER_UNIT],
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        sys.exit(f"burrow-browser: failed to start {BROWSER_UNIT}: {res.stderr.strip()}")
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if cdp_is_up():
            return
        time.sleep(0.2)
    sys.exit("burrow-browser: timed out waiting for DevTools")


def list_pages():
    return [t for t in http_json("/json/list") if t.get("type") == "page"]


def pick_page(tab_id: str = ""):
    pages = list_pages()
    if not pages:
        http_json("/json/new?about:blank", method="PUT")
        pages = list_pages()
    if tab_id:
        for p in pages:
            if p["id"] == tab_id or p["id"].startswith(tab_id):
                return p
        sys.exit(f"burrow-browser: no tab matching {tab_id!r}")
    for p in pages:
        if p.get("webSocketDebuggerUrl"):
            return p
    return pages[0]


class CdpClient:
    def __init__(self, ws_url: str, timeout: float = 30.0):
        parsed = urllib.parse.urlparse(ws_url)
        if parsed.hostname not in ("127.0.0.1", "localhost") or parsed.port != CDP_PORT:
            raise RuntimeError(f"unexpected DevTools URL: {ws_url}")
        self.sock = socket.create_connection(("127.0.0.1", CDP_PORT), timeout=timeout)
        self.sock.settimeout(timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{CDP_PORT}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.sock.sendall(req.encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise RuntimeError("closed during CDP handshake")
            buf += chunk
        head, _, rest = buf.partition(b"\r\n\r\n")
        if b" 101 " not in head:
            raise RuntimeError(f"CDP handshake failed: {head.splitlines()[:1]}")
        self.buf = bytearray(rest)
        self.next_id = 0

    def _read_exact(self, n: int) -> bytes:
        while len(self.buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self.buf)))
            if not chunk:
                raise RuntimeError("CDP socket closed")
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def _read_msg(self):
        chunks = []
        while True:
            hdr = self._read_exact(2)
            fin = (hdr[0] & 0x80) != 0
            op = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._read_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._read_exact(8))[0]
            mask = self._read_exact(4) if masked else b""
            payload = self._read_exact(length)
            if masked:
                payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            if op == 9:
                self._send_frame(payload, opcode=10)
                continue
            if op == 8:
                raise RuntimeError("CDP closed by peer")
            chunks.append(payload)
            if fin:
                return json.loads(b"".join(chunks).decode())

    def _send_frame(self, payload: bytes, opcode: int = 1):
        out = bytearray([0x80 | opcode])
        n = len(payload)
        if n < 126:
            out.append(0x80 | n)
        elif n < 65536:
            out.append(0x80 | 126)
            out.extend(struct.pack("!H", n))
        else:
            out.append(0x80 | 127)
            out.extend(struct.pack("!Q", n))
        key = os.urandom(4)
        out.extend(key)
        out.extend(bytes(b ^ key[i % 4] for i, b in enumerate(payload)))
        self.sock.sendall(out)

    def call(self, method: str, params=None):
        self.next_id += 1
        cid = self.next_id
        self._send_frame(json.dumps({"id": cid, "method": method, "params": params or {}}).encode())
        while True:
            msg = self._read_msg()
            if msg.get("id") == cid:
                if "error" in msg:
                    raise RuntimeError(f"CDP {method}: {msg['error']}")
                return msg.get("result", {})

    def eval_js(self, expression: str):
        res = self.call(
            "Runtime.evaluate",
            {
                "expression": expression,
                "returnByValue": True,
                "awaitPromise": True,
            },
        )
        if "exceptionDetails" in res:
            raise RuntimeError(json.dumps(res["exceptionDetails"]))
        return res.get("result", {}).get("value")

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass


def safe_output_path(raw: str, default_name: str) -> pathlib.Path:
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if not runtime:
        sys.exit("burrow-browser: XDG_RUNTIME_DIR is not set")
    base = pathlib.Path(runtime) / "burrow-browser"
    base.mkdir(parents=True, exist_ok=True)
    if not raw:
        return base / default_name
    p = pathlib.Path(raw)
    if p.is_absolute():
        p.parent.mkdir(parents=True, exist_ok=True)
        return p
    resolved = (base / p).resolve()
    base_resolved = base.resolve()
    if base_resolved != resolved and base_resolved not in resolved.parents:
        sys.exit(f"burrow-browser: relative path escapes runtime dir: {raw}")
    resolved.parent.mkdir(parents=True, exist_ok=True)
    return resolved


SNAPSHOT_JS = r"""(() => {
  const sel = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="textbox"]';
  const items = [];
  for (const el of document.querySelectorAll(sel)) {
    const r = el.getBoundingClientRect();
    if (r.width === 0 && r.height === 0) continue;
    const text = (el.innerText || el.value || el.getAttribute('aria-label') || el.placeholder || '').trim().slice(0, 120);
    let hint = el.tagName.toLowerCase();
    if (el.id) hint += '#' + el.id;
    else if (el.name) hint += `[name="${el.name}"]`;
    else if (el.getAttribute('aria-label')) hint += `[aria-label="${el.getAttribute('aria-label')}"]`;
    items.push({
      tag: el.tagName.toLowerCase(),
      type: el.type || undefined,
      role: el.getAttribute('role') || undefined,
      text: text || undefined,
      href: el.href || undefined,
      selector: hint,
    });
    if (items.length >= 120) break;
  }
  return {
    title: document.title,
    url: location.href,
    interactive: items,
    text: (document.body ? document.body.innerText : '').trim().slice(0, 16000),
  };
})()"""


def resolve_chrome(explicit: str = "") -> str:
    candidate = explicit or CHROME_BIN
    if not candidate:
        raise RuntimeError("no Chromium/Chrome binary configured (set BURROW_BROWSER_CHROME or --chrome)")
    return candidate


def kill_proc_group(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError):
        try:
            proc.kill()
        except OSError:
            pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


def run_selftest(chrome: str = "", timeout: float = 20.0) -> dict:
    """Exercise rendering (2 animation frames) and trusted mouse input in an
    isolated headless browser over Chromium's `--remote-debugging-pipe`
    (fds 3/4, NUL-delimited JSON). Opens no TCP port and never wakes or touches
    the persistent signed-in profile.
    """
    binary = resolve_chrome(chrome)
    started = time.monotonic()
    deadline = started + timeout

    gpu_args = ["--disable-gpu"]
    if os.path.exists("/dev/dri/renderD128") and os.path.isdir("/run/opengl-driver/lib/dri"):
        gpu_args = [
            "--use-gl=angle",
            "--use-angle=gl-egl",
            "--enable-webgl",
            "--ignore-gpu-blocklist",
        ]

    with tempfile.TemporaryDirectory(prefix="burrow-browser-selftest-") as tmpdir, tempfile.TemporaryFile() as log:
        cmd = [
            binary,
            "--headless=new",
            "--ozone-platform=headless",
            *gpu_args,
            f"--user-data-dir={tmpdir}",
            "--remote-debugging-pipe",
            "--password-store=basic",
            "--no-first-run",
            "--no-default-browser-check",
            "--window-size=640,480",
            "about:blank",
        ]
        launch = [SH_BIN, "-c", 'exec "$@" 3<&0 4>&1 </dev/null >/dev/null', "sh", *cmd]
        with subprocess.Popen(
            launch,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=log,
            start_new_session=True,
        ) as browser:
            assert browser.stdin is not None and browser.stdout is not None
            session: dict = {}
            pending = b""
            seq = 0

            def call(method: str, **params) -> dict:
                nonlocal pending, seq
                seq += 1
                msg = {"id": seq, "method": method, "params": params, **session}
                browser.stdin.write(json.dumps(msg).encode() + b"\0")
                browser.stdin.flush()
                while True:
                    while b"\0" not in pending:
                        left = deadline - time.monotonic()
                        if left <= 0 or not select.select([browser.stdout], [], [], left)[0]:
                            raise TimeoutError(f"timed out waiting for {method}")
                        chunk = os.read(browser.stdout.fileno(), 65536)
                        if not chunk:
                            raise BrokenPipeError("browser exited before replying")
                        pending += chunk
                    line, _, pending = pending.partition(b"\0")
                    reply = json.loads(line.decode("utf-8", errors="replace"))
                    if reply.get("id") == seq:
                        if "error" in reply:
                            raise RuntimeError(f"CDP {method}: {reply['error']}")
                        return reply.get("result", {})

            try:
                target = call("Target.createTarget", url="about:blank")
                attached = call("Target.attachToTarget", targetId=target["targetId"], flatten=True)
                session["sessionId"] = attached["sessionId"]
                ready = call(
                    "Runtime.evaluate",
                    awaitPromise=True,
                    returnByValue=True,
                    expression="""
                    new Promise(resolve => {
                        document.body.innerHTML = '<button style="position:fixed;left:0;top:0;width:120px;height:60px">Click</button>';
                        document.querySelector('button').onclick = e => { if (e.isTrusted) document.title = 'ok'; };
                        requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)));
                        setTimeout(() => resolve(false), 3000);
                    })""",
                )
                if not ready.get("result", {}).get("value"):
                    raise RuntimeError("fewer than two animation frames in 3s")
                for event in ("mousePressed", "mouseReleased"):
                    call("Input.dispatchMouseEvent", type=event, x=50, y=30, button="left", clickCount=1)
                title = call("Runtime.evaluate", returnByValue=True, expression="document.title")
                if title.get("result", {}).get("value") != "ok":
                    raise RuntimeError("button did not receive trusted click")
                session.clear()
                call("Browser.close")
                rc = browser.wait(timeout=max(0.5, min(3.0, deadline - time.monotonic())))
                if rc != 0:
                    raise RuntimeError(f"browser exited with status {rc}")
                return {
                    "ok": True,
                    "chrome": binary,
                    "elapsedMs": int((time.monotonic() - started) * 1000),
                }
            except BrokenPipeError:
                log.seek(0)
                lines = [ln.strip() for ln in log.read().decode("utf-8", errors="replace").splitlines() if ln.strip()]
                detail = lines[-1][:200] if lines else "browser exited unexpectedly"
                raise RuntimeError(detail) from None
            finally:
                if browser.poll() is None:
                    kill_proc_group(browser)


def main():
    p = argparse.ArgumentParser(prog="burrow-browser", description="Drive the signed-in burrow browser")
    sub = p.add_subparsers(dest="cmd", required=True)

    s = sub.add_parser("status", help="Show browser state without waking it")
    s.add_argument("--json", action="store_true")

    sub.add_parser("wake", help="Start burrow-browser.service and wait for DevTools")
    sub.add_parser("stop", help="Stop burrow-browser.service cleanly (flushing cookies)")

    st = sub.add_parser("selftest", help="Run an isolated CDP-pipe render and trusted-click check without waking the signed-in browser")
    st.add_argument("--json", action="store_true")
    st.add_argument("--chrome", default="", help="Override Chromium binary path")
    st.add_argument("--timeout", type=float, default=20.0)

    t = sub.add_parser("tabs", help="List open tabs")
    t.add_argument("--json", action="store_true")

    o = sub.add_parser("open", help="Open or navigate to a URL")
    o.add_argument("url")
    o.add_argument("--new", action="store_true", help="Open in a new tab")
    o.add_argument("--tab", default="")

    tx = sub.add_parser("text", help="Print visible page text")
    tx.add_argument("--tab", default="")
    tx.add_argument("--max-chars", type=int, default=20000)

    sn = sub.add_parser("snapshot", help="Print compact page title, interactive controls, and text")
    sn.add_argument("--tab", default="")

    ev = sub.add_parser("eval", help="Evaluate a JS expression in the page")
    ev.add_argument("expression")
    ev.add_argument("--tab", default="")

    sc = sub.add_parser("screenshot", help="Save a PNG screenshot (defaults into XDG_RUNTIME_DIR/burrow-browser)")
    sc.add_argument("path", nargs="?", default="")
    sc.add_argument("--tab", default="")

    cl = sub.add_parser("click", help="Click the first element matching a CSS selector")
    cl.add_argument("selector")
    cl.add_argument("--tab", default="")

    ty = sub.add_parser("type", help="Focus a CSS selector and type text into it")
    ty.add_argument("selector")
    ty.add_argument("text")
    ty.add_argument("--clear", action="store_true")
    ty.add_argument("--tab", default="")

    args = p.parse_args()

    if args.cmd == "status":
        up = cdp_is_up()
        pages = list_pages() if up else []
        info = {
            "state": "running" if up else "asleep",
            "cdpPort": CDP_PORT,
            "tabs": [{"id": x["id"], "title": x.get("title", ""), "url": x.get("url", "")} for x in pages],
        }
        if args.json:
            print(json.dumps(info, indent=2))
        else:
            print(f"state: {info['state']} ({len(pages)} tab(s))")
            for x in info["tabs"]:
                print(f"  {x['id'][:8]}  {x['title'] or '(untitled)'}  {x['url']}")
        return

    if args.cmd == "stop":
        res = subprocess.run([SYSTEMCTL, "stop", "--no-ask-password", BROWSER_UNIT], capture_output=True, text=True)
        if res.returncode != 0:
            sys.exit(f"burrow-browser: failed to stop {BROWSER_UNIT}: {res.stderr.strip()}")
        print("stopped")
        return

    if args.cmd == "selftest":
        try:
            res = run_selftest(chrome=args.chrome, timeout=args.timeout)
        except Exception as exc:
            if args.json:
                print(json.dumps({"ok": False, "error": str(exc)}, indent=2))
            else:
                print(f"burrow-browser selftest failed: {exc}", file=sys.stderr)
            sys.exit(1)
        if args.json:
            print(json.dumps(res, indent=2))
        else:
            print(f"ok ({res['elapsedMs']}ms)")
        return

    ensure_awake()
    if args.cmd == "wake":
        print("running")
        return

    if args.cmd == "tabs":
        pages = [{"id": x["id"], "title": x.get("title", ""), "url": x.get("url", "")} for x in list_pages()]
        if args.json:
            print(json.dumps(pages, indent=2))
        else:
            for x in pages:
                print(f"{x['id'][:8]}  {x['title'] or '(untitled)'}  {x['url']}")
        return

    if args.cmd == "open":
        if args.new:
            created = http_json(f"/json/new?{urllib.parse.quote(args.url, safe='')}", method="PUT")
            page = created if isinstance(created, dict) else pick_page()
        else:
            page = pick_page(args.tab)
        cdp = CdpClient(page["webSocketDebuggerUrl"])
        try:
            cdp.call("Page.enable")
            if not args.new:
                cdp.call("Page.navigate", {"url": args.url})
            deadline = time.monotonic() + 20.0
            while time.monotonic() < deadline:
                state = cdp.eval_js("document.readyState")
                if state in ("interactive", "complete"):
                    break
                time.sleep(0.15)
            title = cdp.eval_js("document.title")
            url = cdp.eval_js("location.href")
            print(json.dumps({"id": page["id"], "title": title, "url": url}))
        finally:
            cdp.close()
        return

    page = pick_page(getattr(args, "tab", ""))
    cdp = CdpClient(page["webSocketDebuggerUrl"])
    try:
        if args.cmd == "text":
            text = cdp.eval_js(f"(document.body ? document.body.innerText : '').trim().slice(0, {args.max_chars})")
            print(text or "")
        elif args.cmd == "snapshot":
            snap = cdp.eval_js(SNAPSHOT_JS)
            print(json.dumps(snap, indent=2))
        elif args.cmd == "eval":
            val = cdp.eval_js(args.expression)
            print(json.dumps(val, indent=2))
        elif args.cmd == "screenshot":
            res = cdp.call("Page.captureScreenshot", {"format": "png"})
            out = safe_output_path(args.path, f"shot-{int(time.time())}.png")
            out.write_bytes(base64.b64decode(res["data"]))
            print(str(out))
        elif args.cmd == "click":
            ok = cdp.eval_js(
                f"(() => {{ const el = document.querySelector({json.dumps(args.selector)});"
                " if (!el) return false; el.scrollIntoView({block:'center'}); el.click(); return true; })()"
            )
            if not ok:
                sys.exit(f"burrow-browser: selector not found: {args.selector}")
            print("ok")
        elif args.cmd == "type":
            clear_js = "el.value = '';" if args.clear else ""
            ok = cdp.eval_js(
                f"(() => {{ const el = document.querySelector({json.dumps(args.selector)});"
                f" if (!el) return false; el.focus(); {clear_js} return true; }})()"
            )
            if not ok:
                sys.exit(f"burrow-browser: selector not found: {args.selector}")
            cdp.call("Input.insertText", {"text": args.text})
            print("ok")
    finally:
        cdp.close()


if __name__ == "__main__":
    main()
