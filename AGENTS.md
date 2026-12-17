# burrow

Reusable NixOS modules and shared CI tooling for a machine driven through T3 Code and terminal sessions alongside Tier-1 Conary provenance. Where things live:

- [docs/CANON.md](docs/CANON.md): the architecture spec (subsystems, crate map, invariants, pipeline switch, CI gate, flaky tests, degradations, and repo baseline).
- [README.md](README.md): overview, module summary, and quick start.
- [docs/modules.md](docs/modules.md): each kept module's behavior and operational notes.
- [docs/settings.md](docs/settings.md): the pipeline switch, settings schema, and repository allow/pause overlay.
- [docs/settings-reference.md](docs/settings-reference.md): generated reference of option types, defaults, and storage; link here instead of restating values.
- [docs/house-style.md](docs/house-style.md): shared repository baseline, house blocks (`house/`), flake gate, and Rust fixture helpers.

<!-- house:rules v1 begin. Copied from FieldmouseWorks/burrow house/rules.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
## House rules

Repo-specific sections add to these and win where they are more specific.

- Fix root causes, not symptoms: avoid shims, silent fallbacks, or untracked half-migrations, and delete replaced paths in the same change.
- Extend existing shared code and docs instead of duplicating them; link to a fact's single home rather than restating it.
- Prefer making mistakes impossible in code, types, tests, or checks over adding more prose rules.
- Report only checks you actually ran and their results; keep local and CI results separate. New checks should be proven to fail on the bug they target.
- Keep going on authorized work without re-asking for what was already asked.
- Never commit secrets, tokens, personal data, or anything listed under this file's `Private` section.
- Use `Closes #N` only when an issue is fully done; otherwise `Refs #N`.

Preferences enforced by CI's house check (if a PR needs an exception, CI will ask for the matching `Why ...:` line in the PR body):
- Rust by default for durable tools, scripts, and services unless the platform picks the language.
- Event-driven over timers/cron; keep code files modular (1,000 non-test lines backstop) and `AGENTS.md` concise as a map (100 own lines backstop).
- No model names in tracked files.

### Commits

Use `area: plain sentence` (lowercase after the colon, no trailing period, no `feat:`/`fix:`). PR titles use the same format. Keep the machine's git identity so commits stay verified.
<!-- house:rules end -->

## Build and test

`flake-gate` is the gate, the same locally as in CI (`.github/workflows/flake.yml`). Avoid running bare `nix flake check`: evaluating the whole flake at once holds 6–7G of memory, so `flake-gate` evaluates each output apart. It builds the example machine (`examples/`), evaluates each module alone, runs `lib/project.nix`'s gates on the fixtures in `tests/house/`, and builds each check (`checks/NAME.nix`).

Rust tools live in one Cargo workspace (`crates/`): each crate is built as `packages.SYSTEM.CRATE` and tested via `checks.crates-*` (`crates-rust-fmt`, `crates-rust-clippy`, `crates-rust-test`). `crates/burrow-flake-check`'s `workflows` tests verify the shared GitHub workflows and expect `git`, `jq`, `nix`, and `rustc` on `PATH` ([the runner README](crates/burrow-flake-check/README.md)).

burrow is generic: machine-specific values (hostname, users, owner, repos, addresses) belong in a machine's flake options, never in a burrow module. Inspect deployed pipeline settings with `settings show` and link [the settings reference](docs/settings-reference.md) rather than restating values or paths.

## Stopping the pipeline

One persisted switch (`off` < `train` < `jobs`) governs gated units ([pipeline switch](docs/CANON.md#the-pipeline-switch)). Every declared unit sets `burrow.pipeline.layer` or is `essential`. Use `settings pipeline stop` to drop back to `off` and `settings pipeline status` to inspect it ([settings](docs/settings.md)); never hand-edit unit files to bypass the switch.

<!-- house:prs v1 begin. Copied from FieldmouseWorks/burrow house/prs.md, verbatim. Change it there, not here. -->
## Pull requests

- One task, one PR: finish the task and open one ready-for-review PR (never draft, no stacks). Rule or workflow changes land in their own PR first.
- Answer every review finding, push fixes or explain why not, resolve all threads, and merge once CI is green.
<!-- house:prs end -->

## Code Review Rules

<!-- house:review v1 begin. Copied from FieldmouseWorks/burrow house/review.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
For reviewers, the review bot included. Flag as P1:

- a change that makes a check pass without fixing the thing it checks
- tests or checks weakened, skipped or deleted to get green
- secrets, tokens or personal data in the diff or the logs it adds
- behavior changed beyond what the PR says it does
<!-- house:review end -->
- a system change that can stay live without being confirmed: the switch's revert, or trial-boot fallback to the last good kernel, broken or skippable
- a unit or timer running or writing to GitHub below its pipeline layer, or an unreadable level that fails to default to `off`
- a crate added without its line in `docs/CANON.md`'s crate map, or a rule given an owner while duplicate copies stay
- secrets committed unencrypted outside sops or printed into service logs
- machine-specific hostnames, repos, keys, or paths hardcoded into a generic burrow module
