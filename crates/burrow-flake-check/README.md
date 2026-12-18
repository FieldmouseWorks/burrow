# Shared flake runner

`burrow-flake-check` (`plan`, `shared`, `leg`, `join`, `run`, `summary`,
`predicate`, and `reuse`) owns the shared workflow's evaluation,
build scheduling, checkout snapshots, and result assembly. The workflow's
`.github/flake-check/*.sh` files only bootstrap it. `plan.rs` owns the
Nix expression used to plan and evaluate outputs.

The runner uses `serde` and `serde_json` for JSON and `ureq` to read a build
store's metadata over HTTP (one agent, whose connections every file shares),
and invokes git, Nix and, where installed, heavy. The planner evaluates the
outputs in batches, up to 4 to a Nix process (`BURROW_EVAL_BATCH`, 1 for
each apart, `src/planner/batch.rs`), so a flake's source and inputs are
evaluated once a batch rather than once an output. Nix keeps each output a
batch evaluates until it's done, so a batch's heap is capped at what one
evaluation is admitted for (4G, `GC_MAXIMUM_HEAP_SIZE`); a batch that fails
as a whole (an output that throws, a kill, a memory stop) is split in two
until what fails is alone, and one that runs past its heap is evaluated
apart at once. Either way, what fails keeps its own error, as it had
evaluated apart. Each batch says when it's done, and in how long.
Evaluations finish and derivations are rooted before
builds start. They run side by side, a core and 4G each, as long as the
job's memory lasts: what one holds isn't known before it runs (`memory/`
says what burrow's take), so it watches the room left, starts none while
it's short and, should it run out, stops the biggest but the eldest, to
evaluate again alone once the rest have (#1484), or to split if it's a
batch, and runs one fewer side by side for the rest of the run. On a shared
machine, a batch there's no room for, with nothing else reserved to finish
and make room, is split at once rather than waited for.

## Delivery and caller cost

The workflow checks out its own immutable `job.workflow_sha` (including
`.github/flake-check`, `crates`, `lib`, and the root `flake.nix` and
`flake.lock`). `.github/flake-check/run.sh` builds (or substitutes) the
workflow's `burrow-flake-check` package with Nix:

```sh
nix build --extra-experimental-features 'nix-command flakes' \
  --no-update-lock-file --out-link "$work/runner" "$repo#burrow-flake-check"
```

Keeping `--out-link` in a private temporary directory roots the store path
while the runner executes and never reuses an executable a preceding step
could have left in `RUNNER_TEMP`. No ambient `rustc`, C linker, Rustup
default, or caller toolchain file is consulted. The local `flake-gate`
fetches the same workflow commit and runs the same `run.sh`.

When the build store (`BURROW_BUILDS_URL`, `BURROW_BUILDS_PUBLIC_KEY`) is
configured, `install-nix-action` adds it as a substituter before `run.sh`
runs in `reuse`, `plan`, `leg`, `gate`, and `docs`, so Nix substitutes
`burrow-flake-check` directly from the store whenever that derivation is
cached (and `plan`'s and `leg`'s `builds-write` steps upload what they built
after a cold build). On self-hosted NixOS runners (`install-nix: false`), Nix
reuses the machine's own store.

The behavioral tests live in `tests/workflows/gate`: they run the workflow's
own steps with real git and Nix evaluation, including store substitution,
signals, VM slots, and memory limits.

## The build store

With a build store named by the caller's Actions variables
(`BURROW_BUILDS_URL` and `BURROW_BUILDS_PUBLIC_KEY`), every job that
installs Nix probes it (`soft/builds`, raising `degraded/builds` and
building cold if unreachable) and configures it as an `extra-substituters`
with its public key from its first step, without global `fallback = true`.
Global `fallback = true` would turn a transient `https://cache.nixos.org`
timeout into a nixpkgs bootstrap from `stage0-posix` (#1650). Instead,
`src/builds.rs` handles mid-run substitution failures per substituter: if the
build store (`BUILDS_SUBSTITUTER`) fails mid-run, it drops only that
substituter and retries cold (which `soft/builds-fallback` reports as
`degraded/builds-fallback`); if an upstream substituter fails transiently, it
retries in a fresh Nix process with short backoff and reports a gate `error`
if the upstream cache stays down across retries. Fork PRs substitute from the
build store too (the store is public) and skip uploading.

A run whose builds may go to the store gets `BUILDS` in the gate step, and
every nix the worker starts adds `accept-flake-config = false` and
`sandbox = true` after the caller's config (`src/builds.rs`): a flake's own
`nixConfig` can't add a substituter or a key, or turn the sandbox off,
whatever the runner's config says. After the gate, `flake-check.yml`'s
`builds-write` step uploads what the leg built (`crates/burrow-keep`,
`burrow-keep-upload`). The gate's identity (`gate.json`) names the store
(`builds.url` and `builds.public-key`) in every attested predicate so a
verifier can refuse a pass built from somewhere else.

## A build that stops making progress

The gate gives every build Nix's `max-silent-time` of an hour (`SILENT_SECONDS`
in `src/main.rs`), after the caller's own `NIX_CONFIG`: a build that prints
nothing for that long is killed and the leg fails, rather than hold its
runner until the run's own limit runs out. The other builds go on
(`--keep-going`), and a push's leg keeps what they built. The longest quiet
stretch in a burrow build that went on to pass was 14 to 16 minutes (codex
linking, on a hosted runner).

A run, its evaluations and builds together, has a limit of its own
(`RUN_SECONDS` in `src/main.rs`, which says why that figure): past it
`timeout` stops the worker and everything it started, and the run can't
tell, saying `error` with why. Each job of flake-check.yml has a
`timeout-minutes` of its own: one that runs the gate gets its run's limit,
the limits of its other steps and half an hour more, which
`tests/workflows/timeouts.rs` holds it to (#1488). A job with none took
GitHub's six hours, and one still going holds every failed job of its run
from being run again.

## A check that flakes

With `FLAKY_EXPIRED` and `FLAKY_REPORT` both set and not empty, the gate
keeps the contract in [docs/CANON.md](../../docs/CANON.md#what-a-gate-does)
for its checks (`src/retry.rs`); unset, it builds as it always did. After
the build fails, a check whose own derivation is the one left to build (its
`nix-store --realise --dry-run` names it alone) is built once more on its
own, in the slot it took, linked apart from its first try, and without the
build store's shadow again. Its name is its attribute under
`checks.SYSTEM` (`browser`). One that passes goes in the report, with the end of its
first try's `nix log`, and counts as a pass; that pass is what the leg
signs, its log holding both tries. A check that fails again, is named in
`FLAKY_EXPIRED`, has a name the flaky tool refuses, or failed because a
derivation it needs did (a build that broke, not a test), fails the gate
as before; the planner (`cold`) gives no second try.

The workflow's `flaky` input (off by default) runs the flaky action's
`start` step before each leg's gate and its `file` step after, from the
workflow's own commit, so the caller grants `issues: write`. A leg whose
report can't be filed fails, and a pass it signs is then an `error`
("A gate that breaks"). A gate-reuse hit runs neither: it builds nothing.

## A gate that breaks

A gate that didn't pass is signed `fail` only when it said that a check, or
the flake, failed. Anything else is `error`, with the reason as the
predicate's `error` (`src/verdict.rs`, #1400): a log or file it couldn't
write, a command killed or unable to run, a tool of its own failing (git,
tar, mktemp, a GC root), a runner that died or never started. It's that
way round because a gate on a full disk can't be counted on to write that
it broke.

- `fail`: a check's build or evaluation failed, the flake doesn't evaluate,
  or the gate refuses the flake or how it was called (the same on a retry).
- `join` (in multi-job mode) and `run` (in single-job mode) write the unified
  result file (`$RUNNER_TEMP/result.json`, `burrow-flake-result/v1`) and fall
  back to `$RUNNER_TEMP/gate-error` if they broke before writing a result;
  `predicate` attests `error` whenever no result file was written or the result
  verdict is `error`.
- An error's reason is also an annotation on the job (`::error title=The gate
  broke::`), for when nothing on the disk could keep it, and is added to the
  log that's uploaded.
- In multi-job runs, `join` produces `fail` only when the plan or a verified
  leg reported a check/flake failure, and `error` if any planned leg is
  missing, tampered, mismatched on tree/plan digest, or broke.
- What broke is remembered where the gate goes on (the other builds, the
  whole-flake fallback): if it then fails that's `error`, and if it passes
  it's a pass.
- A failure inside Nix or heavy that exits as a failed build does (a builder
  or the daemon out of disk, while the gate could still write) is still
  `fail`: their log says which, and the gate doesn't read their words for it.

The gate only emits `fail` or `error` as described above.

## Reusing an attested pass

With the workflow's `gate-reuse` input on (it's off by default, and no
caller burrow ships turns it on), a push to the default branch asks the
caller's `gate-reuse-lookup` whether CI already attested a pass of the same
gate on the same tree, before any job builds. `burrow-flake-check reuse`
(`src/reuse.rs`) asks and reads the answer; the workflow's `identity` step,
one step shared by every job that needs it, says which gate a run is.

**The gate** is `$RUNNER_TEMP/gate.json`, one line of JSON with its keys
sorted:

```json
{"builds":{"public-key":"machine-1:K","url":"https://builds.example/builds"},
 "inputs":{"build-skip":["agents"],"flaky":true,"install-nix":true,"legs":4,"runner":"ubuntu-latest"},
 "source":"tree","workflow":{"commit":"<sha>","file":".github/workflows/flake-check.yml","repository":"FieldmouseWorks/burrow","tree":"<tree of that commit>"}}
```

`workflow` is this workflow (`job.workflow_*`), `inputs` its inputs that
can change a result (`legs` holds the resolved effective leg cap from
`BURROW_MAX_LEGS` with fallback to `inputs.legs` in multi-job mode, or `1` in
single-job mode; `build-skip` is a sorted set), and `builds` the build
store when configured (`BURROW_BUILDS_URL` and `BURROW_BUILDS_PUBLIC_KEY`,
with `install-nix` on). With `gate-reuse` or a build store configured,
every result the workflow attests carries it as the predicate's `gate`,
after the fields it always had; with neither, the predicate is unchanged. Conary's verifier ignores fields it doesn't
know. burrow#728 moves attestation production into Conary's `cn attest`,
which then takes this field as given.

**The request** is an HTTP POST of one line of JSON, keys sorted:

```json
{"commit":"<the push>","contract":"burrow-gate-reuse/v1","gate":{...},"repository":"owner/repo","tree":"<the push's tree>"}
```

Its query digest is the SHA-256 of those exact bytes, in lowercase hex.
It carries `Authorization: Bearer <token>`: the job's GitHub OIDC token,
whose audience is `burrow-gate-reuse:v1:sha256:<query digest>`, so the
lookup can tell which repository and workflow ask, and that they asked this;
a job that can't get one asks nothing. The URL is https, or http on the
runner's own machine (127.0.0.1, localhost or [::1]), its authority a bare
host and port, with no user information. Only a push to the default branch
by its exact name asks; any other ref builds, as without gate-reuse.

**The answer** is HTTP 200 with one JSON object:

```json
{"contract":"burrow-gate-reuse/v1","query":"<query digest>","evidence":"hit","run":"https://github.com/owner/repo/actions/runs/123"}
```

`evidence` is `hit`, `miss` or `unknown`. It is a hit only when the lookup
holds CI's own attestation, verified as Conary's train verifies evidence,
of a passing gate on exactly `tree` in `repository`, whose `gate` is the
request's in everything but `workflow.commit`: two commits of the workflow
with the same tree are the same files, so `workflow.tree` stands for the
commit. burrow's own main push runs the workflow at the pushed commit, which
no earlier run used, so only the tree can match it. `run` names the run
whose evidence it is (`/attempts/N` or `/job/N` may follow).

Equal trees are the whole match for the checked source, so with
gate-reuse on, the gate makes its verdict the tree's (`src/source.rs`): it
evaluates and builds, in either mode, a private checkout of the tree whose
HEAD is a commit of that tree alone, made in a git context of its own (no
parents, fixed authors and dates, no inherited config). Everything Nix reads
of the commit (`self.rev`, `shortRev`, `revCount`, `lastModified`) is then
the same for every checkout of the tree, whichever commit it was, shallow
or full, a repository or a worktree, on the run that attests and on the
push that asks alike; a flake reads a `revCount` and `lastModified` of 1.
Relative submodule URLs resolve against what the checkout's would (its
default remote's URL, or with none the checkout itself), and a checkout
with changes it hasn't committed is refused: its tree isn't what it holds.
Its lock file is the tree's too: a lock that needs changing fails the gate,
and the caller's checkout is never touched. The gate says `"source": "tree"`.

Only a hit, read whole, for this request (its `query`), naming a run of this
repository on this server, skips the gate: the job named check (the gate
job, with legs) reports the pass, linking that run, and builds and attests
nothing. A miss runs the whole gate. Anything else (no answer, another
status, `unknown`, an answer that isn't one JSON object, another contract or
query, a run that isn't this repository's, a push the event names no tree
for, a token the job can't get) runs the whole gate too, and the lookup step
fails softly (`degraded/gate-reuse`).

Nothing on a machine runs this, so it has no NixOS option: a caller turns
it on with the workflow's two inputs.

## Planning a run

`burrow-flake-check plan` (`src/planner/`) is a pure function of a flake tree
and the store (the local store and an optional configured build store), usable
without GitHub or workflow YAML:

- Evaluates every flake output once, in batches, under `memory/` memory
  budgeting, recording per-output (`outputs[].eval_ms`, `checks[].eval_ms`:
  each output's even share of its batch's time) and total `plan` evaluation
  time (`timing.eval_ms`, `timing.discovery_ms`, `timing.store_query_ms`)
  separately from build time and runner queue wait. Each batch's derivations
  are rooted and checked in the store together.
- Queries the local store, the configured build store (`--build-store` /
  `BUILDS_SUBSTITUTER` / `BUILDS`), and active substituters to classify every
  check as `cached` (with `cache_source` and optional `built_by` run metadata
  when store provenance is present), `build` (with its exact `cold_drvs`), or
  `skipped`.
- Extracts shared cold derivations (`shared_cold`, needed by more than one
  check and held by no store) in topological order for the plan job to build
  and upload before any leg starts, and excludes them from all per-leg work
  (disabled with `--no-shared-cold` when the build store is not writable, so
  every check is assigned directly to a leg and no unshared prebuild is wasted).
- Shares out remaining checks across `min(leg_derivations_to_build, max_legs)`
  legs using cost-weighted LPT bin-packing (configurable via `--max-legs` or
  `BURROW_MAX_LEGS`, including large caps such as 32–40+; 0 legs when nothing
  needs building, 1 leg for a single changed check, disjoint across all legs).
- Emits canonical sorted-key JSON (`burrow-flake-plan/v1`, to `--out` or
  stdout), its SHA-256 plan digest (`--digest-out` or summary output), and
  optional exported `.drv` closure archive (`--export-drvs` and
  `--drvs-digest-out`) so build-only legs on fresh VMs can import their `.drv`
  closures without re-evaluating the flake.

## Build-only legs, shared cold builds, join, unified result file, and single-job mode

- **`burrow-flake-check shared`** (`src/shared.rs`) runs in the `plan` job
  before any leg starts when the build store is writable (the same condition as
  `builds-write`): verifies `--plan` against `--plan-digest`, builds all
  derivations in `plan.shared_cold` once, and writes `shared-result.json` +
  `shared.log` before `builds-write` uploads them to the build store. When no
  build store is writable (unset variables, fork PRs, or `install-nix: false`),
  `plan` passes `--no-shared-cold` and the `shared` step is skipped. Single-job
  mode (`burrow-flake-check run`, used on self-hosted runners with
  `install-nix: false` and `legs: 1`) shares one local Nix store and keeps
  shared cold builds enabled.
- **`burrow-flake-check leg`** (`src/leg.rs`) verifies `--plan` against
  `--plan-digest` (and optional `--tree`), optionally verifies and imports the
  exported `.drv` archive (`--import-drvs` / `--drvs-digest`), failing
  immediately on any mismatch before invoking Nix. It evaluates nothing and
  builds only its assigned derivations, preserving `heavy` slots, `flaky`
  retries and JSONL reporting, `max-silent-time`, optional per-build `timeout`,
  and the whole-leg deadline (`--run-timeout`), writing a leg result record
  (`burrow-flake-leg/v1`) with per-check `built`/`failed`/`flaked` status,
  duration, cold derivations, optional runner queue wait, start/end free disk,
  and the leg log.
- **`burrow-flake-check join`** (`src/join.rs`) verifies the plan digest and
  confirms every planned build has a result on the plan's tree and plan digest
  (failing if any planned build is missing or any leg ran another tree or
  plan), writing the run's single unified result file
  (`burrow-flake-result/v1`, `src/result.rs`) containing the tree, gate
  identity, per-output and total `plan` evaluation time kept separate from
  build time and runner queue wait, each check's outcome (`cached` with
  `cache_source` and `built_by`, `built`, `failed`, `flaked`, `skipped`, or
  `unrun`), cold derivations, and per-job start/end free disk.
- **`burrow-flake-check summary`** and **`burrow-flake-check predicate`**
  (`src/result.rs`) render the GitHub step summary and the Conary v1
  attestation predicate (byte-for-byte identical to `flake-check.yml`'s
  `predicate.json` and single-line statement across `pass`, `fail`, `error`,
  evaluated `checks` on pass, skipped checks, commit/revision subjects, and
  `gate` identity) directly from the unified result file.
- **`burrow-flake-check run`** (`src/single.rs`) runs `plan` (`max_legs = 1`),
  shared cold builds, build-only leg execution (skipped when nothing needs
  building), and `join` in one process for machine runners (`legs: 1`,
  `install-nix: false`) and local `flake-gate`, writing the same unified result
  file.
