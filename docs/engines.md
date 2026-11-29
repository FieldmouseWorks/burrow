# Engines and outside-service boundaries

Every surface in the pipeline that talks to an outside service (an LLM
harness or API, a review connector, a VCS host, a backup remote, a notifier)
belongs behind one narrow, replaceable boundary. Adding or swapping a
provider should touch one adapter or plugin and its Nix module, never the
scheduler, the inbox, the settings store, or the landing flow.

This page records what already keeps that boundary across burrow, Conary and
a machine flake, what still couples burrow to Claude Code, and how the
remaining work fits the active redesigns.

## What is already modular

- **Landing flow and plugin contract (Conary).** Conary pins no engine, model
  or effort ([`no-pinned-engines`](https://github.com/FieldmouseWorks/Conary/blob/main/docs/DESIGN.md#61-execution-choices-and-independent-judging),
  [`fresh-judge`](https://github.com/FieldmouseWorks/Conary/blob/main/docs/plugins.md#independence-and-execution-failures)).
  `conary-plugin v5` ([plugins.md](https://github.com/FieldmouseWorks/Conary/blob/main/docs/plugins.md))
  is a language- and harness-independent JSON contract over stdin/stdout with
  model/effort/capability/meter negotiation and session-independence checks.
  `conaryd` reloads its configured `plugins` and `execution` choices on every
  pass ([flow.md](https://github.com/FieldmouseWorks/Conary/blob/main/docs/flow.md)).
- **Live routing, pinned plugin installs, offers and saved setups.** Per-role
  and per-repo engine routing, owner-authenticated pinned plugin installation /
  update / removal with sandboxed `cn plugin check` and atomic removal
  fallback, per-engine model, effort and capability offers, per-job overrides,
  and atomic setup switches (`proj engines use NAME` / `use back`) live in
  `burrow-settings` and the settings/engines doors
  ([settings.md](settings.md#pinned-engine-plugins),
  [settings.md](settings.md#engines-models-and-efforts-per-role),
  [settings-reference.md](settings-reference.md)). Ordered engine chains for
  failover are tracked in [#1326](https://github.com/FieldmouseWorks/burrow/pull/1326).
- **Cross-engine conversation handoff.** When a job's next turn runs on an
  engine without a shared native session,
  [`engine/handoff.rs`](../crates/burrow-proj/src/engine/handoff.rs) already
  builds a handoff prompt carrying prior turns' prompts, bounded answers and
  transcript paths.
- **Capability grants.**
  [`engine/capabilities.rs`](../crates/burrow-proj/src/engine/capabilities.rs)
  resolves what a job is granted (workspace, git metadata, MCP servers, host
  sockets, environment) separately from how an engine renders those grants.
  [`burrow-grants`](../crates/burrow-grants/src/lib.rs) is the one list of
  those capabilities and decides [a plugin's grants](#a-plugins-grants).
- **Front doors.** All GitHub-issue doors (`probe`, `engines`, `undo`,
  `settings`, `inbox`; [front-door.md](front-door.md)) are harness-agnostic,
  and live interactive sessions start on demand rather than through standing
  Claude-only servers.

## A plugin's grants

An engine plugin is granted a capability only when its `describe` declares
it **and** the owner lists it in that engine's
`burrow.agents.engines.NAME.capabilities`. Neither alone grants anything, so
an engine with no list gets nothing.
[`burrow-grants`](../crates/burrow-grants/src/lib.rs) computes this for any
engine, and says for each refusal which capability and why.

Conary's `describe` declares capabilities in this way:

- `network` declares `network`, `mcp` declares `mcp`, and the device `kvm`
  declares `kvm`. Any other device is refused, as `device:NAME`.
- Serving the `job` kind declares the rest of the job contract, which
  `describe` has no field for: `workspace`, `job-state`, `git-metadata`,
  `toolchains`, `system`, `probe`, `units-clear`, `heavy` and `nix`.
- `sandbox` says where the plugin runs and grants nothing.

Never granted, whatever a plugin declares or the owner lists: a GitHub token
or the App's installation authority (`github`, and `environment`, the login
environment that carries them), a write to the settings store, and plugin
installation. What a job is authorized to do that needs those reaches it only
through host-mediated services: proj's jobs socket (to read), the probe,
heavy slots and the MCP servers below.

`mcp` by itself reaches no server. A plugin granted it reaches those of
`burrow.mcpServers` that its engine's
`burrow.agents.engines.NAME.mcpServers` lists, and never one whose
`actsAsOwner` is set, listed or not: the signed-in browser sets it, since
whatever drives that browser is the owner to every site it's signed in to.
A module that adds another such server sets it there. A granted server is
its command, arguments and the `env` the registry sets. Its `envVars` are
never filled for a plugin and its host paths aren't part of the grant. A
refused server is named `mcp:NAME`.

A grant is the capability's name. The runner that gives it to a sandbox
([below](#a-plugins-sandbox)) renders it there, and never copies the host
job's paths or environment for it.

## A plugin's sandbox

`burrow.agents.engines.NAME.plugin` configures an engine's plugin. It runs
only in a microVM of that engine, through `burrow.agents.plugins.NAME`
(installed as `agent-plugin-NAME`): an executable that takes no arguments
and speaks the plugin contract on stdio, so Conary's runner and
`cn plugin check` use it as they would the plugin. It hands the request to
the engine's socket, which only `burrow.user` can open, and the service
behind it ([`burrow-agent`](../crates/burrow-agent/src/plugin.rs)) does the
rest. A call lives as long as its connection: killing the caller ends it.

- `describe` runs with nothing granted: no login, workspace, service or
  network.
- A job's request runs the plugin's describe that way again and takes the
  grants from that answer and the owner's list, never from the caller. Then
  a second VM boots with them, so a job costs two boots, inside its caller's
  deadline.
- Only `describe` and `job` requests run. A plugin that declares
  `sandbox: brings` has its describe run here and its job refused: saying so
  never gets a plugin onto the host.
- The VM's user has root, as in every sandbox, so no guard is inside it.
  What isn't granted isn't attached: no share, forward, device or file. Its
  `/nix/store` holds its image's closure and its granted tools', not the
  host's store. It has no vsock, and no NIC without `network` or a service.
- A job gets its own engine's login (`credentialFile`), and no other's.

What each grant is in the VM:

| Grant | In the VM |
| --- | --- |
| `workspace` | A clone of the project the `workdir` is in, at the same path. The work comes back as `agent fetch` brings it, to `refs/agents/ID/`, and the clone is deleted; one that can't be saved is kept for `agent ls`. |
| `git-metadata` | That clone's `.git`, its configs cut to what names branches and remotes, without logins. Ungranted, it's covered from outside the VM. |
| `job-state` | proj's jobs socket at `PROJ_HOST_JOBS_SOCKET`, for `status`, `state`, `lifecycle`, `log` and `list` alone: a plugin that could `reply` into a host job would have that job's authority. Never the job's directory. |
| `probe` | proj's probe socket, at `PROJ_PROBE_SOCKET`. |
| `units-clear` | The unit watch's socket, at `UNITS_CLEAR_SOCKET`. |
| `heavy` | `heavy -- COMMAND`: the host takes a slot and holds it while the command runs. |
| `system` | The toolbox's everyday tools, git, curl and jq. |
| `toolchains` | The toolbox's languages, with a Cargo and rustup home of the VM's own. |
| `nix` | Nix on a store of the VM's own. Never the host's daemon, whose fixed-output builds would fetch around the proxy. |
| `kvm` | Nested virtualization. |
| `mcp` | `PROJ_MCP_SERVERS`: each approved server as a stdio command. The host runs the server as `burrow.user`. |
| `network` | The engine's filtered proxy and nothing else: the shared list and that engine's hosts. |

A service is carried to the host connection by connection, and the host
connects as `burrow.user`. The jobs and probe sockets are taken only from a
job's scratch, where proj makes them. A grant with nothing behind it in a
call (no such socket, no heavy slots) is logged and left out of
`PROJ_CAPABILITIES`.

The workspace is the project as it is, untracked files included: approving
`workspace` gives the plugin whatever is in that folder. A workdir outside
the projects folder, such as a worktree in a job's scratch, is refused.

## A plugin's conformance check

`lib.engineConformance` ([lib/engine-conformance.nix](../lib/engine-conformance.nix))
builds a VM test for any engine's plugin, given its package, its engine's
name and the owner's list. An engine adds one to `proofs.agents`
([proofs/agents.nix](../proofs/agents.nix)), a proof a machine builds, since
it needs nested KVM; the example plugin's is there. From a proj job, as a
Conary runner calls it, it checks three things:

- `cn plugin check` (Conary's runner's own check) passes on the plugin, in
  its sandbox with the owner's list.
- The fixture ([`burrow-example-plugin`](../crates/burrow-example-plugin/src/around.rs),
  put around the plugin) runs a job in the plugin's engine. It passes the
  describe and Conary's own jobs to the plugin, so the plugin's describe
  decides what's granted. It answers its own job itself, as the plugin,
  trying every capability as its grant renders it. It runs once with the
  owner's list and once with every name a list can hold.
- What the plugin declares, it requires. Each of those has to work and be
  in `PROJ_CAPABILITIES`. Nothing it doesn't declare may work, however much
  is approved, and no GitHub login may be in its environment. A capability
  it declares that the owner didn't approve fails the check, naming it.

## Remaining surfaces to make modular

Swapping in another LLM harness (for example, Antigravity or another agent
CLI) currently hits five places where burrow still assumes Claude Code:

### 1. Closed engine lists and built-in `proj` execution

- **Done (#745):** `burrow_settings::roles::ENGINES`,
  `burrow_proj::engine::Engine`, `modules/proj.nix`'s closed inbox label enum,
  and all provider-specific execution/stream-parsing/refusal paths in
  `burrow-proj` are gone, and `burrow-proj` no longer depends on
  `burrow-engine-anthropic`. Every `proj` role executes through Conary's
  `conary-plugin v5` (`job`) protocol
  ([`engine/plugin.rs`](../crates/burrow-proj/src/engine/plugin.rs)):
  `describe` negotiates the contract, stable `by.engine` identity, offered
  models/efforts, capabilities and meters; `Task::Job` runs with v5
  `Execution`/`Negotiated` provenance verification; and generic stderr
  diagnostics (`stream`, `session`, `activity`, `usage`, `refusal`, `error`)
  supply live progress, normalized usage and refusal classification without
  provider-specific code in `burrow-proj`. `burrow.proj` wires the plugin
  executables (`claude`, `claude-api`, any enabled engine plugin in
  `burrow.agents.engines`, and `burrow.proj.plugins`) and `burrow-settings`
  validates engine names dynamically against configured and offered engine
  plugins. A `proj run --vm` job's turn runs the same plugin inside the
  job's own sandbox over `agent sh`
  ([`engine/plugin/launch.rs`](../crates/burrow-proj/src/engine/plugin/launch.rs)),
  where the guest's `proj` declares its next step, its session carries to
  the next turn and its work stays for `agent fetch`; the engine on the
  credit (`claude-api`, the one `proj.apiCredit` meters, as
  `Config::uses_credit_meter` decides for its runs and its route alike) is
  refused there, since the credit is admitted on the host. The
  sandbox is made for the engine the job's route runs a sandboxed turn on
  (`agent new --engine`), which is the only engine with a login and hosts
  there, so every turn of the job keeps to that engine, and a turn on any
  other is refused. The other way round, an engine whose `describe` says it
  needs a sandbox is refused on the host (the host-mode `claude` and
  `claude-api` wrappers declare none). These refusals hold no engine, so
  the turn ends refused unless its route now runs it elsewhere.

### 2. Per-engine usage holds, meters and accounting

- **Done (#1386):** [`burrow-proj/src/usage.rs`](../crates/burrow-proj/src/usage.rs),
  [`slot/room.rs`](../crates/burrow-proj/src/slot/room.rs), and
  [`snapshot.rs`](../crates/burrow-proj/src/snapshot.rs) key usage holds
  (`proj.usageHolds`, see the [settings reference](settings-reference.md)),
  expired-login notices (`proj-usage-<engine>`), and meter snapshots by engine
  name (`*` for an owner pause over all engines), so a quota or login refusal
  on one engine never blocks another engine from draining work or taking
  failover routes. Each completed turn writes a normalized per-run usage record
  ([`burrow-probe/src/usage_record.rs`](../crates/burrow-probe/src/usage_record.rs))
  that [`burrow-probe/src/answer/usage.rs`](../crates/burrow-probe/src/answer/usage.rs)
  and [`burrow-probe/src/credit.rs`](../crates/burrow-probe/src/credit.rs)
  aggregate across engines without parsing provider-specific stream files
  (retaining read compatibility for historical Claude stream logs).

### 3. Judge producer (`burrow-judge`)

- **Today:** [`burrow-judge/src/look.rs`](../crates/burrow-judge/src/look.rs)
  pins `ENGINE = "claude"`, and
  [`burrow-judge/src/worker.rs`](../crates/burrow-judge/src/worker.rs)
  hardcodes Claude Code's `--restricted`, read-only `--tools`,
  `--json-schema`, output parsing, and OAuth token variable.
- **Target:** Dispatch a look's read-only fresh session through an
  engine-specific worker adapter (or per-engine judge plugin binary) while
  keeping `burrow-judge`'s producer checks, git mirror layout, egress gate,
  session-independence check, and Ed25519 signing unchanged.

### 4. Host guardrails (`burrow-guard`) and microVM sandboxes (`burrow.agents`)

- **Today:** All Anthropic host and sandbox wiring—the Claude Code package,
  `/etc/claude-code/managed-settings.json`, Claude Code's `PreToolUse` hook
  adapter into [`burrow-guard`](../crates/burrow-guard/src/main.rs),
  Anthropic's egress hosts, and the `claude` and `claude-api` entries in
  [`burrow.agents.engines`](../modules/agents/engines.nix) (with their
  credentials and packaged
  [`burrow-engine-anthropic`](../crates/burrow-engine-anthropic/src/main.rs)
  plugins)—lives in one module,
  [`modules/engines/anthropic.nix`](../modules/engines/anthropic.nix). Both
  modes pass [`lib.engineConformance`](../lib/engine-conformance.nix) in
  [`proofs/agents.nix`](../proofs/agents.nix) inside the shared sandbox.
  [`modules/agents.nix`](../modules/agents.nix) builds one guest image and
  one filtered proxy per entry, so a VM started for an engine (`agent new
  --engine`) gets only that engine's packages and credential, and reaches
  only [the shared list](../modules/agents/allow.txt) and that engine's
  hosts. Host sessions still rely on `/etc/claude-code/managed-settings.json`
  and Claude Code's `PreToolUse` hook; a non-Claude CLI will not read those
  files or fire that hook format. Still Claude-shaped in `burrow.agents`:
  `agent claude` and the host model settings `agent new` copies into a VM's
  `~/.claude`. (`proj run --vm` now makes its sandbox for the engine the
  job's route picks and runs that engine's plugin there.)
- **Target:**
  - **Sandbox path (default for new engines):**
    [A plugin's sandbox](#a-plugins-sandbox) enforces its grants. `proj`
    routes onto engine plugins in
    [#745](https://github.com/FieldmouseWorks/burrow/issues/745). Inside
    the microVM, the VM itself is the security boundary.
  - **Host path (when needed):** Keep `burrow-guard`'s ZFS-snapshot and
    one-way-door decision logic engine-agnostic and add a thin hook/policy
    envelope adapter per harness that runs on the host.

### 5. Reviews and other outside services

- **Reviews:** PR reviews currently come from Codex's GitHub connector
  ([Conary flow, Review](https://github.com/FieldmouseWorks/Conary/blob/main/docs/flow.md#review)).
  Conary's plugin contract retains the `review` kind, so switching to a local
  or alternate reviewer later requires only configuring a `review` plugin and
  producer without changing Conary's landing rules.
- **Other external surfaces:** Apply the same single-boundary rule to every
  outside integration—GitHub Apps (`modules/github.nix`), off-site backup
  remotes (`modules/backup.nix`), heartbeats (`modules/heartbeat.nix`), and
  notifiers (`modules/notify.nix`)—so provider changes stay isolated to one
  module or adapter crate.

## Sequencing against active work

Three redesigns are in flight under
[Conary's `m6-order.md`](https://github.com/FieldmouseWorks/Conary/blob/main/docs/m6-order.md):
M6 (Conary landing flow replacing the Python steward, now deleted), `proj`'s state
redesign ([proj-design.md](proj-design.md)), and the CI gate redesign
([gate-design.md](gate-design.md)). To keep blast radius small while those
land:

1. **Engine support goes into Conary's flow and its plugins**: the Python
   steward is deleted (M6 switch S4, burrow#1310), and Conary's flow is
   already engine-agnostic.
2. **Do not add a third engine as another `Engine` enum branch inside
   `burrow-proj` mid-refactor.** Wait for `proj`'s state/pass stages to
   settle, then cut over to the `conary-plugin` `job` boundary at stage 8
   ([#668](https://github.com/FieldmouseWorks/burrow/issues/668),
   [#983](https://github.com/FieldmouseWorks/burrow/issues/983)).
3. **Land the remaining decoupling as bounded follow-ups:**
   - per-engine holds, login notices, meters, and normalized `probe usage`
     accounting;
   - each engine's plugin wired to
     [its conformance check](#a-plugins-conformance-check) as it lands
     ([#744](https://github.com/FieldmouseWorks/burrow/issues/744),
     [#1385](https://github.com/FieldmouseWorks/burrow/issues/1385));
   - pluggable worker dispatch in `burrow-judge`;
   - host-hook adapters into `burrow-guard` only for harnesses that need host
     execution outside a microVM.

## Done looks like

Anthropic (`crates/burrow-engine-anthropic` + `modules/engines/anthropic.nix`)
now follows this shape for both `claude` and `claude-api`, serving its
`conary-plugin v5` `job` plugins through `agent-plugin-claude` and
`agent-plugin-claude-api` and passing
[its conformance check](#a-plugins-conformance-check) in
[`proofs/agents.nix`](../proofs/agents.nix). Adding another LLM harness (such
as Antigravity) to the pipeline requires:

1. One executable plugin/adapter crate passing
   [its conformance check](#a-plugins-conformance-check), `cn plugin check`
   included (handling launch, stream normalization, refusal classification,
   and credential isolation).
2. One Nix module under `modules/engines/` (or machine flake config) declaring
   its package, sops secret, egress host allowlist, runtime model/effort
   offers, and sandbox/guard wiring through `burrow.agents.engines`.
3. Zero changes to Conary's landing flow, `burrow-settings`, the inbox, the
   scheduler, or the front doors (once
   [#745](https://github.com/FieldmouseWorks/burrow/issues/745) replaces
   `burrow-proj`'s built-in `Engine` enum).
