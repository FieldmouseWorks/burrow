# The house style

Shared rules and repository conventions shared across FieldmouseWorks repositories.

| Layer | Home | What's in it |
|---|---|---|
| Machine config | Host flake & `burrow.*` options | Host hardware, users, secrets, and T3 Code workstation settings; nothing machine-specific lives in reusable repos. |
| Every repo | Blocks in `house/`, copied into `AGENTS.md` | House rules and commit format ([`house/rules.md`](../house/rules.md)), PR flow ([`house/prs.md`](../house/prs.md)), and shared review rules ([`house/review.md`](../house/review.md)). Kept in every repo so local and remote sessions share the same baseline. |
| Each project | The repo itself | Native toolchain, CI workflow, domain rules, repo-specific P1 review risks, build/test commands, verification tools, ADRs, and deploy docs. |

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
- Edit canonical blocks in `house/` here in `burrow`.

## House check

`.github/workflows/house.yml` calls `FieldmouseWorks/burrow/.github/actions/house` to validate PR titles (`area: plain sentence`), the file size backstop (`1,000` non-test lines; test files and inline `#[cfg(test)]` excluded; standing waivers via `file-size-allow`), clean branch names, and connector mention safety.

## AGENTS.md and instructions

`AGENTS.md` is a concise map (~100 own lines outside `house:*` blocks): summarize what the repo is, how to build/check it, what stays `Private`, and repo-specific `## Code Review Rules`, linking out to owning docs rather than copying details inline.

Keep personal or machine-local preferences in gitignored local files rather than tracked configuration.

## Models

Tracked repository files never name specific models; model selection belongs in user/runtime settings rather than repository source or docs.

## Commits

Commit messages and PR titles use `area: plain sentence` (lowercase after `:`, no trailing period, verified signatures).

## The repo baseline

Every active repository follows a lightweight baseline:

- **Native CI + house check:** the repo's own native CI workflow plus `.github/workflows/house.yml` pinned to a commit on `burrow/main`.
- **Rust workspaces:** `too_many_lines = "warn"` under `[workspace.lints.clippy]` (or `[lints.clippy]`) with `#![deny(unsafe_code)]` / `[lints.rust]` `unsafe_code = "forbid"` unless justified.
- **`AGENTS.md`:** verbatim `house/` blocks + concise repo map, `## Private`, and `## Code Review Rules`.
- **`README.md`, `.gitignore`, `LICENSE`:** clear build/test docs, clean ignores, and license on public repos.
- **`CODEOWNERS`:** only for explicit human-only sign-off paths if needed, never `*`.

## Executable fixtures in burrow's Rust tests

[`burrow-test`](../crates/burrow-test/src/lib.rs) owns executable creation in Rust tests:

- Use `burrow_test::executable(path, contents)` (which invokes `install -m 0755` via a child process) rather than writing executables in-process so concurrent `fork` never triggers `ETXTBSY`.
- Use `burrow_test::permissions(path, mode)` for non-executable file/directory permissions and `burrow_test::copy_file(from, to)` for data fixtures.
