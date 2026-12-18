# Canon

Architecture spec for burrow: subsystem boundaries, crate ownership, host invariants, shared CI gates, and repository baseline conventions. Anything specific to one host (hostnames, users, disks, secrets, repos) lives in that machine's flake and links here.

How to read it:

- Issue numbers are repo-qualified (`burrow#N`, `Conary#N`).
- Where a rule has an owner in code, the link names it; operational module details live in `docs/modules.md` and shared repository conventions in [house-style.md](house-style.md).

## 1. System map

Four active subsystems, each with a clear boundary and single ownership:

| # | Subsystem | Code | Owns alone | Never owns |
|---|---|---|---|---|
| S1 | **Ledger & attestation**: Conary | `cn`, `conary-core`, `conaryd` | signed PR provenance ledger, `cn why` / `cn verify`, OIDC CI attestation verification, gate reuse (`cn gate-reuse`) | hostNixOS config, builds, VMs, or session orchestration |
| S3 | **Admission**: `burrow-heavy` | `burrow-heavy` | machine-wide concurrency slots (`heavy`), cgroup priority weights, and Nix evaluation memory reservation (`burrow-eval-reserve`) | policy overlay or GitHub state |
| S4 | **Ledger & GitHub tokens**: sync, ACLs, tokens | `burrow-conary`, `burrow-github`, `gh-token` | Tier-1 ledger sync/ownership helpers and App installation token sockets | builds or host switching |
| S5 | **Host & CI tooling**: NixOS modules & CLI tools | `burrow-switch`, `burrow-backup`, `burrow-health`, `burrow-ops`, `burrow-builds`, `burrow-flake-check`, `burrow-house`, `burrow-process`, `burrow-rustc-wrapper`, `burrow-codeql`, `burrow-test` | reproducible pins, dead-man's-switch deploy + trial boot, encrypted backups, health checks + heartbeats, watchdog/oomd, signed Nix binary cache, shared flake/house/CodeQL tooling | ledger attestation truth (reads S1) |

Interactive development and orchestration run directly on the host via T3 Code or terminal sessions rather than in-repo automated fix/judge/sandbox loops.

### Three repositories, one seam

- **A machine's flake** holds host-specific hardware, disko layout, secrets, ahead-of-channel patches, CI runners, and module values (`burrow.*`).
- **burrow** holds reusable NixOS modules (safety net, ops, browser, toolbox, rust-cache, cpu, github) and the small Rust tools they run.
- **Conary** holds the standalone PR provenance ledger (`cn`, `conaryd`, `conary-mcp`), independent of burrow and Nix.

There is no Nix or Cargo dependency from burrow to Conary or back.

### Crate map

Every crate in `crates/` has a single line here (I8), verified by [burrow-house's canon test](../crates/burrow-house/tests/canon.rs). Each crate is an independent compile boundary.

| Subsystem | Target crate | Crates in it | Role |
|---|---|---|---|
| S3 | `burrow-heavy` | `burrow-heavy` | machine-wide concurrency slots, cgroup admission, and Nix evaluation reservation client |
| S4 | `burrow-github` | `burrow-github` | GitHub CLI/HTTP helpers with bounded timeouts and output caps |
| S4 | `gh-token` | `gh-token` | per-App GitHub installation-token socket broker and bare token helper (`--bare`) |
| S5 | `burrow-switch` | `burrow-switch` | atomic `burrow-switch` / `burrow-confirm` dead man's switch and `burrow-boot` GRUB trial boot |
| S5 | `burrow-backup` | `burrow-backup` | encrypted ZFS snapshot backups via restic/rclone, verification, and restore drills |
| S5 | `burrow-health` | `burrow-health` | `burrow-health` snapshot/compare runner, `burrow-heartbeat` external pinger, and `burrow-notify` alerts |
| S5 | `burrow-ops` | `burrow-ops` | out-of-band server recovery tooling (`burrow-robot`) |
| S5 | `burrow-house` | `burrow-house` | PR house rules checker (`burrow-house`) and canon crate-map checker |
| S5 | `burrow-process` | `burrow-process` | durable atomic file writes, bounded flocks, and `burrow-eval-reserve` daemon |
| S5 | `burrow-rustc-wrapper` | `burrow-rustc-wrapper` | hot-path `sccache` wrapper binary for Cargo builds |
| dev | `burrow-test` | `burrow-test` | ETXTBSY-safe executable fixture and permission helpers for Rust tests |

Retired crates:

- `burrow-agent`, `burrow-builds`, `burrow-codeql`, `burrow-conary`, `burrow-dashboard`, `burrow-deps`, `burrow-dispatch`, `burrow-engine-anthropic`, `burrow-engine-antigravity`, `burrow-events`, `burrow-fix`, `burrow-flake-check`, `burrow-judge`, `burrow-probe`, `burrow-producer`, `burrow-proj`, `burrow-proof`, `burrow-settings`, `burrow-update`, `burrow-watchdog`

Conary keeps its own repository crates (`cn`, `conary-core`, `conary-github`, `conaryd`).

### Forbidden to duplicate

| Primitive | The one owner | What must go |
|---|---|---|
| GitHub App tokens | `gh-token` broker (`burrow.github`) | ad-hoc PAT fallbacks inside machine units or raw PEM reads |
| Durable writes and locks | `burrow-process` (synced write + bounded flock) | unsynced renames or unbounded sleep-retry lock loops |
| Environment scrub & HTTP bounds | `burrow-process` + `burrow-github` | custom unbounded curl/HTTP wrappers leaking ambient tokens |
| Resource admission | S3: `heavy` slots + `burrow-eval-reserve` | parallel unslotted Nix evaluations or VM test runs exhausting RAM |
| Ledger layout | Conary (`cn`, `conaryd`) | secondary copies of ledger directories or schema constants |

## 2. Invariants

| | Invariant | Owner | Enforced by |
|---|---|---|---|
| I2 | **Bounded admission.** Peak Nix evaluations and VM tests reserve capacity through `burrow-eval-reserve` and `heavy` slots. | S3 | `checks/cpu.nix` |
| I3 | **Crash safety and bounded state.** Locks use bounded kernel flocks; file writes sync before atomic rename; caches live on bounded volatile storage (`burrow.rustCache`, `burrow.scratchDir`). | each owner | `burrow-process` tests, `tests/switch*.nix`, `tests/backup.nix` |
| I4 | **Event-driven over polling.** Prefer systemd path/socket units and bounded intervals over high-frequency polling loops. | each owner | `house/timers` PR check |
| I7 | **One git.** Every module and unit uses `programs.git.package` host-wide. | S5 | `checks/one-git.nix` |
| I8 | **One owner per rule.** Every crate in `crates/` is registered in `### Crate map`; Markdown docs link facts rather than duplicating them. | all | [burrow-house's canon test](../crates/burrow-house/tests/canon.rs) |

## 3. Repository conventions

Shared repository standards are checked via standalone `.github/workflows/house.yml` (`house/` blocks in `AGENTS.md`). burrow's own CI lives in `.github/workflows/ci.yml` (plain Cargo checks plus fast Nix evaluation/config checks).

### Working rules

- One task, one PR; delete replaced paths and legacy shims in the same change.
- `Closes #N` only when an issue is completely resolved; otherwise `Refs #N`.
- New checks must be proven to fail on the bug they target.
- Never claim a host change works from a merge alone: deploy on the target host, verify health and units, and confirm cleanly.
