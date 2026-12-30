# burrow

Reusable NixOS modules and small Rust tools for an agent-operated machine.

burrow pairs an interactive host (driven through your terminal or T3 Code) with
a layered safety net: ZFS `@pre-*` snapshot delegation and pruning, a dead man's
switch and kernel trial boot for system changes, off-site encrypted backups,
external healthchecks, hardware watchdog and `systemd-oomd` protection, an
on-demand signed-in browser, per-user compile caching, and a per-App GitHub
token broker.

MIT licensed. Architecture and invariants are specified in
[the canon](docs/CANON.md).

All burrow services, timers, sockets, users, and host CLIs use the `burrow-` prefix (`heavy` and internal helper `gh-token` are the only unprefixed binaries).

## Modules

Every module can be imported on its own (`burrow.nixosModules.<name>`) or all at
once via `burrow.nixosModules.default`.

### Safety net and health

| Module | Option | What it does |
| --- | --- | --- |
| [`health`](modules/health.nix) | `burrow.health` | `burrow-health` runner and host checks (`nix-daemon`, `dns`, `github`, `sshd`, `tailscale`, `zfs`, `user-manager`) installed on `PATH` and `/etc/burrow/health.d`. |
| [`undo`](modules/undo.nix) | `burrow.undo` | Delegates ZFS snapshot rights on `burrow.undo.datasets` to `burrow.user` (`burrow-undo-delegate`) and prunes `@pre-*` snapshots (`burrow-undo-prune`). |
| [`switch`](modules/switch.nix) | `burrow.switch` | Dead man's switch (`burrow-switch` / `burrow-confirm`) that reverts unconfirmed system changes, plus GRUB trial boot (`burrow-boot`) for new kernels. |
| [`backup`](modules/backup.nix) | `burrow.backup` | Off-site encrypted ZFS-snapshot backups via restic + rclone, with daily verification and restore drills. |
| [`ops`](modules/ops.nix) | `burrow.ops` | Diagnostics toolset (`perf`, `bpftrace`, `strace`, `smartctl`, `fwupd`), hardware watchdog (`burrow-hardware-watchdog-link`), and `systemd-oomd` protecting SSH/Tailscale, `zram-setup`, and `app.slice`. |
| [`heartbeat`](modules/heartbeat.nix) | `burrow.heartbeat` | Off-box Healthchecks.io pings gated on `burrow-health`, plus optional external site checks. |
| [`robot`](modules/robot.nix) | `burrow.robot` | Hetzner Robot CLI (`status`, `rescue`, `reset`, `wol`) for out-of-band recovery. |
| [`notify`](modules/notify.nix) | `burrow.notify` | Owner alerts as one GitHub issue per active problem, rate-limited daily and auto-closed when resolved. |

### Workstation, builds, and GitHub

| Module | Option | What it does |
| --- | --- | --- |
| [`browser`](modules/browser.nix) | `burrow.browser` | On-demand (`autoStart = false` by default) signed-in `--headless=new` Chromium with auto-detected GPU, idle auto-stop, `burrow-browser` CLI + Playwright MCP, and a mobile/desktop CDP viewer over TCP or Unix socket, isolated by user and persistent nftables guard. |
| [`agents`](modules/agents.nix) | `burrow.agents` | Nix-generated `/etc/burrow/AGENTS.md` manifest, pure-Bash headless-safe `DISPLAY` shell hook, and opt-in global Claude Code / Codex managed config. |
| [`desktop`](modules/desktop.nix) | `burrow.desktop` | Opt-in per-session ephemeral Xvnc virtual desktops (`burrow-desktop`) and stdlib Desktop MCP (`burrow-desktop-mcp`) in memory-capped user slices, loopback-only by default. |
| [`gate`](modules/gate.nix) | `burrow.gate` | Human-in-the-loop approval broker (`burrow-gate`) isolating outbound credentials via `LoadCredential`, splitting agent proposals (`agent.sock`) from 1-tap mobile HTTPS approval (`ui.sock`) with optional `ntfy` push notifications. |
| [`toolbox`](modules/toolbox.nix) | `burrow.toolbox` | Standard dev toolchains (`gh`, `jj`, Rust, Go, Node, Python, `uv`, QEMU). |
| [`rust-cache`](modules/rust-cache.nix) | `burrow.rustCache` | Per-user chrooted `sccache` daemons (`burrow-rust-cache-USER`) over Unix sockets in client-side mode for shared Rust builds. |
| [`cpu`](modules/cpu.nix) | `burrow.cpu` | Slice CPU weights favoring CI gates plus `heavy`, a machine-wide slot queue for builds and VM tests. |
| [`telemetry`](modules/telemetry.nix) | `burrow.telemetry` | [`burrow-stats`](docs/telemetry.md) reports local build timings, cache use, pressure, Actions, Conary phases and delivery history. |
| [`github`](modules/github.nix) | `burrow.github` | Per-App GitHub installation-token broker (`burrow-gh-token-NAME`) over Unix sockets for `gh`, `git`, and LFS, with no fallback to personal logins. |

## Quick start

```nix
{
  inputs.burrow.url = "git+https://github.com/FieldmouseWorks/burrow";
  inputs.nixpkgs.follows = "burrow/nixpkgs";

  outputs = { nixpkgs, burrow, ... }@inputs: {
    nixosConfigurations.mybox = nixpkgs.lib.nixosSystem {
      modules = [
        burrow.nixosModules.default
        ./configuration.nix
        {
          burrow = {
            owner = "Sam";
            undo = { enable = true; datasets = [ "rpool/safe/home" "rpool/safe/data" ]; };
            switch = { enable = true; flakeInputs = inputs; trialBoot.enable = true; };
            notify.repo = "sam/homelab";
            toolbox.enable = true;
            ops.enable = true;
          };
        }
      ];
    };
  };
}
```

See [examples/minimal.nix](examples/minimal.nix) for a complete (diskless)
machine enabling all 13 modules.

## Documentation

- **The spec:** [docs/CANON.md](docs/CANON.md)
- **Module details:** [docs/modules.md](docs/modules.md)
- **Shared project conventions:** [docs/house-style.md](docs/house-style.md)

## Checks

See `.github/workflows/ci.yml` and [AGENTS.md](AGENTS.md#build-and-test).

## License

MIT.
