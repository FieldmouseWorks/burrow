# Checks for burrow.desktop: NixOS module wiring/assertions, real packaged Xvnc
# flag verification, and hermetic tests for `space.py` and `mcp.py`.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  host =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          users.users.dev.linger = true;
          burrow.desktop = {
            enable = true;
            vncPasswordFile = "/run/secrets/burrow-vnc-password";
          };
        }
      ];
    }).config;

  slicePkg = lib.findFirst (
    p: builtins.pathExists "${p}/lib/systemd/user/burrow-space-.slice.d/50-burrow-limit.conf"
  ) null host.systemd.packages;
  desktopCheck = host.burrow.health.checks.desktop;
  userSvcs = host.systemd.user.services;

  testPy = pkgs.writeText "desktop-test.py" ''
    import importlib.util, json, os, pathlib, signal, socket, stat, subprocess, sys, tempfile, textwrap, time

    space_path, mcp_path, xvnc_bin = sys.argv[1:4]

    # S1: Verify space.py does not pass -rendernode (real Xvnc argv check runs after loading space_mod).
    space_src = pathlib.Path(space_path).read_text()
    assert "-rendernode" not in space_src, "space.py must not pass -rendernode"

    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        spaces_dir = root / "spaces"
        x11_dir = root / "x11"
        cache_dir = root / "cache"
        rt_dir = root / "runtime"
        bins = root / "bin"
        for d in (x11_dir, cache_dir, rt_dir, bins):
            d.mkdir(mode=0o700)

        pw_file = root / "vnc-pw.txt"
        pw_file.write_text("secret12\n")

        def make_exe(name, body):
            p = bins / name
            p.write_text(f"#!{sys.executable}\n" + textwrap.dedent(body))
            p.chmod(0o755)
            return str(p)

        vncpasswd_bin = make_exe(
            "vncpasswd",
            """
            import sys
            _ = sys.stdin.read()
            sys.stdout.buffer.write(b"12345678")
            """,
        )
        run_log = root / "systemd-run.log"
        systemd_run_bin = make_exe(
            "systemd-run",
            f"""
            import json, os, socket, sys
            args = sys.argv[1:]
            with open({str(run_log)!r}, "a") as f:
                f.write(json.dumps(args) + "\\n")
            if "--" in args:
                cmd = args[args.index("--") + 1:]
                if cmd and os.path.basename(cmd[0]) == "Xvnc":
                    disp = cmd[1].lstrip(":")
                    sock_path = os.path.join({str(x11_dir)!r}, f"X{{disp}}")
                    if os.path.exists(sock_path):
                        os.unlink(sock_path)
                    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                    s.bind(sock_path)
                    s.listen(1)
                    s.close()
            """,
        )
        ctl_log = root / "systemctl.log"
        systemctl_bin = make_exe(
            "systemctl",
            f"""
            import json, sys
            with open({str(ctl_log)!r}, "a") as f:
                f.write(json.dumps(sys.argv[1:]) + "\\n")
            """,
        )
        ts_state = root / "ts-state.json"
        ts_state.write_text(json.dumps({"TCP": {"35912": {"TCPForward": "localhost:9999"}}}))
        tailscale_bin = make_exe(
            "tailscale",
            f"""
            import json, pathlib, sys
            args = sys.argv[1:]
            p = pathlib.Path({str(ts_state)!r})
            st = json.loads(p.read_text())
            if args == ["serve", "status", "--json"]:
                print(json.dumps(st))
            elif args[:3] == ["serve", "--bg", "--tcp"]:
                st.setdefault("TCP", {{}})[args[3]] = {{"TCPForward": args[4].removeprefix("tcp://")}}
                p.write_text(json.dumps(st))
            elif len(args) == 3 and args[0] == "serve" and args[1].startswith("--tcp=") and args[2] == "off":
                st.setdefault("TCP", {{}}).pop(args[1].split("=", 1)[1], None)
                p.write_text(json.dumps(st))
            else:
                sys.stderr.write(f"unexpected tailscale args: {{args}}\\n")
                sys.exit(2)
            """,
        )
        xdpyinfo_log = root / "xdpyinfo.log"
        xdpyinfo_bin = make_exe(
            "xdpyinfo",
            f"""
            import os
            with open({str(xdpyinfo_log)!r}, "a") as f:
                f.write(os.environ.get("XAUTHORITY", "") + "\\n")
            """,
        )
        xprop_bin = make_exe(
            "xprop",
            """
            import sys
            if "_NET_CLIENT_LIST" in sys.argv:
                print("_NET_CLIENT_LIST(WINDOW): window id # 0x100, 0x200")
            elif "_NET_WM_WINDOW_TYPE" in sys.argv:
                wid = sys.argv[sys.argv.index("-id") + 1]
                print(
                    "_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_DOCK"
                    if wid == "0x100"
                    else "_NET_WM_WINDOW_TYPE(ATOM) = _NET_WM_WINDOW_TYPE_NORMAL"
                )
            """,
        )
        xwininfo_bin = make_exe(
            "xwininfo",
            """
            print("  Absolute upper-left X:  10")
            print("  Absolute upper-left Y:  20")
            print("  Width: 800")
            print("  Height: 600")
            """,
        )
        xdotool_log = root / "xdotool.log"
        xdotool_bin = make_exe(
            "xdotool",
            f"""
            import json, sys
            args = sys.argv[1:]
            with open({str(xdotool_log)!r}, "a") as f:
                f.write(json.dumps(args) + "\\n")
            if args[:1] == ["getwindowname"]:
                print("Test Window")
            elif args[:1] == ["key"] and "BadKeyName" in args:
                sys.stderr.write("No such key name 'BadKeyName'. Ignoring it.\\n")
                sys.exit(0)
            """,
        )
        xmodmap_log = root / "xmodmap.log"
        xmodmap_bin = make_exe(
            "xmodmap",
            f"""
            import json, sys
            args = sys.argv[1:]
            with open({str(xmodmap_log)!r}, "a") as f:
                f.write(json.dumps(args) + "\\n")
            if args == ["-pke"]:
                print("keycode 200 =")
                print("keycode 201 =")
            """,
        )
        import_bin = make_exe("import", "import sys; sys.stdout.buffer.write(b'\\x89PNGfake')\n")

        env = {
            "PATH": os.environ["PATH"],
            "XDG_RUNTIME_DIR": str(rt_dir),
            "BURROW_DESKTOP_SELF": "/nix/store/fake-burrow-desktop/bin/burrow-desktop",
            "BURROW_DESKTOP_DIR": str(spaces_dir),
            "BURROW_DESKTOP_X11_DIR": str(x11_dir),
            "BURROW_DESKTOP_CACHE_DIR": str(cache_dir),
            "BURROW_DESKTOP_DISPLAY_BASE": "150",
            "BURROW_DESKTOP_VNC_PORT_BASE": "35910",
            "BURROW_DESKTOP_MAX_SPACES": "4",
            "BURROW_DESKTOP_TAILSCALE_SERVE": "1",
            "BURROW_DESKTOP_TAILSCALE": tailscale_bin,
            "BURROW_DESKTOP_VNC_PASSWORD_FILE": str(pw_file),
            "BURROW_DESKTOP_VNCPASSWD": vncpasswd_bin,
            "BURROW_DESKTOP_XVNC": "/fake/Xvnc",
            "BURROW_DESKTOP_OPENBOX": "/fake/openbox",
            "BURROW_DESKTOP_SYSTEMD_RUN": systemd_run_bin,
            "BURROW_DESKTOP_SYSTEMCTL": systemctl_bin,
            "BURROW_DESKTOP_XDPYINFO": xdpyinfo_bin,
            "BURROW_DESKTOP_XPROP": xprop_bin,
            "BURROW_DESKTOP_XWININFO": xwininfo_bin,
            "BURROW_DESKTOP_XDOTOOL": xdotool_bin,
            "BURROW_DESKTOP_XMODMAP": xmodmap_bin,
            "BURROW_DESKTOP_IMPORT": import_bin,
            "BURROW_DESKTOP_CHROME": "/fake/chromium",
            "BURROW_DESKTOP_BASH": "/bin/sh",
            "BURROW_DESKTOP_KEYS_WAIT": "0.01",
        }
        os.environ.update(env)

        # Load space.py as a module and test Xvnc CLI flags, check_owned_dir, prepare_vncpasswd, and S6 tailscale ownership.
        spec = importlib.util.spec_from_file_location("space_mod", space_path)
        space_mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(space_mod)

        # S1: Execute the real packaged TigerVNC Xvnc option parser against space.py's exact argv.
        real_argv = [xvnc_bin, *space_mod.xvnc_argv(":199", 0, "/tmp/x", "/tmp/p", "test")[1:], "-help"]
        ok_res = subprocess.run(real_argv, capture_output=True, text=True)
        assert ok_res.returncode == 0, f"real Xvnc rejected space.py argv: {ok_res.stderr}"
        bad_res = subprocess.run([*real_argv[:-1], "-rendernode", "/dev/dri/renderD128", "-help"], capture_output=True, text=True)
        assert bad_res.returncode != 0, "expected real Xvnc to reject -rendernode"

        sym = root / "sym-dir"
        sym.symlink_to(cache_dir)
        try:
            space_mod.check_owned_dir(str(sym), create=False)
            raise AssertionError("symlink dir should have been rejected")
        except RuntimeError:
            pass

        pw_out = pathlib.Path(space_mod.prepare_vncpasswd())
        assert stat.S_IMODE(pw_out.stat().st_mode) == 0o600
        assert pw_out.read_bytes() == b"12345678"

        # S6: pre-existing unowned Tailscale forward on 35912 must be refused and never deleted;
        # a recorded forward whose target was replaced by another service must be relinquished, not deleted.
        sp = space_mod.Spaces()
        try:
            sp.add_tailscale_forward(35912)
            raise AssertionError("unowned tailscale forward on 35912 should be refused")
        except RuntimeError as exc:
            assert "already owned" in str(exc), exc
        sp.add_tailscale_forward(35911)
        assert 35911 in sp.owned_forwards
        # Simulate another service overwriting 35911's target.
        ts_mut = json.loads(ts_state.read_text())
        ts_mut["TCP"]["35911"] = {"TCPForward": "localhost:7777"}
        ts_state.write_text(json.dumps(ts_mut))
        sp.remove_tailscale_forward(35911)
        assert 35911 not in sp.owned_forwards, "stale ownership must be relinquished"
        assert json.loads(ts_state.read_text())["TCP"]["35911"]["TCPForward"] == "localhost:7777"
        # Restore 35911 clean, add & remove our own forward normally.
        ts_mut["TCP"].pop("35911")
        ts_state.write_text(json.dumps(ts_mut))
        sp.add_tailscale_forward(35911)
        assert 35911 in sp.owned_forwards
        sp.cleanup_owned_forwards()
        ts_after = json.loads(ts_state.read_text())["TCP"]
        assert "35911" not in ts_after and "35912" in ts_after, ts_after

        # S4: Shutdown racing with an in-flight create() must wait for and tear down the space.
        import threading as _threading
        sp_race = space_mod.Spaces()
        started_ev = _threading.Event()
        release_ev = _threading.Event()
        def slow_start(n, key):
            started_ev.set()
            release_ev.wait(5)
            os.makedirs(f"{cache_dir}/{n}", exist_ok=True)
            return space_mod.write_xauthority(f"space-{n}", space_mod.display_of(n))
        sp_race.start = slow_start
        create_err = []
        def do_create():
            try:
                sp_race.create("race", "k-race")
            except Exception as exc:
                create_err.append(exc)
        t_create = _threading.Thread(target=do_create)
        t_create.start()
        assert started_ev.wait(5)
        t_stop = _threading.Thread(target=sp_race.destroy_all)
        t_stop.start()
        time.sleep(0.05)
        release_ev.set()
        t_create.join(timeout=5)
        t_stop.join(timeout=5)
        assert create_err and "shutting down" in str(create_err[0]), create_err
        assert sp_race.live == {}, sp_race.live
        assert not (cache_dir / "1").exists()

        # S9: Tailscale TimeoutExpired during shutdown must finish all local teardown first
        # and stop retrying after the first timeout so shutdown never hits TimeoutStopSec.
        sp_to = space_mod.Spaces()
        for n_idx in range(1, 6):
            sp_to.live[n_idx] = f"s{n_idx}"
            sp_to.owned_forwards.add(space_mod.port_of(n_idx))
            (cache_dir / str(n_idx)).mkdir(parents=True, exist_ok=True)
        orig_run_ts = space_mod.run_tailscale_serve
        ts_calls = []
        def fail_ts(*_a):
            ts_calls.append(_a)
            assert sp_to.live == {}, "all local teardown must complete before tailscale cleanup"
            raise subprocess.TimeoutExpired(["tailscale"], 5)
        space_mod.run_tailscale_serve = fail_ts
        try:
            sp_to.destroy_all()
        finally:
            space_mod.run_tailscale_serve = orig_run_ts
        assert sp_to.live == {}, sp_to.live
        assert len(ts_calls) == 1, f"should stop after first timeout, got {len(ts_calls)} calls"
        for n_idx in range(1, 6):
            assert not (cache_dir / str(n_idx)).exists()

        # S10: on_display() uses O(1) scan fds and still pins a matching target under a tight RLIMIT_NOFILE.
        import resource as _resource
        sleeper = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(30)"],
            env={**os.environ, "DISPLAY": ":151"},
        )
        try:
            soft, hard = _resource.getrlimit(_resource.RLIMIT_NOFILE)
            open_fds = len(os.listdir("/proc/self/fd"))
            _resource.setrlimit(_resource.RLIMIT_NOFILE, (min(soft, open_fds + 16), hard))
            try:
                found = space_mod.on_display(1)
                try:
                    assert sleeper.pid in found, f"expected sleeper {sleeper.pid} in {list(found)}"
                finally:
                    space_mod.close_pinned(found)
            finally:
                _resource.setrlimit(_resource.RLIMIT_NOFILE, (soft, hard))
        finally:
            sleeper.terminate()
            sleeper.wait(timeout=5)

        # Start the real daemon subprocess and test socket lifecycle, Xauthority, menu, MCP, and SIGTERM teardown.
        daemon_proc = subprocess.Popen([sys.executable, "-I", space_path, "daemon"], env=env)
        try:
            sock_file = spaces_dir / "ctl.sock"
            for _ in range(100):
                if sock_file.exists():
                    break
                time.sleep(0.05)
            assert sock_file.exists(), "ctl.sock did not appear"
            assert stat.S_IMODE(sock_file.stat().st_mode) == 0o600

            # 1. Raw socket lifecycle: create -> Xauthority (-auth, 0600) -> menu uses SELF_BIN -> disconnect destroys.
            with socket.socket(socket.AF_UNIX) as c:
                c.connect(str(sock_file))
                c.sendall(b'{"op":"create","label":"test","key":"sess-1"}\n')
                reply = json.loads(c.makefile("r").readline())
                assert reply["n"] == 1 and reply["display"] == ":151" and reply["port"] == 35911, reply
                xauth_f = pathlib.Path(reply["xauthority"])
                assert xauth_f.is_file() and stat.S_IMODE(xauth_f.stat().st_mode) == 0o600
                assert b"MIT-MAGIC-COOKIE-1" in xauth_f.read_bytes()
                assert (spaces_dir / "by-key" / "sess-1").read_text() == f":151\n{xauth_f}\n"

                run_lines = [json.loads(ln) for ln in run_log.read_text().splitlines()]
                xvnc_call = next(r for r in run_lines if "/fake/Xvnc" in r)
                assert "--property=PartOf=burrow-desktop-spaced.service" in xvnc_call, xvnc_call
                assert "-auth" in xvnc_call and str(xauth_f) in xvnc_call, xvnc_call

                # S8: menu must emit absolute SELF_BIN path, not bare burrow-desktop.
                menu_xml = subprocess.check_output([sys.executable, "-I", space_path, "menu"], env=env, text=True)
                assert "/nix/store/fake-burrow-desktop/bin/burrow-desktop view 1" in menu_xml, menu_xml
            for _ in range(100):
                if not (spaces_dir / "by-key" / "sess-1").exists() and not xauth_f.exists():
                    break
                time.sleep(0.05)
            assert not (spaces_dir / "by-key" / "sess-1").exists(), "by-key should be removed on disconnect"
            assert not xauth_f.exists(), "per-space xauth should be removed on destroy"

            # 2. MCP stdio server with nested Codex session (S7) + XAUTHORITY propagation (S3).
            mcp_proc = subprocess.Popen(
                [sys.executable, "-I", mcp_path],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
                env={
                    **env,
                    "BURROW_AGENT": "codex",
                    "CLAUDE_CODE_SESSION_ID": "outer-claude",
                },
            )
            try:
                def mcp_call(rid, method, params=None):
                    mcp_proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params or {}}) + "\n")
                    mcp_proc.stdin.flush()
                    return json.loads(mcp_proc.stdout.readline())

                init = mcp_call(1, "initialize", {})
                assert init["result"]["serverInfo"]["name"] == "burrow-desktop", init
                info = mcp_call(2, "tools/call", {"name": "screen_info", "arguments": {}, "_meta": {"threadId": "codex-inner"}})
                assert not info["result"].get("isError"), info
                # S7: Codex threadId won over inherited CLAUDE_CODE_SESSION_ID.
                assert (spaces_dir / "by-key" / "codex-inner").exists()
                assert not (spaces_dir / "by-key" / "outer-claude").exists()
                # S3: xdpyinfo received XAUTHORITY.
                assert "xauth-space-1" in xdpyinfo_log.read_text()

                x151 = x11_dir / "X151"
                if x151.exists():
                    x151.unlink()
                xsrv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                xsrv.bind(str(x151))
                xsrv.listen(64)
                try:
                    wins = mcp_call(3, "tools/call", {"name": "windows", "arguments": {}})
                    assert wins["result"]["content"][0]["text"] == "0x200 10 20 800 600 Test Window", wins

                    bad_key = mcp_call(4, "tools/call", {"name": "key", "arguments": {"keys": "BadKeyName"}})
                    assert bad_key["result"].get("isError") is True, bad_key

                    uni = mcp_call(5, "tools/call", {"name": "type_text", "arguments": {"text": "café"}})
                    assert not uni["result"].get("isError"), uni
                    assert "U00E9" in xmodmap_log.read_text()

                    bad_url = mcp_call(6, "tools/call", {"name": "open_url", "arguments": {"url": "file:///etc/passwd"}})
                    assert bad_url["result"].get("isError") is True, bad_url
                    good_url = mcp_call(7, "tools/call", {"name": "open_url", "arguments": {"url": "https://example.com"}})
                    assert not good_url["result"].get("isError"), good_url
                finally:
                    xsrv.close()
            finally:
                mcp_proc.stdin.close()
                mcp_proc.wait(timeout=10)

            # Wait for mcp_proc's space 1 to finish teardown completely (`list` returns empty).
            for _ in range(100):
                if subprocess.check_output([sys.executable, "-I", space_path, "list"], env=env, text=True).strip() == "":
                    break
                time.sleep(0.05)

            # 3. S4: SIGTERM while a space is still held open tears down slice, by-key, owned forward, and ctl.sock.
            holder = socket.socket(socket.AF_UNIX)
            holder.connect(str(sock_file))
            holder.sendall(b'{"op":"create","label":"sigterm","key":"sess-term"}\n')
            term_reply = json.loads(holder.makefile("r").readline())
            assert "error" not in term_reply and term_reply["n"] == 1, term_reply
            assert (spaces_dir / "by-key" / "sess-term").exists()
            assert "35911" in json.loads(ts_state.read_text())["TCP"]

            daemon_proc.send_signal(signal.SIGTERM)
            daemon_proc.wait(timeout=10)
            holder.close()
            assert not (spaces_dir / "by-key" / "sess-term").exists(), "SIGTERM must remove by-key"
            assert not sock_file.exists(), "SIGTERM must remove ctl.sock"
            ts_final = json.loads(ts_state.read_text())["TCP"]
            assert "35911" not in ts_final and "35912" in ts_final, ts_final
            assert any("burrow-space-1.slice" in ln for ln in ctl_log.read_text().splitlines())
        finally:
            if daemon_proc.poll() is None:
                daemon_proc.terminate()
                daemon_proc.wait(timeout=10)
  '';
in
assert slicePkg != null;
assert lib.elem "x /tmp/burrow-desktop" host.systemd.tmpfiles.rules;
assert userSvcs.burrow-desktop-spaced.unitConfig.ConditionUser == "dev";
assert userSvcs.burrow-desktop-display.unitConfig.ConditionUser == "dev";
assert userSvcs.burrow-desktop-wm.unitConfig.ConditionUser == "dev";
assert userSvcs.burrow-desktop-wm.environment.XAUTHORITY == "%t/burrow-desktop/xauth-main";
assert lib.hasInfix "burrow-desktop list" desktopCheck;
assert lib.hasInfix "xauth-main" desktopCheck;
pkgs.runCommand "desktop-check" { nativeBuildInputs = [ pkgs.python3 ]; } ''
  grep -qxF 'MemoryMax=6G' ${slicePkg}/lib/systemd/user/burrow-space-.slice.d/50-burrow-limit.conf
  grep -qxF 'MemorySwapMax=0' ${slicePkg}/lib/systemd/user/burrow-space-.slice.d/50-burrow-limit.conf
  python3 ${testPy} ${../modules/desktop/space.py} ${../modules/desktop/mcp.py} ${pkgs.tigervnc}/bin/Xvnc
  touch $out
''
