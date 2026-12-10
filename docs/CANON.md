# Canon

The one spec for burrow and the pipeline around it: what owns what, the
rules that never bend, the contracts of the four loops, and the phases that
turn the automation back on one layer at a time. It is generic: anything
about one machine (its name, repos, units, numbers measured there) lives in
that machine's flake and docs, and links here.

How to read it:

- **Today** is what the code on main does. **Target (Pn)** is what phase Pn
  builds; until then the code is what runs. A section that says neither
  describes both.
- Issue numbers are repo-qualified (burrow#N, Conary#N), since the repos'
  numbers overlap.
- Where a rule has an owner in code, the link names it. A fact stated here
  is stated nowhere else in docs/; the other docs link here.

It absorbs eight docs that no longer exist on their own (landing,
repo-baseline, gate-design, proj-design, engines, flaky-tests,
degradations, task-planning); their rules are in §4. Operational detail
lives in the docs AGENTS.md maps: [front-door.md](front-door.md) for the
doors, [settings.md](settings.md) and the
[settings reference](settings-reference.md) for options,
[house-style.md](house-style.md) for what every repo shares, and
`docs/modules.md` and `docs/adding-an-engine.md` for modules and engines.

## 1. System map

Five subsystems, one owner each. A subsystem calls only the ones after it in
the edges below, and never keeps a copy of a fact another one owns.

| # | Subsystem | Code (target) | Owns alone | Never owns |
|---|---|---|---|---|
| S1 | **Control plane**: Conary | `cn`, `conary-core`, `conary-flow`, `conary-github`, `conary-plugin`, `conaryd` | the signed ledger and every read of it; what attests what; the flow's state machine per PR (review rounds, strikes, deadlines, train, landing, undo); the flow's pause, per repo and global; gate reuse (`cn gate-reuse covers`) | running models, builds or VMs; machine names; host resources |
| S2 | **Executors**: burrow's flow plugins | `burrow-producer`, `burrow-proof`, `burrow-judge`, `burrow-fix` | doing the work a flow request names and answering it; signing check runs with the producer's key; the systemd exit-status boundary around untrusted PR code | whether or when anything lands; counting rounds; a private copy of a PR's state; admitting their own concurrency |
| S3 | **Admission**: proj and heavy | `burrow-proj`, `burrow-heavy`, `burrow-agent`, the engine crates | every model session (jobs, fixes, judge looks, reviews); every heavy slot (VM tests, gates, toplevel builds, evaluations); job records, keys and joins; sandboxes and scratch, and their retention | GitHub landing state; policy values (it reads them from S4) |
| S4 | **Policy**: settings and the doors | `burrow-settings`, `burrow-conary`, `burrow-github`, `burrow-probe`, `burrow-events`, `burrow-dashboard`, `gh-token` | the pipeline level (§2); the allow list and per-repo pauses; roles, engines and grants; the doors that work with everything else off; who lands each repo (`landing/owners.json`) and conaryd's events file; webhook dispatch; App tokens | doing work: it stores, validates, renders and wakes |
| S5 | **Host**: the machine's flake and HOST-update | `burrow-update`, `burrow-switch`, `burrow-backup`, `burrow-health`, `burrow-ops`, `burrow-deps`, `burrow-builds`, `burrow-dispatch`, `burrow-flake-check`, `burrow-house`, `burrow-watchdog`, `burrow-process`, `burrow-rustc-wrapper`, `burrow-test` | the one set of pins; host configuration; deploys (rehearsal, toplevel build in a slot, switch with an armed revert, trial boot, confirm); the essentials (§2) | landing decisions; proving again what S1 already attested |

**Edges.** The flow (S1) asks executors (S2) for work over their plugin
sockets. Executors run every session and every heavy step through S3. S3
asks S4 on every admission. S5 asks S1 whether a tree is covered, and builds
and switches in an S3 slot. Calls go that way only, with one exception: S4's
level gates every layer. Across repos the order is Conary, then burrow, then
the machine's flake: nothing in burrow links `conary_github::flow`, and
Conary names no machine.

### Three repositories, one seam

- **A machine's flake** holds what is that machine's alone: hardware, disk
  layout, secrets, ahead-of-channel patches, its repos and its settings. It
  imports burrow and sets burrow's options; nothing generic lives there.
- **burrow** holds the reusable modules: the safety net (undo, switch,
  backup, ops, heartbeat, notify), the job runner and its sandboxes (proj,
  agents, toolbox, probe, dashboard, browser, settings), Conary's deployment
  on NixOS and the host-backed plugins that implement its contract (fix,
  judge, proof, the engines), and the house sync.
- **Conary** holds the ledger, the landing flow, the train, undo and
  attestation, distro-agnostic and usable on any Linux without Nix or
  burrow.

The seam runs one way, burrow to Conary, over Conary's published surfaces
only: the `conary-plugin` contract crate, `cn`, conaryd's socket and MCP
reads, and its published schemas. burrow links nothing internal to the flow
(`conary_github::flow`), and Conary has no build or CI dependency on burrow.

After the steward (burrow#1310), what survives of each duplicate it left:

- **Landing:** conaryd is the one landing controller. The landing record's
  live half (who holds each repo, conaryd's events file) stays; its
  handover half for the steward goes in P1.
- **PR events:** one intake on the machine. burrow-events receives every
  delivery and passes a held repo's to conaryd as GitHub signed it, deciding
  nothing about it; conaryd is the only reader of PR events for the repos it
  holds.
- **Stopping:** the pause switches converge on one level and one typed
  settings source (§2; burrow#1215, burrow#655).
- **Flow plugins** stay in burrow, as proj-backed implementations of
  Conary's published contract.
- **proj** stays burrow's job-runner core behind a separable crate boundary
  (burrow#974).

### Crate map

Every crate in `crates/` has its line here (I8): which target crate it is or
folds into, or why it goes. A crate without one fails
[burrow-house's canon test](../crates/burrow-house/tests/canon.rs), so a new
crate arrives with its owner named. Today's workspace has 32 crates; the
target is 30, reached in P2 (§5) by folding along the subsystem lines, never
into one mega-crate (each crate is a compile boundary: one edit rebuilds only
what depends on it).

| Subsystem | Target crate | Today's crates in it | What the fold does |
|---|---|---|---|
| S2 | `burrow-producer` | `burrow-producer` | the plugin socket, signer and job kit, plus the prompt policy; a switch check at entry and re-adoption of `runs/`; the producers' bare mirrors (`mirror`) |
| S2 | `burrow-proof` | `burrow-proof` | the producer's prepare and prove (steward-era CLI deleted) |
| S2 | `burrow-judge` | `burrow-judge` | the judge and the two-pass machine reviewer, on Conary's markers and severities; judge builds in heavy slots |
| S2 | `burrow-fix` | `burrow-fix` | the fix broker and connector verdict reader; the review-ask door lives here until the connector's reviews end (P3c), then goes |
| S3 | `burrow-proj` | `burrow-proj` | proj and its scratch sweeper |
| S3 | `burrow-heavy` | `burrow-heavy` | slots, plus a cgroup fence and the evaluation budget |
| S3 | `burrow-agent` | `burrow-agent` | microVM sandboxes, admitted through heavy |
| S3 | `burrow-engine-anthropic` | `burrow-engine-anthropic` | one owner for one provider's plugin, host guard and usage reset |
| S3 | `burrow-engine-antigravity` | `burrow-engine-antigravity` | the second engine; one shared environment-scrub list |
| S4 | `burrow-settings` | `burrow-settings` | the pipeline level, one overlay, grants, the engines door, the one route and offer resolver; the example plugin as its test fixture |
| S4 | `burrow-conary` | `burrow-conary` | the Conary glue in one crate: landing record and events file, flow files, ledger paths (read from Conary's exported list, never a copy) |
| S4 | `burrow-github` | `burrow-github` | one client outside the control plane, with timeouts and output caps |
| S4 | `burrow-probe` | `burrow-probe` | the read-only diagnostic door |
| S4 | `burrow-events` | `burrow-events` | webhook dispatch, gated per handler by the level |
| S4 | `burrow-dashboard` | `burrow-dashboard` | kept apart for its web dependencies |
| S4 | `gh-token` | `gh-token` | App tokens, including bare token minting (`token --bare`) |
| S5 | `burrow-update` | `burrow-update` | HOST-update: `covers`, a drvPath memo, the toplevel in a slot |
| S5 | `burrow-switch` | `burrow-switch` | switch with an armed revert, and the trial boot |
| S5 | `burrow-backup` | `burrow-backup` | backups, bounded and watched for age |
| S5 | `burrow-health` | `burrow-health` | health checks, heartbeats and notices, out of the update module |
| S5 | `burrow-ops` | `burrow-ops` | out-of-band recovery and the firmware check |
| S5 | `burrow-deps` | `burrow-deps` | dependency upkeep, all in layer `jobs` |
| S5 | `burrow-builds` | `burrow-builds` | the build store and its uploader, one protocol owner |
| S5 | `burrow-dispatch` | `burrow-dispatch` | fresh CI runners (essential) apart from deploy watching (`train`) |
| S5 | `burrow-flake-check` | `burrow-flake-check` | one CI program, served from the build store |
| S5 | `burrow-house` | `burrow-house` | the house check, this crate map's check and the house sync |
| S5 | `burrow-watchdog` | `burrow-watchdog` | detection (essential) apart from escalation (`jobs`) |
| S5 | `burrow-process` | `burrow-process` | durable writes, bounded locks, process fences, the environment scrub, proj job keys, runuser's words for a program run as a user, a wrapper's words ahead of a program, the epoch stamp |
| S5 | `burrow-rustc-wrapper` | `burrow-rustc-wrapper` | kept apart: a hot-path binary |
| dev | `burrow-test` | `burrow-test` | shared test fixtures |

Deleted, with what they hold moved first:

| Crate | Goes because | What moves first |
|---|---|---|
| `burrow-codeql` | a cold build per PR for a fixed language list | the scan, as a step of the CI program |
| `burrow-guidance` | a regex linter over Markdown | the settings reference, generated from the schema and checked as such |

Conary keeps its six crates (`cn`, `conary-core`, `conary-flow`,
`conary-github`, `conary-plugin`, `conaryd`).

### Forbidden to duplicate

| Primitive | The one owner | What must go |
|---|---|---|
| GitHub client and tokens | Conary's API client for the flow and evidence; `burrow-github` for everything else; tokens only from `gh-token` | upkeep's CI, verdict and tracking code; direct `gh label` calls in proj; quota polling by subprocess |
| Review protocol and its parser | Conary's review markers and `Severity` | retyped markers and severities in the reviewer; upkeep's review parser |
| Durable writes and locks | Conary's whole-file write; `burrow-process`'s synced write and bounded flock | every helper that renames without syncing, every sleep-and-retry lock |
| HTTP and environment scrub | one client per side, one scrub list | hand-rolled HTTP clients; divergent scrub lists |
| Bare git mirrors | `burrow-producer`'s `mirror`: flocked per repo across processes, made whole or not at all, a bounded fetch, refs held by leases and the rest expired; its `mirror_owner` test holds every other crate to it | the separate copies in proof, judge, the reviewer and upkeep (gone, burrow#1606) |
| Role routing and offer settling | `burrow-settings`'s `resolve`: the route and tuning by role key, a pin and a removed plugin's fallback, the order along a route by the caller's holds and meters, and `settle` against an offer (Conary's `Offers::allows`); its parity table (`resolve::parity`) holds proj, the reviewer, the judge and the flow's choice to it | proj's own route picker and offer check, the reviewer's `pick_initial`/`pick_fallback`, the judge's flat offer check (gone); the producer's `jobs::offered` and `Offer::refuses` (burrow#2027); the reviewer's own reader of proj's hold store (burrow#2026) |
| Resource admission | S3: one machine-wide count of slots and evaluations | the gate's own memory sizing; unslotted toplevel, judge, repack, advisory and Renovate work |
| Ledger layout | Conary's reader, socket and `cn` | a second list of Conary's directories |
| Pause and stop | S4's level plus per-repo pause; the flow's pause file rendered from them | a hold file outside the flake; stopping units by hand as a way to pause; a second independent pause |
| Round counting | the flow's counter | any reviewer, brief or plugin counting rounds itself |

## 2. Invariants and the pipeline switch

Each invariant has one owner and a mechanical check. "Added in" is the phase
that builds the check where none exists today.

| | Invariant | Owner | Enforced by |
|---|---|---|---|
| I1 | **One full-stop switch, turned on in layers.** One persisted level says which layers may run. Every unit is in exactly one layer or is `essential`. `off` stops every pipeline unit and every machine-account GitHub write within 120 s, and touches no essential. | S4 | Added in P1: `burrow.pipeline.layer` on every unit with an evaluation check that none is unclassified, and a VM test that walks the levels both ways with the revert timer still armed at `off`. |
| I2 | **Resource and concurrency admission.** Every evaluation, build, VM test, cargo run and model session counts against one budget held by S3. Peak evaluation memory is reserved per evaluation started, never sampled. `max-jobs × cores ≤ threads`. | S3 | Today: the cpu and proj-slots checks. Added in P1: an evaluation-budget VM test (burrow#1681), the toplevel through heavy (burrow#1607). |
| I3 | **Crash safety, bounded state, no stale locks.** Every lock is a flock the kernel releases, waited on with a bound. Every record is written and synced before the act it records. Every store has retention. A restarted producer or broker re-adopts its live runs. | each store's owner | Today: Conary's persistence tests, the switch's revert tests. Added in P2: a producer-restart VM test, proj retention, a size watch on the update state. |
| I4 | **Event-driven.** No timer without an owner and a stated reason. Every change wakes its reader. An idle pass costs O(live), never O(history). | each unit's owner | Today: the house `timers` rule on every PR, and every timer a burrow module declares carries `burrow.timerReason`, checked at evaluation (modules/pipeline.nix). Added in P1: an idle-CPU gate. |
| I5 | **Fail-closed evidence and reads.** Only attested check runs and producer-signed statements count; a status never stands in for one. A read that fails is unknown, never green. An unreadable level, pause or landing record means stop. A reviewer that errors posts nothing. | S1, S2, S4 | Today: Conary's flow and reuse tests; an unreadable pause stops every flow decision; an unreadable level reads as `off`, in the switch's VM test (`checks.pipeline-switch`); a missing landing record holds Renovate. |
| I6 | **Bounded loops.** Two review passes, at most two fix rounds, three strikes, two lost jobs, one uncertain recovery. A loop that runs out goes to the judge or files an issue. Only R2 or a one-way door waits on the owner. | S1 | Today: the flow's rounds, strikes and deadlines. Added in P2: Conary simulation tests of the two-pass shape (burrow#1695). |
| I7 | **One set of pins.** burrow and the machine's flake hold the same nixpkgs and rust-overlay revisions; one Conary revision feeds both the crates and the package; one git; pinned CI versions. | S5 | Today: the one-git, ledger-pin and proof-producer checks. Added in P1: a machine-flake check that fails when the lock revisions differ. |
| I8 | **One owner per rule.** A PR that gives a rule its owner deletes the copies it replaces, and every crate names its owner in §1. | all | Today: [burrow-house's canon test](../crates/burrow-house/tests/canon.rs) and the reviewers' house rules. |

### The pipeline switch

**Target (P1).** One level, persisted, read everywhere.

- **Levels, ordered:** `off` < `train` < `proofs` < `review` < `jobs`. Each
  includes the ones below it. Landing, proofs and review are verified on
  human and explicit PRs before anything autonomous can open PRs or issues.
- **State.** One file in the persisted state directory (`/` may be wiped at
  boot), written only by `settings pipeline LEVEL` and the settings door's
  `pipeline LEVEL`: synced, logged with its actor and reason. Missing,
  unreadable or malformed reads as `off`. After a reboot the persisted level
  holds.
- **Units by rule**, never by a list kept somewhere else:

| Layer | What runs in it |
|---|---|
| `essential` | ZFS and snapshots, backups (bounded, with an age check and a notice-only fallback below `jobs`), TLS and the web server, ssh, the VPN, the chat front end, the switch's revert timer and trial boot, recovery and hardware watchers, garbage collection; health, heartbeats and notices (reporting only); the settings door and the probe (read-only); the build store's serving; App token sockets; conaryd's read socket; the hand-run HOST-update; fresh CI runners, so a hand-landed PR still gets evidence |
| `train` | conaryd's flow and gate reuse, the landing record and events file, webhook forwarding and its catch-up, the build store's upload door, the review-ask door (until P3c), automatic HOST-update and deploy watching |
| `proofs` | the proof producer and its workers, the fix broker |
| `review` | the judge and its looks, the machine reviewer |
| `jobs` | intake (the inbox and its watcher), escalations that start jobs, Renovate and its sweep, cargo-follow, advisory-watch, the house sync, the usage reset, firmware review, and any project automation a machine adds |

- **Three chokepoints**, each enough alone:
  1. **systemd.** One `pipeline-LAYER.target` per layer, each requiring the
     one below. Every layer unit, timer, path and socket is part of its
     target and starts only while its layer is on, so a timer, a path or a
     socket can't start it at a lower level.
  2. **Drain, then stop.** Lowering the level first writes the flow's global
     pause, so one pass vacates the workers and leaves the train (bounded by
     60 s), with no worker process surviving its service's stop; then the
     targets above the new level stop. Raising it starts them.
  3. **Each actor checks at entry**: the flow before it takes work, a
     producer before it answers, the fix broker for re-adopted jobs too, the
     judge, every events handler (no deliveries, kicks or wakes below its
     layer), settings' admission decision (a global check before any
     per-repo or local exception), proj's watcher (exits clean, books no
     retry), Renovate (no landing record means hold), the usage reset, the
     ledger door and `cn train`.
- **What the flow sees.** A plugin whose layer is off reads to the flow as
  `no_plugin`: its PRs wait, saying why, and are never failed or struck. At
  `train`, a repo whose flow requires a proof lands nothing until `proofs`.
  A PR that needs the judge waits until `review`.
- **The per-repo pause stays**, as a narrower scope with S4 its only writer;
  it renders the flow's pause file. Conary gains a global scope for it.
- **Off the box.** Hosted CI is evidence, never action, and may keep
  running. Renovate merges only where conaryd doesn't land and sits in
  `jobs`. A merge path the switch can't stop (a host's native auto-merge)
  is moved under the flow or Renovate before P3d.
- **Retired by it:** hold files outside the flake, stopping units by hand,
  the steward's handover half of the landing record, and the landing
  backstop timer (the hold books its own wake at its deadline).

**Today** the level, its targets and two of the chokepoints are in:
`settings pipeline LEVEL|stop|start|status` and the door's `pipeline ...`
set and read it ([settings.md](settings.md)); the essential `burrow-pipeline`
unit ([modules/pipeline.nix](../modules/pipeline.nix)) applies it at boot and
at each change, writing the flow's machine pause (`cn flow pause --all`) on a
drop below `train`; and every unit a burrow module declares names its layer,
checked at evaluation. The actors' entry checks are in for the events
handlers, settings' admission decision, proj's watcher, Renovate, the
producers (the fix broker's re-adopted jobs included), the judge, the usage
reset, the ledger door, and backup's and the watchdog's jobs. Not yet:
Conary's own side (a plugin whose layer is off read as `no_plugin`, `cn
train`'s check) and the retirements. A machine first deployed with the switch
is `off` until `settings pipeline LEVEL` turns it on. Hand landing is the
owner's, or the operator's under standing authority.

## 3. The four loops

### 3.1 PR landing and two-pass review

S1 decides; S2 executes. The owner's rulings (burrow#1695): one full review,
one review of the fixes, at most two fix rounds, findings of P2 and up block,
and nothing waits on the owner but R2 or a one-way door.

| State | Entered when | Leaves when | Bound or failure |
|---|---|---|---|
| fast checks | a push | commits, lint, house and the negative run are green (no full gate on a PR where the train runs one) | red goes to fix, counted as a strike |
| review 1 | fast checks green, or beside them | the reviewer, on its role's engine and never the author's session, posts every finding with a severity, or posts clean | an error, timeout or unreadable answer posts nothing (I5); the flow asks again |
| fix 1 | findings of P2 or more | the fixer pushes, or answers why a finding is wrong; its brief names the class of finding, not only the instance | a P3 never starts a round: it is listed once, in the summary |
| review 2 | fix 1 answered | the reviewer reads only the fixes (`since..head`), with the round from the flow's counter | any P0 or P1 raised here goes to the judge, even when fix 2 pushes |
| fix 2 | review-2 findings of P2 or more | push or answer | no third review: a leftover P0 or P1 goes to the judge; lower leftovers go to one issue naming the PR, and the PR goes on |
| judge | the cases above, growth in fixes, a finding raised again | a signed verdict: land, fix, or owner (owner only for R2 or a one-way door) | running out of rounds never makes an owner wait |
| evidence | review settled | the proofs (§3.2) and the negative are attested on the head | three strikes, two lost jobs, one uncertain recovery, then a failure notice |
| train | evidence complete | the candidate's gate is attested on the merged tree, and the PR lands as that tree | a red candidate ejects the PR back to fix |
| main push | landed | gate reuse hits | a miss runs the gate: cost, not failure |

The ledger counts rounds per change, fixes after landing that name a
change, and judge verdicts. Today the connector reviews most repos and the
machine reviewer the ones set to it; the two-pass shape lands in Conary in
P2 and turns on in P3c.

### 3.2 Proofs: prepare and prove

| Step | Contract |
|---|---|
| Request | the flow asks `prepare` or `prove` for (repo, commit, tree, check); the recipe comes from the flow configuration, never the request |
| Admit | one S3 slot and one evaluation reservation before evaluating |
| Evaluate once | one evaluation per (tree, check); its drvPath is kept for prove, and the evaluation cache survives between the steps |
| Prepare | build the non-VM inputs only; a failed prepare answers ready, so the proof decides (burrow#1603); prepared outputs stay rooted until the proof's turn |
| Prove | the VM tests, in a worker of their own user; two or three VMs side by side once I2 holds |
| Attest | a check run signed with the producer's key on the exact commit and tree, counted only as Conary's attestation rules allow |
| Restart | the producer re-adopts its runs; a restart for a deploy drains, never kills |
| Bounds | the proof's timeout; a second deadline on the same tree is a stall; no uncounted retry loop |

### 3.3 Jobs and admission

| Step | Contract |
|---|---|
| Request | every job the machine starts carries a key (repo, number, kind, head) and starts with `--join`; one without a key is refused, and a join takes only the job at work under its key started the same: the same settings (role, engine, slot, App, layer), project and task |
| Admit | in order: the level allows the job's layer; the repo is allowed and not paused; role and engine resolved from S4; a slot free, per project and overall; usage budget. The answer is a typed wait, never a silent queue |
| Run | in a sandbox; heavy steps nest through heavy |
| Answer | recorded before any GitHub write: the record is the truth |
| End | worktree off; scratch renamed `.gone-*` and swept by its path unit; the folder pruned after its retention |
| Wake | every change of state asks for one pass; no rescan loop, no reconcile timer |
| Pause or level drop | vacate the running work, park the queued, keep the sessions; on release, keep order and priority |

A job pruned once it has been over for `proj.pruneAfterDays` ([prune.rs](../crates/burrow-proj/src/prune.rs)) keeps its record as one line of `jobs/.pruned/pruned-YYYY-MM.jsonl`: `proj state`, `lifecycle`, `find`, `why`, and `log` answer from that line, and `proj pruned ID` appends a superseding correction line while the live folder (whenever present) wins.

### 3.4 Host update and gate reuse

S5 trusts S1 for what S1 attested, on the exact tree.

1. main of the machine's flake moved (an event). HOST-update asks
   `cn gate-reuse covers` for every check it would run, which needs the
   attested gate's `checks` list (burrow#1691). **Today** HOST-update doesn't
   ask yet (burrow#1686).
2. A hit builds the toplevel in a heavy slot, switches with the revert armed,
   checks health, trial-boots and confirms. A miss runs only the uncovered
   checks, remembered by drvPath, then the same path.
3. When main moves mid-run, every check that passed for an unchanged drvPath
   is kept: never start again from the first check.
4. A failed activation is remembered and not retried blindly.

Pins move together (I7). Automatic deploys need `train`; a hand deploy is
essential and runs at any level. The revert and the trial boot stay armed at
every level. `covers` is trusted only once no local user can plant a VM
test's output in the store, and turns on in the same phase as that fix.

## 4. Rules of the control plane

### Landing ownership

Each repo's PRs are landed by Conary's flow in conaryd once the repo is
given to it; a repo it isn't given is landed by nobody. The steward that
landed before is gone (burrow#1310) and nothing hands a repo back to it: the
way back from conaryd is a pause. The pieces are
[the landing module](../modules/autoland/landing.nix) and
[burrow-landing](../crates/burrow-conary/src/landing.rs).

- **The switch** is a live setting, changed through the settings door and
  logged like `pause` and `allow`: `settings landing OWNER/REPO conaryd`
  gives a repo to conaryd, `settings pause OWNER/REPO` stops it landing
  there, `settings show` says who holds each repo. Handing one to the
  steward is refused. `conaryd` is refused for a repo outside
  `burrow.landing.conaryd`, a deploy option listing the repos it has a flow
  configuration for; being listed gives it nothing.
- **One record.** `landing/owners.json` in the state directory says who
  holds each repo now, and only burrow-landing writes it. burrow-events reads
  it per delivery and forwards a held repo's deliveries to conaryd as GitHub
  signed them. conaryd reads its events file, which lists the held repos
  whose automated work is allowed, each with its rendered flow
  configuration. Renovate's run reads the record as it starts and merges
  only where conaryd doesn't hold the repo; an unreadable record merges
  nowhere.
- **A handover** has two steps so two landers never act on one repo at
  once: the record names who the repo goes to and counts a generation, and
  nothing lands there; then the new owner takes it once the one letting go
  is quiet, which is waited on through the holders' own locks, never
  guessed. conaryd is quiet once it has restarted since the events file was
  last published without the repo (a publication serial, naming the file's
  hash, says so), and neither its repository lock nor any worker it started
  is held. conaryd runs only while it holds a repo.
- **Pauses are independent of ownership.** `settings pause` takes the repo
  off conaryd's events file and parks proj's jobs and proofs for it; the
  flow's own `cn flow pause` vacates its workers at the next pass and is
  never written or lifted by burrow. A pause names a whole repo on both
  sides; nothing hands one PR past a pause.
- A late connector review in a repo conaryd lands is asked for through the
  owner's door ([burrow-review-ask](../crates/burrow-fix/src/review_ask.rs)), which
  serves only its configured users by their socket's peer and exits 0 only
  once the head is asked.

### The ledger and events

- **The ledger** is Conary's: append-only, signed, read through conaryd's
  read socket, `cn` and its MCP wrapper. burrow reads its paths from the
  list Conary exports, keeps its own copies of nothing it records, and
  writes to it only through `cn`. The ledger and flow data are S1's store;
  proj's records are S3's; the settings overlay is S4's; HOST-update's
  state is S5's. A second record of the same fact is a bug.
- **Events** are deliveries: [burrow-events](../modules/events.nix)
  receives GitHub's signed webhooks and starts the passes of the handlers
  they concern, and nothing else; its one timer, an hourly full pass of
  every handler, covers a delivery GitHub never made. An event carries no
  instruction: it asks for a pass, so a duplicate is harmless and a lost
  one costs only the time to the next pass.

### proj's design

proj runs the machine's agent jobs and turns issues into them: a job runner
(when a turn may start, which engine runs it, what its end means) and the
inbox (enrol, sort, plan, hand on, answer). Its stalls came from five missing
owners; the design gives each one:

1. **One record per item.** Every job and every issue the inbox knows has
   one [record](../crates/burrow-proj/src/record.rs): stage, wait, since,
   when to look again, when it's overdue, what the next pass will do, and
   its history. Every view (`proj state`, `proj why`, the snapshot, the
   watchdog, the dashboard) prints it. One writer, the pass; a job reads its
   own and declares, never writes.
2. **A wait says what ends it.** `Wait` is closed: one variant per thing
   that can end a wait (a slot, another job, an engine's usage, GitHub's
   quota, a condition on a PR or issue, an answer, a plan step, a policy, a
   login, the expedite lane), each with the fact that ends it and when it's
   overdue. Nothing fires a release: the pass reads the fact.
3. **One pass: facts in, steps out.** A pure `decide` over gathered facts
   (settle, release, pause, admit, the inbox's steps), then apply. The local
   half (slots, verdicts, releases, pauses, admission) always finishes and
   never waits on the remote half; GitHub writes are keyed effects in an
   outbox, recorded before they're tried.
4. **The line is records, not processes.** A turn waiting for a slot is a
   record; admission is a step of the pass; a deploy is the new binary
   reading the records.
5. **Events mean look now, and a stall is a rule** over records: released
   but not moving, a wait that can't end, or overdue.

Where it stands: stage 0 (local before remote), stage 1 (one record and
`proj why`), stage 2 (the closed
[`Wait`](../crates/burrow-proj/src/wait.rs) every path that parks, queues
or awaits builds, released by whichever look reads its fact, burrow#972)
and the engine half of stage 8 (every role through the plugin contract,
burrow#745) have landed, and so has the one stall rule (burrow#971): the
watchdog judges every source's items by one rule, proj's entries are one
projection of its record and `Wait` that says what ends each wait (the
other sources are judged by their deadlines until they say as much), and
a job that finds a stall legitimately waiting holds it on a condition the
watchdog reads itself, until a deadline; its live measurement is still
owed. Stage 4's one
event-woken pass and the slice of stage 6 that deletes the retry transfer
are P2 work (burrow#974), done directly with no shadow period; stages 5, 7
and the rest of 8 come after P3d. The deploy protocol for the process line
that stage 6 removes is the crate's own
([DEPLOY-COMPAT.md](../crates/burrow-proj/DEPLOY-COMPAT.md)).

### Task planning

`burrow.proj.inbox.planning` is on by default. Before a worker starts, a
fresh job on the `planner` role reads the verified issue and repository and
answers:

- **ready** approves the exact verified input; an engine label alone never
  bypasses planning.
- **split** is a JSON array of 2 to 16 tasks (`title`, `body`, `check`, and
  optionally `issue` to reuse an authorized issue, or `carries` to name the
  open PR a child carries to landing). The whole plan is validated before any
  child is made; an invalid one gets an `Invalid split` comment and `later`.

The rules the list keeps:

- `.plans/OWNER_REPO-N/tasks.json` is the ordered list, and one comment on
  the parent mirrors it as a checklist. Children are made `later`; the pass
  makes only the first unfinished one `ready`, and admission checks the list.
- **A child is done** when a merged PR is tied to it: one that closes it, one
  its job awaited and closed on, the PR it carries, or one an author records
  (`proj plan done OWNER/REPO#N PR-URL`, or `--no-pr REASON` for a child
  whose deliverable wasn't a PR). Every record is bound to the closure it was
  made on: reopened, edited or closed again, the child waits as a hand close
  does. `Continued as OWNER/REPO#N`, written by an author on a closed child,
  hands its place to the successor.
- **An edited parent pauses its list** until it's replanned from the new
  text or its text goes back; an author's comment opening with `Note:` is
  status, never scope. `proj plan end OWNER/REPO#N` ends a list without
  closing its parent. An issue whose body a bot keeps is a tracker, never
  split.
- **Creation is durable**: each child has a receipt; a lost response is
  reconciled against every issue before anything is made again, and an
  ambiguous create is never repeated blind.
- A worker that finds its task too big writes the same JSON and runs
  `proj split FILE`, after publishing its progress.

### Engines and plugins

Every outside service (an LLM harness or API, a review connector, a VCS
host, a backup remote, a notifier) sits behind one narrow, replaceable
boundary: adding or swapping a provider touches one plugin or adapter and
its module, never the scheduler, the inbox, settings or the landing flow.
Conary pins no engine, model or effort, and `conary-plugin` v5 is the
contract: every proj role, the judge's looks and the machine reviewer run
through it, and the engine crates (one per provider) are the plugins. Host
sessions adapt each harness's settings and `PreToolUse` hook format into
`burrow-guard`'s engine-agnostic decisions (`claude-guard` and
`antigravity-guard`).

#### A plugin's grants

An engine plugin is granted a capability only when its `describe` declares
it **and** the owner lists it in that engine's
`burrow.agents.engines.NAME.capabilities`; neither alone grants anything.
[burrow-settings' grants module](../crates/burrow-settings/src/grants.rs) computes this and names
each refusal and its reason.

- `network`, `mcp` and the device `kvm` are declared by name; any other
  device is refused as `device:NAME`.
- Serving the `job` kind declares the rest of the job contract: `workspace`,
  `job-state`, `git-metadata`, `toolchains`, `system`, `probe`,
  `units-clear`, `heavy` and `nix`. `sandbox` says where the plugin runs and
  grants nothing.
- **Never granted**, whatever is declared or listed: a GitHub token or an
  App's authority (`github`, and `environment`, which carries them), a write
  to the settings store, and plugin installation. A job reaches what needs
  them only through host-mediated services.
- `mcp` alone reaches no server: only those of `burrow.mcpServers` the
  engine's `mcpServers` lists, and never one marked `actsAsOwner` (a signed-in
  browser is the owner to every site). A refused server is `mcp:NAME`.

#### A plugin's sandbox

A plugin runs only in a microVM of its engine, through
`agent-plugin-NAME`, which speaks the plugin contract on stdio and hands the
request to the engine's socket ([burrow-agent](../crates/burrow-agent/src/plugin.rs)).

- `describe` runs with nothing granted. A job's request runs `describe`
  again and takes the grants from that answer and the owner's list, never
  from the caller; a second VM boots with them. Only `describe` and `job`
  run; a plugin that declares it brings its own sandbox has its job refused.
- What isn't granted isn't attached: no share, forward, device or file. The
  VM's store holds its image's closure and its granted tools'. A job gets
  its own engine's login and no other's.
- Each grant is rendered in the VM, never copied from the host job:
  `workspace` is a clone of the project at the same path, fetched back to
  `refs/agents/ID/`; `git-metadata` is that clone's `.git` without logins;
  `job-state` is proj's jobs socket for reads only; `probe` and
  `units-clear` are their sockets; `heavy` takes a host slot; `system` and
  `toolchains` are the toolbox's; `nix` is a store of the VM's own;
  `kvm` is nested virtualization; `mcp` is each approved server as a stdio
  command the host runs; `network` is the engine's filtered proxy only.
- A workdir outside the projects folder is refused.

#### A plugin's conformance check

`lib.engineConformance` ([engine-conformance.nix](../lib/engine-conformance.nix))
builds a VM test for any engine's plugin, added to `proofs.agents`. It
checks that `cn plugin check` passes in the plugin's sandbox with the
owner's list; that the fixture plugin around it, trying every capability as
its grant renders it, gets exactly what was declared and approved (once with
the owner's list, once with every name a list can hold); and that no GitHub
login is in its environment. A capability declared but not approved fails
the check by name.

### The CI gate

The gate is the CI every repo's flake runs: the shared workflow
(`.github/workflows/flake-check.yml`), the runner it starts
([burrow-flake-check](../crates/burrow-flake-check/README.md)) and the
shared build store. One question, asked of a tree: do its checks pass? Its
readers are a person on a PR, the flow (check runs and attestations), and
the machine, which builds what a hosted runner can't as a proof.

Five rules, one per cause of the gate's past thrash (a memo keyed by where a
build ran, one late writer, a full cache, six ways to skip work, a workflow
that was the program):

1. **A check is a derivation, and it passed if a trusted run built it.** A
   check whose output is in a store only trusted runs write has passed and
   isn't built again. That is the one memo.
2. **One build store, written by whoever may sign** (below).
3. **One plan a run.** `burrow-flake-check plan` says, for every check:
   built already; needs building, and what under it is cold; or this kind
   of runner can't build it. Legs only build their share; none waits on
   another; every build has a deadline; the join is the same program.
4. **The workflow launches, the program decides,** and one result file says
   what happened: the step summary, the attested predicate, the flaky report
   and drift reads are that file printed.
5. **Conary owns evidence and when; burrow owns builds and how.** Subjects,
   predicates, signing, the verifier, the negative's test patterns and
   whether a tree is gated at all are Conary's (`cn`); the result file,
   building, and making a gate cheap are burrow's. One file crosses each
   way.

#### One build store, written by whoever may sign

The store is a Nix binary cache the machine serves (`burrow.builds`), signed
with the machine's key and keyed as Nix keys everything. A run may write it
when its token passes Conary's evidence rules: GitHub signed it, the
workflow that asked is the signer workflow at a commit on its default
branch, and the job ran on a runner started fresh for it. The store's door
checks that through `cn`, never a copy of the rule, and takes only repos the
machine lists. A PR's run of its own copy of the workflow reads and never
writes. Where a run substitutes from comes from the repo's or
organization's Actions variables, never a caller's input, and the result
names it. A private repo's paths are never admitted. When the store can't be
reached a run builds cold and says so ([degradations](#degradations)).

**Where it stands.** Stages 0, 1, and 2 have landed: every job that installs Nix
substitutes from the build store; `plan` evaluates the flake once, builds
shared cold derivations and uploads them before any leg starts when the build
store is writable (otherwise skipping shared prebuilds so legs build their
assigned checks directly), exports planned leg `.drv` closures with a SHA-256
digest, and emits a
dynamic leg matrix sized `min(derivations_to_build, max_legs)` using
`vars.BURROW_MAX_LEGS` (falling back to `inputs.legs`, emitting zero legs when
nothing needs building); build-only legs evaluate nothing and upload what they
built; `join` verifies every planned build and tree match, writes the unified
result file (`burrow-flake-result/v1`), prints the step summary from it, and
generates the byte-identical Conary v1 predicate; and machine runners
(`legs: 1`, `install-nix: false`) plus local `flake-gate` run the same plan,
build, and join in one job via `burrow-flake-check run` (burrow#990,
burrow#1644). Stage 3 (Conary signs from the result file), stage 4 (the docs
lane retires once a docs-only plan builds nothing everywhere) and stage 5 (a
check says what runner it needs, retiring `build-skip`) follow. Each stage
deletes what it replaces and keeps CI running in every repo; each stage's tests
fail with its change reverted.

### Flaky tests

A flaky test fails some runs and passes others on the same code. A gate
gives a failed test one more try, an agent job fixes what flaked, and a
flake nobody fixed blocks again:

1. A test fails; the gate runs it once more on the same tree.
2. It fails again: a real failure. It passes: it's flaky, the gate passes and
   reports it.
3. The report opens an issue `flaky: TEST`, labelled `flaky`, saying where
   it flaked. While it's open the test is quarantined: each new flake is
   noted on it, and a failure of both tries fails the gate as any test's
   does.
4. A job finds the cause and opens a PR that says `Closes #N`; merged, the
   quarantine lifts. Today nothing hands the issue to a job: upkeep's pass
   is gone until burrow#1303 gives it one.
5. Two days after the issue opened the quarantine runs out: until it
   closes, the test gets no second try.

The quarantine is the set of open issues, so it changes the moment one opens
or closes, on every branch, with no file to edit. Closing an issue lifts it;
a closed one stays lifted, and a new flake gets a new issue.

#### What a gate does

A gate (a repo's test runner, or the script that drives its suites) reads two
environment variables, which the flaky tool always sets together. Unless both
are set, and neither is empty, it runs as it always did: no second tries, and
every failure fails.

- `FLAKY_EXPIRED`: a file of the names of the tests whose quarantine has run
  out, one a line.
- `FLAKY_REPORT`: a file it appends its report to, one JSON object a line for
  each test that failed, then passed when it ran again:

  ```json
  {"test": "browser/stream", "detail": "the end of what the failed try printed"}
  ```

  `detail` is optional; the issue shows its last 60 lines. It goes on an
  issue, so it carries no secrets and nothing the repo keeps private.

With both set:

- A test that fails runs once more, on its own if it can, the same way. A
  pass reports it and counts as a pass; a second failure fails the gate.
- A test named in `FLAKY_EXPIRED` gets no second try: its failure fails the
  gate at once.
- Anything else the gate does is unchanged: a build that breaks, a check
  that isn't a test, fails as before.

A test's name is what the gate calls it, the same from run to run: ASCII
letters, digits and `_ . : / @ + = - [ ]`, starting with a letter, a digit or
`_`, at most 200 bytes. The flaky tool refuses a report with any other.
burrow's shared flake gate does this for a caller that turns on its `flaky`
input:
[the runner's README](../crates/burrow-flake-check/README.md#a-check-that-flakes)
says how it names a check and which get a second try.

#### Around a gate

The flaky tool ([burrow-flake-check's flaky module](../crates/burrow-flake-check/src/flaky.rs)) reads the
quarantine before the gate and files its report after, each read
conditional on the last answer's etag, so a run with nothing new costs no
rate limit. A quarantine it can't read sets both variables empty (no second
tries: what has run out is unknown). A report it can't file fails a run that
passed, and so does a report of a test whose quarantine had run out. In
GitHub Actions burrow's step goes on each side of the gate
(`.github/actions/flaky`, with `issues: write`); a fork's PR files nothing.
Elsewhere `flaky run OWNER/REPO --where TEXT -- ./gate` wraps the gate and
exits with its code, and `flaky quarantine OWNER/REPO` lists what's held.

#### Who can quarantine a test

Only an issue opened by someone who can push to the repo (asked of GitHub
each time), or by the repo's own CI, quarantines a test, and every retitle
and every `flaky` label since must be by one of those too. Running out fails
closed: it counts every open `flaky` issue, whoever opened it. Opening,
retitling or relabelling can take a second try away, never give one back.

### Degradations

A degradation means a workflow completed with reduced service (it lost a
cache, or couldn't save work for the next run), independent of pass or fail.
The shared workflow records each as a step named `degraded/KEY`, and the
same line in the step summary; keys are letters, digits, dots, underscores
and hyphens, stable across revisions. A `continue-on-error` step has an id,
a name `soft/KEY` and an `always()` reporter for its failed outcome;
`burrow-flake-check`'s workflow tests reject an unreported soft step, and its negative fixture
proves it.

The build store's keys: `degraded/builds` (unreachable before Nix
installs, so the job builds cold), `degraded/builds-fallback` (it failed
mid-substitution) and `degraded/builds-write` (the upload didn't finish). A
door that refuses a run is not a degradation: who may write is the door's
decision.

The watchdog's reader (`burrow.watchdog.degradations`) reads them from the
Actions jobs API on `workflow_run` events: the same key in both latest
default-branch push runs, or in a set number of distinct PR runs by the
configured authors within 24 hours, is a stall. It counts each run once, by
its jobs' current results, trusts a PR run only by immutable ids, and
escalates through the watchdog's existing ladder. A run that never started
is the missing-runner case, which the flow's recovery owns, not this.

### The repo baseline

Every repo the machine covers is held to the same baseline:

- **Files**, brought up to it once by a job's PR: the flake gate, the house
  blocks in AGENTS.md, the review rules, the files every repo carries
  ([house-style.md, the repo baseline](house-style.md#the-repo-baseline)).
- **The PR flow** is §3.1, run by conaryd in every repo it lands. A repo it
  doesn't land is landed by nobody, and its PRs are the owner's.
- **Settings, webhooks and branch hygiene** were the steward's passes and
  lapsed with it: repo settings and webhooks aren't corrected, a new or
  renamed repo gets no baseline job, stray branches aren't cleaned, the
  owner and stuck issues aren't published (burrow#1302 to #1305), and
  nothing repairs a red default branch: its fix comes from a branch of its
  own, by hand. They return as one upkeep pass in layer `jobs` before P3d
  (burrow#1303).

### Working rules

- One task, one PR; a PR deletes what it replaces, and a rule change lands
  in its own PR first.
- `Closes #N` only when an issue is fully done; otherwise `Refs #N`.
- A check proves it fails on the bug it targets.
- Merged is not running: a change counts once the machine runs it (a Conary
  change, once burrow's pin follows it and the machine deploys).

## 5. Phases

Every phase exits on counts and measurements, never on a clock or a settle
period (owner ruling, 2026-11-28). A regression at any step drops one level,
is fixed in that phase, and walks back up.

### P0: clean slate (level `off`)

- The pipeline stopped with today's levers, verified, and a read-only
  inventory of every unit on the machine with its proposed layer (the
  machine's own docs keep it).
- The backlog cut to what a phase names, with a reversible label; armed
  `ready` and `first` labels taken off everything out of phase.
- The open flaky issues fixed or quarantined, so a hosted gate can be
  trusted for hand landing.
- This canon landed, the eight docs it absorbs deleted, the crate map's
  test and the timer-reason warning added, and `probe settings`
  (burrow#723) answering.

**Exit:** an observed hour with no pipeline unit active and no
machine-account GitHub write; open issues no more than the phases name;
hosted gates green on every default branch; the canon on main; every
running unit classified.

### P1: the switch, a quiet host, one set of pins (level `off`)

- The pipeline switch (§2): the level, the targets, the door's command, the
  drain, the flow's global pause, the actors' entry checks, and its VM tests;
  the health checks split out of the update module so they stay essential.
- Host safety: the switch never disarms a revert before arming the next
  (burrow#1608); backups bounded and watched; the flow's worker can't wedge
  silently; symlink-safe job writes (burrow#579, burrow#908); one synced
  write and one scrub list.
- One set of pins with its check (I7); the Conary pin followed.
- `proofs.agents` evaluated once with shared package sets (burrow#1685),
  under a machine-wide evaluation budget (burrow#1681), the toplevel in a
  slot (burrow#1607), negative runs scoped (burrow#1687).
- `covers` in HOST-update with a drvPath memo (burrow#1686), turned on with
  the store fix it depends on; `gate-reuse` on burrow's main.
- Timers carry `burrow.timerReason`, enforced.

**Exit (measured on the machine):** the switch's VM tests green, and a live
`off → jobs → off` round trip leaves no layer unit active within 120 s with
the revert timer armed; lock revisions equal; the agents evaluation within
its memory target, with no OOM kill over three full deploy cycles; an idle
hour at `jobs` under 0.5 CPU-h for the system slice with no unit outside the
allow list over 10 runs; three consecutive merges of the machine's flake live
within 20 minutes each, and a burrow bump within 30.

### P2: control plane, storage and crates (level `off`, or `train` as needed)

- Storage bounded and measured before any schema change: retention for
  closed-PR, producer and job records; logs rotated.
- Settings as one typed overlay with a schema-driven door and a generated
  reference (burrow#655, burrow#719, burrow#721).
- proj: the closed `Wait` everywhere, one stall rule, one event-woken pass,
  and the retry transfer deleted (burrow#972, burrow#971, burrow#974).
- Executors: judge looks under proj, restart re-adoption, one mirror module,
  keyed jobs everywhere (burrow#1605, burrow#1606, burrow#1609).
- The two-pass review shape in Conary, simulated and merged off.
- The crate map (§1) carried out, and gate stage 2 (burrow#990).

**Exit:** the workspace at its target crate count; the flow's memory steady
under its bound; `cn flow status` answers where a PR is and why; no
evaluation or session started outside S3; the review simulation tests and
the producer-restart VM test green.

### P3: turn on, one layer at a time

| Step | Level | Exit |
|---|---|---|
| 3a | `train` | Repos with no required proof only. 10 consecutive PRs land through the train with no hand step, each with a gate-reuse hit on main; median last push to merge within 30 minutes; automatic deploys live within 20 minutes. |
| 3b | `proofs` | 5 burrow PRs proved with one evaluation per proof; a producer restarted mid-proof still gives a verdict; no duplicate fix job for one key. |
| 3c | `review` | The machine reviewer replaces the connector and burrow-review-ask is deleted. 10 PRs reviewed in the two-pass shape with no third review, P3s filed once, a review-2 P0 or P1 taken to the judge at least once, and no owner wait but R2. |
| 3d | `jobs` | Upkeep's pass, cost caps per session and job, and every merge path under the switch first. Intake on allowed repos only, dependency upkeep running, every session counted by proj, no job's GitHub write without a key, and P1's idle and OOM budgets holding under load. Paused repos join one at a time, each once its train CI exists. |

### Owner rulings

Recorded so they aren't asked again: cut over first, with no clock gates and
no settle periods; the full gate runs once, on the train's candidate, with
fast checks on PRs; burrow's and the machine's pins move together; the
update trusts the train's checks on the exact tree; two or three VMs side by
side; the review rulings in §3.1; edits to `.github/` need the judge as R2;
review leaves the connector for the machine's reviewer on an engine chosen
in settings.
