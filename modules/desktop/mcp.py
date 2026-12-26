#!/usr/bin/env python3
"""burrow-desktop-mcp: stdlib MCP server giving each agent session an ephemeral
private X11/Xvnc screen (`burrow-desktop`) with screenshot, mouse, keyboard,
window listing, and app launch tools.

Uses store-path binaries provided via `BURROW_DESKTOP_*` env vars (including
ImageMagick's `import` by absolute path so `import` never collides on PATH).
"""

import base64
import inspect
import json
import os
import re
import socket
import stat
import subprocess
import sys
import threading
import time
import urllib.parse
import uuid

DIR = os.environ.get("BURROW_DESKTOP_DIR", "/tmp/burrow-desktop").rstrip("/")
X11_DIR = os.environ.get("BURROW_DESKTOP_X11_DIR", "/tmp/.X11-unix")
CACHE_SPACES = os.environ.get(
    "BURROW_DESKTOP_CACHE_DIR",
    f"{os.path.expanduser('~')}/.cache/burrow-desktop/spaces",
)
TAILSCALE_SERVE = os.environ.get("BURROW_DESKTOP_TAILSCALE_SERVE", "0") == "1"

IMPORT_BIN = os.environ.get("BURROW_DESKTOP_IMPORT", "import")
XDOTOOL_BIN = os.environ.get("BURROW_DESKTOP_XDOTOOL", "xdotool")
XMODMAP_BIN = os.environ.get("BURROW_DESKTOP_XMODMAP", "xmodmap")
XPROP_BIN = os.environ.get("BURROW_DESKTOP_XPROP", "xprop")
XWININFO_BIN = os.environ.get("BURROW_DESKTOP_XWININFO", "xwininfo")
XDPYINFO_BIN = os.environ.get("BURROW_DESKTOP_XDPYINFO", "xdpyinfo")
CHROME_BIN = os.environ.get("BURROW_DESKTOP_CHROME", "chromium")
BASH_BIN = os.environ.get("BURROW_DESKTOP_BASH", "/bin/sh")
TAILSCALE_BIN = os.environ.get("BURROW_DESKTOP_TAILSCALE", "tailscale")

BUTTONS = {"left": "1", "middle": "2", "right": "3"}
SCROLL = {"up": "4", "down": "5", "left": "6", "right": "7"}
KEYS_WAIT = float(os.environ.get("BURROW_DESKTOP_KEYS_WAIT", "0.2"))
CHROME_ARGS = [
    CHROME_BIN,
    "--ozone-platform=x11",
    "--password-store=basic",
    "--no-first-run",
    "--no-default-browser-check",
]

INSTRUCTIONS = (
    "You get an isolated private X11 screen for this session on your first desktop tool call. "
    "Call screen_info before launching a GUI app from the shell; check `echo \"$DISPLAY\"` and "
    "prefix GUI commands with DISPLAY=<returned> if needed. The screen, its slice, and its "
    "ephemeral browser profile are destroyed when this session ends."
)

def initial_session_key() -> str:
    agent = os.environ.get("BURROW_AGENT", "")
    if agent == "claude":
        return os.environ.get("CLAUDE_CODE_SESSION_ID", "")
    if agent == "codex":
        return os.environ.get("CODEX_THREAD_ID", "")
    return os.environ.get("CLAUDE_CODE_SESSION_ID") or os.environ.get("CODEX_THREAD_ID", "")


space: dict = {}
lock = threading.Lock()
mouse_lock = threading.Lock()
type_lock = threading.Lock()
notices: list[str] = []
session = {"key": initial_session_key(), "agent": os.environ.get("BURROW_AGENT", "")}


class Image:
    def __init__(self, data: bytes) -> None:
        self.data = data


def drop() -> None:
    if "conn" in space:
        try:
            space["io"].close()
        finally:
            space["conn"].close()
    space.clear()


def daemon(msg: dict, retry: bool = True) -> dict:
    """Send one JSON-line request on this session's daemon connection."""
    if "conn" not in space:
        try:
            owner = os.lstat(DIR)
        except OSError:
            owner = None
        if owner is not None and (not stat.S_ISDIR(owner.st_mode) or owner.st_uid != os.getuid()):
            raise RuntimeError(f"{DIR} is not owned by uid {os.getuid()}; refusing to connect")
        conn = socket.socket(socket.AF_UNIX)
        try:
            conn.connect(f"{DIR}/ctl.sock")
        except OSError as exc:
            conn.close()
            raise RuntimeError(f"burrow-desktop daemon is not answering ({exc})") from None
        space["conn"] = conn
        space["io"] = conn.makefile("rw", encoding="utf-8")
    try:
        space["io"].write(json.dumps(msg) + "\n")
        space["io"].flush()
        line = space["io"].readline()
        if not line:
            raise ConnectionError("burrow-desktop daemon closed the connection")
    except OSError:
        drop()
        if msg.get("op") != "create" or not retry:
            raise RuntimeError(
                "this session lost its screen because burrow-desktop-spaced restarted; "
                "call screen_info for a new screen"
            ) from None
        return daemon(msg, retry=False)
    reply = json.loads(line)
    if "error" in reply:
        raise RuntimeError(reply["error"])
    return reply


def owned() -> bool:
    try:
        return space["conn"].recv(1, socket.MSG_PEEK | socket.MSG_DONTWAIT) != b""
    except BlockingIOError:
        return True
    except OSError:
        return False


def x_socket_answers(disp: str) -> bool:
    num = disp.lstrip(":")
    with socket.socket(socket.AF_UNIX) as probe:
        probe.settimeout(2)
        try:
            probe.connect(f"{X11_DIR}/X{num}")
        except OSError:
            return False
    return True


def current_display() -> str:
    with lock:
        old = space.get("display")
        if old and (not owned() or not x_socket_answers(old)):
            drop()
        if "display" not in space:
            try:
                with open(f"/proc/{os.getppid()}/comm", encoding="utf-8", errors="replace") as f:
                    agent = f.read().strip()
            except OSError:
                agent = "agent"
            label = f"{agent.capitalize()} - {os.path.basename(os.getcwd())}"
            space.update(daemon({"op": "create", "key": session["key"], "label": label}))
            if old:
                notices.append(
                    f"Previous screen {old} ended; new empty screen is DISPLAY={space['display']}."
                )
        return space["display"]


def current_state() -> dict:
    current_display()
    with lock:
        return {k: v for k, v in space.items() if k in ("n", "display", "port", "xauthority")}


def x_env(disp: str | None = None, xauth: str | None = None) -> dict[str, str]:
    if disp is None or xauth is None:
        st = current_state()
        disp = disp or st["display"]
        xauth = xauth if xauth is not None else st.get("xauthority", "")
    env = {**os.environ, "DISPLAY": disp}
    if xauth:
        env["XAUTHORITY"] = xauth
    return env


def told(text: str = "ok") -> str:
    with lock:
        extra = notices[:]
        notices.clear()
    return "\n".join([text, *extra]) if extra else text


def run_x(*args: str, timeout: float = 30.0) -> bytes:
    out = subprocess.run(
        args,
        env=x_env(),
        capture_output=True,
        timeout=timeout,
    )
    if out.returncode != 0:
        raise RuntimeError(out.stderr.decode("utf-8", errors="replace").strip() or f"{args[0]} failed")
    # xdotool key warns on invalid key names while still exiting 0.
    if len(args) >= 2 and args[0] == XDOTOOL_BIN and args[1] == "key" and b"No such key name" in out.stderr:
        warnings = dict.fromkeys(out.stderr.decode("utf-8", errors="replace").splitlines())
        raise RuntimeError(told("\n".join(warnings) + "\nOther keys may have been pressed."))
    return out.stdout


def spawn_in_space(args: list[str]) -> str:
    current_display()
    with lock:
        unit = f"burrow-space-{space['n']}-{uuid.uuid4().hex[:8]}.service"
        daemon({"op": "run", "argv": args, "cwd": os.getcwd(), "unit": unit})
    return unit


def xprop(disp: str, *args: str, xauth: str | None = None) -> str | None:
    out = subprocess.run(
        [XPROP_BIN, *args],
        env=x_env(disp, xauth),
        capture_output=True,
        text=True,
        timeout=10,
    )
    return out.stdout if out.returncode == 0 else None


def app_windows(disp: str, first_only: bool = False, xauth: str | None = None) -> list[str] | None:
    """Top-level app windows on `disp` as `id x y width height title`, skipping
    dock bars and using xwininfo (xdotool getwindowgeometry double-counts frames)."""
    env = x_env(disp, xauth)
    out = xprop(disp, "-root", "_NET_CLIENT_LIST", xauth=xauth)
    if out is None:
        raise RuntimeError(f"cannot read windows on {disp}")
    if "window id" not in out:
        return None
    rows = []
    for wid in re.findall(r"0x[0-9a-f]+", out.split("#", 1)[1]):
        kind = xprop(disp, "-id", wid, "_NET_WM_WINDOW_TYPE", xauth=xauth)
        if kind is None or "_NET_WM_WINDOW_TYPE_DOCK" in kind:
            continue
        if first_only:
            return [wid]
        name = subprocess.run([XDOTOOL_BIN, "getwindowname", wid], env=env, capture_output=True, text=True, timeout=5)
        geo = subprocess.run(
            [XWININFO_BIN, "-id", wid],
            env=env,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=5,
        )
        if name.returncode != 0 or geo.returncode != 0:
            continue
        place = re.findall(r"^  (?:Absolute upper-left [XY]|Width|Height): +(-?\d+)$", geo.stdout, re.M)
        if len(place) >= 4:
            rows.append(f"{wid} {' '.join(place[-4:])} {name.stdout.strip()}")
    return rows


def check_screen(disp: str, xauth: str | None = None) -> None:
    try:
        probe = subprocess.run([XDPYINFO_BIN, "-display", disp], env=x_env(disp, xauth), capture_output=True, timeout=2)
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"screen {disp} did not answer X11 within 2s") from None
    if probe.returncode != 0:
        raise RuntimeError(f"cannot connect to screen {disp}")


def shared_on_tailnet(port: int) -> bool:
    if not TAILSCALE_SERVE:
        return False
    try:
        raw = subprocess.check_output([TAILSCALE_BIN, "serve", "status", "--json"], stderr=subprocess.DEVNULL, timeout=2)
        return json.loads(raw)["TCP"][str(port)]["TCPForward"] == f"localhost:{port}"
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError):
        return False


TOOLS: dict = {}


def tool(fn):
    types = {int: "integer", float: "number", str: "string"}
    params = inspect.signature(fn).parameters.values()
    TOOLS[fn.__name__] = (
        fn,
        {
            "name": fn.__name__,
            "description": inspect.cleandoc(fn.__doc__ or ""),
            "inputSchema": {
                "type": "object",
                "properties": {p.name: {"type": types[p.annotation]} for p in params},
                "required": [p.name for p in params if p.default is inspect.Parameter.empty],
            },
        },
    )
    return fn


@tool
def screen_info() -> str:
    """Create (on first call) and return this session's private X11 DISPLAY and
    how a human can watch or take over via VNC."""
    s = current_state()
    disp, host, port = s["display"], os.uname().nodename, s["port"]
    xauth = s.get("xauthority", "")
    check_screen(disp, xauth=xauth)
    if shared_on_tailnet(port):
        watch = f"Watch on tailnet: vnc://{host}:{port}"
    else:
        watch = (
            f"Watch via SSH tunnel: `ssh -o ExitOnForwardFailure=yes -L {port}:localhost:{port} {host}`, "
            f"then open `vnc://localhost:{port}`"
        )
    auth_hint = f" XAUTHORITY={xauth}" if xauth else ""
    return told(
        f"Private screen: space {s['n']}, DISPLAY={disp}{auth_hint}. {watch}. "
        f"Prefix shell GUI commands with DISPLAY={disp}{auth_hint} if `echo \"$DISPLAY\"` differs. "
        "Destroyed automatically when this session ends."
    )


@tool
def screenshot():
    """Capture a PNG screenshot of this session's full screen."""
    image = Image(run_x(IMPORT_BIN, "-window", "root", "png:-"))
    st = current_state()
    disp, xauth = st["display"], st.get("xauthority", "")
    hint = ""
    try:
        if not app_windows(disp, first_only=True, xauth=xauth):
            hint = f"No app windows on {disp} yet. Verify apps started with DISPLAY={disp}."
    except Exception:
        pass
    note = told(hint).strip()
    return [image, note] if note else image


def mouse(x: int, y: int, *args: str) -> str:
    with mouse_lock:
        run_x(XDOTOOL_BIN, "mousemove", str(x), str(y), *args)
    return told()


@tool
def click(x: int, y: int, button: str = "left", count: int = 1) -> str:
    """Move pointer to (x, y) and click. button: left, middle, or right."""
    if button not in BUTTONS:
        raise ValueError(f"unsupported button {button!r}")
    return mouse(x, y, "click", "--repeat", str(count), BUTTONS[button])


@tool
def move(x: int, y: int) -> str:
    """Move pointer to (x, y) without clicking."""
    return mouse(x, y)


@tool
def drag(x1: int, y1: int, x2: int, y2: int) -> str:
    """Drag with left button from (x1, y1) to (x2, y2)."""
    return mouse(
        x1,
        y1,
        "mousedown",
        "1",
        "sleep",
        "0.02",
        "mousemove",
        str((x1 + x2) // 2),
        str((y1 + y2) // 2),
        "sleep",
        "0.02",
        "mousemove",
        str(x2),
        str(y2),
        "sleep",
        "0.02",
        "mouseup",
        "1",
    )


def type_keys(text: str) -> None:
    run_x(XDOTOOL_BIN, "type", "--delay", "12", "--", text, timeout=30.0 + len(text) / 30.0)


def set_keys(codes: list[str], names: list[str]) -> None:
    run_x(XMODMAP_BIN, *[a for code, name in zip(codes, names) for a in ("-e", f"keycode {code} = {name}")])


def type_with_spare_keys(text: str) -> None:
    """Bind non-ASCII characters onto free keycodes with a settle window so
    slow X11 apps do not drop them when xdotool releases temporary bindings."""
    spare = re.findall(r"^keycode +(\d+) =\s*$", run_x(XMODMAP_BIN, "-pke").decode("utf-8", errors="replace"), re.M)
    if not spare:
        raise RuntimeError("no free keycodes available for non-ASCII input")
    try:
        while text:
            extra = list(dict.fromkeys(c for c in text if c > "\x9f"))
            end = text.index(extra[len(spare)]) if len(extra) > len(spare) else len(text)
            set_keys(spare, [f"U{ord(c):04X}" for c in extra[: len(spare)]])
            time.sleep(KEYS_WAIT)
            type_keys(text[:end])
            time.sleep(KEYS_WAIT)
            text = text[end:]
    finally:
        set_keys(spare, [""] * len(spare))


@tool
def type_text(text: str) -> str:
    """Type UTF-8 text into the currently focused window."""
    with type_lock:
        if text.isascii():
            type_keys(text)
        else:
            type_with_spare_keys(text)
    return told()


@tool
def key(keys: str) -> str:
    """Press xdotool key chords, e.g. `Return`, `ctrl+l`, `ctrl+a BackSpace`."""
    parts = keys.split()
    if not parts:
        raise ValueError("keys must be non-empty")
    run_x(XDOTOOL_BIN, "key", "--", *parts)
    return told()


@tool
def scroll(x: int, y: int, direction: str = "down", amount: int = 3) -> str:
    """Scroll wheel at (x, y). direction: up, down, left, or right."""
    if direction not in SCROLL:
        raise ValueError(f"unsupported direction {direction!r}")
    return mouse(x, y, "click", "--repeat", str(amount), SCROLL[direction])


@tool
def windows() -> str:
    """List open app windows as `id x y width height title`."""
    rows = app_windows(current_display())
    if rows is None:
        return told("no windows yet; window manager is starting")
    return told("\n".join(rows) or "no windows")


@tool
def open_url(url: str) -> str:
    """Open an http(s)/about/data URL in a new browser window with an ephemeral
    per-space profile."""
    scheme = urllib.parse.urlparse(url).scheme.lower()
    if scheme not in ("http", "https", "about", "data"):
        raise ValueError(f"unsupported URL scheme {scheme!r}; use http, https, about, or data")
    s = current_state()
    profile = f"--user-data-dir={CACHE_SPACES}/{s['n']}/chrome"
    spawn_in_space([*CHROME_ARGS, profile, "--new-window", "--", url])
    return told("opened in ephemeral space profile; wait for load then take a screenshot")


@tool
def launch(command: str) -> str:
    """Start a GUI command inside this space's slice via a login shell; returns
    the systemd user unit name for reading logs."""
    unit = spawn_in_space([BASH_BIN, "-lc", command])
    return told(f"started; inspect logs with: journalctl --user -u {unit}")


@tool
def wait(seconds: float = 1.0) -> str:
    """Wait up to 30 seconds while an app or page renders."""
    time.sleep(max(0.0, min(seconds, 30.0)))
    return told()


out_lock = threading.Lock()


def send(msg: dict) -> None:
    with out_lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()


def to_blocks(result) -> list[dict]:
    items = result if isinstance(result, list) else [result]
    return [
        {"type": "image", "data": base64.b64encode(i.data).decode(), "mimeType": "image/png"}
        if isinstance(i, Image)
        else {"type": "text", "text": str(i)}
        for i in items
    ]


def handle_call(rid, params: dict) -> None:
    key_meta = (params.get("_meta") or {}).get("threadId")
    if key_meta and (session["agent"] != "claude" or not session["key"]):
        sanitized = re.sub(r"[^A-Za-z0-9-]", "", str(key_meta))[:64]
        if sanitized:
            session["key"] = sanitized
    try:
        name = params["name"]
        if name not in TOOLS:
            raise KeyError(f"unknown tool {name!r}")
        fn = TOOLS[name][0]
        result = {"content": to_blocks(fn(**(params.get("arguments") or {})))}
    except Exception as exc:
        result = {"content": [{"type": "text", "text": f"{type(exc).__name__}: {exc}"}], "isError": True}
    send({"jsonrpc": "2.0", "id": rid, "result": result})


def serve() -> None:
    for line in sys.stdin:
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        rid, method, params = msg.get("id"), msg.get("method"), msg.get("params") or {}
        if rid is None or method is None:
            continue
        if method == "tools/call":
            threading.Thread(target=handle_call, args=(rid, params), daemon=True).start()
            continue
        if method == "initialize":
            result = {
                "protocolVersion": params.get("protocolVersion", "2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "burrow-desktop", "version": "1"},
                "instructions": INSTRUCTIONS,
            }
        elif method == "tools/list":
            result = {"tools": [schema for _, schema in TOOLS.values()]}
        elif method == "ping":
            result = {}
        else:
            send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": f"no method {method}"}})
            continue
        send({"jsonrpc": "2.0", "id": rid, "result": result})


if __name__ == "__main__":
    serve()
