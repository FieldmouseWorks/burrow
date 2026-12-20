"""Mobile- and desktop-friendly CDP screencast viewer for burrow.browser.

Pure Python stdlib HTTP + RFC6455 WebSocket server that:
- enforces strict Origin checks on /ws and frame-ancestors 'none' on all pages,
- listens on TCP (guarded by nftables) and optionally a Unix socket (for
  tailscale serve HTTPS),
- wakes burrow-browser.service on demand via systemd/polkit when a viewer opens,
- gracefully stops burrow-browser.service (running Browser.close to flush
  cookies) after --idle-timeout seconds with no viewer or CDP clients,
- never logs URLs, keystrokes, text inputs, or page contents.
"""

import argparse
import asyncio
import base64
import hashlib
import json
import os
import signal
import socket
import struct
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

HTML = """<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no">
<title>burrow browser</title>
<style>
  * { box-sizing: border-box; }
  html, body { margin: 0; height: 100%; background: #111318; color: #e6e8ee; font-family: system-ui, -apple-system, sans-serif; }
  body { display: flex; flex-direction: column; height: 100dvh; overflow: hidden; }
  .bar { display: flex; gap: 6px; padding: 6px 8px; background: #1a1d24; border-bottom: 1px solid #2b303b; align-items: center; flex-wrap: wrap; }
  #tabs { gap: 4px; overflow-x: auto; flex-wrap: nowrap; scrollbar-width: thin; }
  .tab { display: inline-flex; align-items: center; gap: 6px; padding: 5px 10px; border-radius: 6px; border: 1px solid #2e3440; background: #222630; color: #c7ccd8; font-size: 13px; max-width: 220px; cursor: pointer; flex-shrink: 0; }
  .tab.active { background: #304260; border-color: #4f74b0; color: #fff; }
  .tab span { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .tab button { all: unset; padding: 0 3px; color: #9aa3b2; font-weight: bold; }
  .tab button:hover { color: #fff; }
  input[type="text"], input[type="url"] { flex: 1; min-width: 140px; padding: 7px 9px; border-radius: 6px; border: 1px solid #353b48; background: #111318; color: #fff; font-size: 16px; }
  button.btn { padding: 7px 10px; border-radius: 6px; border: 1px solid #353b48; background: #262b36; color: #e6e8ee; font-size: 13px; cursor: pointer; white-space: nowrap; }
  button.btn:active { background: #364054; }
  #stage { flex: 1; display: flex; align-items: center; justify-content: center; overflow: auto; padding: 4px; background: #0c0e12; }
  canvas { max-width: 100%; max-height: 100%; background: #fff; touch-action: none; cursor: pointer; box-shadow: 0 2px 16px rgba(0,0,0,.45); }
  #status { font-size: 12px; color: #9aa3b2; margin-left: auto; white-space: nowrap; }
</style>
</head>
<body>
<div class="bar" id="tabs">
  <button class="btn" id="newTabBtn" title="New tab">+</button>
  <span id="status">connecting...</span>
</div>
<div class="bar">
  <button class="btn" id="backBtn" title="Back">&#8592;</button>
  <button class="btn" id="fwdBtn" title="Forward">&#8594;</button>
  <button class="btn" id="reloadBtn" title="Reload">&#8635;</button>
  <input id="urlInput" type="url" placeholder="https://..." autocomplete="off" autocapitalize="none" spellcheck="false">
  <button class="btn" id="goBtn">Go</button>
  <button class="btn" id="vpBtn" title="Toggle desktop/phone viewport">1280&times;800</button>
</div>
<div class="bar">
  <input id="txtInput" type="text" placeholder="Type/paste into focused field (mobile-safe)" autocomplete="off">
  <button class="btn" id="typeBtn">Type</button>
  <button class="btn" id="pasteBtn">Paste</button>
  <button class="btn" id="enterBtn">Enter</button>
  <button class="btn" id="bsBtn">Bksp</button>
  <button class="btn" id="tabBtn">Tab</button>
</div>
<div id="stage"><canvas id="c" width="1280" height="800" tabindex="0"></canvas></div>
<script>
const canvas = document.getElementById('c');
const ctx = canvas.getContext('2d');
const tabsEl = document.getElementById('tabs');
const statusEl = document.getElementById('status');
const urlInput = document.getElementById('urlInput');
const txtInput = document.getElementById('txtInput');
const vpBtn = document.getElementById('vpBtn');
const newTabBtn = document.getElementById('newTabBtn');

let mobileMode = window.innerWidth < 700;
let ws = null;
const img = new Image();
img.onload = () => ctx.drawImage(img, 0, 0, canvas.width, canvas.height);

function updateVpLabel() {
  vpBtn.textContent = mobileMode ? '412\u00d7844' : '1280\u00d7800';
}
updateVpLabel();

function send(obj) {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(obj));
}

function renderTabs(tabs, activeId) {
  for (const old of tabsEl.querySelectorAll('.tab')) old.remove();
  for (const t of tabs) {
    const el = document.createElement('div');
    el.className = 'tab' + (t.id === activeId ? ' active' : '');
    const title = document.createElement('span');
    title.textContent = t.title || t.url || 'New Tab';
    title.onclick = () => send({type: 'select_tab', id: t.id});
    const x = document.createElement('button');
    x.textContent = '\u00d7';
    x.onclick = (e) => { e.stopPropagation(); send({type: 'close_tab', id: t.id}); };
    el.appendChild(title);
    el.appendChild(x);
    tabsEl.insertBefore(el, newTabBtn);
    if (t.id === activeId && document.activeElement !== urlInput) {
      urlInput.value = t.url || '';
    }
  }
}

function connect() {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  ws = new WebSocket(`${proto}//${location.host}/ws`);
  ws.onopen = () => {
    statusEl.textContent = 'connected';
    send({type: 'viewport', mobile: mobileMode});
  };
  ws.onclose = () => {
    statusEl.textContent = 'reconnecting...';
    setTimeout(connect, 1500);
  };
  ws.onmessage = (ev) => {
    const msg = JSON.parse(ev.data);
    if (msg.type === 'frame') {
      if (msg.w && msg.h && (canvas.width !== msg.w || canvas.height !== msg.h)) {
        canvas.width = msg.w; canvas.height = msg.h;
      }
      img.src = 'data:image/jpeg;base64,' + msg.data;
    } else if (msg.type === 'tabs') {
      renderTabs(msg.tabs || [], msg.activeId || '');
    } else if (msg.type === 'status') {
      statusEl.textContent = msg.text || '';
    }
  };
}
connect();

function coords(e) {
  const r = canvas.getBoundingClientRect();
  return {
    x: Math.round((e.clientX - r.left) * (canvas.width / r.width)),
    y: Math.round((e.clientY - r.top) * (canvas.height / r.height)),
  };
}

let dragging = false;
canvas.addEventListener('pointerdown', (e) => {
  e.preventDefault();
  canvas.focus();
  dragging = true;
  const {x, y} = coords(e);
  send({type: 'mouse', action: 'down', x, y, button: e.button === 2 ? 'right' : 'left'});
});
canvas.addEventListener('pointermove', (e) => {
  if (!dragging) return;
  const {x, y} = coords(e);
  send({type: 'mouse', action: 'move', x, y});
});
canvas.addEventListener('pointerup', (e) => {
  if (!dragging) return;
  dragging = false;
  const {x, y} = coords(e);
  send({type: 'mouse', action: 'up', x, y, button: e.button === 2 ? 'right' : 'left'});
});
canvas.addEventListener('contextmenu', (e) => e.preventDefault());
canvas.addEventListener('wheel', (e) => {
  e.preventDefault();
  const {x, y} = coords(e);
  send({type: 'wheel', x, y, dx: e.deltaX, dy: e.deltaY});
}, {passive: false});

window.addEventListener('keydown', (e) => {
  if (document.activeElement === txtInput || document.activeElement === urlInput) return;
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'v') return;
  if (e.metaKey || e.ctrlKey) return;
  e.preventDefault();
  if (e.key.length === 1) {
    send({type: 'text', text: e.key});
  } else {
    send({type: 'key', key: e.key, code: e.code, keyCode: e.keyCode});
  }
});
window.addEventListener('paste', (e) => {
  if (document.activeElement === txtInput || document.activeElement === urlInput) return;
  const text = (e.clipboardData || window.clipboardData).getData('text');
  if (text) { e.preventDefault(); send({type: 'text', text}); }
});

function navigate() {
  let u = urlInput.value.trim();
  if (!u) return;
  if (!/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(u)) u = 'https://' + u;
  send({type: 'navigate', url: u});
  urlInput.blur();
}
document.getElementById('goBtn').onclick = navigate;
urlInput.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); navigate(); } });
document.getElementById('backBtn').onclick = () => send({type: 'history', delta: -1});
document.getElementById('fwdBtn').onclick = () => send({type: 'history', delta: 1});
document.getElementById('reloadBtn').onclick = () => send({type: 'reload'});
newTabBtn.onclick = () => send({type: 'new_tab'});
vpBtn.onclick = () => {
  mobileMode = !mobileMode;
  updateVpLabel();
  send({type: 'viewport', mobile: mobileMode});
};

function sendTxt(withEnter) {
  if (txtInput.value) {
    send({type: 'text', text: txtInput.value});
    txtInput.value = '';
  }
  if (withEnter) send({type: 'key', key: 'Enter', code: 'Enter', keyCode: 13});
}
document.getElementById('typeBtn').onclick = () => sendTxt(false);
txtInput.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); sendTxt(true); } });
document.getElementById('pasteBtn').onclick = async () => {
  try {
    const text = await navigator.clipboard.readText();
    if (text) send({type: 'text', text});
  } catch {
    txtInput.focus();
  }
};
document.getElementById('enterBtn').onclick = () => send({type: 'key', key: 'Enter', code: 'Enter', keyCode: 13});
document.getElementById('bsBtn').onclick = () => send({type: 'key', key: 'Backspace', code: 'Backspace', keyCode: 8});
document.getElementById('tabBtn').onclick = () => send({type: 'key', key: 'Tab', code: 'Tab', keyCode: 9});
</script>
</body>
</html>
"""


def security_headers(status: str, content_type: str, length: int) -> bytes:
    return (
        f"HTTP/1.1 {status}\r\n"
        f"Content-Type: {content_type}\r\n"
        "Content-Security-Policy: frame-ancestors 'none'\r\n"
        "X-Frame-Options: DENY\r\n"
        "Referrer-Policy: no-referrer\r\n"
        "Cache-Control: no-store\r\n"
        f"Content-Length: {length}\r\n"
        "Connection: close\r\n\r\n"
    ).encode()


async def ws_read_message(reader: asyncio.StreamReader):
    chunks = []
    msg_opcode = None
    while True:
        hdr = await reader.readexactly(2)
        b1, b2 = hdr[0], hdr[1]
        fin = (b1 & 0x80) != 0
        opcode = b1 & 0x0F
        masked = (b2 & 0x80) != 0
        length = b2 & 0x7F
        if length == 126:
            length = struct.unpack("!H", await reader.readexactly(2))[0]
        elif length == 127:
            length = struct.unpack("!Q", await reader.readexactly(8))[0]
        mask = await reader.readexactly(4) if masked else b""
        payload = await reader.readexactly(length)
        if masked:
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        if opcode >= 8:
            return opcode, payload
        if msg_opcode is None:
            msg_opcode = opcode
        chunks.append(payload)
        if fin:
            return msg_opcode, b"".join(chunks)


def ws_encode_frame(payload: bytes, opcode: int = 1, mask: bool = False) -> bytes:
    out = bytearray([0x80 | opcode])
    n = len(payload)
    mbit = 0x80 if mask else 0
    if n < 126:
        out.append(mbit | n)
    elif n < 65536:
        out.append(mbit | 126)
        out.extend(struct.pack("!H", n))
    else:
        out.append(mbit | 127)
        out.extend(struct.pack("!Q", n))
    if mask:
        key = os.urandom(4)
        out.extend(key)
        out.extend(bytes(b ^ key[i % 4] for i, b in enumerate(payload)))
    else:
        out.extend(payload)
    return bytes(out)


class ViewerServer:
    def __init__(self, args):
        self.cdp_port = args.cdp_port
        self.origins = set(args.origins)
        self.browser_unit = args.browser_unit
        self.systemctl = args.systemctl
        self.ss_bin = args.ss_bin
        self.idle_timeout = args.idle_timeout
        self.active_clients = 0
        self.last_active = time.monotonic()
        self.was_running = False
        self.wake_lock = asyncio.Lock()

    def _http_json(self, path: str, method: str = "GET", timeout: float = 3.0):
        req = urllib.request.Request(f"http://127.0.0.1:{self.cdp_port}{path}", method=method)
        with urllib.request.urlopen(req, timeout=timeout) as r:
            body = r.read().decode("utf-8", errors="replace")
            return json.loads(body) if body.strip().startswith(("{", "[")) else body

    async def cdp_ready(self) -> bool:
        try:
            await asyncio.to_thread(self._http_json, "/json/version", "GET", 1.5)
            return True
        except Exception:
            return False

    async def list_pages(self):
        targets = await asyncio.to_thread(self._http_json, "/json/list", "GET", 3.0)
        return [
            {
                "id": t["id"],
                "title": t.get("title", ""),
                "url": t.get("url", ""),
                "ws": t.get("webSocketDebuggerUrl", ""),
            }
            for t in targets
            if t.get("type") == "page"
        ]

    async def ensure_browser(self, send_status=None):
        self.last_active = time.monotonic()
        if await self.cdp_ready():
            return
        async with self.wake_lock:
            if await self.cdp_ready():
                return
            if send_status:
                await send_status("Waking browser...")
            proc = await asyncio.create_subprocess_exec(
                self.systemctl,
                "start",
                "--no-ask-password",
                self.browser_unit,
                stdout=asyncio.subprocess.DEVNULL,
                stderr=asyncio.subprocess.PIPE,
            )
            _, err = await proc.communicate()
            if proc.returncode != 0:
                msg = err.decode("utf-8", errors="replace").strip()
                raise RuntimeError(f"failed to start {self.browser_unit}: {msg}")
            deadline = time.monotonic() + 30.0
            while time.monotonic() < deadline:
                if await self.cdp_ready():
                    self.last_active = time.monotonic()
                    self.was_running = True
                    return
                await asyncio.sleep(0.2)
            raise RuntimeError("timed out waiting for DevTools")

    async def has_cdp_clients(self) -> bool:
        if not self.ss_bin:
            return False
        proc = await asyncio.create_subprocess_exec(
            self.ss_bin,
            "-Hnt",
            "state",
            "established",
            f"( sport = :{self.cdp_port} )",
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )
        out, _ = await proc.communicate()
        return bool(out.strip())

    async def idle_reaper(self):
        if self.idle_timeout <= 0:
            return
        interval = min(30.0, max(2.0, self.idle_timeout / 4.0))
        while True:
            await asyncio.sleep(interval)
            try:
                running = await self.cdp_ready()
                if not running:
                    self.was_running = False
                    continue
                if not self.was_running:
                    # Browser started externally: grant a full idle window.
                    self.was_running = True
                    self.last_active = time.monotonic()
                    continue
                if self.active_clients > 0 or await self.has_cdp_clients():
                    self.last_active = time.monotonic()
                    continue
                if time.monotonic() - self.last_active >= self.idle_timeout:
                    proc = await asyncio.create_subprocess_exec(
                        self.systemctl,
                        "stop",
                        "--no-ask-password",
                        self.browser_unit,
                        stdout=asyncio.subprocess.DEVNULL,
                        stderr=asyncio.subprocess.DEVNULL,
                    )
                    await proc.wait()
                    self.was_running = False
            except Exception:
                pass

    async def cdp_open_ws(self, ws_url: str):
        parsed = urllib.parse.urlparse(ws_url)
        if parsed.hostname not in ("127.0.0.1", "localhost") or parsed.port != self.cdp_port:
            raise RuntimeError("unexpected CDP target URL")
        reader, writer = await asyncio.open_connection(
            "127.0.0.1", self.cdp_port, limit=16 * 1024 * 1024
        )
        key = base64.b64encode(os.urandom(16)).decode()
        path = parsed.path + (f"?{parsed.query}" if parsed.query else "")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{self.cdp_port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        writer.write(req.encode())
        await writer.drain()
        resp = await reader.readuntil(b"\r\n\r\n")
        if b" 101 " not in resp:
            writer.close()
            raise RuntimeError("CDP WebSocket handshake rejected")
        return reader, writer

    async def handle_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        try:
            raw = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=15.0)
        except Exception:
            writer.close()
            return

        lines = raw.decode("latin1").split("\r\n")
        req_parts = lines[0].split()
        if len(req_parts) < 2:
            writer.close()
            return
        method, raw_path = req_parts[0], req_parts[1]
        path = urllib.parse.urlsplit(raw_path).path
        headers = {}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()

        if path in ("/", "/index.html"):
            body = HTML.encode()
            writer.write(security_headers("200 OK", "text/html; charset=utf-8", len(body)))
            if method != "HEAD":
                writer.write(body)
            await writer.drain()
            writer.close()
            return

        if path == "/health":
            body = b"ok\n"
            writer.write(security_headers("200 OK", "text/plain; charset=utf-8", len(body)))
            if method != "HEAD":
                writer.write(body)
            await writer.drain()
            writer.close()
            return

        if path != "/ws":
            body = b"Not Found\n"
            writer.write(security_headers("404 Not Found", "text/plain; charset=utf-8", len(body)))
            if method != "HEAD":
                writer.write(body)
            await writer.drain()
            writer.close()
            return

        origin = headers.get("origin", "")
        if not origin or origin not in self.origins:
            body = b"Forbidden\n"
            writer.write(security_headers("403 Forbidden", "text/plain; charset=utf-8", len(body)))
            await writer.drain()
            writer.close()
            return

        ws_key = headers.get("sec-websocket-key", "")
        if not ws_key:
            body = b"Bad Request\n"
            writer.write(security_headers("400 Bad Request", "text/plain; charset=utf-8", len(body)))
            await writer.drain()
            writer.close()
            return

        accept = base64.b64encode(hashlib.sha1((ws_key + WS_GUID).encode()).digest()).decode()
        writer.write(
            (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n"
                "Content-Security-Policy: frame-ancestors 'none'\r\n"
                "X-Frame-Options: DENY\r\n\r\n"
            ).encode()
        )
        await writer.drain()

        self.active_clients += 1
        self.last_active = time.monotonic()
        try:
            await self.run_session(reader, writer)
        finally:
            self.active_clients = max(0, self.active_clients - 1)
            self.last_active = time.monotonic()
            try:
                writer.close()
            except Exception:
                pass

    async def run_session(self, client_r: asyncio.StreamReader, client_w: asyncio.StreamWriter):
        write_lock = asyncio.Lock()

        async def send_client(obj):
            data = json.dumps(obj).encode()
            async with write_lock:
                client_w.write(ws_encode_frame(data, 1, mask=False))
                await client_w.drain()

        async def send_status(text):
            await send_client({"type": "status", "text": text})

        try:
            await self.ensure_browser(send_status)
        except Exception as e:
            await send_status(str(e))
            return

        cdp_r = None
        cdp_w = None
        cdp_pump_task = None
        active_id = ""
        msg_id = 0
        mobile_mode = False

        async def cdp_send(method, params=None):
            nonlocal msg_id
            if cdp_w is None:
                return
            msg_id += 1
            payload = json.dumps({"id": msg_id, "method": method, "params": params or {}}).encode()
            cdp_w.write(ws_encode_frame(payload, 1, mask=True))
            await cdp_w.drain()

        async def detach_tab():
            nonlocal cdp_r, cdp_w, cdp_pump_task
            if cdp_pump_task is not None:
                cdp_pump_task.cancel()
                try:
                    await cdp_pump_task
                except BaseException:
                    pass
                cdp_pump_task = None
            if cdp_w is not None:
                try:
                    await cdp_send("Page.stopScreencast")
                except Exception:
                    pass
                try:
                    cdp_w.close()
                except Exception:
                    pass
            cdp_r = None
            cdp_w = None

        async def apply_viewport():
            w, h = (412, 844) if mobile_mode else (1280, 800)
            await cdp_send(
                "Emulation.setDeviceMetricsOverride",
                {"width": w, "height": h, "deviceScaleFactor": 1, "mobile": mobile_mode},
            )
            await cdp_send("Page.stopScreencast")
            await cdp_send(
                "Page.startScreencast",
                {"format": "jpeg", "quality": 80, "maxWidth": w, "maxHeight": h, "everyNthFrame": 1},
            )

        async def broadcast_tabs():
            try:
                pages = await self.list_pages()
            except Exception:
                return []
            await send_client(
                {
                    "type": "tabs",
                    "activeId": active_id,
                    "tabs": [{"id": p["id"], "title": p["title"], "url": p["url"]} for p in pages],
                }
            )
            return pages

        async def attach_tab(target_id=None):
            nonlocal cdp_r, cdp_w, cdp_pump_task, active_id
            await detach_tab()
            pages = await self.list_pages()
            if not pages:
                await asyncio.to_thread(self._http_json, "/json/new?about:blank", "PUT", 3.0)
                pages = await self.list_pages()
            chosen = next((p for p in pages if p["id"] == target_id and p["ws"]), None)
            if chosen is None:
                chosen = next((p for p in pages if p["ws"]), None)
            if chosen is None:
                await send_status("Waiting for an unattached tab...")
                return
            active_id = chosen["id"]
            cdp_r, cdp_w = await self.cdp_open_ws(chosen["ws"])
            await cdp_send("Page.enable")
            await apply_viewport()
            await send_status("live")
            await broadcast_tabs()

            async def pump_cdp():
                try:
                    while True:
                        op, data = await ws_read_message(cdp_r)
                        if op == 8:
                            break
                        if op == 9:
                            cdp_w.write(ws_encode_frame(data, 10, mask=True))
                            await cdp_w.drain()
                            continue
                        if op != 1:
                            continue
                        ev = json.loads(data.decode())
                        method = ev.get("method")
                        if method == "Page.screencastFrame":
                            p = ev["params"]
                            meta = p.get("metadata", {})
                            await send_client(
                                {
                                    "type": "frame",
                                    "data": p["data"],
                                    "w": meta.get("deviceWidth", 1280),
                                    "h": meta.get("deviceHeight", 800),
                                }
                            )
                            await cdp_send("Page.screencastFrameAck", {"sessionId": p["sessionId"]})
                        elif method in ("Page.frameNavigated", "Page.loadEventFired"):
                            await broadcast_tabs()
                except asyncio.CancelledError:
                    raise
                except Exception:
                    pass

            cdp_pump_task = asyncio.create_task(pump_cdp())

        async def tab_poller():
            while True:
                await asyncio.sleep(3.0)
                await broadcast_tabs()

        poll_task = asyncio.create_task(tab_poller())
        try:
            await attach_tab()
            while True:
                op, data = await ws_read_message(client_r)
                self.last_active = time.monotonic()
                if op == 8:
                    break
                if op == 9:
                    async with write_lock:
                        client_w.write(ws_encode_frame(data, 10, mask=False))
                        await client_w.drain()
                    continue
                if op != 1:
                    continue
                cmd = json.loads(data.decode())
                t = cmd.get("type")
                if t == "viewport":
                    mobile_mode = bool(cmd.get("mobile", False))
                    if cdp_w is not None:
                        await apply_viewport()
                elif t == "select_tab":
                    await attach_tab(cmd.get("id"))
                elif t == "new_tab":
                    created = await asyncio.to_thread(
                        self._http_json, "/json/new?about:blank", "PUT", 3.0
                    )
                    new_id = created.get("id") if isinstance(created, dict) else None
                    await attach_tab(new_id)
                elif t == "close_tab":
                    tid = cmd.get("id", "")
                    if tid:
                        try:
                            await asyncio.to_thread(
                                self._http_json, f"/json/close/{urllib.parse.quote(tid)}", "GET", 3.0
                            )
                        except Exception:
                            pass
                        if tid == active_id:
                            await attach_tab()
                        else:
                            await broadcast_tabs()
                elif t == "navigate":
                    url = cmd.get("url", "")
                    if url:
                        await cdp_send("Page.navigate", {"url": url})
                elif t == "reload":
                    await cdp_send("Page.reload")
                elif t == "history":
                    delta = int(cmd.get("delta", 0))
                    if delta < 0:
                        await cdp_send("Runtime.evaluate", {"expression": "history.back()"})
                    elif delta > 0:
                        await cdp_send("Runtime.evaluate", {"expression": "history.forward()"})
                elif t == "mouse":
                    action = cmd.get("action")
                    x, y = cmd.get("x", 0), cmd.get("y", 0)
                    btn = cmd.get("button", "left")
                    if action == "down":
                        await cdp_send("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x, "y": y})
                        await cdp_send(
                            "Input.dispatchMouseEvent",
                            {"type": "mousePressed", "x": x, "y": y, "button": btn, "clickCount": 1},
                        )
                    elif action == "move":
                        await cdp_send("Input.dispatchMouseEvent", {"type": "mouseMoved", "x": x, "y": y})
                    elif action == "up":
                        await cdp_send(
                            "Input.dispatchMouseEvent",
                            {"type": "mouseReleased", "x": x, "y": y, "button": btn, "clickCount": 1},
                        )
                elif t == "wheel":
                    await cdp_send(
                        "Input.dispatchMouseEvent",
                        {
                            "type": "mouseWheel",
                            "x": cmd.get("x", 0),
                            "y": cmd.get("y", 0),
                            "deltaX": cmd.get("dx", 0),
                            "deltaY": cmd.get("dy", 0),
                        },
                    )
                elif t == "text":
                    text = cmd.get("text", "")
                    if text:
                        await cdp_send("Input.insertText", {"text": text})
                elif t == "key":
                    key = cmd.get("key", "")
                    code = cmd.get("code", "")
                    kc = int(cmd.get("keyCode", 0))
                    await cdp_send(
                        "Input.dispatchKeyEvent",
                        {"type": "rawKeyDown", "key": key, "code": code, "windowsVirtualKeyCode": kc},
                    )
                    await cdp_send(
                        "Input.dispatchKeyEvent",
                        {"type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": kc},
                    )
        except (asyncio.IncompleteReadError, ConnectionResetError, BrokenPipeError):
            pass
        finally:
            poll_task.cancel()
            try:
                await poll_task
            except BaseException:
                pass
            await detach_tab()


async def run_server(args):
    viewer = ViewerServer(args)
    servers = []
    tcp = await asyncio.start_server(
        viewer.handle_client, args.listen_host, args.port, limit=16 * 1024 * 1024
    )
    servers.append(tcp)
    if args.unix_socket:
        try:
            os.unlink(args.unix_socket)
        except FileNotFoundError:
            pass
        old_umask = os.umask(0o117)
        try:
            unix_srv = await asyncio.start_unix_server(
                viewer.handle_client, path=args.unix_socket, limit=16 * 1024 * 1024
            )
        finally:
            os.umask(old_umask)
        os.chmod(args.unix_socket, 0o660)
        servers.append(unix_srv)

    stop_event = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        loop.add_signal_handler(sig, stop_event.set)

    reaper = asyncio.create_task(viewer.idle_reaper())
    try:
        await stop_event.wait()
    finally:
        reaper.cancel()
        try:
            await reaper
        except BaseException:
            pass
        for s in servers:
            s.close()
            await s.wait_closed()
        if args.unix_socket:
            try:
                os.unlink(args.unix_socket)
            except FileNotFoundError:
                pass


def main():
    p = argparse.ArgumentParser(description="burrow.browser CDP screencast viewer")
    p.add_argument("--cdp-port", type=int, required=True)
    p.add_argument("--listen-host", default="127.0.0.1")
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--unix-socket", default="")
    p.add_argument("--origins", nargs="*", default=[])
    p.add_argument("--browser-unit", default="burrow-browser.service")
    p.add_argument("--systemctl", default="systemctl")
    p.add_argument("--ss-bin", default="")
    p.add_argument("--idle-timeout", type=int, default=900)
    args = p.parse_args()
    asyncio.run(run_server(args))


if __name__ == "__main__":
    main()
