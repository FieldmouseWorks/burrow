# Checks for burrow.agents: generated manifest, Claude JSON / Codex TOML
# validity, SessionStart hook safety, and shell.sh DISPLAY resolution rules.
{ self, pkgs, ... }:
let
  inherit (pkgs) lib;
  host =
    (self.nixosConfigurations.example.extendModules {
      modules = [
        {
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

  manifest = host.environment.etc."burrow/AGENTS.md".text;
  shellHook = host.environment.etc."burrow/agent/shell.sh".text;
  claudeJson = host.environment.etc."claude-code/managed-settings.json".text;
  codexToml = host.environment.etc."codex/managed_config.toml".source;
in
assert lib.hasInfix "burrow-undo" manifest;
assert lib.hasInfix "burrow-browser" manifest;
assert lib.hasInfix "burrow-gate" manifest;
assert lib.hasInfix "Custom host note." manifest;
pkgs.runCommand "agents-check"
  {
    nativeBuildInputs = [
      pkgs.python3
      pkgs.bash
    ];
  }
  ''
    cat >shell.sh <<'EOF'
    ${shellHook}
    EOF
    cat >claude.json <<'EOF'
    ${claudeJson}
    EOF

    python3 - "$PWD/shell.sh" "$PWD/claude.json" "${codexToml}" <<'PY'
    import json, os, pathlib, socket, subprocess, sys, tempfile, tomllib

    shell_sh, claude_path, codex_path = sys.argv[1:4]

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
    PY

    touch $out
  ''
