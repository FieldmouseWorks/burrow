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
- **burrow** holds reusable NixOS modules (safety net, ops, browser, toolbox, rust-cache, cpu, github, ledger, builds) and shared Rust/GitHub CI tooling.
- **Conary** holds the standalone PR provenance ledger (`cn`, `conaryd`, `conary-mcp`) and OIDC gate-reuse/attestation verification, independent of Nix.

The seam runs one way, burrow to Conary, over Conary's published CLI, `conaryd` socket, `gate-reuse` HTTP endpoint, and schemas.

### Crate map

Every crate in `crates/` has a single line here (I8), verified by [burrow-house's canon test](../crates/burrow-house/tests/canon.rs). Each crate is an independent compile boundary.

| Subsystem | Target crate | Crates in it | Role |
|---|---|---|---|
| S3 | `burrow-heavy` | `burrow-heavy` | machine-wide concurrency slots, cgroup admission, and Nix evaluation reservation client |
| S4 | `burrow-conary` | `burrow-conary` | Tier-1 Conary ledger glue: ledger ownership normalization and sync helpers (`burrow-ledger-access`, `burrow-ledger-sync`) read from Conary's exported layout |
| S4 | `burrow-github` | `burrow-github` | GitHub CLI/HTTP helpers with bounded timeouts and output caps |
| S4 | `gh-token` | `gh-token` | per-App GitHub installation-token socket broker and bare token helper (`--bare`) |
| S5 | `burrow-switch` | `burrow-switch` | atomic `HOST-switch` / `HOST-confirm` dead man's switch and `HOST-boot` GRUB trial boot |
| S5 | `burrow-backup` | `burrow-backup` | encrypted ZFS snapshot backups via restic/rclone, verification, and restore drills |
| S5 | `burrow-health` | `burrow-health` | `HOST-health` snapshot/compare runner, `HOST-heartbeat` external pinger, and `HOST-notify` alerts |
| S5 | `burrow-ops` | `burrow-ops` | out-of-band server recovery tooling (`burrow-robot`) |
| S5 | `burrow-builds` | `burrow-builds` | public OIDC-gated Nix binary cache upload door and bounded cache eviction |
| S5 | `burrow-flake-check` | `burrow-flake-check` | shared flake CI planner, leg runner, result aggregator, `flake-gate`, and `flaky` test quarantine helper |
| S5 | `burrow-house` | `burrow-house` | PR house rules checker (`burrow-house`) and canon crate-map checker |
| S5 | `burrow-process` | `burrow-process` | durable atomic file writes, bounded flocks, and `burrow-eval-reserve` daemon |
| S5 | `burrow-rustc-wrapper` | `burrow-rustc-wrapper` | hot-path `sccache` wrapper binary for Cargo builds |
| S5 | `burrow-codeql` | `burrow-codeql` | path-based CodeQL language matrix selector for PRs and default-branch scans |
| dev | `burrow-test` | `burrow-test` | ETXTBSY-safe executable fixture and permission helpers for Rust tests |

Retired pipeline crates (deleted cleanly as automated job loops moved to T3 Code):

- `burrow-agent`, `burrow-dashboard`, `burrow-deps`, `burrow-dispatch`, `burrow-engine-anthropic`, `burrow-engine-antigravity`, `burrow-events`, `burrow-fix`, `burrow-judge`, `burrow-probe`, `burrow-producer`, `burrow-proj`, `burrow-proof`, `burrow-settings`, `burrow-update`, `burrow-watchdog`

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
| I2 | **Bounded admission.** Peak Nix evaluations and VM tests reserve capacity through `burrow-eval-reserve` and `heavy` slots. | S3 | `checks/cpu.nix` and `burrow-flake-check` evaluation/slot bounds |
| I3 | **Crash safety and bounded state.** Locks use bounded kernel flocks; file writes sync before atomic rename; caches live on bounded volatile storage (`burrow.builds`, `burrow.rustCache`, `burrow.scratchDir`). | each owner | `burrow-process` tests, `tests/switch*.nix`, `tests/backup.nix` |
| I4 | **Event-driven over polling.** Prefer systemd path/socket units and bounded intervals over high-frequency polling loops. | each owner | `house/timers` PR check |
| I5 | **Fail-closed evidence and reads.** Build-store uploads require verified OIDC job attestations via `cn`; expired flaky quarantines disable retries. | S1, S5 | Conary attestation checks, `tests/builds.nix` |
| I7 | **Shared pin alignment.** Machine flakes follow `burrow/nixpkgs`, `burrow/nixpkgs-unstable`, and `burrow/rust-overlay`; `burrow.ledger.package` matches `crates/Cargo.lock`'s pinned Conary rev; one `programs.git.package` is used host-wide. | S5 | `checks/ledger-conary-pin.nix`, `checks/one-git.nix`, flake inputs checks |
| I8 | **One owner per rule.** Every crate in `crates/` is registered in `### Crate map`; Markdown docs link facts rather than duplicating them. | all | [burrow-house's canon test](../crates/burrow-house/tests/canon.rs) |

## 3. Ledger, CI gate, and repository conventions

### The ledger

- **Tier-1 Ledger (`burrow.ledger`):** `conaryd` serves read-only ledger queries on `/run/conary/conaryd.sock` and `conary-mcp` (lookup, `cn why`, `cn verify`). `burrow-ledger.timer` (`burrow.ledger.syncInterval`, default `15min`) triggers `burrow-ledger-sync` across `owners`. With `gateReuse.enable = true`, `conary-gate-reuse` serves CI attestation reuse lookups locally (`listen`) and via nginx (`burrow.ledger.gateReuse.host`).

### The CI gate

The shared CI workflow ([`.github/workflows/flake-check.yml`](../.github/workflows/flake-check.yml)) and runner ([`burrow-flake-check`](../crates/burrow-flake-check/README.md)) evaluate flake checks identically locally (`flake-gate`) and on GitHub Actions:

1. **A check is a derivation.** Passed derivation outputs cached in the shared build store need not be rebuilt.
2. **One build store, written only by trusted signers** (below).
3. **One plan per run.** `burrow-flake-check plan` evaluates outputs cleanly under memory bounds, prebuilds shared derivations when writable, partitions cold derivations across matrix legs (`min(derivations_to_build, max_legs)` using `vars.BURROW_MAX_LEGS` or `inputs.legs`), and `join` produces `burrow-flake-result/v1`, summaries, and OIDC attestations (`burrow#990`, `burrow#1644`).
4. **Conary owns evidence (`cn`), burrow owns execution (`burrow-flake-check`).**

#### One build store, written by whoever may sign

`burrow.builds` serves a signed Nix binary cache over nginx (`PATH/public-key`, upload door at `PATH/upload`). Uploads validate the caller's GitHub OIDC token via `cn attest job` against the configured `signerWorkflow` on its default branch before buffering or admitting NARs for public repos in `repos`. Eviction bounds disk usage via `maxSize`. When unreachable, CI degrades cleanly by building cold and emitting `degraded/*` annotations ([degradations](#degradations)).

### Flaky tests

A flaky test fails intermittently on identical code. When `flaky: true` is enabled on `flake-check.yml`:

1. A failing check runs one automatic retry on the same tree.
2. If the second try passes, the gate passes and opens or updates a `flaky: TEST` issue labelled `flaky` (unless quarantined past expiry).
3. Two days after a `flaky` issue opens, quarantine expires (`FLAKY_EXPIRED`): subsequent failures fail the gate immediately until the issue is closed (`Closes #N`).

#### What a gate does

External gates integrate via two environment variables set together by `flaky`:

- `FLAKY_EXPIRED`: path listing expired quarantined test names (one per line; any failure fails immediately).
- `FLAKY_REPORT`: append-only JSONL file where retried-then-passed checks append `{"test": "...", "detail": "..."}` (secret-free).

Test names must use ASCII `A-Za-z0-9_.:/@+=-[]` starting with `[A-Za-z0-9_]` and at most 200 bytes. See [the runner README](../crates/burrow-flake-check/README.md#a-check-that-flakes) for how flake checks opt in.

#### Around a gate

[burrow-flake-check's flaky module](../crates/burrow-flake-check/src/flaky.rs) and `.github/actions/flaky` fetch open quarantine issues conditionally via ETags (zero rate-limit cost on unchanged state), export both variables cleanly, and fail closed if the report cannot be filed or an expired quarantined test fails. Fork PRs never file issues.

#### Who can quarantine a test

Only issues opened, retitled, or labelled `flaky` by collaborators with push permission or the repo's CI workflow count toward quarantine authorization; expiry counting fails closed across open `flaky` issues.

### Degradations

A degradation indicates reduced CI service (e.g., cache miss or upload fallback) rather than a test failure. Shared workflow steps mark expected soft steps with `continue-on-error: true`, an `id`, a `soft/KEY` name, and an `always()` reporter emitting `degraded/KEY` when `outcome == 'failure'`. Build-store keys are `degraded/builds`, `degraded/builds-fallback`, and `degraded/builds-write`. `burrow-flake-check`'s workflow tests fail on unreported `continue-on-error` steps.

### The repo baseline

Shared repository standards enforced across FieldmouseWorks repos live in [house-style.md#the-repo-baseline](house-style.md#the-repo-baseline):

- `house/` blocks in `AGENTS.md` and commit/PR checks via `.github/workflows/house.yml`.
- Shared flake gate (`.github/workflows/flake.yml` + `flake-retarget.yml` calling `flake-check.yml`) with verified commits (`commits`) and new-test failure validation (`negative`).
- Path-scoped CodeQL scanning (`.github/workflows/code-scanning.yml` calling `codeql.yml`).

### Working rules

- One task, one PR; delete replaced paths and legacy shims in the same change.
- `Closes #N` only when an issue is completely resolved; otherwise `Refs #N`.
- New checks must be proven to fail on the bug they target.
- Never claim a host change works from a merge alone: deploy on the target host, verify health and units, and confirm cleanly.
