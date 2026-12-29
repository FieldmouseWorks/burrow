# Checks for burrow.agents: generated manifest, Claude CLAUDE.md + JSON /
# Codex TOML validity, SessionStart hook safety, shell.sh DISPLAY resolution
# rules, desktop option alignment, and the `agents` readiness health check.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  host =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.desktop.socketDir = "/tmp/burrow-agents-test";
          burrow.agents = {
            enable = true;
            claude.enable = true;
            codex.enable = true;
            spacesDir = "/tmp/burrow-agents-test";
            manifest.extra = "- Custom host note.";
          };
        }
      ];
    }).config;

  mismatchedDesktop =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
          burrow.desktop.socketDir = "/tmp/burrow-desktop-a";
          burrow.agents = {
            enable = true;
            spacesDir = "/tmp/burrow-desktop-b";
          };
        }
      ];
    }).config;

  manifest = host.environment.etc."burrow/AGENTS.md".text;
  manifestSrc = host.environment.etc."burrow/AGENTS.md".source;
  claudeMd = host.environment.etc."claude-code/CLAUDE.md".text;
  claudeMdSrc = host.environment.etc."claude-code/CLAUDE.md".source;
  shellHookSrc = host.environment.etc."burrow/agent/shell.sh".source;
  claudeJsonSrc = host.environment.etc."claude-code/managed-settings.json".source;
  codexToml = host.environment.etc."codex/managed_config.toml".source;
  readinessScript = pkgs.writeShellScript "agents-readiness-check" ''
    export PATH="$TEST_MOCK_BIN:${
      lib.makeBinPath (
        with pkgs;
        [
          coreutils
          gnugrep
        ]
      )
    }"
    ${host.burrow.health.checks.agents}
  '';
in
assert lib.hasInfix "burrow-undo" manifest;
assert lib.hasInfix "burrow-browser" manifest;
assert lib.hasInfix "burrow-gate" manifest;
assert lib.hasInfix "Custom host note." manifest;
assert claudeMd == manifest;
assert lib.any (
  a: !a.assertion && lib.hasInfix "burrow.desktop.socketDir" a.message
) mismatchedDesktop.assertions;
pkgs.runCommand "agents-check"
  {
    nativeBuildInputs = [
      pkgs.python3
      pkgs.bash
    ];
  }
  ''
    python3 - "${shellHookSrc}" "${claudeJsonSrc}" "${codexToml}" "${manifestSrc}" "${claudeMdSrc}" "${readinessScript}" "${host.system.path}/bin" <<'PY'
    import json, os, pathlib, shutil, socket, subprocess, sys, tempfile, tomllib

    shell_sh, claude_path, codex_path, manifest_path, claude_md_path, readiness_bin, system_bin = sys.argv[1:8]

    # 1. Validate Claude JSON and Codex TOML.
    claude = json.loads(pathlib.Path(claude_path).read_text())
    assert claude["env"]["BASH_ENV"] == "/etc/burrow/agent/shell.sh", claude
    assert claude["env"]["BURROW_AGENT"] == "claude", claude
    hook_cmd = claude["hooks"]["SessionStart"][0]["hooks"][0]["command"]

    codex = tomllib.loads(pathlib.Path(codex_path).read_text())
    assert codex["features"]["shell_snapshot"] is False, codex
    assert codex["shell_environment_policy"]["set"]["BASH_ENV"] == "/etc/burrow/agent/shell.sh", codex
    assert codex["shell_environment_policy"]["set"]["BURROW_AGENT"] == "codex", codex
    assert "Custom host note." in codex["developer_instructions"], codex

    # 2. Validate Claude SessionStart hook only writes to matching non-symlink paths.
    with tempfile.TemporaryDirectory() as tmp:
        good = pathlib.Path(tmp) / "session-env" / "abc" / "sessionstart-hook-1.sh"
        good.parent.mkdir(parents=True)
        good.touch()
        subprocess.run(["bash", "-c", hook_cmd], env={**os.environ, "CLAUDE_ENV_FILE": str(good)}, check=True)
        assert ". /etc/burrow/agent/shell.sh" in good.read_text()

        bad_path = pathlib.Path(tmp) / "other.sh"
        bad_path.touch()
        subprocess.run(["bash", "-c", hook_cmd], env={**os.environ, "CLAUDE_ENV_FILE": str(bad_path)}, check=True)
        assert bad_path.read_text() == ""

        traversal = pathlib.Path(tmp) / "session-env" / ".." / "session-env" / "abc" / "sessionstart-hook-2.sh"
        real_target = pathlib.Path(tmp) / "session-env" / "abc" / "sessionstart-hook-2.sh"
        real_target.touch()
        subprocess.run(["bash", "-c", hook_cmd], env={**os.environ, "CLAUDE_ENV_FILE": str(traversal)}, check=True)
        assert real_target.read_text() == ""

        sym = pathlib.Path(tmp) / "session-env" / "abc" / "sessionstart-hook-3.sh"
        sym.symlink_to(bad_path)
        subprocess.run(["bash", "-c", hook_cmd], env={**os.environ, "CLAUDE_ENV_FILE": str(sym)}, check=True)
        assert bad_path.read_text() == ""

    # 3. Validate shell.sh DISPLAY resolution using a real Unix socket for X151/X152.
    with tempfile.TemporaryDirectory() as tmp:
        spaces = pathlib.Path(tmp) / "spaces"
        by_key = spaces / "by-key"
        by_key.mkdir(parents=True, mode=0o700)
        x11 = pathlib.Path(tmp) / "x11"
        x11.mkdir(mode=0o700)

        patched = pathlib.Path(tmp) / "patched-shell.sh"
        patched.write_text(pathlib.Path(shell_sh).read_text().replace("/tmp/burrow-agents-test", str(spaces)))

        socks = []
        for num in (99, 151, 152):
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.bind(str(x11 / f"X{num}"))
            s.listen(1)
            socks.append(s)

        xauth_b = pathlib.Path(tmp) / "xauth-b"
        xauth_b.write_bytes(b"cookie")
        xauth_b.chmod(0o600)
        xauth_sym = pathlib.Path(tmp) / "xauth-sym"
        xauth_sym.symlink_to(xauth_b)

        (by_key / "sess-a").write_text(":151\n")
        (by_key / "sess-b").write_text(f":152\n{xauth_b}\n")
        (by_key / "sess-sym-xauth").write_text(f":152\n{xauth_sym}\n")
        (by_key / "sess-lobby").write_text(":99\n")
        (by_key / "sess-bad").write_text(":151; echo pwn\n")
        (by_key / "sess-nosock").write_text(":199\n")

        def run_shell(extra_env):
            env = {"PATH": os.environ["PATH"], "BURROW_X11_DIR": str(x11), **extra_env}
            out = subprocess.check_output(
                ["bash", "-c", f'. "{patched}"; printf "%s|%s|%s" "''${{DISPLAY:-}}" "''${{BURROW_SCREEN:-}}" "''${{XAUTHORITY:-}}"'],
                env=env,
                text=True,
            )
            return tuple(out.split("|", 2))

        try:
            # Main display :99 is unset even without any session ID.
            assert run_shell({"DISPLAY": ":99", "BURROW_AGENT": "codex"}) == ("", "", "")
            # Main display :99 is unset; private session display resolves.
            assert run_shell({"DISPLAY": ":99", "BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-a"}) == (":151", "sess-a :151", "")
            # Mapping pointing back to the lobby :99 is rejected even if X99 socket exists.
            assert run_shell({"BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-lobby"}) == ("", "", "")
            # Explicit non-lobby display (e.g. xvfb-run / SSH forwarding) is preserved.
            assert run_shell({"DISPLAY": ":55", "BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-a"}) == (":55", "", "")
            # env -u DISPLAY is respected when BURROW_SCREEN already remembers this session/display.
            assert run_shell({"BURROW_SCREEN": "sess-a :151", "BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-a"}) == ("", "sess-a :151", "")
            # Nested codex agent clears inherited outer claude display+xauth and picks its own.
            assert run_shell({
                "DISPLAY": ":151",
                "XAUTHORITY": "/tmp/outer-xauth",
                "BURROW_SCREEN": "sess-a :151",
                "BURROW_AGENT": "codex",
                "CLAUDE_CODE_SESSION_ID": "sess-a",
                "CODEX_THREAD_ID": "sess-b",
            }) == (":152", "sess-b :152", str(xauth_b))
            # Symlinked XAUTHORITY path is ignored while DISPLAY still resolves.
            assert run_shell({"BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-sym-xauth"}) == (":152", "sess-sym-xauth :152", "")
            # Invalid display string or missing X socket is ignored.
            assert run_shell({"BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-bad"}) == ("", "", "")
            assert run_shell({"BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-nosock"}) == ("", "", "")
            # Symlinked by-key entry is rejected.
            sym_key = by_key / "sess-sym"
            sym_key.symlink_to(by_key / "sess-a")
            assert run_shell({"BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-sym"}) == ("", "", "")
            # Symlinked spacesDir itself is rejected.
            sym_spaces = pathlib.Path(tmp) / "spaces-link"
            sym_spaces.symlink_to(spaces)
            patched_sym = pathlib.Path(tmp) / "patched-sym-shell.sh"
            patched_sym.write_text(pathlib.Path(shell_sh).read_text().replace("/tmp/burrow-agents-test", str(sym_spaces)))
            out = subprocess.check_output(
                ["bash", "-c", f'. "{patched_sym}"; printf "%s|%s" "''${{DISPLAY:-}}" "''${{BURROW_SCREEN:-}}"'],
                env={"PATH": os.environ["PATH"], "BURROW_X11_DIR": str(x11), "BURROW_AGENT": "claude", "CLAUDE_CODE_SESSION_ID": "sess-a"},
                text=True,
            )
            assert out == "|", out
        finally:
            for s in socks:
                s.close()

    # 4. Validate the `agents` readiness health check (passes healthy, fails on each defect).
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        etc = root / "etc"
        (etc / "burrow").mkdir(parents=True)
        (etc / "claude-code").mkdir(parents=True)
        (etc / "codex").mkdir(parents=True)
        shutil.copyfile(manifest_path, etc / "burrow/AGENTS.md")
        shutil.copyfile(claude_md_path, etc / "claude-code/CLAUDE.md")
        shutil.copyfile(claude_path, etc / "claude-code/managed-settings.json")
        shutil.copyfile(codex_path, etc / "codex/managed_config.toml")

        mocks = root / "mocks"
        mocks.mkdir()
        uid = os.getuid()
        for name, body in {
            "id": f"#!/bin/sh\necho {uid}\n",
            "runuser": "#!/bin/sh\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n[ \"$1\" = \"--\" ] && shift\nexec \"$@\"\n",
            "systemctl": "#!/bin/sh\nprintf '%s\\n' \"''${FAKE_USER_ENV:-PATH=/usr/bin}\"\n",
            "systemd-run": "#!/bin/sh\nexit ''${FAKE_SYSTEMD_RUN_RC:-0}\n",
        }.items():
            p = mocks / name
            p.write_text(body)
            p.chmod(0o755)

        cg = root / "cgroup" / "user.slice" / f"user-{uid}.slice"
        cg.mkdir(parents=True)
        (cg / "memory.current").write_text("12345\n")

        # Use the example machine's actual realized system path so missing
        # advertised binaries cannot be hidden by test mocks.
        base_env = {
            "PATH": os.environ["PATH"],
            "TEST_MOCK_BIN": str(mocks),
            "BURROW_AGENTS_ETC": str(etc),
            "BURROW_AGENTS_PATH": system_bin,
            "BURROW_AGENTS_SHELL_HOOK": shell_sh,
            "BURROW_AGENTS_CGROUP_ROOT": str(root / "cgroup"),
        }

        def run_readiness(**overrides):
            return subprocess.run(
                [readiness_bin],
                env={**base_env, **overrides},
                capture_output=True,
                text=True,
            )

        res = run_readiness()
        assert res.returncode == 0, res.stderr

        # Divergent CLAUDE.md fails.
        (etc / "claude-code/CLAUDE.md").write_text("stale\n")
        res = run_readiness()
        assert res.returncode != 0 and "differs" in res.stderr, res.stderr
        shutil.copyfile(claude_md_path, etc / "claude-code/CLAUDE.md")

        # Stale Codex developer_instructions fails.
        orig_codex = (etc / "codex/managed_config.toml").read_text()
        (etc / "codex/managed_config.toml").write_text(orig_codex.replace("Custom host note.", "Stale host note."))
        res = run_readiness()
        assert res.returncode != 0 and "differs" in res.stderr, res.stderr

        # Broken Codex shell_snapshot fails.
        (etc / "codex/managed_config.toml").write_text(orig_codex.replace("shell_snapshot = false", "shell_snapshot = true"))
        res = run_readiness()
        assert res.returncode != 0 and "shell_snapshot" in res.stderr, res.stderr
        (etc / "codex/managed_config.toml").write_text(orig_codex)

        # Shell hook failing to strip DISPLAY=:99 fails.
        bad_hook = root / "bad-hook.sh"
        bad_hook.write_text("# noop\n")
        res = run_readiness(BURROW_AGENTS_SHELL_HOOK=str(bad_hook))
        assert res.returncode != 0 and "failed to unset :99" in res.stderr, res.stderr

        # Missing advertised tool fails.
        trimmed = root / "trimmed-tools"
        trimmed.mkdir()
        for entry in pathlib.Path(system_bin).iterdir():
            if entry.name != "burrow-confirm":
                (trimmed / entry.name).symlink_to(entry)
        res = run_readiness(BURROW_AGENTS_PATH=str(trimmed))
        assert res.returncode != 0 and "burrow-confirm" in res.stderr, res.stderr

        # User manager leaking DISPLAY=:99 fails.
        res = run_readiness(FAKE_USER_ENV="PATH=/usr/bin\nDISPLAY=:99")
        assert res.returncode != 0 and "leaks DISPLAY=:99" in res.stderr, res.stderr

        # Broken systemd-run --user fails.
        res = run_readiness(FAKE_SYSTEMD_RUN_RC="1")
        assert res.returncode != 0 and "systemd-run --user failed" in res.stderr, res.stderr

        # Missing cgroup memory.current fails.
        (cg / "memory.current").unlink()
        res = run_readiness()
        assert res.returncode != 0 and "memory.current" in res.stderr, res.stderr
    PY

    touch $out
  ''
