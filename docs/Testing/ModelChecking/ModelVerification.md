# Model verification: Petri nets, TLA+ and tests

This document explains how model checking, the Petri-net executor, the
functional core and the tests fit together. It states the target, what each
part proves, and which gaps the tests still close.

Status: the method is in use for hand-written specs (`Writeback.tla`,
`SettleWake.tla`, `HomeBySettle.tla`). Two parts are hypotheses that spikes
test now:
- A spec generated from a net file: `WorkRuntimeSpike.md`.
- A hand-written spec of the executor's reader isolation (its spike report lands with that spec).

## Worked example: one keystroke, three views

You type `a` in a block. The block shows in the editor, in a backlink panel
and in a search result. You want this to be true:

- **Safety.** A view never shows text that you did not type, and a view never
  goes back to an older version.
- **Liveness.** When you stop typing, every view eventually shows the last
  keystroke. While you type, views may differ.

In TLA+ the liveness half reads:

```tla
Converges == <>[]UserIdle => <>[](\A v \in Views : view[v] = buffer)
```

"Eventually" needs the condition `UserIdle`. Without it, a user who never
stops typing makes the property fail for a trivial reason: no view ever shows
the newest key.

Liveness also needs fairness: a transition that stays enabled eventually
fires. The engine must keep this promise. A test of the engine checks it once.

## Terms

| Term | Meaning |
|---|---|
| Engine | The general firing rules of the Petri-net executor (consume, read, inhibit, produce, priority). |
| Net instance | One net, for example `crates/holon-net/nets/work-runtime.yaml`. It is the coordination design. |
| Spec | A TLA+ description of the states and the steps of a system. |
| Property | A statement that every behaviour of the spec must satisfy: an invariant (safety) or a liveness property. |
| Witness | An invariant that must FAIL. It shows that a state is reachable, so that a property does not hold only because nothing happens. |
| Contract | The precondition and the postcondition of one transition body, over its arc places. |
| Environment | What the outside world may do: effect outcomes, probe facts, the clock, the user. |

## A Petri net and a TLA+ spec are the same kind of thing

Both describe a state-transition system.

| Petri net | TLA+ spec |
|---|---|
| place | variable |
| marking | state |
| transition with its enabling rule | action: enabling condition and next state |
| input arcs (what a transition reads) | the variables the action reads |
| one firing | one step |

A net that is data (a net file) can become a spec by generation. The spec then
follows the net, but only while the gate regenerates it from the net file and a
conformance PBT checks the executor against it. Without both, a generated spec
goes stale like a hand-written one.

The generator also writes the executor's run semantics that the net file does
not state. For the work-runtime net (`WorkRuntimeNet.tla`) these are:
- failure marks, retries, run and abandon timers, parking, and the moved-row
  set of each run;
- reader isolation during a take (`docs/Architecture/PetriNetLayers.md`,
  "Reader isolation during a take"):
  - A reader that reads or inhibits a place which an open take of another
    effectful transition consumed does not fire until the take commits or
    fails. A parked take keeps the reader waiting until it is resolved.
  - A put, take or retract of a single-token row while the take is open
    supersedes the take (`<T>_superseded`). The reader then does not wait,
    and the failed take does not put its token back.
  - A FIFO row is never superseded. A pool row holds no reader.
  - The generator refuses a net where an effectful transition is such a
    reader: the spec does not model a held effect.

For normal code this is not possible. A hand-written spec repeats the logic of
the code (`HomeBySettle.tla` repeats the supervision of `home_by`), and the
copy can drift. The check of the `Models:` anchors and the conformance PBTs
keep a hand-written spec close to its code. They do not make the drift
impossible.

## What the net does not describe

1. **Transition bodies.** The net says which tokens move, not which value an
   output token has. A property about content ("the keystroke shows up") needs
   the contract of each body involved.
   - Contracts compose with the generated net spec, because each contract
     reads and writes only the places on its arcs.
   - This holds only when the arcs list every read and write. The engine
     enforces it: reading an undeclared place is a refusal
     (`docs/Architecture/PetriNetLayers.md`, section "L0 petri-net").
2. **The environment.** Effects, probes, the clock and the user are written
   as "what the outside may do". The model checker assumes these statements.
   It cannot check them.
3. **Data size.** TLC needs a finite state space: for example 2 blocks,
   3 keystrokes and 2 views. Most bugs show at small sizes. That is a
   hypothesis, not a proof.

So in the target state a person writes:
- the properties of the net instance;
- the contracts of the transition bodies;
- the environment.

The generator writes the behaviour.

## The functional core is where code and spec meet

A conformance PBT needs a pure function: state and input in, next state out.
The functional core gives this.

- **One TLA+ action = one core function.** The conformance PBT calls the
  function and checks each step against the matching action. tla-checker
  evaluates the action in process. Each recorded call is a search over a few
  unobserved steps, so a case costs more than one evaluation.
- **The imperative shell = the scheduler.** It decides which action runs when.
  TLA+ writes this as a free choice between the enabled actions, and TLC tries
  every order. A random PBT samples some orders.
  - A deterministic scheduling step in the test harness (a `pump`) makes the
    shell's choice explicit, so that a PBT can replay a TLC trace.
- **One transaction = one action.** A read-modify-write is one pure plan
  inside the engine transaction. Each split of a transaction adds a point
  where other steps can interleave. The reason for a split therefore includes
  the TLC run that shows the split is safe.

## Layers compose by refinement

The executor has layers: the general Petri net, the workflow net (effects,
timers, retry), and the Holon net. A higher layer's spec is an abstraction of
the lower one. TLC checks the refinement mapping between them.

Witness invariants are the TLA+ form of Petri-net liveness: every transition
can fire at least once.

## What the model checker proves, and what the tests close

The model checker proves:

> design + transition contracts + environment assumptions ⇒ properties, within the bound.

Each part of the left side is a gap between the model and the running code.
The tests close the gaps:

| Gap | What checks it |
|---|---|
| The engine fires as the semantics say | Engine PBT against a reference semantics, once |
| The generator reads the net file correctly | A mutated net file makes a property red |
| A transition body meets its contract | A PBT per transition; pure; tla-checker evaluates the contract |
| No hidden channels | The footprint refusal, and architecture tests |
| The outside world matches the environment | Integration tests against real Turso, Loro and the file system; the keystone PBT; dogfood |
| Sizes above the bound | Random PBT at larger sizes, with the spec as oracle |
| Latency, memory, pixels | Performance tests, GPUI PBT, dogfood |
| The property is what the user wants | Witnesses, review, dogfood |

Trace validation ("the special logs") records the firings of real runs and
checks that each one is a step of the spec. It finds hidden channels and wrong
environment assumptions. It does not cover interleavings: TLC does.

Expected effect: race bugs move to design time. The remaining bugs collect at
the gaps in the table, so tests can aim at them.

## How this makes the test suite faster

1. **The race search leaves the slow tests.** The keystone PBT hunts
   interleavings with long random runs under load, which is slow and flaky.
   TLC covers all interleavings within the bound, in seconds for small bounds
   and in many minutes for larger ones under load. The keystone then checks
   wiring and the gaps, with fewer and shorter cases.
2. **Contract PBTs are pure.** A case takes microseconds to milliseconds, with
   no database and no async runtime.
3. **Selection by contract.** If a change in a body keeps its contract, its
   contract PBT runs, and the model-check result stays valid. The wide test
   steps can go to the landing gate. This needs strong contract tests.
4. **No search for known counterexamples.** A TLC counterexample becomes a
   fixed example in the PBT.

The cost: TLC time grows with the state space. Specs need bounds, and they are
split along their parts.

## Crate interfaces as specs

A crate interface can be a Rust type plus a TLA+ spec. The crate proves the
spec under its assumptions and promises it to its callers. This is
assume-guarantee composition, and TLA was designed for it.

What it gives: high confidence in the coordination logic. What it does not
give: a correct system.

- TLC checks within a bound. A full proof (TLAPS) costs much more.
- Code meets its spec only as far as the tests check it. Proving code against
  a spec is possible, but at a very high cost.
- Safety composes easily. Liveness needs care: if crate A progresses only when
  B progresses, and B only when A progresses, the assumptions are circular and
  the composition is not sound.
- Rust types give the shape of data, not the order of calls. The order lives
  in the spec.
- Performance, resource limits, library bugs and UI stay outside unless they
  are modelled. A crash can be modelled as a transition (the Poisoned place).
- A wrong property gives a verified wrong system.

Recommendation: where possible, a crate interface is the same thing as a
transition contract. Then one kind of artifact specifies both, and both
compose by one rule (`docs/Architecture/Vision-PetriNetCoordination.md`,
section 5, "Engines as substitution transitions").

## Block carriers after sync

`BlockCarriers.tla` states what "one carrier per block id after sync" means.
Two devices create the same block id offline, so the id gets one Loro tree
node (a carrier) per device. The designs and their configs:

- `BlockCarriers_today.cfg`: the import is the notify path, and a delete
  removes only the smallest carrier. TLC finds the deleted block live again
  with the other device's content, and two carriers at quiescence. The code
  imports this way, but a delete removes every carrier.
- `BlockCarriers_fixed.cfg`: `RemoteMerge(batch)` applies a batch, stamps the
  frontier, and enables `CarrierMerge(id)` for each id of its delta.
  `CarrierMerge` is a separate step that folds the extra carriers into the
  smallest; a delete removes every carrier. All properties hold.
- Design `drain`: as `fixed`, but `CarrierMerge` deletes no carrier. It
  moves each live child (entry) of an extra carrier under the smallest, as a
  system op. An entry's place is its create or move op with the largest
  (lamport, device), as in a Loro tree. A user creates an entry, moves it to
  another page or deletes it (a move to the trash).
- Design `reassert`: as `drain`, plus the re-assert rule. When the winning op
  of an entry is a system op (a drain or a re-assert) and the newest user op
  of the entry is not in its causal past, any device that holds both issues
  that user op again, as a system op. When that op put the entry under the
  page of a block id, the re-assert targets the page's canonical carrier.
  Each system op carries its causal past (`seen`). The drain repair: a
  device drains an entry only when no re-assert is owed for it (re-assert
  first, then drain). It also drains an entry whose winning op is a system
  op under a carrier that was deleted by deletes that did not see that op,
  while the page of the id is live.
- Design `reassert_b`: as `reassert`, without the drain repair.
- Design `reassert_any`: as `reassert`, but the rule is owed for any user
  move that the winning system op did not see, not only the newest user op.

A user op moves an entry to another page, into or within the page of a block
id, or deletes it.

The configs of the drain designs:

- `BlockCarriers_drain.cfg` (`drain`, 2 devices, one entry, one user op per
  device): TLC violates `LogicalParentIsUsers`, `UserMoveKept` and
  `DeletedEntryStaysDeleted`. One device drains an entry while the other,
  offline, moves or deletes it. The drain move can have the larger lamport,
  so it wins, and a deleted entry comes back. These rows show why the
  re-assert rule is needed.
- `BlockCarriers_drain_core.cfg` (`reassert`, 2 devices, one entry per
  device, no user entry ops): `AllEntriesUnderCanonical`, `NoEntryLost`,
  `DeletedStaysDeleted`, `MergeFiringBound`, `ReimportEmptyDelta`,
  `MergeStepTerminates`, `NoEntryStrandedByDrain`, `NoEntryStrandedStrict`
  and `ReassertTerminates` hold.
- `BlockCarriers_reassert_b.cfg` (`reassert_b`, as `drain_core`): TLC
  violates `NoEntryStrandedByDrain`. A device drains an entry into its
  carrier; the other device deletes that carrier before it sees the drain.
  The drain wins, so the entry is dead while the page is live. This row shows
  why the drain repair is needed.
- `BlockCarriers_reassert_any.cfg` (`reassert_any`, as `drain_user`): TLC
  violates `LogicalParentIsUsers`. A device moves the entry within its page,
  then drains it; the other device, offline, deletes it. The drain wins, and
  the other device re-asserts its delete, though the newest user op is the
  move. This row shows why the rule re-asserts only the newest user op.
- `BlockCarriers_drain_user.cfg` (`reassert`, 2 devices, one entry, one user
  op per device): `LogicalParentIsUsers`, `UserMoveKept`,
  `DeletedEntryStaysDeleted`, `AllEntriesUnderCanonical`, `NoEntryLost`,
  `ReassertBound`, `ReassertTerminates`, `NoEntryStrandedByDrain` and
  `NoEntryStrandedStrict` hold.
  Both devices re-assert one entry in some behaviours, and no ping-pong
  follows.
- `BlockCarriers_drain_user3.cfg` (`reassert`, 3 devices, one entry, two user
  ops): two devices drain one entry. The exhaustive check does not finish,
  so it is in `SCHEDULED`. TLC simulation violates `NoEntryStrandedStrict`
  (`SIMULATED` in run.py: one worker, seed 1670, depth 60, a time limit; a
  simulation, not a complete search; no violation within the limit is a
  mismatch):
  two devices drain the entry into two different carriers, and the drain of
  device 3 wins the tie. The user of device 3 deletes the page with the
  carriers it knows, after it saw its own drain but not the concurrent one,
  so the entry is dead while the page stays live through the unseen
  carrier. The user saw the entry in the page they deleted, so no unseen
  content is lost. `NoEntryStrandedByDrain` excludes exactly this case (a
  delete of the winning carrier saw the winning op); the simulation finds no
  violation of it, which is partial evidence.

The spec has carriers without an ancestor; a delete of an ancestor of a
carrier is covered by the static example
`an_entry_drained_under_a_block_the_peer_deleted_unseen_is_rescued` only.

`LogicalParentIsUsers` holds at quiescence: the page of every entry is the
page the newest user op gave it. `UserMoveKept` and `DeletedEntryStaysDeleted`
are its two special cases. Between quiescent states an entry can be on an
older user's page for a while (with 3 devices, in the trash) until the owed
re-assert fires.

The properties of `today` and `fixed`: `OneCarrierAtQuiescence`,
`DeletedStaysDeleted`, `ReimportEmptyDelta`, `MergeFiringBound` and
`MergeStepTerminates`. `OneCarrierAtQuiescence` does not apply to the drain
designs. Each property that holds has a witness row in `run.py` that shows
its subject is reached.
