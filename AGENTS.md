# burrow

Reusable NixOS modules and small Rust host tools for an agent-operated machine, plus the standalone `house.yml` PR check. Where things live:

- [docs/CANON.md](docs/CANON.md): the architecture spec (subsystems, crate map, invariants, working rules).
- [README.md](README.md): overview, module summary, and quick start.
- [docs/modules.md](docs/modules.md): each kept module's behavior and operational notes.
- [docs/house-style.md](docs/house-style.md): shared repository baseline and house blocks (`house/`).

<!-- house:rules v1 begin. Copied from FieldmouseWorks/burrow house/rules.md, verbatim. Change it there, not here. -->
## House rules

Repo-specific sections add to these and win where they are more specific.

- Fix root causes, not symptoms: avoid shims, silent fallbacks, or untracked half-migrations, and delete replaced paths in the same change.
- Extend existing shared code and docs instead of duplicating them; link to a fact's single home rather than restating it.
- Prefer making mistakes impossible in code, types, tests, or checks over adding more prose rules.
- Report only checks you actually ran and their results; keep local and CI results separate. New checks should be proven to fail on the bug they target.
- Keep going on authorized work without re-asking for what was already asked.
- Never commit secrets, tokens, personal data, or anything listed under this file's `Private` section.
- Use `Closes #N` only when an issue is fully done; otherwise `Refs #N`.
- Keep code files modular (1,000 non-test lines backstop, enforced by CI's `house/file-size` check unless waived in `file-size-allow`).

### Commits

Use `area: plain sentence` (lowercase after the colon, no trailing period, no `feat:`/`fix:`). PR titles use the same format. Keep the machine's git identity so commits stay verified.
<!-- house:rules end -->

## Build and test

CI lives in `.github/workflows/ci.yml`:

- From `crates/`: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, and `cargo test --workspace --locked`.
- Nix checks: `nix fmt -- --check flake.nix modules/*.nix checks/*.nix tests/*.nix examples/*.nix` and `nix build --no-link .#checks.x86_64-linux.<check>`.

Rust tools live in one Cargo workspace (`crates/`): each crate is built as `packages.x86_64-linux.<crate>` and checked via `checks.x86_64-linux.crates-*`.

burrow is generic: machine-specific values (hostname, users, owner, repos, addresses) belong in a machine's flake options, never in a burrow module. All burrow services, timers, sockets, and CLIs use the `burrow-` prefix (`burrow.prefix` defaults to `"burrow"`).

<!-- house:prs v1 begin. Copied from FieldmouseWorks/burrow house/prs.md, verbatim. Change it there, not here. -->
## Pull requests

- One task, one PR: finish the task and open one ready-for-review PR (never draft, no stacks). Rule or workflow changes land in their own PR first.
- Answer every review finding, push fixes or explain why not, resolve all threads, and merge once CI is green.
<!-- house:prs end -->

## Code Review Rules

<!-- house:review v1 begin. Copied from FieldmouseWorks/burrow house/review.md, verbatim. Change it there, not here. -->
For reviewers, the review bot included. Flag as P1:

- a change that makes a check pass without fixing the thing it checks
- tests or checks weakened, skipped or deleted to get green
- secrets, tokens or personal data in the diff or the logs it adds
- behavior changed beyond what the PR says it does
<!-- house:review end -->
- a system change that can stay live without being confirmed: the switch's revert, or trial-boot fallback to the last good kernel, broken or skippable
- a crate added without its line in `docs/CANON.md`'s crate map, or a rule given an owner while duplicate copies stay
- secrets committed unencrypted outside sops or printed into service logs
- machine-specific hostnames, repos, keys, or paths hardcoded into a generic burrow module
