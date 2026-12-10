# burrow

NixOS modules for a machine you run by talking to an agent. Where things live:

- [docs/CANON.md](docs/CANON.md): the spec. What owns what (five subsystems,
  every crate's line in the crate map), the invariants, the pipeline switch,
  the four loops, landing, proj, engines, the CI gate, flaky tests,
  degradations, the repo baseline, and the phases. Read it before changing
  how the pipeline works.
- [README](README.md): overview, quick start, and grouped module summary.
- [docs/modules.md](docs/modules.md): each module's behavior and operational notes.
- [docs/front-door.md](docs/front-door.md): the doors into a machine (probe,
  engines, undo, inbox jobs) and how a chat thread uses them.
- [docs/settings.md](docs/settings.md): the pipeline's options, their one
  schema (crates/burrow-settings) and `proj settings show`.
- [docs/settings-reference.md](docs/settings-reference.md): every option's
  type, default and where it's kept, written from the schema; the one place
  the guidance states them (crates/burrow-guidance holds the rest to that).
- [docs/house-style.md](docs/house-style.md): what every repo shares (the
  house blocks in [house/](house/), the flake gate, the repo baseline).
- [docs/adding-an-engine.md](docs/adding-an-engine.md): a new engine's plugin
  crate and module.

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

`flake-gate` is the gate, the same here as in CI
(`.github/workflows/flake.yml` says how CI splits it across runners). Don't
run a bare `nix flake check`: evaluating the whole flake at once holds 6-7G,
more than a Claude job on the machine may, so the gate evaluates each output
apart. It builds the example machine (`examples/`), evaluates each module
alone, runs `lib/project.nix`'s gates on the projects in `tests/house/`, and
builds each check, one file per check in `checks/NAME.nix`.
`nix build .#legacyPackages.x86_64-linux.proofs.agents -L` boots the agent
sandboxes and needs `/dev/kvm`: a proof the machine builds, not a check.

The programs the modules run are Rust, one Cargo workspace in `crates/`: each
crate is a package of its own (`packages.SYSTEM.CRATE`) and a check
(`checks.crates-*`), and `cargo test` there runs the same tests.
`crates/burrow-flake-check`'s `workflows` tests check the shared workflows' own steps and need git,
jq, nix and rustc on PATH. [The Rust runner](crates/burrow-flake-check/README.md)
owns the shared gate and negative run.

burrow is generic: anything about one machine (its hostname, users, owner,
repos, addresses) is an option a machine's flake sets, never a value in a
module. Pipeline options live in the settings source: change them through its
door, read them with `proj settings show`, and link the
[settings reference](docs/settings-reference.md) rather than restate a value or
where one is kept.

## Stopping the pipeline

One switch, turned on in layers (`off` < `train` < `proofs` < `review` <
`jobs`), is the canon's [pipeline switch](docs/CANON.md#the-pipeline-switch);
every unit belongs to a layer or is essential. `settings pipeline stop` (or
`pipeline stop` through the settings door) is a full stop, and `settings
pipeline status` says where it stands ([settings](docs/settings.md)).
Never raise a level, or restart a stopped pipeline unit, outside the phase
whose exit gate it serves, and never by editing a unit around the switch.

<!-- house:prs v1 begin. Copied from FieldmouseWorks/burrow house/prs.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
## Pull requests

- One task, one PR: finish the task and open one ready-for-review PR (never draft, no stacks). Pipeline or rule changes land in their own PR first.
- Leave merging to `conaryd`: once review is clean, all threads are resolved, and CI is green, it merges automatically. Answer every finding, push fixes or explain why not, and resolve the thread.
- Nothing repairs a red default branch on its own yet: fix it from `autoland/red-<commit>`, in a PR of its own.
<!-- house:prs end -->

## Code Review Rules

<!-- house:review v1 begin. Copied from FieldmouseWorks/burrow house/review.md, verbatim. Change it there, not here: burrow's house sync rewrites everything between these markers. -->
For reviewers, the review bot included. Flag as P1:

- a change that makes a check pass without fixing the thing it checks
- tests or checks weakened, skipped or deleted to get green
- secrets, tokens or personal data in the diff or the logs it adds
- behavior changed beyond what the PR says it does
<!-- house:review end -->
- a one-way door that stops asking: an R2 `ask` rule in `modules/engines/anthropic.nix`
  dropped or narrowed, or the guard (`crates/burrow-engine-anthropic/src/guard.rs`) letting a
  delete through without its snapshot or a default-branch force-push without
  asking
- a system change that can stay live without being confirmed: the switch's
  revert, or the trial boot's fallback to the last good kernel, broken or
  skippable
- a sandbox that reaches more than it's given: egress past the allowlist
  proxy, a GitHub token, or host paths beyond its clones
- the flow or a plugin landing what it shouldn't: a head whose own change
  its reviewers didn't check, or a head CI didn't check, a one-way path, or
  a PR with open threads
- a unit, timer or actor that keeps running or writing to GitHub below its
  pipeline layer, or a level, pause or landing record that can't be read
  and doesn't mean stop
- a crate added without its line in the canon's crate map, or a rule given
  an owner while its old copies stay
- a secret a reviewer could read: anything committed outside sops's
  encryption (Codex's GitHub connector reads every path GitHub holds)
- `HOST-update` going live or confirming without the VM tests and health
  checks passing first, or pushing to main anything but what went live or
  that rebased onto a moved main and built (the push's own run tests the
  rebased tree before it goes live)
- a job acting on text from anyone outside its configured authors
- one machine's details hard-coded into a generic module
- an artificial context-window cutoff on any engine or model: let every
  model use its native default context window and compact and continue
  naturally; bound runaway work by spend, retry limits, or slot timeouts
  instead
