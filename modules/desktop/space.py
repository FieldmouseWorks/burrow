#!/usr/bin/env python3
"""burrow-desktop: per-session ephemeral Xvnc virtual desktops ("spaces").

Each agent session opens one Unix-socket connection to `burrow-desktop daemon`
and sends `{"op": "create"}`. The space (private Xvnc with private `-auth`
Xauthority cookie + Openbox inside `burrow-space-N.slice`, bound to
`burrow-desktop-spaced.service`) lives as long as that connection: when the
session ends, crashes, or the daemon stops, the daemon sweeps shell-spawned
apps via pinned pidfds, stops the slice, and deletes its ephemeral state.

Subcommands:
  burrow-desktop daemon       run the spaces daemon (user service)
  burrow-desktop display      start the shared lobby Xvnc (user service)
  burrow-desktop list         list live spaces: N, display, VNC port, label
  burrow-desktop view N       open space N in view-only TigerVNC (F8 for input)
  burrow-desktop menu         emit an Openbox pipe menu for live spaces
  burrow-desktop hold         create a space and keep it until Enter/Ctrl+C
"""

import contextlib
import ctypes
import glob
import itertools
import json
import os
import re
import shutil
import signal
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
from html import escape
from stat import S_ISDIR

DIR = os.environ.get("BURROW_DESKTOP_DIR", "/tmp/burrow-desktop").rstrip("/")
SOCK = f"{DIR}/ctl.sock"
BY_KEY = f"{DIR}/by-key"
X11_DIR = os.environ.get("BURROW_DESKTOP_X11_DIR", "/tmp/.X11-unix")

GEOMETRY = os.environ.get("BURROW_DESKTOP_GEOMETRY", "1440x900")
MAIN_DISPLAY = os.environ.get("BURROW_DESKTOP_MAIN_DISPLAY", ":99")
MAIN_PORT = int(os.environ.get("BURROW_DESKTOP_MAIN_PORT", "5999"))
DISPLAY_BASE = int(os.environ.get("BURROW_DESKTOP_DISPLAY_BASE", "150"))
VNC_PORT_BASE = int(os.environ.get("BURROW_DESKTOP_VNC_PORT_BASE", "5910"))
MAX_SPACES = int(os.environ.get("BURROW_DESKTOP_MAX_SPACES", "40"))
TAILSCALE_SERVE = os.environ.get("BURROW_DESKTOP_TAILSCALE_SERVE", "0") == "1"

SELF_BIN = os.environ.get("BURROW_DESKTOP_SELF", "/run/current-system/sw/bin/burrow-desktop")
XVNC = os.environ.get("BURROW_DESKTOP_XVNC", "Xvnc")
OPENBOX = os.environ.get("BURROW_DESKTOP_OPENBOX", "openbox")
OPENBOX_RC = os.environ.get("BURROW_DESKTOP_OPENBOX_RC", "")
VNCVIEWER = os.environ.get("BURROW_DESKTOP_VNCVIEWER", "vncviewer")
VNCPASSWD = os.environ.get("BURROW_DESKTOP_VNCPASSWD", "vncpasswd")
VNC_PASSWORD_FILE = os.environ.get("BURROW_DESKTOP_VNC_PASSWORD_FILE", "")
SYSTEMD_RUN = os.environ.get("BURROW_DESKTOP_SYSTEMD_RUN", "systemd-run")
SYSTEMCTL = os.environ.get("BURROW_DESKTOP_SYSTEMCTL", "systemctl")
TAILSCALE = os.environ.get("BURROW_DESKTOP_TAILSCALE", "tailscale")
LIBCRYPTO = os.environ.get("BURROW_DESKTOP_LIBCRYPTO", "libcrypto.so.3")
CHROME = os.environ.get("BURROW_DESKTOP_CHROME", "chromium")

AGENTS = {"claude", "codex"}
TMUX = "tmux: server"
HOME = os.path.expanduser("~")
CACHE_SPACES = os.environ.get("BURROW_DESKTOP_CACHE_DIR", f"{HOME}/.cache/burrow-desktop/spaces")
DAEMON_UNIT = "burrow-desktop-spaced.service"


def runtime_dir() -> str:
    xdg = os.environ.get("XDG_RUNTIME_DIR")
    if xdg:
        return f"{xdg}/burrow-desktop"
    return f"{DIR}/runtime"


def vncpasswd_path() -> str:
    return f"{runtime_dir()}/vncpasswd"


def xauth_path(name: str) -> str:
    return f"{runtime_dir()}/xauth-{name}"


def owned_forwards_path() -> str:
    return f"{runtime_dir()}/tailscale-owned.json"


def display_of(n: int) -> str:
    return f":{DISPLAY_BASE + n}"


def port_of(n: int) -> int:
    return VNC_PORT_BASE + n


def xvnc_argv(display: str, port: int, xauth: str, pw: str, desktop_name: str) -> list[str]:
    """Build the TigerVNC Xvnc command line shared by lobby and space displays."""
    return [
        XVNC,
        display,
        "-auth",
        xauth,
        "-geometry",
        GEOMETRY,
        "-depth",
        "24",
        "-localhost",
        "-rfbport",
        str(port),
        "-SecurityTypes",
        "VncAuth",
        "-PasswordFile",
        pw,
        "-AlwaysShared",
        "-desktop",
        desktop_name,
    ]


def check_owned_dir(path: str, create: bool = False) -> None:
    """Refuse symlinks or directories owned by another user, enforcing 0700."""
    if create:
        os.makedirs(path, mode=0o700, exist_ok=True)
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        raise RuntimeError(f"missing directory {path}: is {DAEMON_UNIT} running?") from None
    if not S_ISDIR(st.st_mode) or st.st_uid != os.getuid():
        raise RuntimeError(f"{path} is not a directory owned by uid {os.getuid()}")
    if create:
        os.chmod(path, 0o700)


def write_private_file(target: str, data: bytes) -> str:
    rdir = os.path.dirname(target)
    check_owned_dir(rdir, create=True)
    fd, tmp = tempfile.mkstemp(prefix=f".{os.path.basename(target)}-", dir=rdir)
    try:
        os.fchmod(fd, 0o600)
        os.write(fd, data)
        os.fsync(fd)
    finally:
        os.close(fd)
    os.replace(tmp, target)
    return target


def write_xauthority(name: str, disp: str) -> str:
    """Write a private 0600 Xauthority file containing a fresh 128-bit
    MIT-MAGIC-COOKIE-1 entry (FamilyWild) for `disp`."""
    num = disp.lstrip(":").encode("ascii")
    proto = b"MIT-MAGIC-COOKIE-1"
    cookie = os.urandom(16)
    entry = b"".join(
        [
            struct.pack("!H", 0xFFFF),  # FamilyWild: matches regardless of hostname
            struct.pack("!H", 0),
            struct.pack("!H", len(num)),
            num,
            struct.pack("!H", len(proto)),
            proto,
            struct.pack("!H", len(cookie)),
            cookie,
        ]
    )
    return write_private_file(xauth_path(name), entry)


def prepare_vncpasswd() -> str:
    """Encode the first line of VNC_PASSWORD_FILE with `vncpasswd -f` into a
    private 0600 runtime file via atomic rename."""
    rdir = runtime_dir()
    check_owned_dir(rdir, create=True)
    target = vncpasswd_path()
    if not VNC_PASSWORD_FILE:
        if os.path.isfile(target) and not os.path.islink(target):
            return target
        raise RuntimeError("BURROW_DESKTOP_VNC_PASSWORD_FILE is not set")
    with open(VNC_PASSWORD_FILE, "r", encoding="utf-8") as f:
        secret = f.readline().rstrip("\r\n")
    if not secret:
        raise RuntimeError(f"VNC password file {VNC_PASSWORD_FILE} is empty")
    res = subprocess.run(
        [VNCPASSWD, "-f"],
        input=(secret + "\n").encode("utf-8"),
        capture_output=True,
        check=True,
        timeout=10,
    )
    if len(res.stdout) < 8:
        raise RuntimeError("vncpasswd produced fewer than 8 bytes")
    return write_private_file(target, res.stdout)


def run_tailscale_serve(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [TAILSCALE, "serve", *args],
        capture_output=True,
        text=True,
        timeout=5,
    )


def in_space(
    n: int,
    *argv: str,
    cwd: str | None = None,
    unit: str | None = None,
    xauthority: str | None = None,
) -> None:
    """Start argv inside space n's memory-capped systemd user slice, bound to
    the spaces daemon lifecycle so daemon exit stops transient space units."""
    env_args = ["-E", f"DISPLAY={display_of(n)}"]
    if xauthority:
        env_args.extend(["-E", f"XAUTHORITY={xauthority}"])
    subprocess.run(
        [
            SYSTEMD_RUN,
            "--user",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            f"--slice=burrow-space-{n}.slice",
            f"--property=PartOf={DAEMON_UNIT}",
            *env_args,
            *([f"--working-directory={cwd}"] if cwd else []),
            *([f"--unit={unit}"] if unit else []),
            "--",
            *argv,
        ],
        check=True,
    )


def des_ecb(key: bytes, data: bytes, encrypt: bool) -> bytes:
    """DES-ECB with bit-reversed key bytes as RFB VncAuth uses (via 3DES with
    one repeated key so OpenSSL's legacy provider is not required)."""
    crypto = ctypes.CDLL(LIBCRYPTO)
    crypto.EVP_CIPHER_CTX_new.restype = crypto.EVP_des_ede3_ecb.restype = ctypes.c_void_p
    ctx = ctypes.c_void_p(crypto.EVP_CIPHER_CTX_new())
    cipher = ctypes.c_void_p(crypto.EVP_des_ede3_ecb())
    k = bytes(int(f"{b:08b}"[::-1], 2) for b in key) * 3
    out, size = ctypes.create_string_buffer(len(data) + 8), ctypes.c_int()
    try:
        ok = (
            crypto.EVP_CipherInit_ex(ctx, cipher, None, k, None, int(encrypt))
            and crypto.EVP_CIPHER_CTX_set_padding(ctx, 0)
            and crypto.EVP_CipherUpdate(ctx, out, ctypes.byref(size), data, len(data))
        )
        if not ok:
            raise ValueError("OpenSSL DES failed")
    finally:
        crypto.EVP_CIPHER_CTX_free(ctx)
    return out.raw[: size.value]


def watch_rfb(vnc_port: int) -> None:
    """Keep one silent RFB 3.8 client connected so TigerVNC does not throttle
    its frame clock to 1 FPS when no human viewer is attached."""
    with open(vncpasswd_path(), "rb") as f:
        hidden = f.read(8)
    if len(hidden) < 8:
        raise OSError("VNC password file is incomplete")
    password = des_ecb(bytes([23, 82, 107, 6, 35, 78, 88, 7]), hidden, encrypt=False)
    with socket.create_connection(("127.0.0.1", vnc_port), timeout=5) as conn, conn.makefile("rb") as srv:
        conn.settimeout(None)

        def read_exact(n: int) -> bytes:
            data = srv.read(n)
            if len(data) < n:
                raise ConnectionError("Xvnc closed RFB connection")
            return data

        read_exact(12)
        conn.sendall(b"RFB 003.008\n")
        read_exact(read_exact(1)[0])
        conn.sendall(b"\x02")
        conn.sendall(des_ecb(password, read_exact(16), encrypt=True))
        if any(read_exact(4)):
            raise ValueError(f"wrong VNC password for port {vnc_port}")
        conn.sendall(b"\x01")
        with contextlib.suppress(ConnectionError, OSError):
            while conn.recv(65536):
                pass


def keep_awake(vnc_port: int, stop: threading.Event, forever: bool = False) -> None:
    for tries in itertools.count():
        if stop.is_set():
            return
        try:
            watch_rfb(vnc_port)
            if not forever:
                return
        except OSError as exc:
            if not forever and tries == 20:
                print(f"port {vnc_port}: {exc}; screen may throttle without a viewer", file=sys.stderr, flush=True)
                return
        except ValueError as exc:
            print(f"{exc}; stopping keep-awake", file=sys.stderr, flush=True)
            return
        if stop.wait(5 if forever else 0.5):
            return


def proc_comm(pid: int) -> str:
    with open(f"/proc/{pid}/comm", errors="replace") as f:
        return f.read().strip()


def proc_stat(pid: int) -> tuple[int, str]:
    with open(f"/proc/{pid}/stat", errors="replace") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    return int(fields[1]), fields[19]


def pidfd_pid(fd: int) -> int | None:
    try:
        with open(f"/proc/self/fdinfo/{fd}", encoding="utf-8", errors="replace") as f:
            for line in f:
                if line.startswith("Pid:"):
                    val = int(line.split(":", 1)[1].strip())
                    return val if val > 0 else None
    except (OSError, ValueError):
        return None
    return None


def inspect_proc(
    pid: int, my_uid: int, want: set[bytes], mark: set[bytes], slice_tag: str
) -> dict | None:
    """Temporarily pin `pid` with a single pidfd, read coherent metadata, and
    close the fd immediately so scanning /proc uses O(1) file descriptors."""
    try:
        fd = os.pidfd_open(pid)
    except OSError:
        return None
    try:
        if pidfd_pid(fd) != pid or os.stat(f"/proc/{pid}").st_uid != my_uid:
            return None
        ppid, started = proc_stat(pid)
        comm = proc_comm(pid)
        with open(f"/proc/{pid}/environ", "rb") as f:
            env = set(f.read().split(b"\0"))
        with open(f"/proc/{pid}/cgroup", encoding="utf-8", errors="replace") as f:
            cgroup = f.read()
        if pidfd_pid(fd) != pid or proc_stat(pid)[1] != started:
            return None
        return {
            "ppid": ppid,
            "started": started,
            "comm": comm,
            "has_disp": not want.isdisjoint(env),
            "has_mark": bool(mark) and not mark.isdisjoint(env),
            "in_slice": slice_tag in cgroup,
        }
    except (OSError, IndexError, ValueError):
        return None
    finally:
        with contextlib.suppress(OSError):
            os.close(fd)


def pin_verified(
    pid: int,
    my_uid: int,
    info: dict,
    want: set[bytes],
    mark: set[bytes],
    slice_tag: str,
    requires_disp: bool,
) -> int | None:
    """Re-open and retain a pidfd for one selected target, verifying its
    identity and matching environment/cgroup while pinned."""
    try:
        fd = os.pidfd_open(pid)
    except OSError:
        return None
    try:
        if pidfd_pid(fd) != pid or os.stat(f"/proc/{pid}").st_uid != my_uid:
            os.close(fd)
            return None
        if proc_stat(pid) != (info["ppid"], info["started"]) or proc_comm(pid) != info["comm"]:
            os.close(fd)
            return None
        with open(f"/proc/{pid}/environ", "rb") as f:
            env = set(f.read().split(b"\0"))
        with open(f"/proc/{pid}/cgroup", encoding="utf-8", errors="replace") as f:
            cgroup = f.read()
        matched = (not want.isdisjoint(env) and slice_tag not in cgroup) if requires_disp else (
            bool(mark) and not mark.isdisjoint(env)
        )
        if not matched or pidfd_pid(fd) != pid or proc_stat(pid)[1] != info["started"]:
            os.close(fd)
            return None
        return fd
    except (OSError, IndexError, ValueError):
        with contextlib.suppress(OSError):
            os.close(fd)
        return None


def on_display(n: int, key: str = "", kept: bool = False) -> dict[int, tuple[int, str]]:
    """Pin this user's processes outside space n's slice that have DISPLAY set
    to space n's display. Pass 1 scans /proc with O(1) open pidfds; Pass 2
    retains verified pidfds only for selected targets."""
    disp = display_of(n)
    want = {f"DISPLAY={disp}".encode(), f"DISPLAY={disp}.0".encode()}
    mark = {f"CLAUDE_CODE_SESSION_ID={key}".encode(), f"CODEX_THREAD_ID={key}".encode()} if key else set()
    slice_tag = f"/burrow-space-{n}.slice/"
    my_uid = os.getuid()
    my_pid = os.getpid()

    procs: dict[int, dict] = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        if pid == my_pid:
            continue
        info = inspect_proc(pid, my_uid, want, mark, slice_tag)
        if info is not None:
            procs[pid] = info

    # Map selected PID -> True if selected directly for DISPLAY, False if ancestor via mark.
    selected: dict[int, bool] = {}
    for pid, info in procs.items():
        if not info["has_disp"] or info["in_slice"]:
            continue
        agent = pid
        visited = set()
        while agent in procs and agent not in visited and procs[agent]["comm"] not in AGENTS:
            visited.add(agent)
            agent = procs[agent]["ppid"]
        agent_has_disp = procs[agent]["has_disp"] if agent in procs else False
        if not kept and (info["comm"] in (TMUX, "timeout") or agent_has_disp):
            continue
        selected[pid] = True
        parent = info["ppid"]
        seen_parents = {pid}
        while (
            mark
            and parent in procs
            and parent not in seen_parents
            and procs[parent]["has_mark"]
            and procs[parent]["comm"] not in AGENTS | {TMUX}
        ):
            seen_parents.add(parent)
            if procs[parent]["comm"] != "timeout" and parent not in selected:
                selected[parent] = False
            parent = procs[parent]["ppid"]

    result: dict[int, tuple[int, str]] = {}
    for pid, requires_disp in selected.items():
        info = procs[pid]
        fd = pin_verified(pid, my_uid, info, want, mark, slice_tag, requires_disp)
        if fd is not None:
            result[pid] = (fd, info["started"])
    return result


def close_pinned(pinned: dict[int, tuple[int, str]]) -> None:
    for fd, _ in pinned.values():
        with contextlib.suppress(OSError):
            os.close(fd)


def sweep(n: int, key: str = "") -> None:
    """Stop shell-started apps on space n via pinned pidfds before removing the
    X server, so apps never leak into the next space that reuses number n."""
    deadline = time.monotonic() + 3.0
    seen: dict[int, str] = {}
    while True:
        procs = on_display(n, key)
        if not procs:
            return
        try:
            new = {p: pair for p, pair in procs.items() if seen.get(p) != pair[1]}
            if new:
                print(f"space {n}: stopping {sorted(new)}", file=sys.stderr, flush=True)
                for pid, (fd, started) in new.items():
                    with contextlib.suppress(OSError):
                        signal.pidfd_send_signal(fd, signal.SIGTERM)
                    seen[pid] = started
            if time.monotonic() > deadline:
                for fd, _ in procs.values():
                    with contextlib.suppress(OSError):
                        signal.pidfd_send_signal(fd, signal.SIGKILL)
                break
        finally:
            close_pinned(procs)
        time.sleep(0.1)

    for _ in range(2):
        time.sleep(0.1)
        left = on_display(n, key)
        try:
            for fd, _ in left.values():
                with contextlib.suppress(OSError):
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
        finally:
            close_pinned(left)


def listens(n: int) -> bool:
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(("127.0.0.1", port_of(n)))
        except OSError:
            return True
    return False


def taken(n: int) -> bool:
    if listens(n) or os.path.exists(f"{X11_DIR}/X{DISPLAY_BASE + n}"):
        return True
    strays = on_display(n, kept=True)
    has_strays = bool(strays)
    close_pinned(strays)
    if has_strays:
        return True
    shutil.rmtree(f"{CACHE_SPACES}/{n}", ignore_errors=True)
    return os.path.exists(f"{CACHE_SPACES}/{n}")


def expected_tailscale_targets(p: int) -> set[str]:
    return {f"localhost:{p}", f"127.0.0.1:{p}", f"tcp://localhost:{p}", f"tcp://127.0.0.1:{p}"}


def tailscale_tcp_ports() -> dict:
    st = run_tailscale_serve("status", "--json")
    if st.returncode != 0:
        raise RuntimeError(f"tailscale serve status failed: {st.stderr.strip()}")
    data = json.loads(st.stdout or "{}") or {}
    ports = data.get("TCP") or {}
    return ports if isinstance(ports, dict) else {}


def tailscale_forward_target(ports: dict, p: int) -> str | None:
    entry = ports.get(str(p))
    if not entry:
        return None
    if isinstance(entry, dict) and isinstance(entry.get("TCPForward"), str):
        return entry["TCPForward"]
    return str(entry)


class Spaces:
    def __init__(self) -> None:
        self.live: dict[int, str] = {}
        self.keys: dict[int, str] = {}
        self.xauths: dict[int, str] = {}
        self.stops: dict[int, threading.Event] = {}
        self.space_locks: dict[int, threading.Lock] = {}
        self.lock = threading.Lock()
        self.sharing = threading.Lock()
        self.owned_forwards: set[int] = set()
        self.shutting_down = False

    def load_owned_forwards(self) -> None:
        path = owned_forwards_path()
        try:
            with open(path, encoding="utf-8") as f:
                raw = json.load(f)
            if isinstance(raw, list):
                self.owned_forwards = {int(p) for p in raw if isinstance(p, int)}
        except (OSError, ValueError):
            self.owned_forwards = set()

    def save_owned_forwards(self) -> None:
        write_private_file(owned_forwards_path(), (json.dumps(sorted(self.owned_forwards)) + "\n").encode())

    def add_tailscale_forward(self, p: int) -> None:
        if not TAILSCALE_SERVE:
            return
        with self.sharing:
            ports = tailscale_tcp_ports()
            target = tailscale_forward_target(ports, p)
            if target is not None and (p not in self.owned_forwards or target not in expected_tailscale_targets(p)):
                if p in self.owned_forwards:
                    self.owned_forwards.discard(p)
                    self.save_owned_forwards()
                raise RuntimeError(f"tailscale serve port {p} is already owned by another forward: {target}")
            res = run_tailscale_serve("--bg", "--tcp", str(p), f"tcp://localhost:{p}")
            if res.returncode != 0:
                raise RuntimeError(f"tailscale serve failed for port {p}: {res.stderr.strip()}")
            self.owned_forwards.add(p)
            self.save_owned_forwards()

    def remove_tailscale_forward(self, p: int) -> bool:
        """Remove one daemon-owned forward if it still points at our loopback
        target. Returns False on timeout/transport failure so batch teardown
        can stop retrying an unresponsive tailscale daemon."""
        if not TAILSCALE_SERVE:
            return True
        with self.sharing:
            if p not in self.owned_forwards:
                return True
            try:
                ports = tailscale_tcp_ports()
                target = tailscale_forward_target(ports, p)
                if target is None:
                    self.owned_forwards.discard(p)
                    self.save_owned_forwards()
                    return True
                if target not in expected_tailscale_targets(p):
                    print(
                        f"tailscale serve port {p} target changed to {target}; relinquishing ownership",
                        file=sys.stderr,
                        flush=True,
                    )
                    self.owned_forwards.discard(p)
                    self.save_owned_forwards()
                    return True
                res = run_tailscale_serve(f"--tcp={p}", "off")
                if res.returncode != 0:
                    print(f"tailscale serve --tcp={p} off failed: {res.stderr.strip()}", file=sys.stderr, flush=True)
                    return True
                self.owned_forwards.discard(p)
                self.save_owned_forwards()
                return True
            except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as exc:
                print(f"tailscale serve cleanup for port {p} failed: {exc}", file=sys.stderr, flush=True)
                return not isinstance(exc, subprocess.TimeoutExpired)

    def cleanup_owned_forwards(self) -> None:
        if not TAILSCALE_SERVE:
            return
        for p in sorted(self.owned_forwards):
            if not self.remove_tailscale_forward(p):
                break

    def create(self, label: str, key: str = "") -> tuple[int, str]:
        with self.lock:
            if self.shutting_down:
                raise RuntimeError("burrow-desktop daemon is shutting down")
            n = next((i for i in range(1, MAX_SPACES + 1) if i not in self.live and not taken(i)), None)
            if n is None:
                raise RuntimeError(f"all {MAX_SPACES} spaces are in use")
            self.live[n] = label
            space_lock = self.space_locks.setdefault(n, threading.Lock())
        with space_lock:
            try:
                with self.lock:
                    if self.shutting_down or n not in self.live:
                        raise RuntimeError("burrow-desktop daemon is shutting down")
                xauth = self.start(n, key)
                with self.lock:
                    if self.shutting_down:
                        raise RuntimeError("burrow-desktop daemon is shutting down")
            except Exception:
                self._destroy_locked(n)
                raise
        return n, xauth

    def run_in_space(
        self, n: int, *argv: str, cwd: str | None = None, unit: str | None = None, xauthority: str | None = None
    ) -> None:
        with self.lock:
            if self.shutting_down or n not in self.live:
                raise RuntimeError("space is no longer live")
            space_lock = self.space_locks.setdefault(n, threading.Lock())
        with space_lock:
            with self.lock:
                if self.shutting_down or n not in self.live:
                    raise RuntimeError("space is no longer live")
            in_space(n, *argv, cwd=cwd, unit=unit, xauthority=xauthority)

    def start(self, n: int, key: str) -> str:
        os.makedirs(f"{CACHE_SPACES}/{n}", mode=0o700, exist_ok=True)
        pw = prepare_vncpasswd()
        xauth = write_xauthority(f"space-{n}", display_of(n))
        with self.lock:
            self.xauths[n] = xauth
            stop_ev = threading.Event()
            self.stops[n] = stop_ev
        in_space(
            n,
            *xvnc_argv(display_of(n), port_of(n), xauth, pw, f"{os.uname().nodename} space {n}"),
            xauthority=xauth,
        )
        sock_path = f"{X11_DIR}/X{DISPLAY_BASE + n}"
        for _ in range(100):
            if os.path.exists(sock_path):
                break
            time.sleep(0.1)
        if not os.path.exists(sock_path):
            raise RuntimeError(f"Xvnc did not create {sock_path}")
        threading.Thread(target=keep_awake, args=(port_of(n), stop_ev), daemon=True).start()
        wm_args = [OPENBOX] + (["--config-file", OPENBOX_RC] if OPENBOX_RC else [])
        in_space(n, *wm_args, xauthority=xauth)
        self.add_tailscale_forward(port_of(n))
        if re.fullmatch(r"[A-Za-z0-9-]{1,64}", key):
            with self.lock:
                self.keys[n] = key
                check_owned_dir(BY_KEY, create=True)
                tmp = f"{BY_KEY}/.{key}.{os.getpid()}.{n}"
                with open(tmp, "w", encoding="utf-8") as f:
                    f.write(f"{display_of(n)}\n{xauth}\n")
                os.chmod(tmp, 0o600)
                os.replace(tmp, f"{BY_KEY}/{key}")
        return xauth

    def _destroy_locked(self, n: int, remove_forward: bool = True) -> None:
        with self.lock:
            if n not in self.live:
                return
            key = self.keys.pop(n, "")
            xauth = self.xauths.pop(n, "")
            stop_ev = self.stops.pop(n, None)
            if key:
                with contextlib.suppress(OSError):
                    path = f"{BY_KEY}/{key}"
                    if not os.path.islink(path):
                        with open(path, encoding="utf-8") as f:
                            if f.readline().strip() == display_of(n):
                                os.remove(path)
        try:
            if stop_ev is not None:
                stop_ev.set()
            with contextlib.suppress(Exception):
                sweep(n, key)
            with contextlib.suppress(OSError, subprocess.SubprocessError):
                subprocess.run([SYSTEMCTL, "--user", "stop", f"burrow-space-{n}.slice"], capture_output=True, timeout=10)
        finally:
            shutil.rmtree(f"{CACHE_SPACES}/{n}", ignore_errors=True)
            if xauth:
                with contextlib.suppress(OSError):
                    os.remove(xauth)
            with contextlib.suppress(OSError):
                os.remove(f"{X11_DIR}/X{DISPLAY_BASE + n}")
            with self.lock:
                self.live.pop(n, None)
        if remove_forward:
            self.remove_tailscale_forward(port_of(n))

    def destroy(self, n: int, remove_forward: bool = True) -> None:
        with self.lock:
            space_lock = self.space_locks.setdefault(n, threading.Lock())
        with space_lock:
            self._destroy_locked(n, remove_forward=remove_forward)

    def destroy_all(self) -> None:
        with self.lock:
            self.shutting_down = True
            active = list(self.live.keys())
        for n in active:
            try:
                self.destroy(n, remove_forward=False)
            except Exception as exc:
                print(f"space {n}: teardown error: {exc}", file=sys.stderr, flush=True)
        self.cleanup_owned_forwards()


SPACES = Spaces()


class Session(socketserver.StreamRequestHandler):
    def handle(self) -> None:
        n = None
        xauth = None
        try:
            for line in self.rfile:
                try:
                    req = json.loads(line)
                    op = req.get("op")
                    if op == "create" and n is None:
                        n, xauth = SPACES.create(str(req.get("label", "agent"))[:120], str(req.get("key", "")))
                        reply = {"n": n, "display": display_of(n), "port": port_of(n), "xauthority": xauth}
                    elif op == "run" and n is not None:
                        argv = req["argv"]
                        if not isinstance(argv, list) or not argv or not all(isinstance(a, str) for a in argv):
                            raise ValueError("argv must be a non-empty list of strings")
                        SPACES.run_in_space(n, *argv, cwd=req.get("cwd"), unit=req.get("unit"), xauthority=xauth)
                        reply = {"ok": True}
                    elif op == "list":
                        with SPACES.lock:
                            reply = {"spaces": {str(k): v for k, v in sorted(SPACES.live.items())}}
                    else:
                        reply = {"error": f"bad request {op!r}"}
                except Exception as exc:
                    reply = {"error": str(exc)}
                self.wfile.write((json.dumps(reply) + "\n").encode())
                self.wfile.flush()
        finally:
            if n is not None:
                SPACES.destroy(n)


class Server(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


def run_daemon() -> None:
    check_owned_dir(DIR, create=True)
    check_owned_dir(BY_KEY, create=True)
    prepare_vncpasswd()
    SPACES.load_owned_forwards()
    SPACES.cleanup_owned_forwards()
    for path in glob.glob(f"{BY_KEY}/*"):
        if os.path.islink(path):
            os.remove(path)
            continue
        with contextlib.suppress(OSError):
            with open(path, encoding="utf-8") as f:
                raw = f.readline().strip()
            m = re.fullmatch(r":(\d+)", raw)
            if m:
                n = int(m[1]) - DISPLAY_BASE
                if 1 <= n <= MAX_SPACES:
                    sweep(n, os.path.basename(path))
            os.remove(path)
    subprocess.run([SYSTEMCTL, "--user", "stop", "burrow-space-*.slice"], capture_output=True)
    shutil.rmtree(CACHE_SPACES, ignore_errors=True)
    if os.path.exists(SOCK) or os.path.islink(SOCK):
        os.remove(SOCK)

    stop_lobby = threading.Event()
    threading.Thread(target=keep_awake, args=(MAIN_PORT, stop_lobby, True), daemon=True).start()
    with Server(SOCK, Session) as srv:
        os.chmod(SOCK, 0o600)

        def on_signal(_signum, _frame) -> None:
            threading.Thread(target=srv.shutdown, daemon=True).start()

        signal.signal(signal.SIGTERM, on_signal)
        signal.signal(signal.SIGINT, on_signal)
        try:
            srv.serve_forever()
        finally:
            stop_lobby.set()
            SPACES.destroy_all()
            with contextlib.suppress(OSError):
                os.remove(SOCK)


def run_display() -> None:
    """Prepare the VNC password and private Xauthority cookie, and exec the
    shared lobby Xvnc on MAIN_DISPLAY."""
    pw = prepare_vncpasswd()
    xauth = write_xauthority("main", MAIN_DISPLAY)
    os.execvp(XVNC, xvnc_argv(MAIN_DISPLAY, MAIN_PORT, xauth, pw, f"{os.uname().nodename} desktop"))


def connect() -> socket.socket:
    check_owned_dir(DIR, create=False)
    conn = socket.socket(socket.AF_UNIX)
    conn.settimeout(10)
    conn.connect(SOCK)
    return conn


def rpc(conn: socket.socket, msg: dict) -> dict:
    conn.sendall((json.dumps(msg) + "\n").encode())
    line = conn.makefile("r", encoding="utf-8").readline()
    if not line:
        raise RuntimeError("burrow-desktop daemon closed connection")
    return json.loads(line)


def live_spaces() -> dict[str, str]:
    with connect() as conn:
        reply = rpc(conn, {"op": "list"})
        if "error" in reply:
            raise RuntimeError(reply["error"])
        return reply["spaces"]


def main() -> None:
    cmd = sys.argv[1] if len(sys.argv) > 1 else ""
    if cmd == "daemon":
        run_daemon()
    elif cmd == "display":
        run_display()
    elif cmd == "list":
        for k, label in live_spaces().items():
            n = int(k)
            print(f"{n}\t{display_of(n)}\t{port_of(n)}\t{label}")
    elif cmd == "view":
        if len(sys.argv) < 3 or not sys.argv[2].isdigit():
            sys.exit("usage: burrow-desktop view N")
        n = int(sys.argv[2])
        if not (1 <= n <= MAX_SPACES):
            sys.exit(f"space {n} out of range 1..{MAX_SPACES}")
        pw = prepare_vncpasswd()
        os.execvp(
            VNCVIEWER,
            [VNCVIEWER, "-FullScreen", "-ViewOnly", "-PasswordFile", pw, f"127.0.0.1::{port_of(n)}"],
        )
    elif cmd == "menu":
        def item(label: str, command: str) -> str:
            return f'<item label="{escape(label, quote=True)}"><action name="Execute"><command>{escape(command, quote=True)}</command></action></item>'

        try:
            screens = [item(f"{k}  {label}", f"{SELF_BIN} view {k}") for k, label in live_spaces().items()]
        except OSError:
            screens = []
        print(
            "<openbox_pipe_menu>",
            '<separator label="Agent screens"/>',
            *(screens or ['<item label="None right now"/>']),
            "<separator/>",
            item("Browser", f"{CHROME} --password-store=basic --no-first-run --no-default-browser-check"),
            "</openbox_pipe_menu>",
            sep="\n",
        )
    elif cmd == "hold":
        with connect() as conn:
            print(json.dumps(rpc(conn, {"op": "create", "label": "manual"})))
            input("Holding space. Press Enter or Ctrl+C to destroy it. ")
    else:
        print("usage: burrow-desktop {daemon|display|list|view N|menu|hold}", file=sys.stderr)
        sys.exit(2)


if __name__ == "__main__":
    main()
