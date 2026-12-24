# ADR 0031 — Holon-native transition catalog, reified by macro

Date: 2026-08-09. Status: accepted (Martin, ratified 2026-08-08 as decision D7 of the
agent-op/revert design; this ADR is the in-repo record of that ratification).
Amended 2026-10-08 — guard 1; see
[Vision-PetriNetCoordination.md](../Architecture/Vision-PetriNetCoordination.md).
Amended 2026-12-01 — user operations as typed transitions (decisions UT1-UT7
below; design in [OPERATION_SURFACES.md](../Proposals/OPERATION_SURFACES.md)).
Companion to ADR 0024 (unified action execution — the PN transition vocabulary and the
dual-evaluated Pattern AST) and ADR 0030 (birth atomicity — whose Enforcement clause
names this machinery).
Direction: [Vision-PetriNetCoordination.md](../Architecture/Vision-PetriNetCoordination.md)
(direction, not a decision). A change to the catalog should move toward one
source that the planner, the dispatcher and the simulator all read, with each
transition's kind (pure or effectful) declared in it.

## Problem

A user-intent operation's knowledge is scattered. The trait method carries the
signature; the provider body carries the real semantics; an opaque precondition closure
carries the guard; hand-written descriptor literals carry the UI and boundary metadata;
and anything that must be *simulated* carries a second, hand-written declaration in a
`holon-engine` YAML net. Nothing ties them together, so a declaration that diverges from
what the provider actually does is misinformation with authority.

Two consequences are already paid for:

- **Guards are not data.** `OperationDescriptor::precondition` was
  `Option<Arc<Box<dyn Fn(&HashMap<String, Box<dyn Any>>) -> Result<bool, String>>>>`.
  A `dyn Fn` over `dyn Any` is not serializable, not inspectable, not simulatable, and
  not comparable — the type carried a manual `PartialEq` that skipped the field, a
  `Debug` impl that printed `"<closure>"`, and a serde skip. A closure cannot be loaded
  by a second consumer, so the differential oracle below is unreachable while it exists.
- **Shared predicates are single-sourced by value but hand-wired by call site.**
  `holon_core::block_op_catalog::page_under_non_page_prohibited` is documented as "the
  ONE shared predicate for every reparenting/re-tagging chokepoint", yet each chokepoint
  calls it by hand. One forgotten call site is a silent hole.

## Decision

**Adopt option (a): a Holon-native transition catalog, derived from the op definitions
by macro.** Arcs and guards are declared in Holon's own vocabulary, against the real op
pipeline, next to the trait method they describe. `holon-engine` remains what it is
today — the ranking / what-if simulator over the task layer — **fed FROM the native
catalog rather than being the catalog**.

Concretely: the declaration surface is the existing `#[operations_trait]` attribute
family (`#[affects]`, `#[placement]`, `#[menu_exposure]`, `#[boundary_behavior]`,
`#[require]` — note `target_scope` is hardcoded to `TargetScope::Block` in the macro, not
a parsed attribute), extended with guard and arc declarations. The macro's
output is a plain, serializable value on `OperationDescriptor`. One declaration, every
consumer derived. The guard and arc attributes are `#[require]`, `#[reads]`, `#[emits]`
and `#[marking_delta]`. Today an operation that no trait declares carries the same fields
in a hand-written descriptor, `holon_net::derive_net` compiles the catalog into the
derived net, and `holon-engine` does not read the catalog yet.

### Why option (b) was refused

Option (b) was: extend `holon-engine`'s flat net to carry inhibitor arcs, relational
attribute access and dynamic arc sets, and let that net be the catalog. It was refused
because all three additions are **structural** to the engine's `TokenState` / flat
attribute model, so (b) pays a large engine rewrite to obtain a declaration language
that is still further from the real op pipeline than Holon's own vocabulary is. The
three gaps the de-risking experiment hit are cheap in the native direction and expensive
in the engine direction: an inhibitor is a predicate over live state; ancestor-chain
reads are an accessor over the block tree; per-firing arc lists are data-dependent
arity. The engine's job — ranking and what-if over the task layer — does not improve by
becoming the system of record for op semantics.

A third shape (a declarative `ops.toml` + `build.rs` codegen) was considered and refused
for a different reason: it re-opens the exact drift this ADR exists to close. The
declaration would live in a different file from the method it describes, so signature
changes and declaration changes become separately reviewable, and a renamed method
becomes a runtime lookup miss instead of a compile error.

### The three standing unification guards

These are binding on every increment (they predate this ADR; it restates them so they
are enforceable in-repo):

1. **The Petri net coordinates Holon, also on the live dispatch path.** Today `holon-petri`
   ranks tasks, and some subsystems (file write-back, the device key) run their
   own nets in the `petri-workflow` executor. The dispatcher evaluates a declared
   guard with a SQL query. The net derived from the catalog does not guard, plan or
   run an operation on the live dispatch path. The direction is that a pull planner
   also runs at boot and pure transitions run inline, while effectful transitions
   always go through the normal dispatcher
   ([Vision-PetriNetCoordination.md](../Architecture/Vision-PetriNetCoordination.md)).
   Simulation works only on a copy and never writes the real state. A plan commits
   only when its transitions fire through the dispatcher. Guard evaluation stays a
   compiled predicate; accept stays semantic replay through the dispatcher. The
   planner, the dispatcher and the simulator read one catalog. The old rule no
   longer applies because more duties for the net make the mental model simpler
   and let Holon extend itself.
2. **The catalog is derived from op definitions, never hand-maintained in parallel.** A
   hand-maintained parallel catalog that can drift is the kill criterion for the whole
   design.
3. **Adoption is incremental.** Only ops that appear in scenarios or in an
   exhaustiveness set get declarations. A day-one total catalog is explicitly refused.

### The HARD dual-consumer requirement

**The catalog substrate must be loadable by BOTH the in-memory engine and the real
dispatcher.** One catalog, two consumers — otherwise the differential oracle compares a
declaration against itself and proves nothing. This is what forces the declaration to be
serializable data rather than a closure, and it is the reason the closure guard is
deleted rather than wrapped.

### Declarable-as-EXCLUDED

Effects below the declaration boundary are **declared as excluded, never omitted**. The
de-risking experiment surfaced exactly one undeclared write — `sort_key`, the
consolidator's order monopoly (Model.md invariant 2; invariant 3 already bans intents
from carrying order keys). "Not declared" and "deliberately below the boundary" must be
different states in the type system, so silence is a red and an explicit
`Excluded { reason }` is the only way to be quiet about a field.

This follows the house pattern already applied three times on `OperationDescriptor`
(`menu_exposure`, `boundary_behavior`, `target_scope`): a non-defaultable field with a
fail-closed variant plus an exhaustiveness certificate — never an `Option<T>` that
defaults to absent. For `menu_exposure`, UT2 below moves the fail-closed property to a
trait bound on parameter types and derives membership; the field goes away with it.

### The equality oracle is the standing truthfulness gate

Macro derivation satisfies unification guard (2) by construction for signatures and
preconditions. It cannot satisfy it for effects below the declaration boundary. So the
standing gate on catalog truthfulness is the **mutation-proven marking-equality oracle**
— for each declared op, every place that the real op writes is inside the declared
places, with a mutated declaration that omits a written place required to red. The law
is containment, not equality
(`crates/holon-integration-tests/tests/catalog_suite/arc_marking_equality.rs`): a
declaration is static, and one op can write different places for different parameters. Prose review is not the gate. The corollary is
operational: **do not expand the exhaustiveness set faster than the oracle covers it.**

### Scope of "transition"

Transitions are ADR 0024 PN transitions: semantic operations above the **intent
boundary**. Keystrokes, CRDT merge, fractional-index minting, projection, CDC, org
write-back and Sync/Ingest environment moves are below it and are never catalogued.
`split_block` the *op* is in; `TypeChars` the *gesture* is not.

## Guard language

Guards are the ADR 0024 dual-evaluated **Pattern AST** — not Rhai, not free-form SQL.
That AST is not future work: it exists in prod as `holon_api::pattern`, with a guard
string parser (`Guard::parse`), an in-memory `evaluate()` over an `InMemoryWorld`, a
`to_sql()` compiler against a projection-owned `SchemaAbstraction`, and a
mutation-proven in-memory ≡ SQL agreement PBT (`holon-advice/tests/pattern_agreement.rs`).
Its first consumer is already the ADR 0024 user rule block surface
(`holon-rules/src/lib.rs`, the `when:` guard string).

The catalog therefore does **not** introduce a guard AST. It adopts that one. Two
consequences follow and are binding:

- **No third predicate-ish type.** `holon_api::pattern`'s own doc records the committed
  convergence (`Pattern::Scalar(Predicate)`); adding a separate op-precondition AST
  beside it would re-create the duplication this ADR exists to remove.
- **The parser must be reachable from the macro.** `holon-api` depends on
  `holon-macros`, so `holon-macros` cannot depend on `holon-api`. Parsing a guard at
  macro-expansion time (below) requires the Pattern module to sit in a leaf crate that
  both depend on. That relocation is part of the increment that lands the retargeted
  `#[require]`, not a separate cleanup.

`to_sql()` is already built, so the catalog inherits SQL compilation rather than
deferring it. The subject set is NOT extended for op parameters: guards are
relational-only (P6=A, ruled below).

`holon-engine`'s own guards stay Rhai. User-authored YAML nets keep Rhai until a
separate ruling says otherwise; the catalog's guards are the Pattern AST, and the
engine loader translates. Unifying the two guard languages is NOT part of this ADR.

### Ruled: guard syntax is a string literal (P2)

Guard expressions are written as **string literals parsed by the Pattern parser at
macro-expansion time**, exactly as ADR 0024 already rules for user rule blocks ("rule
bodies are valid YAML, with guard expressions as strings parsed by the Pattern
parser"). A parse error is therefore a **compile error**, and built-in ops and user rule
blocks share ONE grammar instead of forking into two.

The known hazard is that rustfmt's `format_strings` mangles long string literals
containing escaped quotes, and a corrupted guard is worse than a broken build because it
may still parse and mean something else. Mitigation: guards compose by named
sub-pattern, and the parser **hard-errors on any guard literal over 80 characters**,
naming the composition escape hatch in the message. That is a lint, not a convention.

### Ruled: exhaustiveness scope is minimal and oracle-paced (P3)

The fail-closed exhaustiveness set contains only the ops named in the increment plan and
grows **one op at a time, together with the oracle coverage for that op, in the same
revision**. Ops outside the set legitimately carry the fail-closed variant. This is
unification guard (3) made operational and it is the mitigation for catalog
untruthfulness: the set may never outrun its oracle.

### Ruled: op-precondition guards are RELATIONAL-ONLY (P6=A)

`holon_pattern::pattern::Subject` is a block, the clock or a declared relation, and a
guard evaluates by iterating that relation and returning bindings — "enabled" means at
least one binding. An op precondition such as "this parameter is non-empty" iterates nothing and binds nothing.
The open question was whether the catalog's guards gain a parameter subject.

**They do not.** A guard is a predicate over the state the op touches; **parameter
validity belongs in the typed params and NEVER in a guard subject.** Two reasons:

- **The oracle stays total.** A parameter subject has no relation to iterate, so it has
  no meaning under `to_sql()`. It would have to be carved out of the mutation-proven
  in-memory ≡ SQL agreement PBT, and a grammar with a hole is a grammar whose oracle
  proves less than it appears to. Every leaf reachable from a guard string is dual
  evaluated, with no exceptions.
- **Typed params already own it.** `OperationParam` carries a `TypeHint`, and the
  parse-don't-validate rule makes the parameter's own type the place where "non-empty" /
  "in 1..=5" is enforced. Restating it in a guard would be a second, weaker,
  drift-prone copy of a constraint the type system can hold.

The consequence is concrete: the pre-existing `#[require]` fixtures were all
parameter-shaped (`!id.is_empty()`, `priority >= 1`) and are therefore illegal under
this ruling. They are rewritten as relational predicates
(`crates/holon-macros-test/src/lib.rs`).

The increment that lands the retarget adds exactly one leaf to serve the first real
relational need: `Pattern::Parent(Box<Pattern>)` — "the subject block HAS a parent and
that parent satisfies the inner pattern". It is existential, not implicative, so a
parentless block never matches and `parent(not has_tag("Page"))` means "has a
non-page parent" — precisely the shape `page_under_non_page_prohibited` needs, where a
root page is legal. It compiles to a 2-valued `EXISTS` correlated on `parent_id`, so it
stays sound under `Not`, and it is covered by the agreement PBT like every other leaf.

### Deferred-open: facet authority (P4)

Whether facet-level authority declarations (ADR 0030 D5 — "who owns this facet") fold
into this catalog is **deferred and still open**. ADR 0030 records it as an open
question and it is an architecture-level call, not a lane decision. Until it is ruled,
repair-by-re-derivation for file mirrors stays blocked exactly as ADR 0030 states.

## Enforcement

- `OperationDescriptor`'s guard field is non-defaultable and carries an explicit
  "declares no precondition" variant: that is a stated fact, not an absence.
- The guard is ordinary serializable data: it round-trips through serde, participates in
  `PartialEq` and prints in `Debug`. A serde round-trip test on the descriptor with its
  guard intact is the certificate that the dual-consumer requirement stays reachable.
- **The gate evaluates declared guards against the CURRENT world state** (ruling G1=A,
  2026-08-10) and refuses before the op fires. There is no overlay world, no post-image
  materialisation and no speculative provider call: the gate reads what is, and says no.
  A guard is evaluated SUBJECT-BOUND — "does THIS block satisfy the body", the op's `id`
  param — never `GuardResult::enabled()`, which means "some row satisfies this" and
  would admit an op on an unrelated block's binding.
- **Three call sites are declared EXCLUDED from the guard machinery**, because they judge
  a PROPOSED state that a current-state guard cannot express:
  - `crates/holon-core/src/traits.rs` (`BlockMovePrefetched::move_block_prefetched`) —
    evaluates the PROSPECTIVE parent of a move that has not happened yet;
  - `crates/holon/src/core/sql_operation_provider.rs` (the `add_tag` arm) and
  - `crates/holon-loro/src/loro_block_operations.rs` (the same `add_tag` chokepoint) —
    evaluate a PROSPECTIVE tag against the block's current parent.

  All three call `block_op_catalog::page_under_non_page_prohibited` and stay bespoke.
  Overlay-world evaluation is deferred until an oracle demands it. Each site carries a
  comment naming this exclusion.
- **The truth-table bridge is not an authorisation to swap.**
  `parent_guard_reproduces_the_chokepoint_truth_table`
  (`crates/holon-pattern/src/pattern.rs`) reproduces all six
  `(child_is_page, parent_is_page)` cases of `page_under_non_page_prohibited`,
  including the parentless case. It proves the two predicates agree **over a given
  topology** — it does NOT license replacing the chokepoints with the declared guard.
  Under the current topology the guard is trivially false for the very move the
  chokepoint exists to refuse, so the swap would delete the prohibition with no test
  turning red at the call site. The standing keystone invariant `no_page_under_non_page`
  is the net if the comments are ignored.
- Guard evaluation is a single generated gate at the one routing point, not codegen
  inside each provider. Totality is delivered by the provider's write transaction and
  its rollback (ADR 0030's own position: "total or refused" is delivered by the
  transaction, not by literal guard-before-write), so the guard is free to run before
  the provider — which also gives mode honesty for free: one evaluation, both write
  authorities.
- An advertised op with no catalog entry, and a catalog entry no provider advertises,
  should become **boot refusals**, not warnings — the regression guard for bug class I1
  (descriptors drifting between the two write authorities). This is FUTURE WORK, not the
  current state. `crates/holon/tests/block_op_catalog_parity.rs` asserts something
  narrower: that *catalog-owned bespoke* descriptors are byte-identical across the two
  providers. It does not assert "every advertised op has a catalog entry". Promoting it
  is blocked until the exhaustiveness set is substantially complete — the refusal would
  reject every op that declares no arcs.
- What this deliberately does NOT do: it does not prove a provider body opens a
  transaction, nor that no write escapes it. That obligation stays with ADR 0030's
  fault-injection PBT. A typestate firing token would make a forgotten guard a *compile*
  error rather than a *boot* error; it is recorded as the escalation path, not adopted,
  because it means threading a parameter through both providers' entire write surface.

## Consequences

- `PreconditionChecker` and every producer of it are deleted. Old and new do not
  coexist.
- ADR 0030's "until D7 lands" clauses become pointers to this ADR and to the increment
  that satisfies them.
- The keystone PBT is a third consumer and the host of the truthfulness oracle. Deriving
  the keystone's *enabledness* from the catalog is legitimate; deriving its *effects*
  from the catalog would trivialize the oracle and is refused.

## Out of scope

- Anything below the intent boundary; replacing the temporal-LIFO user undo stack;
  a day-one total catalog.
- Extending `holon-engine`'s flat net (refused option (b)); unifying its Rhai guards
  with the Pattern AST.
- User-authored rule blocks' authoring surface (they share the grammar, not the track).
- An op-name newtype/enum replacing the free-string op-name sites across frontends and
  keymaps — genuinely valuable, genuinely orthogonal.
- The scenario store / staging and external-twin overlays. This catalog unblocks them;
  it does not build them.

## Amendment 2026-08-18 — relation-scoped guards

A declared guard may name a relation other than `block` or `clock`, spelled
`relation.field` — the same vocabulary `#[reads]`/`#[emits]` use. Its predicate
vocabulary is column comparison (`==`, `!=`) combined with `and` / `or` / `not`;
`has_tag`, `block_exists` and `parent` remain block-only and are refused at parse
under a relation subject. A relation is nameable only if it is declared in
`holon_pattern::schema` AND carries a `RelationBinding` (the table and id column
a guard iterates), so a guard can never query a relation with no queryable
mirror.

A relation guard is dual-evaluated. `SqlGuardWorld` answers the dispatcher gate
by compiling the guard against the relation's table and binding the op's `id`.
`Guard::evaluate_row` answers the render layer from one row's values, with no
database: the row is what the render layer already holds. A column the row does
not carry is an error, never `false` — the two evaluators can only agree on a
row that carries the guard's columns.

Ruling G1=A is unchanged: the dispatcher gate is authoritative and refuses
before the op fires. Render-layer evaluation is ADVISORY — it withdraws an
affordance the gate would refuse. A disagreement between the two is a defect the
agreement oracle catches (`crates/holon-advice/tests/pattern_agreement.rs`),
never a security boundary.

## Amendment 2026-12-01 — user operations as typed transitions

Status: accepted (Martin, holon-work #1650, rulings OPSURF1, OPSURF5-OPSURF16 and,
for UT5, DELREC1650 of 2026-12-03; arc rules from the #1422 ruling of 2026-11-24). Not built: the sub-cards of #1650
implement it. Design and scenarios:
[OPERATION_SURFACES.md](../Proposals/OPERATION_SURFACES.md).

An operation without a hand-set `menu_exposure` mark is hidden: it stays
invisible until someone deliberately lists it. So a phone surface shows a
hand-picked list, and share operations are hidden. The parameter types cannot
replace the mark because the macro erases them to strings.

- **UT1 — membership is derived.** An operation is on a general surface (slash menu,
  action bar, radial menu, command palette, MCP) when it is a user action and every
  argument the context does not give can be entered there. A surface decides only
  order and density. "User action" is a declared closed set until the writer family
  exists (OPSURF14); usage counts for the order stay on the device (OPSURF13).
  `MenuExposure`, `SurfaceSet` and `NonMenuSurface` go away.
- **UT2 — ordinary types, entry kind on the type.** The macro keeps real parameter
  types (enums for closed sets, newtypes for domain values). Every parameter type
  implements one trait that names how a person enters it (block picker, choice, text,
  number, non-echo paste, CONFIRM for a plan type) or that only a gesture or the
  system gives it. A type without the trait does not compile: this is the
  fail-closed rule. The guard of the operation filters the candidates; the type gives
  only the renderer.
- **UT3 — context by role.** The operation's entity id is the subject. Other context
  roles are types of their own (`Placement`, `CursorOffset`, `Selection`). Every other
  parameter is asked for. A marked context place wins over an ask; the context may
  prefill an ask but never binds a value unseen. `ParamMapping` goes away. Share
  operations are block operations, so the focused block is their subject (OPSURF15).
  A `Placement` from the placement picker may cross a container boundary like a drop
  (ADR 0028 D1, OPSURF10). An operation with a plan keeps its subject parameter
  beside the plan (OPSURF16).
- **UT4 — consent covers a plan.** An operation with an effect from the UT5 consent
  list (`widens_audience`, `ends_shares`, `replaces_device_key`, `reveals_secret`) has a pure plan
  function that builds the plan from the other arguments; the plan holds no copy of
  the subject. The person confirms the plan; the method takes it as an ordinary
  parameter, re-plans inside its write transaction and returns `Err(Stale)` on a difference. `#[consent(…)]` is the
  conservative upper bound; widens-audience consent is the ADR 0028 D1 confirm. In the
  lowered transition consent is a handle token bound to the plan digest and the asking
  call, taken once, expiring, never built from data. A dylint refuses direct Rust calls
  of consent methods outside sync, undo, migration and tests.
  `TransitionDescriptor.irreversible` and `user_gesture_only_ops` go away.
- **UT5 — undo before confirm.** Block deletes write a delete record; undo removes
  it. The record holds the root, the blocks visible under the root when the person
  decided, and the actor; a block is dead only while a record covers it and it is
  still under that root, so the result does not depend on merge order and undo
  re-creates nothing. The rule is the same on every storage. Consent remains for
  effects that leave the device: audience growth (`widens_audience`), share
  revocation (`ends_shares`: an unshare, and the shares a deleted subtree ends),
  device-key replacement (`replaces_device_key`), and a secret result that leaves the
  device (`reveals_secret`: a share ticket, an exported key); a secret input needs no
  consent. Undo of a share is
  unshare plus the ADR 0028 D3 disclosure (OPSURF11). Ingest stays outside consent;
  the ADR 0028 crossing log and the directional-alignment oracle cover it (OPSURF12).
  `Secret<T>` is a redacted type and a handle in the net: never in token content, the
  marking, logs or an MCP read.
- **UT6 — the Rust type gives the arc kind.** `T` by value takes, `&mut T` holds
  (takes and puts back when the firing ends), `&T` reads, the returned or `Ok` value
  puts. A newtype or `#[place]` names the place when two places hold one type. The
  macro refuses `&T` of a handle, `Option<&mut T>` and `T -> Result<T, E>` of a
  handle; it accepts `Result<(), E>` with `&mut T`. A handle's value lives in a side
  table, its token is a marker; a guard dropped without commit moves a held handle to
  a derived `<place>.Poisoned` companion. Only handle places get one; a data token goes
  to a declared failure output. `Poisoned<T>` never appears in a signature: the net
  stays in the lowering.
- **UT7 — staged lowering.** Stage 1 needs no net: the derived descriptor feeds today's
  collectors. Stage 2 lowers the whole operation catalog after the L0 pull planner
  (#1653) and the move of the lowering macro into holon-macros / holon-net, gated by a
  release-build latency check. The fired transition runs through the existing
  dispatcher, which stays the only dynamic path (guard 1).
