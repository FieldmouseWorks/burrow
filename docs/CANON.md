# Canon

Architecture spec for burrow: subsystem boundaries, crate ownership, host invariants, and repository baseline conventions. Anything specific to one host (hostnames, users, disks, secrets, repos) lives in that machine's flake and links here.

How to read it:

- Issue numbers are repo-qualified (`burrow#N`, `Conary#N`).
- Where a rule has an owner in code, the link names it; operational module details live in `docs/modules.md` and shared repository conventions in [house-style.md](house-style.md).

## 1. System map

Four active subsystems, each with a clear boundary and single ownership:

| # | Subsystem | Code | Owns alone | Never owns |
|---|---|---|---|---|
| S3 | **Admission**: `burrow-heavy` | `burrow-heavy` | machine-wide concurrency slots (`heavy`) and cgroup priority weights | policy overlay or GitHub state |
| S4 | **GitHub tokens**: broker & HTTP client | `burrow-github`, `gh-token` | App installation token sockets and bounded GitHub CLI/HTTP helpers | builds or host switching |
| S5 | **Host modules & standalone house check**: NixOS modules & CLI tools | `burrow-switch`, `burrow-backup`, `burrow-health`, `burrow-ops`, `burrow-house`, `burrow-process`, `burrow-rustc-wrapper`, `burrow-test` | dead-man's-switch deploy + trial boot, encrypted backups, health checks + heartbeats, watchdog/oomd, and standalone `house.yml` PR check | ledger provenance or attestation (owned by standalone Conary) |
| S6 | **[Operational history](telemetry.md)** | `burrow-stats` | retained local performance samples and reports | signed evidence, ledger writes or deployment decisions |

Interactive development and orchestration run directly on the host via T3 Code or terminal sessions rather than in-repo automated fix/judge/sandbox loops.

### Three repositories, one seam

- **A machine's flake** holds host-specific hardware, disko layout, secrets, ahead-of-channel patches, CI runners, and module values (`burrow.*`).
- **burrow** holds reusable NixOS modules (safety net, ops, browser, gate, toolbox, rust-cache, cpu, github, telemetry) and the small Rust tools they run.
- **Conary** holds the standalone PR provenance ledger (`cn`, `conaryd`, `conary-mcp`), independent of burrow and Nix.

There is no Nix or Cargo dependency from burrow to Conary or back.

### Crate map

Every crate in `crates/` has a single line here (I8), verified by [burrow-house's canon test](../crates/burrow-house/tests/canon.rs). Each crate is an independent compile boundary.

| Subsystem | Target crate | Crates in it | Role |
|---|---|---|---|
| S3 | `burrow-heavy` | `burrow-heavy` | machine-wide concurrency slots and cgroup admission |
| S4 | `burrow-github` | `burrow-github` | GitHub CLI/HTTP helpers with bounded timeouts and output caps |
| S4 | `gh-token` | `gh-token` | per-App GitHub installation-token socket broker and bare token helper (`--bare`) |
| S5 | `burrow-switch` | `burrow-switch` | atomic `burrow-switch` / `burrow-confirm` dead man's switch and `burrow-boot` GRUB trial boot |
| S5 | `burrow-backup` | `burrow-backup` | encrypted ZFS snapshot backups via restic/rclone, verification, and restore drills |
| S5 | `burrow-health` | `burrow-health` | `burrow-health` snapshot/compare runner, `burrow-heartbeat` external pinger, and `burrow-notify` alerts |
| S5 | `burrow-ops` | `burrow-ops` | out-of-band server recovery tooling (`burrow-robot`) |
| S5 | `burrow-house` | `burrow-house` | PR house rules checker (`burrow-house`) and canon crate-map checker |
| S5 | `burrow-process` | `burrow-process` | bounded subprocesses, durable file writes, locks and the numeric telemetry event format |
| S5 | `burrow-rustc-wrapper` | `burrow-rustc-wrapper` | hot-path `sccache` wrapper binary for Cargo builds |
| S6 | `burrow-stats` | `burrow-stats` | local collectors and the read-only `burrow-stats` CLI, optionally reading conaryd over JSON-RPC |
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
| Resource admission | S3: `heavy` slots | parallel unslotted VM test runs or heavy builds exhausting RAM |
| Ledger layout | Conary (`cn`, `conaryd`) | secondary copies of ledger directories or schema constants |

## 2. Invariants

| | Invariant | Owner | Enforced by |
|---|---|---|---|
| I2 | **Bounded admission.** Peak VM tests and heavy builds reserve capacity through `heavy` slots. | S3 | `checks/cpu.nix` |
| I3 | **Crash safety and bounded state.** Locks use bounded kernel flocks; file writes sync before atomic rename; caches live on bounded volatile storage (`burrow.rustCache`, `burrow.scratchDir`). | each owner | `burrow-process` tests, `tests/switch*.nix`, `tests/backup.nix` |
| I4 | **Event-driven over polling.** Prefer systemd path/socket units and bounded intervals over high-frequency polling loops. | each owner | module checks and code review |
| I7 | **One git.** Every module and unit uses `programs.git.package` host-wide. | S5 | `checks/one-git.nix` |
| I8 | **One owner per rule.** Every crate in `crates/` is registered in `### Crate map`; Markdown docs link facts rather than duplicating them. | all | [burrow-house's canon test](../crates/burrow-house/tests/canon.rs) |

## 3. Repository conventions

Shared repository standards are checked via standalone `.github/workflows/house.yml` (`house/` blocks in `AGENTS.md`). burrow's own CI lives in `.github/workflows/ci.yml` (plain Cargo checks plus fast Nix evaluation/config checks).

### Working rules

- One task, one PR; delete replaced paths and legacy shims in the same change.
- `Closes #N` only when an issue is completely resolved; otherwise `Refs #N`.
- New checks must be proven to fail on the bug they target.
- Never claim a host change works from a merge alone: deploy on the target host, verify health and units, and confirm cleanly.
