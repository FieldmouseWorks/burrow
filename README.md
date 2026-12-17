# burrow

NixOS modules and shared project tooling for a self-operating machine.

burrow pairs an interactive host (driven through your terminal or T3 Code) with
a layered safety net and shared CI infrastructure: ZFS `@pre-*` snapshot
delegation and pruning, a dead man's switch and kernel trial boot for system
changes, off-site encrypted backups, external healthchecks, hardware watchdog
and `systemd-oomd` protection, an on-demand signed-in browser, and Conary's
verifiable PR ledger, webhook dispatcher, and OIDC-attested binary build cache.

MIT licensed. Architecture and invariants are specified in
[the canon](docs/CANON.md).

## Modules

Every module can be imported on its own (`burrow.nixosModules.<name>`) or all at
once via `burrow.nixosModules.default`.

### Safety net and health

| Module | Option | What it does |
| --- | --- | --- |
| [`health`](modules/health.nix) | `burrow.health` | `HOST-health` runner and host checks (`nix-daemon`, `dns`, `github`, `sshd`, `tailscale`, `zfs`, `user-manager`) installed on `PATH` and `/etc/burrow/health.d`. |
| [`undo`](modules/undo.nix) | `burrow.undo` | Delegates ZFS snapshot rights on `burrow.undo.datasets` to `burrow.user` and prunes `@pre-*` snapshots. |
| [`switch`](modules/switch.nix) | `burrow.switch` | Dead man's switch (`HOST-switch` / `HOST-confirm`) that reverts unconfirmed system changes, plus GRUB trial boot (`HOST-boot`) for new kernels. |
| [`backup`](modules/backup.nix) | `burrow.backup` | Off-site encrypted ZFS-snapshot backups via restic + rclone, with daily verification and restore drills. |
| [`ops`](modules/ops.nix) | `burrow.ops` | Diagnostics toolset (`perf`, `bpftrace`, `strace`, `smartctl`, `fwupd`), hardware watchdog, and `systemd-oomd` protecting SSH/Tailscale, `zram-setup`, and `app.slice`. |
| [`heartbeat`](modules/heartbeat.nix) | `burrow.heartbeat` | Off-box Healthchecks.io pings gated on `HOST-health`, plus optional external site checks. |
| [`robot`](modules/robot.nix) | `burrow.robot` | Hetzner Robot CLI (`status`, `rescue`, `reset`, `wol`) for out-of-band recovery. |
| [`notify`](modules/notify.nix) | `burrow.notify` | Owner alerts as one GitHub issue per active problem, rate-limited daily and auto-closed when resolved. |

### Workstation, builds, and GitHub

| Module | Option | What it does |
| --- | --- | --- |
| [`browser`](modules/browser.nix) | `burrow.browser` | On-demand (`autoStart = false` by default) signed-in Chromium exposed via Playwright MCP and noVNC, isolated by user and persistent nftables guard. |
| [`toolbox`](modules/toolbox.nix) | `burrow.toolbox` | Standard dev toolchains (`gh`, `jj`, Rust, Go, Node, Python, `uv`, QEMU, `flaky`, `flake-gate`). |
| [`rust-cache`](modules/rust-cache.nix) | `burrow.rustCache` | Per-user chrooted `sccache` daemons over Unix sockets in client-side mode for shared Rust builds. |
| [`cpu`](modules/cpu.nix) | `burrow.cpu` | Slice CPU weights favoring CI gates plus `heavy`, a machine-wide slot queue for builds and VM tests, and `burrow-eval-reserve`. |
| [`github`](modules/github.nix) | `burrow.github` | Per-App GitHub installation-token broker over Unix sockets for `gh`, `git`, and LFS, with no fallback to personal logins. |
| [`settings`](modules/settings.nix) | `burrow.settings` | Layered switch (`burrow-pipeline`), schema-backed settings overlay, and independent GitHub settings door ([settings](docs/settings.md), [reference](docs/settings-reference.md)). |

### Ledger, events, and binary cache

| Module | Option | What it does |
| --- | --- | --- |
| [`ledger`](modules/ledger.nix) | `burrow.ledger` | Conary PR provenance ledger (`cn`), read-only `conaryd` socket daemon, and `gateReuse` HTTP lookup server. |
| [`events`](modules/events.nix) | `burrow.events` | Socket-activated GitHub webhook receiver and local event dispatcher that starts passes in seconds, monitored via `burrow.health.checks.events`. |
| [`builds`](modules/builds.nix) | `burrow.builds` | Signed Nix binary cache served by nginx and writable only by OIDC-attested CI jobs ([the CI gate](docs/CANON.md#the-ci-gate)). |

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
machine enabling all 17 modules.

## Documentation

- **The spec:** [docs/CANON.md](docs/CANON.md)
- **Configuration:** [docs/settings.md](docs/settings.md) · [docs/settings-reference.md](docs/settings-reference.md)
- **Shared project conventions:** [docs/house-style.md](docs/house-style.md)

## Checks

```sh
flake-gate   # CI gate, evaluated per output (see AGENTS.md)
```

## License

MIT.
