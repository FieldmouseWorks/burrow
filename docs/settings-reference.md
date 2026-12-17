# Settings reference

<!-- Written by `burrow-settings reference` from
crates/burrow-settings/src/schema.rs: change the schema, not this file. -->

Every pipeline option, declared once in burrow-settings' schema
([crates/burrow-settings/src/schema.rs](../crates/burrow-settings/src/schema.rs)).
This is the one place the guidance gives an option's value or where it's
kept: anything else links here. `settings show` prints the value in force
on the machine and where it came from; [settings.md](settings.md) says how
they're read and changed.

An option that isn't live is set in the machine's flake, under `burrow.`
and its name: a change is a PR to the flake and a deploy. A live one is kept
in a file on the machine (`settings/overlay.json` under `burrow.stateDir`),
and its readers read it again at their next decision.

| Option | Type | Allowed | Default | Live | Owner | Kept in | What it is |
|---|---|---|---|---|---|---|---|
| `authors` | list of {login: text, id: integer} | each login: any; id: 1 or more | `[]` | no | doors | `burrow.authors` in the flake | GitHub accounts ({login, id}) authorized to drive this machine's settings issue door; only the positive numeric account id grants access. |
| `settings.allowed` | list of repository | each `OWNER/NAME` | `[]` | no | proj | `burrow.settings.allowed` in the flake | Tracked repositories whose automated work may move; the live repository overlay overrides these defaults. |
| `settings.repositoryOverrides` | map of boolean | each `true`, `false` | `{}` | yes | proj | `settings/overlay.json` | Runtime repository permissions overriding settings.allowed; false vacates every role immediately. |
| `settings.pipelineUntil` | integer or null | 0 or more, or `null` | `null` | yes | proj | `settings/overlay.json` | Until this timestamp only pipeline repositories may move; null means no scoped hold. |
| `github.machinery` | text or null | any, or `null` | `null` | no | github | `burrow.github.machinery` in the flake | The App, one of burrow.github.apps, the machine's own jobs act as on GitHub; null for the user's own login. |
