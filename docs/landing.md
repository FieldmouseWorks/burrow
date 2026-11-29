# Landing ownership

Each repository's PRs are landed by Conary's flow in conaryd
([Conary#313](https://github.com/FieldmouseWorks/Conary/issues/313)), once
the repo is given to it, and a repo it isn't given is landed by nobody. The
steward that landed those before is gone
([burrow#1310](https://github.com/FieldmouseWorks/burrow/issues/1310)), and
nothing hands a repo back to it: the way back from conaryd is a pause. The
record still names the steward for a repo conaryd was never given, and
reads that as nobody's. The pieces are
[modules/autoland/landing.nix](../modules/autoland/landing.nix) and
[crates/burrow-landing](../crates/burrow-landing/src/lib.rs).

## The switch

```
settings landing OWNER/REPO conaryd    give the repo to conaryd
settings pause OWNER/REPO              stop conaryd landing it
settings show                          who holds each repo, and any handover under way
```

It's a live setting in the settings overlay, changed through the same
door as `pause` and `allow` (the issue door takes `landing OWNER/REPO ...` too) and
logged the same way. No deploy is needed. `settings landing OWNER/REPO
steward` is refused, saying the steward is gone. `conaryd` is refused for a
repo that isn't in `burrow.landing.conaryd` (a deploy option). A repo may
only be listed there once it's shadowed (`burrow.autoland.shadow`, which
renders its flow configuration). Being listed gives conaryd nothing; only
the setting does. Taking a repo off the list at a deploy takes it off
conaryd through the same handover, and leaves it to nobody. That works even
when it's the last repo and conaryd no longer runs: burrow-landing runs
wherever the ledger does, and then waits only for the workers conaryd left.

## Who lands, and when

The record (`landing/owners.json` in the state dir) says who holds each
repo now. Only burrow-landing writes it. Everything that could land reads it:

- burrow-events reads it at each delivery. Deliveries for a repo conaryd
  holds go to conaryd's listener exactly as GitHub signed them.
- conaryd reads its events file. It lists the repos the record gives
  conaryd whose automated work is allowed, and no others, each with its own
  flow configuration (`flow_config`), the one its shadow reads, as the
  machine renders it with each role-run plugin's live choice
  (`autoland-flow-configs`, autoland/shadow.nix), read again at each
  pass. Its
  `evidence.fresh` is the machine's fresh runners
  (`burrow.dispatch.fresh`) for a repo in their `repos` or whose
  `trainFresh` setting is true (a private repo, on the runners dispatch
  registers for it), and null, GitHub-hosted runners only, for every other.
- renovate-run ([crates/burrow-renovate](../crates/burrow-renovate/src/run.rs))
  reads it as each run of Renovate starts. Renovate merges only in a repo
  the record doesn't give conaryd; anywhere else, a handover under way
  included, it opens
  and updates PRs and merges none, however its config or a security fix
  asks ([patches/renovate-no-merge.patch](../patches/renovate-no-merge.patch)).
  If the record can't be read, it merges nowhere and the run fails.

conaryd runs as the flow's user, the controller where there is one
(`burrow.ledger.controllerUser`). A flow configuration with a train or
evidence has it sign the ledger, and the ledger module gives the controller
that, as its option says.

## A handover

A handover has two steps, so Renovate's merges and conaryd never land in a
repo at the same time:

1. **The handover starts.** The record names who the repo goes to (`to`)
   and counts a new `generation`. From then on, nothing lands there.
   - A repo the record names the steward for has nothing of the steward's
     left at work: it's gone, and writes no release marker any more.
   - conaryd lets go by being taken off its events file. It passes no repo
     it isn't given.
2. **The new owner takes the repo** once the one letting go is quiet:
   - A repo the record names the steward for is quiet once no run of
     Renovate holds renovate-run's run lock. A run takes that lock before
     it reads the record, and the Renovate it starts holds it until it
     exits, so a run that read the record before the handover, and may
     merge there, is over once the lock is free. A later run reads the
     handover and merges nothing. burrow-landing doesn't wait on
     the lock, since a run can last hours: the lock file's last close starts
     it again (`burrow-landing.path`). A queue of Renovate runs holds the
     handover until it drains.
   - conaryd is quiet once three things hold. It has started again since
     the events file was last published without the repo, which a
     publication serial shows; matching contents isn't enough, because a
     quick hand-over-and-back republishes the same file. The serial also
     names the hash of the file it counts, so a file replaced by a run cut
     short before its count was written is counted at the next run, and
     never taken for one conaryd has started on. A pass reads its
     repos before it takes the repo's lock, so until the restart, a pass
     that read the old file could still start. No pass holds the flow's repository lock. Every
     worker it launched there has exited. The last two are Conary's own
     locks, and they're waited on, never guessed at.

   Then the record gives the repo to the new owner. Given to conaryd, its
   events file changes, which restarts it, and its start kicks every repo
   it's given.

conaryd runs only while it's given a repo. Next to its events file,
burrow-landing keeps `landing/conaryd-given`, there exactly while the file
gives conaryd one; conary-flow starts only while it's there, and a change of
it is a publication of its own, counted even when the file's repos didn't
change. It holds the count of the publication that put it there, so one a
run cut short before its count is still counted at the next run. So conaryd starts with the first repo it's given, and stops for good
at the restart that takes off its last one. A machine that lists repos in
`burrow.landing.conaryd` but gives conaryd none never starts it, and so
never needs its credentials (the hooks' secret and the App's key). Given a
repo without them, conaryd fails, and says so.

Taking a repo off `burrow.landing.conaryd` before its handover to conaryd
finishes ends the handover where it is. burrow-landing reads everything
again on each run, which happens at each change of the setting, a run of
Renovate's end or conaryd's restart, at each
deploy, at boot, and five minutes after the last run as a backstop. A run
goes again if what it reads changed while it ran, and a failed run is
restarted. A run that was cut short carries on from the record.

The repo's ledger state (its changes, evidence and train) stays where it
is.

## Pauses

Pausing is independent of ownership. A switch in ownership doesn't lift
a pause, and a pause doesn't move ownership:

- `settings pause OWNER/REPO` stops landing, and proj parks the repo's
  Claude jobs and proofs. Under conaryd, the repo is taken off conaryd's events
  file while the pause lasts, so conaryd passes it no more. Its workers
  aren't vacated, though; their jobs are proj's to park. With the only
  repo conaryd is given paused, conaryd stops until the pause ends (it runs
  only while it's given a repo). A pipeline-only
  hold that ends writes nothing, so the repo is given back to conaryd at
  burrow-landing's next run.
- The flow's own switch, `cn flow pause OWNER/REPO --reason TEXT`, run as the
  flow's user, is independent of burrow's. It needs no conaryd, GitHub or
  deploy, and it vacates the flow's workers at conaryd's next pass (Conary's
  [docs/flow.md](https://github.com/FieldmouseWorks/Conary/blob/main/docs/flow.md#pause-and-hold)).
  burrow never writes or lifts it.
- A pause names a whole repository, on both sides. The flow's pause leaves
  room for a narrower scope as another kind of the same pause, but that's not
  built yet. There's no handoff (`settings land` is refused: the steward that
  spent one is gone). So every change in a repo conaryd lands
  gets everything landing needs: its review, its proofs and its judgment
  (lesson `scope-below-a-repo`).

A late review in a repo conaryd lands is asked for through the owner's door
(burrow-review-ask): the flow config's `review_ask`
names its command and `burrow.autoland.askAsOwner.repos`, and the command
is a client of the door's broker, a service of burrow.user's that runs the
door with that user's gh login for that user and the flow's user (its
controller, where it has one) and refuses anyone else by their socket's
peer. The door exits 0 only once the head is asked, so a no that may not
last (the day's cap, a hold) leaves the flow to ask again on a later pass.

## The way back

Handing a repo back to the steward is gone with it. A conaryd regression is
met with a pause (`settings pause OWNER/REPO`, or the flow's own `cn flow
pause`). The deletion itself is undone by reverting its PRs, which is a
deploy. A burrow from before the overlay's `landing` entry refuses an
overlay that has one, so a rollback that far back needs the entry taken out
of the overlay by hand.
