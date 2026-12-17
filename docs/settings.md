# Settings

Typed operational configuration and pipeline layer control via `burrow-settings` (`crates/burrow-settings`), combining flake-declared configuration with a persisted runtime overlay under `burrow.stateDir`. All schema-tracked option names, types, defaults, and storage locations are documented in [settings-reference.md](settings-reference.md).

## Reading deployed settings

Use the `settings` CLI installed by `burrow.settings`:

```sh
settings show       # effective policy values and their sources (default, flake, live)
settings pipeline status
```

Schema definitions and generated reference tables live in [crates/burrow-settings/src/schema.rs](../crates/burrow-settings/src/schema.rs) and [settings-reference.md](settings-reference.md). `checks/settings.nix` validates rendered settings against the schema at build time.

## Repository allow and pause overlay

`burrow.settings.allowed` sets the flake's default repository allow list, while the runtime overlay lets the operator pause or allow individual repositories immediately without a system rebuild:

```sh
settings show
settings pause OWNER/REPO
settings allow OWNER/REPO
```

## The pipeline switch

One persisted level governs optional gated services (`off` < `train` < `jobs`; [the canon's pipeline switch](CANON.md#the-pipeline-switch)):

```sh
settings pipeline status
settings pipeline off|train|jobs [--why TEXT]
settings pipeline stop [--now] [--why TEXT]
settings pipeline start [LEVEL] [--why TEXT]
```

- `stop` lowers the level to `off`; `start` raises it to `jobs` unless another level is specified.
- Every switch change is logged with actor and reason. Missing, unreadable, or malformed switch state defaults safely to `off`.
- `burrow-pipeline` (`modules/pipeline.nix`) applies transitions cleanly at boot and on changes, starting or stopping `pipeline-<layer>.target` units while leaving all `essential` services running.

For emergency out-of-band control over GitHub issues when needed, `burrow.settings.door` can optionally be enabled with an authorized `burrow.authors` list (authenticated strictly by numeric GitHub account ID).
