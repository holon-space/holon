# Petri-net layers: petri-net, petri-workflow, holon-net

*Target design, ruled. The executor is in `crates/petri-workflow/src/exec.rs`
today; the migration section below carves it into these layers. Ratified
semantics: [ADR 0032](../adr/0032-petri-net-execution-semantics.md) §8, §9.*

The engine has three layers, like UDP, TCP and HTTP:

| Layer | Crate | Knows |
|---|---|---|
| L0 | `petri-net` | an ordinary coloured Petri net |
| L1 | `petri-workflow` | workflow features: effects, retry, timers, undo, human tasks; nothing of Holon |
| L2 | `holon-net` | Holon: values, the Loro store, Holon names |

## Worked example: one effectful transition

An author writes one high-level transition:

```
FetchFeed
  consumes  Feed
  reads     Settings
  produces  Items
  body      Effectful(receiver = Keyed)
  retry     backoff, max 3 tries
```

L1 compiles it into L0 places and L0 transitions. L0 sees only these:

| L0 place | Holds |
|---|---|
| `Feed`, `Settings`, `Items` | the author's places |
| `Clock` | the current time, one token |
| `FetchFeed.Running` | the moved input token while the effect runs, with its attempt and read trace |

| L0 transition | Trigger | Consumes | Reads | Produces | Bind |
|---|---|---|---|---|---|
| `FetchFeed.take` | Auto | `Feed[s]` | `Settings[s]`, `Clock` | `FetchFeed.Running[s]`, `tries` (planned, not in the code) raised | the author's guard; `tries < 3` (planned, not in the code); no `next_try`, or `next_try` at or before `Clock` |
| `FetchFeed.record` | External | `FetchFeed.Running[s]` | | `Items[s]`, or the candidate place, or nothing (stale-record rule) | caller binding: attempt, outputs |
| `FetchFeed.fail` | External | `FetchFeed.Running[s]` | `Clock` | `Feed[s]` with the cause (planned, not in the code) and `next_try` | caller binding: attempt, cause (planned, not in the code) |
| `Tick` | External | `Clock` | | `Clock` with the new time | caller binding: `now`; guard: `now` is not older than `Clock` |

`FetchFeed.record` is an illustration. Whether the record is one L0
transition or three is open, see
[Record: one transition or three](#record-one-transition-or-three).

What happens:

1. A token arrives in `Feed[s]`. `FetchFeed.take` is enabled. It fires and
   moves the token into `FetchFeed.Running[s]`. It raises `tries` (planned, not in the code) in the
   token's header. The payload and its stamp do not change. A crash between
   the take and the failure therefore counts as a try.
2. `Feed[s]` is now empty, so `FetchFeed.take` is no longer enabled. The
   transition disables itself by firing. This is what the Level-dead law
   requires.
3. The L1 driver sees the new Running token and asks the host to run the
   effect.
4. The host reports the result. The driver fires `FetchFeed.record` or
   `FetchFeed.fail` with a binding that holds the result.
5. `FetchFeed.record` compares the stamps in the read trace with the current
   stamps of the authority rows. All equal: it produces `Items[s]`. Else the
   stale-record rule decides (ADR 0032 §9.2).
6. `FetchFeed.fail` returns the token to `Feed[s]` with the cause (planned, not in the code) and
   `next_try` (the time on `Clock` plus the backoff) in its header. Other
   consumers of `Feed` can take it. The guard of `FetchFeed.take` is false
   until `Clock` reaches `next_try`. The driver fires `Tick` at that time.
   When `tries` (planned, not in the code) reaches 3, the guard stays false.

L0 never reads a system clock, never sees an effect, a retry policy or a Holon name. It sees
places, tokens, arcs, binds and atomic firings.

## Goal and constraints

Goal:

- An ordinary Petri-net kernel behind a cargo-enforced crate boundary.
- Workflow features as a second layer, built on the kernel, independent of
  Holon.
- Holon as the outer layer.

Constraints:

- The executor behaves as today. The existing executor PBT is the oracle.
- Callers keep their imports from `holon-net`. `holon-net` is the single
  instantiation point of the generic layers.
- Latency SLO: p95 interaction to projection below 200 ms.
- No special cases in the firing loop (ADR 0032 NET-run.a).
- One expression language for guards.
- Fail loud. Parse at the boundary. No old code path after a refactor.

## The three layers

### L0 `petri-net`: an ordinary coloured Petri net

- **Tokens.** An opaque token type `T`, addressed by (place, key).
- **Place ids.** Generic. L0 does not name places.
- **Places.** A store trait with the disciplines Single (one token, kept),
  Register (one token, replaced), Fifo and Counted. A pool is a counted place.
- **Stamp.** Each token carries a stamp, and each row has a row stamp. The
  store trait owns the stamp type, so a replicated store can bring its own.
  Every store keeps two laws: equal row stamps mean equal row content
  (stamp-sound), and a token that moves out and back, with no other change
  of the row, gives the same row stamp (move-neutral). The in-memory store
  uses the list of the row's token stamps as the row stamp (rule L); an
  empty row is the empty list, a Counted row uses its count. The stamp of
  the head token alone is not a row stamp: an append to a Fifo row keeps the
  head and changes the content, so it breaks stamp-sound. The shadow-stamp
  spike shows this.
- **Arcs.** Consume, read, inhibit and produce, declared per transition.
- **Bind.** Guard and binding in one predicate. It reads through a view.
- **Footprint.** The view records every row it read, every row it found
  absent and every place it scanned. It also holds the output rows that can
  refuse: Single and Counted rows, and Fifo rows an index move lands in. `enabled` returns the footprint also for a disabled
  pair, because a change-driven scheduler must check that pair again when
  one of these rows changes. Reading an undeclared place is a refusal.
- **Fire.** Pure and atomic. It returns the outputs of one firing.
- **Outputs.** A new token, or `Moved { from, at: Index(i) | Back }`: a
  token that the firing consumed, with its stamp, put at position `i` or at
  the back of the row. `Index` is legal only on Fifo places and at most the
  row's length; a FIFO restore computes it from the write order. Ruled in
  [holon-work#1476](https://github.com/holon-space/holon-work/issues/1476#issuecomment-7205138440).
- **Triggers.** Auto and External. An external transition fires with a
  binding that the caller supplies; a manual transition is an external one.
- **No outside writes.** Every change from outside is a firing of an external
  transition. L0 has no put, take or revert API.
- **Firing rule: level semantics, interleaving.** Fire one enabled
  (transition, key) pair, then check again: highest priority over all auto
  transitions, then declaration order, then the transition's key order.
  No batched rounds. No per-place producer-priority rule. A firing bound
  turns a run that does not settle into an error.
- **Key order.** Ascending keys, or `ByHead(place)`: keys ordered by the
  arrival of the head token of an own-key consume of `place` (the host's
  `Kinds::arrival`, total and deterministic). A pool take serves the oldest
  waiter first this way.
- **Agenda (change-driven).** The firing rule looks only at candidate pairs.
  The store holds an agenda: a pair is pending until an evaluation finds it
  not enabled, then dead with the rows that evaluation read (present or
  absent, outputs that can refuse included) and the places it scanned. Every
  `Store::apply` marks the rows it changes; before the next pick, a changed
  row wakes its readers, the scanners of its place, and the pairs whose key
  it can make a candidate of. A bind is a pure function of its view, so a
  dead pair stays not enabled until a read row changes, and the pick equals
  a full scan. A write costs the binds of the pairs it can change, not of
  every pair. The full scan stays as the test oracle (testkit
  `agenda_laws`). An agenda of another net, or a fresh one (boot, crash,
  clone), makes every pair pending. Every store carries an agenda and marks
  every row it changes (store law touch-complete).
- **Analysis** (planned, not in the code). Structural analysis over the
  declared arcs: conflicts, cycles, the self-feed check (ADR 0032 §9.3).
- **Why-not.** Structural: which arc or bind blocks a pair.
- **Pull.** `Bound::plan(goal, key)` chains backward from a goal pair over
  the arcs and the marking and changes nothing. It returns the steps in
  firing order with the external steps as the frontier, or an `Unfillable`
  with the path: no producer (an environment place), a cycle, every producer
  failed, a marked inhibitor row, more needs of one row than its place holds,
  or a full output row. Each step puts one token into each produced place as
  the kernel stores it: a Single or Counted row at capacity refuses the step,
  a Register row is overwritten and gains no token. Binds are not evaluated;
  a producer fires at the needed row's key; a need takes one token; the first
  producer whose needs solve wins, in priority, then declaration order.
  Vision-PetriNetCoordination.md §2.
- **Not in L0:** time, effects, failure, retry, undo, answers, token classes,
  record fields, conditions.

### L1 `petri-workflow`: workflow nets, independent of Holon

- **Typed bookkeeping tokens.** `Token<V>` holds an `Envelope` header
  (`tries` per contribution id (planned, not in the code), `cause` (planned, not in the code), `next_try`) around a `Record<V>`
  payload. Today nothing sets `next_try`: the due time of a retry is a
  `<T>.RetryPending` token. The Running, Clock (planned, not in the code) and
  undo tokens are typed variants, never encoded into `V`.
- **The stamp covers the payload only.** A take raises `tries` (planned, not in the code) in the header
  and keeps the payload stamp, so the take is a move that changes no content
  and no version (ADR 0032 REV11-running.a) and still counts the try
  (ADR 0032 §9.1).
- **Time is a Clock place.** Timed transitions read it through read arcs.
  To L0 it is an ordinary place. The driver advances it by firing the
  external `Tick` transition with `now` in its binding, at the due times of
  its next-due index (a rebuildable cache). Built today is the next-due output
  (`Executor::next_due`), computed from the timers at each read; `Tick` is not
  built. The time rule is in
  [Principles.md](Principles.md#functional-core-imperative-shell).
- **Compiler.** Compiles each high-level transition into L0 places and L0
  transitions. Features it compiles:
  - effects with the receivers Keyed, StateProbe and None;
  - `<T>.Running` and attempts;
  - the record with the stale-record rule, by stamp;
  - candidate places;
  - facts;
  - retry: a definite failure returns the input to its place with `tries` (planned, not in the code),
    `cause` (planned, not in the code) and `next_try` (planned, not in the code) in the header; the
    retry guard compares `next_try` with the Clock place (planned, not in the code);
  - run timers and abandon timers, as guards over the Clock place (planned, not in the code);
  - failure and timeout ports;
  - the fail or restore of a take, which moves the old token back to its
    row:
    - when a newer token was written to the row while the take ran, a
      Single or Register row drops the old token;
    - a Fifo row moves the old token back with `Index`, at its write-order
      position;
    - the old token is also dropped when the newer token is now held by
      another take;
  - undo: UndoRow tokens and compiled inverse transitions;
  - human tasks as generic primitives: offer, witness,
    fire-if-witness-unchanged, expiry.
- **A take is an exclusivity lock.** A token that a take holds is hidden from
  every other transition. A reader that saw the hole of an open take may run
  its effect, but its commit waits until the take commits or fails. When the
  take fails and restores the token, the reader is stale and binds again.
  See [Reader isolation during a take](#reader-isolation-during-a-take).
  Ruled in
  [holon-work#1474](https://github.com/holon-space/holon-work/issues/1474#issuecomment-7212524683).
- **Typed place ids.** A user place, or (transition, role).
- **Decompile.** A first-class map from an L0 marking back to high-level
  state. The viewer, why-not and the differential test use it.
- **Driver.** Sans-IO. It turns Running tokens into effect requests. It fires
  the external transitions for results and answers, and `Tick` for time.
- **Also L1:** occurrence ids, conditions, derived places, token class
  semantics, the net file format, the loader, probes.
- The crate doc states that it does not check workflow-net soundness.

### What the executor keeps of its history

The executor uses memory for its open work, not for the firings of the past.
- **Closed.** An occurrence is closed when its settle is terminal (`Done`,
  `OverChangedInputs`, `Failed`) and no attempt of it runs or may still answer.
- **Dropped.** A closed occurrence loses its attempts. A closed minted
  occurrence also loses its entry. Caller and work entries stay.
- **Handed out.** The call that settles an occurrence returns the outcome, once,
  in `Quiesced::settled` or `Stepped::settled`. For a minted occurrence this is
  the only place that gives it.
- **Old ids.** `settled` of a dropped number is `UnknownOccurrence::Dropped`, a
  late result for a closed occurrence is `UnknownAttempt`, and a second fire of
  a caller id stays a `DuplicateOccurrence`.

The entries are at most: the open occurrences (running, held, parked), the
settled ones with an attempt that may still answer, and all caller and work
occurrences. Two parts of this grow with time:
- **Caller and work ids** stay for ever, with their answers and undos. A person
  fires them. A program that fires caller ids at commit rate needs a way to
  release an id first.
- **An attempt that never answers** keeps its occurrence. This also holds when a
  person resolves the parked occurrence: the entry goes with the late result,
  and stays if none comes.

`docs/Testing/ModelChecking/OccurrenceRetention.tla` models the rule.

### Reader isolation during a take

Worked example. `T0` takes the token `k` from `P0[s]` and runs an effect.
`T1` binds for `s` and reads `P0[s]`: empty, because the take hides `k`.
- `T1` records an edge "waits on `T0`'s take of `k`" (`waits_on` in
  `crates/petri-workflow/src/exec.rs`).
- `T1`'s effect may finish; its commit is held (`Executor::held()`) while the
  edge is open. `T1.Running[s]` stays, so `T1` does not fire again for `s`.
- `T0` commits: `k` leaves the net. `T1` read the row as it is now committed,
  so its read version moves along with the take's commit, unless another
  write moved the row meanwhile. The edge goes; `T1` commits.
- `T0` fails: `k` goes back. `T1` read a state that never committed, so it is
  stale (`stale_rows`) and its effect's outputs take the stale path: a fact
  of `T1` into a row that got its token back is withheld.

Rules:
- A reader commits only on rows as they are committed: the row's tokens plus
  the tokens that open takes hold from it. P1 in
  `crates/holon-net/tests/exec_support/` checks this against the model on
  every op of every executor PBT.
- A reader waits only where a failed take could put its token back into
  what the reader saw. A single-token row that moved since the take got a
  newer token (in the row, held by a later take, or already consumed), so
  the failed take drops its older token. One function decides this for the
  edge and for the restore (`Executor::superseded`). A FIFO row always
  waits.
- Held readers are released at the top of each quiesce round, never inside
  the commit or rollback of the take, so a record never nests in another.
- The edges are acyclic: a reader waits only on takes that started before
  its bind, and a held reader's own takes stay open for later readers.
- A reader that a write already made stale records stale at once and is
  never held: no take's outcome can make its read current again. A write
  that makes a held reader stale releases it to the stale path in the next
  quiesce round, with its edges and its `WaitsOnParkedTake` Condition.
- A failed take puts a FIFO token back at its place by token id, which grows
  with write order; the committed front of a FIFO row is the oldest token of
  the row and of the open takes that hold its tokens.
- A parked take (outcome unknown) has neither committed nor failed, so its
  readers wait until `resolve`, unless a write makes a reader stale first
  (see above). `Condition::WaitsOnParkedTake` discloses each such wait and
  goes away when the wait ends: at `resolve`, when a write releases the
  reader to the stale path, or when the reader settles or is dropped.
  `Verify` and `Drop` commit the take. `Retry` keeps the wait; a retried
  attempt that fails definitely parks the take again, because an earlier
  attempt may have taken effect.
- An ask reads the committed view (`Reader::committed`, through
  `Marking::committed_front`, which skips the held tokens that a take's marker
  records as superseded): a token
  an open take holds reads as still in its row. No take's outcome changes
  such a read, so it waits on nothing; an ask is never offered on a hole,
  and its `Answer` never waits.
- An asked work takes only the committed front its situation showed. While
  an open take holds that front (a FIFO row), the work waits; a parked
  holder is disclosed by `Condition::WaitsOnParkedTake` until `resolve`.
  Other FIFO consumers take the next token behind a held front.
- The `WaitsOnParkedTake` set is derived again at the end of each quiesce
  from both sources (held readers' edges, asked works on a parked front);
  no other code raises or removes it.

### L2 `holon-net`

- `V = holon_pattern::Value`.
- The Loro data-class store.
- The host functions of `Host<Value>`: the value encoder, text, probe
  facts and the answer codec.
- Holon names: `Answer.T`, `AskRow`, the `TypeHint` table, the `AskMeta`
  side table that `Asks::asks` reads.
- The uft lowering.
- The mapping from header fields to holon-expr fields, so guards read
  `tries` (planned, not in the code) and `cause` (planned, not in the code).
- The derived projection and its analyses, unchanged and separate from the
  executor.

## Feature to layer

| Feature today | L0 `petri-net` | L1 `petri-workflow` | L2 `holon-net` |
|---|---|---|---|
| place and subject names, tokens | yes, generic place id | typed place ids | Holon place names |
| row versions | one stamp per row, type owned by the store | stale-record rule by stamp | |
| capacity Single / Register / Fifo, pools | store disciplines, Counted | PoolFull condition | |
| arcs, priority, bind, trigger | yes | | |
| pure body | fire | | |
| effectful body, receiver, Running, attempts, OutcomeUnknown | | compiled to places | |
| facts, failure and timeout ports, retry, run timer, abandon | | compiled | |
| reader and read trace | footprint: rows, absent rows, place scans | field values, witness | |
| re-check of auto pairs | level semantics, interleaving, priority order, agenda | discloses declines of re-evaluated pairs | |
| round bound | firing bound, error | NoQuiescence condition | |
| write and retract from outside | external transitions | | |
| `step(now)`, `complete`, `resolve` | external transitions | driver | |
| time, timers, retry wait | none: the Clock place is an ordinary place | Clock place, `Tick`, next-due index, `next_try` guard (planned, not in the code) | |
| manual fire with occurrence id | External trigger | occurrence ids | |
| undo | | UndoRow tokens, inverse transitions, undo mark; UndoHeld as why-not | |
| answers, asks, expiry | | offer, witness, fire-if-witness-unchanged, expiry (a second transition with the negated bind) | `Answer.T`, `AskRow` |
| derived places, candidates | | yes | |
| token classes | | semantics | Loro data-class store |
| conditions | | yes | |
| why-not | structural | "in Running of T", UndoHeld | |
| deliberately wrong twins | with each rule | with each rule | with each rule |
| net file, loader, probes | | yes | |
| uft lowering | | | yes |
| conflict and cycle analysis | over declared arcs (planned, not in the code) | | over the projection |
| decompile to high-level state | | yes | |

## Durable state and laws

Durable-state rules:

- All durable state is marking.
- Every change is a firing of a declared transition.
- Everything else is a rebuildable cache: the waiter index, the next-due
  index, live attempts, the decompiled view.

Persistence:

- The compiled place layout is a persisted schema. A change to the compiler
  that changes the layout is a schema change.
- `<T>.Running` takes the class of its input, at most device
  (ADR 0032 REV11-running.a).
- The Clock place and timers are process class and monotonic
  (ADR 0032 §9.1).

Laws, checked as PBT invariants:

- **Level-dead.** At quiescence, no auto pair is enabled when checked again
  from scratch. So every auto transition disables itself by firing, and
  the L0 agenda equals level semantics.
- **Crash.** Drop the driver and every cache, rebuild from the marking: the
  observable run is the same. Today the executor PBTs check it with a shadow
  executor that crashes before every call; a drawn `Crash` action is planned.
  Of the fields of `Executor` (crates/petri-workflow/src/exec.rs), `net` is the
  definition, `tokens` the marking with the store's L0 agenda, and `kernel`
  the L0 net, a function of the definition and its places. `crash()` starts
  the agenda over, so no decision survives, and keeps the kernel;
  `with_twin` rebuilds the kernel. The other fields, except the test
  switches, are state outside the marking that later carve steps compile into
  tokens.
- **Witness.** The witness is a digest of the read trace. The host gives
  `NetDef` an encoder function from `V` to bytes, so `V` needs no `Eq + Hash`
  bound and no trait (Holon's `Value` holds floats and is only `PartialEq`).
  The law: two values that are `==` encode to the same bytes.

## Migration: an inside-out carve

Not a strangler rewrite. Each step keeps the existing executor PBT green and
adds the two laws as invariants.

1. Make today's executor generic over the token value `V` and move it to
   `petri-workflow`. Done: `crates/petri-workflow` holds the executor, the
   net file format, the loader and probes. The host passes a `Host<V>` of
   plain functions in `NetDef` (the value encoder, text in and out of `V`,
   the probe fact parser, and the answer codec with the keys of an answer
   token), and an ask is declared by its places and transition. `holon-net`
   keeps the faces at `V = Value`: type aliases, the host functions, the ask
   names and `AskMeta` side table, and the `Asks` surface of the UI and MCP.
   `petri-workflow` depends on no Holon crate: it owns the occurrence, answer
   and ask-hash ids, and `holon-transition-contract` re-exports them.
   Typed bookkeeping tokens follow in this step.
2. Carve the kernel under the executor into `petri-net`: marking, stores,
   arcs, atomic fire, level semantics with interleaving. Done:
   `petri-workflow` depends on `petri-net`. `Tokens` is a read facade over
   a `MemStore`, and every marking change is one atomic `Store::apply`
   (Single and Register rows are L0 Register rows; pools are Counted units
   with an L1 lent count). A take is an L0 transition that moves its inputs
   into `<T>.Running` (`Out::Moved`, stamps kept); a failed take moves them
   back, into a FIFO at its write-order index. The Running markers carry
   each held token's origin and supersession, and failure marks are tokens
   of `<T>.Mark`, so a bind reads only the marking. `quiesce` loops on
   `Bound::next_enabled()` and fires each pair through the L0 atomic fire;
   L1 keeps the occurrence, attempt and read trace. The stale check still
   compares the L1 version counter. The L0 agenda picks the next pair, and
   L1 discloses a declined bind only for the pairs L0 evaluated again.
3. Compile one feature at a time down to L0: timers, the effect lifecycle,
   retry, asks, undo. Each step is green on the existing executor PBT plus
   the Level-dead and Crash laws.

Removed by the carve: the special cases of today's quiesce loop that
ADR 0032 NET-run.a forbids or NET-level.a replaces.

- Answers are routed specially inside the quiesce loop.
- Pending undos are applied in each round.
- Firing runs in step rounds, with a per-place producer-priority rule.
  Removed in step 2.

## Evidence

Measured on today's executor, with its PBT:

- **Level-dead holds today.** A full re-check at every quiescence of the
  executor tests and the drawn-net PBTs finds no enabled auto pair. A planted
  fault in the timer due check makes the check fail, so the check has teeth.
- **Today's executor is already level for every pair that fired.** A firing
  touches `<T>.Running[s]`, which the transition watches, so a fired pair is
  always checked again. An auto transition that does not disable itself does
  not settle and is refused with NoQuiescence. The agenda is only an
  optimisation.
- **Interleaving needs no per-place producer-priority rule.** Under step
  rounds, two producers with an inhibitor on a common empty output both pass
  the check in one round and both fire. Under interleaving the first firing
  fills the output and the inhibitor blocks the second. So priority only
  orders firings.
- **The extra L0 firings fit.** Rounds per quiescence stay small (at most a
  few in both the executor PBT and the drawn nets). Three L0 firings per
  high-level firing stay far below the firing bound.

## Open questions

### A persisted `next_try` against a fresh process clock

The Clock place is process class, so it restarts with the process. A
`next_try` sits in the header of a token whose class is its input's class,
so it can persist. Open: how a persisted `next_try` is read against a fresh
process clock.

- (a) `next_try` holds wall-clock time, and `Tick` puts wall-clock time
  beside the monotonic time. Simple; a forward jump fires retries early, and
  the `Tick` guard refuses a backward jump, so a backward jump stops time until
  the wall clock catches up or the process restarts.
- (b) `next_try` holds (process epoch, monotonic time). A `next_try` from an
  older epoch counts as due, or is re-armed by one declared rule.
- (c) `next_try` holds the remaining wait, and the first take after a restart
  counts it from the fresh clock.

Recommendation: (b). Time stays monotonic inside an epoch, and the boundary
has one explicit rule.

### `tries` per token against attempts per run

Today `Run.attempts` per (transition, subject) is the only count; the count
bound reads it. The header holds no `tries` yet: a second counter that must
equal the first broke on every way a token is replaced or consumed while its
run is open. The retry step picks the unit of a retry.

Example: `T0` (Keyed) takes `x` from `P0[s]` and fails retryably; its run
stays open with 1 attempt and a backoff. `T1` consumes `x`. After the
backoff an outside write puts `y` with the same content into `P0[s]`. The due
retry timer lifted the failure mark and left the run of (`T0`, s) open.
`T0` takes `y`: attempt 2 of the run, but `y` has never been taken.

- (A) The token is the unit. A run ends when the token it counts on leaves
  the net; `y` is new input with 0 tries and fires at once, without the
  backoff. The bound reads the header.
- (B) The run is the unit. A token that joins an open run gets
  `tries = attempts - 1` at the take; the header copies the run, and the
  bound may read either.

Recommendation: open, for the retry step.

### Pool tokens

A pool token serves the runs of every subject. Open for the retry step:
does a failed run over a pool token retry, and with (A), does the pool
token count the tries of one subject's run?

### `notify(rows)` for Loro-backed stores

A Loro merge from another device changes rows outside any local firing.

- (a) The store reports the changed rows, and the driver fires an external
  merge transition for them. The durable-state rule holds.
- (b) The report only wakes pairs in the L0 agenda. The merge is not a
  firing, an exception to the rule.

Recommendation: (a). It keeps "every change is a firing" without an
exception.

### Record: one transition or three

- (a) Three L0 transitions with mutually exclusive binds: fresh, candidate,
  withheld.
- (b) One transition whose fire branches.

(a) gives a more precise structural why-not; (b) gives a smaller net.

### Outbox place

- (a) No outbox. The driver derives effect requests from Running tokens.
- (b) An outbox place that holds each effect request as a token.

Recommendation: (a), until a feature needs requests that no Running token
carries.

### holon-engine convergence

`holon-engine` (YAML nets, Rhai guards, WSJF ranking, what-if) could run on
L0: clone the marking and fire.

Recommendation: out of scope now.

### Projection analysis in L0

The conflict and cycle analysis of the derived projection lives in
`holon-net`; L0 gets its own structural analysis over declared arcs (planned,
not in the code).

- (a) Later, compile the projection to an L0 net and use L0's analysis.
- (b) Keep the two analyses separate.

Recommendation: decide after migration step 3, when L0's analysis exists.
