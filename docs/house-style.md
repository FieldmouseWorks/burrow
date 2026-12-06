# The house style

What every repo shares: the same rules for agents, the same commit style and
the same [baseline](#the-repo-baseline) of files. Each piece has one home, so
a change is made once and reaches every repo. Where the baseline sits in the
pipeline is [the canon's](CANON.md#the-repo-baseline).

| Layer | Home | What's in it |
|---|---|---|
| The machine | `burrow.claude` and the settings overlay | Permissions, the guard and the one-way doors (`burrow.claude`); which engine, model and effort each role runs on ([settings](settings.md)). Every session on the box gets them; nothing in a repo repeats them. |
| Every repo | The blocks in `house/`, copied into AGENTS.md | The house rules and the commit style ([`house/rules.md`](../house/rules.md)), how a PR lands ([`house/prs.md`](../house/prs.md)), and the shared review rules ([`house/review.md`](../house/review.md)). They live in the repo because Codex, cloud sessions and outside contributors never see the machine. |
| Every code repo | [`lib/project.nix`](../lib/project.nix), through its `flake.nix` | The toolchains, and the gate: format, lint and tests in `nix flake check`. CI only calls it. |
| Each project | the repo itself | Its domain rules, its own review risks, how to build and test it, its verification tools, ADRs, status docs and deploys. |

## The house blocks

Each file in `house/` is the source of one block:
[`house/rules.md`](../house/rules.md), the house rules,
[`house/prs.md`](../house/prs.md), the Pull requests section, and
[`house/review.md`](../house/review.md), the shared review rules inside
`## Code Review Rules`. Every repo's
AGENTS.md carries a copy of each, **verbatim, markers included**, from
`<!-- house:NAME v1 begin ... -->` to `<!-- house:NAME end -->`. The house
sync (`burrow.house`) finds each block by its markers and rewrites it when its
file here changes, so:

- Copy it byte for byte. Don't reword, reflow or trim it, and keep both marker
  lines exactly as they are.
- Put the rules block straight after the AGENTS.md's title and opening
  paragraph, before the repo's own sections, the Pull requests block just
  before `## Code Review Rules`, and the review block at the top of
  `## Code Review Rules`, with the repo's own P1 risks directly below it.
- Anything the repo needs on top goes outside the markers: in its own
  sections, or straight after the block it adds to (a path whose PRs wait for
  the owner goes after the Pull requests block). A repo-specific rule that's
  stricter than a house rule wins; say so where you write it.
- When a repo's AGENTS.md already says the same thing as a house rule, delete
  the repo's version in the same change: one fact, one home.
- A repo that keeps things private (keys, personal data, a ROM and the assets
  extracted from it) lists them under `## Private` in its AGENTS.md. The house
  rules point at that section.
- To change a block, change its file in `house/` here. Edits inside the
  markers in a repo are overwritten.
- A new block is a new file in `house/`, named for the block, with its marker
  lines first and last. A repo without a block yet is left alone (except
  `review`, which the house sync places inside an existing `## Code Review
  Rules` section carrying the four common P1 lines once a repo already carries
  a house block), so each other block's copy goes in by hand once; the house
  sync keeps it from then on.

## The gate is the flake

Every repo with code gets a `flake.nix` from the template
(`nix flake init -t github:FieldmouseWorks/burrow`), a few lines calling
[`burrow.lib.project`](../lib/project.nix) with the languages it has:

- `nix develop` gives the toolchains: Rust as `rust-toolchain.toml` pins it
  (with rust-analyzer), Python with ruff and uv, Node's LTS.
- `nix flake check` is the gate, the same on a laptop, in an agent's sandbox
  and in CI: rustfmt, clippy on all targets with warnings as errors, and the
  tests of the Cargo workspace, built as `cargo test` builds them (debug
  assertions on); ruff's error rules on Python (and `ruff
  format`, once a repo has been formatted); and in every repo, gitleaks
  over every tracked text file for credentials with a known shape (tokens,
  private keys), reported by file and line, never by what the file says. A
  false alarm gets `gitleaks:allow` on its line or its fingerprint in
  `.gitleaksignore`. `flake-gate` runs it on a machine exactly as the repo's
  CI does, the workflow's own gate step with the inputs the repo gives it
  (such as `eval-apart`, for a flake too big to evaluate at once).
- CI is `.github/workflows/flake.yml` from the template, which calls burrow's
  shared [`flake-check`](../.github/workflows/flake-check.yml) workflow. A
  public repo runs it on GitHub's hosted runners, which cost it nothing and
  have KVM for NixOS VM tests. A private repo pays for hosted minutes, so it
  runs it on a self-hosted NixOS runner (`runner` and `install-nix: false`).
  It attests the gate's result for Conary's ledger with the job's own OIDC
  token, the only evidence Conary's train reads, and on a public repo with
  a Sigstore bundle too, so the caller's job grants it `id-token: write`
  and `attestations: write`. The gate job inherits the caller's permissions. On
  a PR, its `commits` job fails any commit GitHub can't verify: a signed one
  under a name and email its key isn't for (the house rules' Commits). Its
  `negative` job holds a PR to the house rule that a new check fails on the
  bug it's for: a PR that adds or changes test files and changes anything
  else too has its new tests built on its base's code, and is red when they
  pass there (Conary's
  [Negative runs](https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#negative-runs)
  says how). A test is a file by its path, so tests go in files of their
  own (`tests/`, `tests.rs`, `*_tests.rs`, `test_*.py`), not inline. A
  repo whose PRs land through its merge train (autoland's `train`) runs it on
  pushes to `conary/train/**` too, and turns
  `pr-gate` off: the gate checks the candidates the train lands, and a PR to
  the default branch gets only its `commits` and `negative` (one to another branch, or
  retargeted to one, still gets the gate). The train counts a result only
  when the copy of `flake-check.yml` that signed it is at a commit on burrow's
  main, so a repo's candidates and negatives call it from there, never from
  their own tree. burrow's own `flake.yml` does that in a second call,
  `train`, pinned to a commit on `main` (checked by `.github/workflows/house.yml`),
  for its candidates (its whole gate, legs and all) and
  its PRs to main (their only negative, pr-gate off), while `check` keeps every
  PR's own gate, and its negative on a PR to any other base: the train's
  configuration
  names `train / check` and `train / negative`
  ([train.rs](../crates/burrow-flake-check/tests/workflows/train.rs) holds which run takes
  which call). Both callers route the train call using exact branch names in
  `train-route`: GitHub expression equality would also match case variants of
  the default branch, which are distinct git branches. `flake-gate` runs a
  caller's `check` when it has several. A repo that lists its
  documentation in `docs-paths` (files nothing its flake builds or tests
  reads; the input says how) gives a PR that changes only those the docs
  lane: only the checks named in `docs-checks`, and none of autoland's
  proofs. Every repo runs it again for a new base, from the template's
  `flake-retarget.yml`, which takes pull_request's `edited` so `flake.yml`
  doesn't: the flow counts a run only for the base it judged, and what a PR
  changes depends on its base, but a title or body edit also starts a run of
  whichever workflow takes `edited`, whose job skips, and that run in
  `flake.yml` would keep a ruleset from counting the required `check / check`.
  Check what the build
  reads before listing a path: the docs burrow's crates' tests read (its
  canon, whose crate map they hold every crate to, the settings reference
  and the docs they link, listed in `modules/autoland/baseline-docs.json`)
  and its `house/` aren't on its list. A repo's heavier gates (VM replays, browser tiers, databases)
  stay its own jobs, alongside it, and run their tools from `nix develop`.
- Beside it, `.github/workflows/house.yml` from the template runs burrow's
  [house action](../.github/actions/house/action.yml) on every PR, and again
  whenever its title or body is edited. It holds the PR to the house rules a
  machine can read ([which, and how](../crates/burrow-house/src/lib.rs)): its
  title is `area: plain sentence`, and a PR that adds Python or grows Python
  and shell past a fix, adds a timer, pushes a non-test code file across the
  1,000-line backstop (over it at the head, at or under it or absent at the
  merge base; test files and Rust inline `#[cfg(test)]` blocks don't count),
  grows an AGENTS.md's own part past 100 lines or names a model has the line
  in its body that says why, with a reason. Growing a non-test code file
  already over the backstop at the merge base fails unless the path has a
  standing waiver in `file-size-allow`: a `Why not split:` body line does not
  pass it. A PR whose head is under `renovate/` fails
  unless Renovate opened it, since Renovate takes every branch there as its
  own, and so does one whose title or body writes the review connector's
  mention, even in backticks, which the connector reads as a task instead of
  reviewing the PR. Each rule is a commit status for the PR of its own,
  `house/RULE (#N)`, replaced by the next run's, so fixing the title or body
  clears it; a fork's PR, whose token can't post them, gets them as the job's
  result. A repo can set the action's `growth`, `lines`, `rust-first-allow`
  and `file-size-allow` (standing per-path waivers, one path or glob per line,
  with `#` comments), and one whose subject is models turns off `model-names`.
  A private repo runs it on its self-hosted runner, as it does the gate: the
  action builds the check with the runner's cargo and runs it with gh.
- Renovate keeps `flake.lock` current, so a repo's toolchains and gate move
  when burrow's do. Change a Rust version in `rust-toolchain.toml` only.
- The template also brings `.editorconfig`. Rust crates forbid `unsafe` in
  `[workspace.lints]` (or `[lints]`) unless the repo says why it needs it.

Bringing a repo onto it: keep the checks it already runs, move the ones that
are hermetic into the flake (its `checks` argument takes more), and delete
the CI steps the flake now covers, in the same PR.

## AGENTS.md and CLAUDE.md

AGENTS.md is a map, read at the start of every session, so every line costs
every agent every time. Its own part (outside the house blocks) says what the
repo is, the rules only it has, how to build and check it, what it keeps
private and its Code Review Rules, and points to where everything else lives:
a feature map (each feature's owning paths and focused tests) once the repo
has more than a handful, and the doc that owns each subject. Detail goes in
that doc, linked, never copied in. The house check asks a PR that grows the
own part past 100 lines for `Why a longer guide:`.

CLAUDE.md is one line, `@AGENTS.md`, then only what Claude alone needs
(usually nothing). Personal or machine-local notes, model choices included,
go in an untracked `CLAUDE.local.md`.

## Models

Repos never name a model. Model names go stale every few weeks and differ by
machine, so which model does what is set on the machine, not in a tracked file.

## Commits

`area: plain sentence`, as in the house rules. From now on, not by rewriting
history. DCO sign-off only where a repo takes outside contributions and its
CONTRIBUTING asks for it.

## What a repo keeps for itself

- Its domain contracts, and its own lines under the review rules.
- Its verification runner and gates. They share the house rules' vocabulary,
  not code.
- ADRs, status docs, PR and issue templates, CONTRIBUTING.
- Its license.

## The repo baseline

What every repo is held to, brought up to it in one PR, opened ready for
review, that goes through the same flow as any other:

- **CI** on every PR that builds the code and runs its tests, in any repo
  with code: the [flake gate](#the-gate-is-the-flake), from burrow's
  template, with the template's house workflow beside it. Pin actions to a
  commit (Renovate keeps them current). Jobs the flake can't hold stay
  alongside it.
- **Rust workspaces** turn on `too_many_lines = "warn"` under
  `[workspace.lints.clippy]` (or `[lints.clippy]` in a single-crate repo),
  with every member inheriting `[lints] workspace = true`, so CI's clippy
  holds function length by machine. An existing over-length function carries
  a per-function `#[expect(clippy::too_many_lines, reason = "...")]` until
  it's shortened.
- **Code scanning** in a public repo: a `code-scanning.yml` like
  [burrow's](../.github/workflows/code-scanning.yml) calling the shared
  [`codeql.yml`](../.github/workflows/codeql.yml) with the repo's CodeQL
  languages, and GitHub's default setup off (the two can't both upload).
- **AGENTS.md** with [the house blocks](#the-house-blocks), the review block
  inside `## Code Review Rules` followed by the repo's own P1 risks, plus
  what the repo's own agents need (how to build, test and run it). The
  reviewers apply only that section of the AGENTS.md nearest each changed
  file, as the base branch has it, so review rules under any other heading
  move under it.
- **CLAUDE.md** containing `@AGENTS.md`, then anything only Claude needs.
- **README.md**: what it is, how to build and run it, and its license.
- **.gitignore** for the language's build output and editor files.
- **LICENSE** in public repos (ask the owner which, if there's none).
- **One dependency bot.** Renovate covers every repo from the machine (a
  `renovate.json` only adds to it). A repo set aside for Dependabot on
  purpose goes on `burrow.updates.renovate.followOnly`, so Renovate still
  moves its pins on the owner's own repos and nothing else.
- **CODEOWNERS** only for paths the owner must sign off on themselves, never
  `*`: the owner can't approve PRs their own sessions open.

## Executable fixtures in burrow's Rust tests

[`burrow-test`](../crates/burrow-test/src/lib.rs) owns executable installation:
`burrow_test::executable(path, contents)` writes a temporary source that is
never run, then waits for a child `install -m 0755` to copy it into place.
The test process never opens the executable for writing, so a concurrent
fork cannot inherit a writer and cause ETXTBSY. No spawn lock is needed.
Caches may still share fixtures across tests.

For directory permissions and non-executable file metadata, use
`burrow_test::permissions(path, mode)`. It refuses execute bits on a file. `burrow_test::copy_file(from, to)`
copies data fixtures and refuses executable sources or destinations.
The workspace's
[`test_executables`](../crates/burrow-flake-check/tests/workflows/test_executables.rs)
test follows inline and external test modules and rejects direct permission
setters, including aliases, macro calls and permission-changing commands.
To run its negative control against another checkout's `crates/`, set
`BURROW_TEST_SOURCE_ROOT` for that test.
