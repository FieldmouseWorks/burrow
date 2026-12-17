# The house style

Shared rules, repository layout, CI gates, and test hygiene shared across FieldmouseWorks repositories.

| Layer | Home | What's in it |
|---|---|---|
| Machine config | Host flake & `burrow.*` options | Host hardware, users, secrets, and T3 Code workstation settings; nothing machine-specific lives in reusable repos. |
| Every repo | Blocks in `house/`, copied into `AGENTS.md` | House rules and commit format ([`house/rules.md`](../house/rules.md)), PR flow ([`house/prs.md`](../house/prs.md)), and shared review rules ([`house/review.md`](../house/review.md)). Kept in every repo so local and remote sessions share the same baseline. |
| Every code repo | [`lib/project.nix`](../lib/project.nix), through `flake.nix` | Toolchains (`nix develop`) and CI checks (`nix flake check`). |
| Each project | The repo itself | Domain rules, repo-specific P1 review risks, build/test commands, verification tools, ADRs, and deploy docs. |

## The house blocks

Each file in `house/` defines one verbatim block (`rules`, `prs`, `review`), bounded by `<!-- house:NAME v1 begin ... -->` and `<!-- house:NAME end -->`:

- [`house/rules.md`](../house/rules.md) — shared engineering and commit rules (`## House rules`)
- [`house/prs.md`](../house/prs.md) — PR workflow rules (`## Pull requests`)
- [`house/review.md`](../house/review.md) — shared P1 review rules (`## Code Review Rules`)

Conventions for keeping them consistent:

- Copy each block byte-for-byte with both marker lines intact.
- Place `rules` after the title and opening paragraph of `AGENTS.md`, `prs` right before `## Code Review Rules`, and `review` at the top of `## Code Review Rules` above repo-specific P1 risks.
- Put repo-specific rules outside markers; stricter repo rules win. Delete duplicated prose rather than restating a house rule.
- List secrets, tokens, or sensitive paths that must never be committed under `## Private` in `AGENTS.md`.
- Edit canonical blocks in `house/` here in `burrow`; [crates/burrow-guidance](../crates/burrow-guidance) enforces verbatim matching against `house/`.

## The gate is the flake

Code repos initialize `flake.nix` via `lib/project.nix` (`nix flake init -t github:FieldmouseWorks/burrow`) and wire `.github/workflows/flake.yml` + `.github/workflows/flake-retarget.yml` calling [`flake-check.yml`](../.github/workflows/flake-check.yml):

- **`nix develop`:** provides pinned toolchains (`rust-toolchain.toml` + `rust-analyzer`, Python + `ruff`/`uv`, Node LTS).
- **`nix flake check` / `flake-gate`:** formats/lints Rust (`rustfmt`, `clippy -D warnings`), runs Cargo workspace debug tests, checks Python with `ruff`, and runs `gitleaks` across tracked files (suppress verified false positives only with `gitleaks:allow` or `.gitleaksignore`). `flake-gate` runs the same checks locally as CI (supporting `eval-apart` for large flakes).
- **Attestation, commit verification & negative runs:** CI runs on GitHub hosted runners for public repos (with KVM for NixOS VM tests and OIDC build-store substitution from `burrow.builds`) or confined self-hosted runners for private repos (`runner` + `install-nix: false`). Every PR checks commit signatures (`commits`) and verifies newly added/modified test files fail against the base commit when paired with non-test changes (`negative`, per [Conary's Negative runs](https://github.com/FieldmouseWorks/Conary/blob/main/docs/ci-attestation.md#negative-runs)). Keep tests in dedicated test files/modules (`tests/`, `tests.rs`, `*_tests.rs`, `test_*.py`).
- **Docs lane & retargets:** `docs-paths` routes pure documentation edits to lightweight checks (`docs-checks: guidance`) while excluding build-coupled docs listed in `docs/baseline-docs.json`, `house/`, `templates/`, and `lib/`. `flake-retarget.yml` re-runs the gate when a PR's base branch changes without polluting `flake.yml` on title/body edits.
- **House check (`.github/workflows/house.yml`):** validates PR titles (`area: plain sentence`), Rust-first limits (`growth`, `lines`), file size backstop (`1,000` non-test lines; test files and inline `#[cfg(test)]` excluded; standing waivers via `file-size-allow`), timer annotations (`burrow.timerReason`), `AGENTS.md` size (`100` own lines outside house blocks), zero model names, clean branch names, and body waivers (`Why ...:`) where applicable.

## AGENTS.md and instructions

`AGENTS.md` is a concise map (~100 own lines outside `house:*` blocks): summarize what the repo is, how to build/check it, what stays `Private`, and repo-specific `## Code Review Rules`, linking out to owning docs rather than copying details inline.

Keep personal or machine-local preferences in gitignored local files rather than tracked configuration.

## Models

Tracked repository files never name specific models; model selection belongs in user/runtime settings rather than repository source or docs.

## Commits

Commit messages and PR titles use `area: plain sentence` (lowercase after `:`, no trailing period, verified signatures).

## The repo baseline

Every active repository follows a uniform baseline:

- **CI gate & house checks:** `.github/workflows/{flake,flake-retarget,house}.yml` calling `burrow`'s shared workflows/actions pinned to a commit on `burrow/main`, plus domain-specific heavy jobs alongside them.
- **Rust workspaces:** `too_many_lines = "warn"` under `[workspace.lints.clippy]` (or `[lints.clippy]`) with `#![deny(unsafe_code)]` / `[lints.rust]` `unsafe_code = "forbid"` unless justified.
- **Code scanning (public repos):** `.github/workflows/code-scanning.yml` calling [`codeql.yml`](../.github/workflows/codeql.yml) for the languages present in the repo, with GitHub default setup disabled.
- **`AGENTS.md`:** verbatim `house/` blocks + concise repo map, `## Private`, and `## Code Review Rules`.
- **`README.md`, `.gitignore`, `LICENSE`:** clear build/test docs, clean ignores, and license on public repos.
- **`CODEOWNERS`:** only for explicit human-only sign-off paths if needed, never `*`.

## Executable fixtures in burrow's Rust tests

[`burrow-test`](../crates/burrow-test/src/lib.rs) owns executable creation in Rust tests:

- Use `burrow_test::executable(path, contents)` (which invokes `install -m 0755` via a child process) rather than writing executables in-process so concurrent `fork` never triggers `ETXTBSY`.
- Use `burrow_test::permissions(path, mode)` for non-executable file/directory permissions and `burrow_test::copy_file(from, to)` for data fixtures.
- `burrow-flake-check`'s [`test_executables`](../crates/burrow-flake-check/tests/workflows/test_executables.rs) enforces this across crates; set `BURROW_TEST_SOURCE_ROOT` to run its negative control against another checkout.
