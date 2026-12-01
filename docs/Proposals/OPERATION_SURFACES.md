# Operation surfaces: every user operation on every surface

Status: ruled design (holon-work #1650, rulings OPSURF1, OPSURF5-OPSURF9). Not built.
Implementation goes to the sub-cards of #1650. The decisions that change the
transition catalog are recorded in
[ADR 0031](../adr/0031-native-transition-catalog-and-macro-reification.md)
(amendment "User operations as typed transitions").

## Goal

- A user can start every user operation from every general surface: slash
  menu, action bar, radial menu, command palette, and agents through MCP.
- When the context does not give an argument, the surface asks for it with an
  input that fits the argument's type.
- Sharing is one instance of this rule, not a special case.
- Hiding an operation needs a reason that the code can see. "Nobody decided"
  is not a reason.

Constraints:
- Fail-closed stays: a new parameter type that no surface can fill is a
  compile error, never a silently hidden operation.
- No hand-kept parallel catalog (ADR 0031 guard 2).
- No hard-coded special cases; order on a surface is data the user can change.
- Parse, don't validate: closed sets are enums, domain values are newtypes.

## Current state (what this replaces)

- `MenuExposure` on every `OperationDescriptor` decides membership per surface
  (`Listed { SurfaceSet { slash_menu, action_bar } }`, `PickerBacked`,
  `NotListed { … }`). A missing mark is `NotListed(ProviderDefault)`: hidden
  everywhere (crates/holon-api/src/render_types.rs, `MenuExposure`;
  crates/holon-macros/src/operations_trait.rs).
- The mobile action bar shows only ops marked `action_bar`
  (crates/holon-frontend/src/value_fns/ops_of.rs).
- Three separate collectors fill missing arguments: the slash-menu entity
  search (crates/holon-frontend/src/command_provider.rs), the GPUI
  `ParamCollector` (crates/holon-frontend/src/param_collection.rs), and the
  Flutter gesture param providers ([GESTURE_PARAM_PROVIDERS.md](GESTURE_PARAM_PROVIDERS.md)).
- The context fills parameters by NAME (`ParamMapping { from, provides }`,
  crates/holon-api/src/render_types.rs; `find_operations` in
  crates/holon-core/src/traits.rs).
- The macro erases `String`, `Value`, `DateTime` and `StorageEntity` into
  `TypeHint::String`, so a closed set such as the share `retention`
  ("full" / "none") cannot offer its choices.
- Share operations are hidden; the desktop reaches them through hand-made UI
  (frontends/gpui/src/share_ui.rs).
- Irreversible deletes are on the slash menu without a confirm step.
- Irreversibility is known only after the run (`UndoAction::DeclaredIrreversible`
  in the result, crates/holon-core/src/traits.rs).

A source-level classification of the whole catalog refuted the first idea
"membership is derivable from parameter types alone": with erased types, a
type-only rule admits internal, gesture-only and effectful ops alike.

## Model

One sentence: **a user operation is a typed transition; the type of a
parameter says how a person enters it, the role of a parameter says whether
the context gives it, and a surface shows what is left to ask.**

### 1. Membership (OPSURF1)

An operation is on a general surface when both hold:
- it is a user action (sync steps, internal planner steps and test ops are not;
  a declared closed set for now);
- every argument the context does not give can be entered on this surface.

A surface decides only ORDER and DENSITY (section 6), never membership.

### 2. Ordinary types (OPSURF5)

Parameters and results are ordinary domain types. Tests call the methods
directly. The Petri net appears only in the lowered transition that the macro
emits beside the method, never in the signature.

```rust
#[consent(irreversible, "Children cannot be restored")]
async fn delete_subtree(&self, plan: DeletePlan) -> Result<OperationResult>;
async fn move_block(&self, id: BlockId, to: Placement) -> Result<OperationResult>;
async fn share_subtree(&self, id: BlockId, retention: Retention) -> Result<Secret<ShareTicket>>;
async fn accept_shared_subtree(&self, parent: BlockId, ticket: Secret<ShareTicket>) -> Result<OperationResult>;
async fn rename(&self, id: BlockId, title: String) -> Result<OperationResult>;
```

### 3. The type says how a value is entered (OPSURF5)

Every parameter type implements one trait that names its ENTRY KIND, once per
type:

| Type | Entry kind |
|---|---|
| `BlockId` | block picker |
| an enum (`Retention`, task state, …) | choice |
| `String` | text field |
| a number | number field |
| `Secret<T>` | paste field that does not echo |
| `Placement { parent, after }` | placement picker ("drop by search") or a drop gesture |
| `CursorOffset` | none: only a gesture gives it |
| a system-only type | none: only the system gives it |

A type without the trait does not compile. This is the fail-closed rule, held
by a trait bound instead of a list.

The type gives the RENDERER, not the candidates. The candidate filter (for
example "a move target is not inside the moved subtree") is the operation's
guard, evaluated per candidate.

### 4. The role says whether the context gives it (OPSURF5)

- The operation's entity id is the SUBJECT: the focused block, the selected
  row.
- The few other context roles are types of their own because they are other
  concepts: `Placement` (from a drop), `CursorOffset` (from the caret),
  `Selection` (from a multi-select).
- Every other parameter is asked for.
- When several sources can fill a parameter, a marked context place wins over
  the ask. The context may PREFILL an ask (the focused block as the suggested
  parent, the clipboard as the suggested ticket), but it never binds a value
  the person did not see.
- This replaces the name-based `ParamMapping`.

### 5. Effects (OPSURF5, OPSURF6, OPSURF7)

- **Consent covers a plan.** An operation that may lose data the device cannot
  restore, or that widens an audience, has a pure plan function (for example
  `plan_delete(subject) -> DeletePlan`). The plan lists what is lost and who
  gains access. The person confirms the plan. The method takes the plan as an
  ordinary parameter, computes it again inside its write transaction, and
  returns `Err(Stale)` if it differs.
- **The `#[consent(…)]` attribute is the conservative upper bound** ("this
  operation may need consent"), in the same way as
  `BoundaryBehavior::Crossing { widens_audience }`. The plan decides whether it
  needs consent now. Widens-audience consent IS the ADR 0028 D1 confirm path,
  not a second mechanism.
- **Consent is a handle token in the lowered transition.** It is bound to the
  plan digest and to the asking call, it expires, it is taken once, and it is
  never built from data: an agent cannot send `consent: true`.
- **Rust callers** of a consent method are guarded by a dylint
  (archlint/dylint): a direct call outside the allowed callers (sync, undo,
  migration, tests) is refused. A catalog PBT checks that every operation that
  returns `DeclaredIrreversible` declares consent.
- **Prefer undo over confirm** (OPSURF7). Block deletes become reversible
  (a subtree inverse with ids and order, or a trash). Consent then remains only
  for effects that leave the device: audience growth, secrets, device-key
  replacement, and the share revocation inside a deleted subtree.
- **Secrets.** `Secret<T>` is a redacted wrapper and a handle in the net. A
  secret result never enters token content, the marking, logs or an MCP read.
  The surface copies it and shows the warning. A secret input is a paste field
  that does not echo.
- **Audit.** Each consent event (who, which plan digest, when) is recorded as
  an event. The handle itself is never recorded.

### 6. Order and density (OPSURF8)

- Default order: the nearest `TargetScope` first (Block, then Page, then
  Global), then usage frequency on this device.
- The user can pin and reorder; the order is stored as data.
- The end of a small surface (phone action bar, radial menu) opens the full
  command palette, so every operation stays reachable.

### 7. One ask model, many renderers

- The slash menu, action bar, radial menu, command palette and MCP render the
  same asks. The three collectors become renderers of one model (the #167
  `AskDecl` / `AnswerCall` / `parse_input` shape, parse at the boundary).
- A failed run puts the given answers into a refused place with the cause; the
  surface shows the error and offers "retry with these answers".
- The descriptor is derived by the macro: entry kinds, roles and consent kinds.
  `MenuExposure`, `SurfaceSet`, `TransitionDescriptor.irreversible`,
  `user_gesture_only_ops` and the hand-made share UI go away.

### 8. The Petri-net reading

- A surface is a CONTEXT MARKING: places for subject, page, view, selection,
  and (only on a gesture) cursor and drop target.
- Starting an operation sets the goal "this transition fired for this
  subject". Pull plans backward: marked context places are solved; an unmarked
  argument place has an ask producer, which lands on the FRONTIER; the
  surface renders the frontier. A place no producer on this surface can fill is
  `Unfillable`, so the operation is not offered there.
- Membership (section 1) is then a computed fact: pull, in this surface's
  marking, gives a frontier of asks this surface can render.
- Arc kinds follow the Rust type (ADR 0031 amendment): `T` takes, `&mut T`
  holds, `&T` reads, the result puts. Handles live in a side table; data lives
  in token content.

## Stages (OPSURF9)

- **Stage 1, no net.** Real parameter types, the entry-kind trait, role
  types, the derived descriptor, plan functions and consent through one shared
  function that today's collectors call. The dispatcher refuses capability
  arguments in its parameter map. Agents cannot run consent operations until
  stage 2.
- **Stage 2, the net.** After the L0 pull planner (#1653) and the move of the
  lowering macro into holon-macros / holon-net: lower the whole operation
  catalog, gated by a release-build latency check on one context-only
  operation (p95 interaction to projection-visible below 200 ms). The fired
  transition runs through the existing dispatcher (undo stack, crossing log,
  origin, sync); the dispatcher stays the only dynamic path. Agent asks route
  to a person. This gives why-not for disabled operations, long-lived asks with
  retraction, and audit from the firing history.

## Scenarios

| Scenario (who does what, where) | Works / breaks | Why | Rule or question |
|---|---|---|---|
| Phone: share the focused block | works | subject = focused block; `retention` is an enum → choice; widens audience → plan + D1 confirm; `Secret<ShareTicket>` → copy + warning | section 5 |
| Phone: accept a share under the focused block | works once the Android clipboard exists (#11) | `parent` = subject; `ticket` = paste field prefilled from the clipboard, shown before use | section 4 |
| Desktop slash menu: delete a subtree | works | reversible delete → no confirm; a share inside the subtree → plan + consent for the revocation | OPSURF7 |
| Move a block far away without dragging | works | `Placement` from the placement picker instead of a drop | open question 1 (ADR 0028 D1 wording) |
| Sync: a remote delete or move arrives | outside consent | devices sync effects, not operations; consent guards local intent only | stated limit |
| Two devices: confirm "delete A (3 children)", sync adds 40 children | works | the run re-plans and returns `Stale`; the person sees a fresh plan | OPSURF6 |
| Agent asks to delete, the person approves, the agent never calls | works | consent is bound to the asking call and expires | OPSURF6 |
| Delete 50 selected blocks | works | one plan over the `Selection`, one consent | OPSURF6 |
| Undo a share | partly | the ticket already left the device; undo says "the ticket stays valid" and offers unshare | open question 2 |
| Redo a consented operation | works | redo asks again; consent is taken once | section 5 |
| The subject is deleted (by sync) while an ask is open | works in stage 2 | the ask retracts; an unconsumed consent is dropped | stage 2 |
| Schema change: a new parameter type | refused at compile time until it has an entry kind | trait bound | section 3 |
| App versions differ between two devices | works | operations do not sync; the device that runs the operation builds the preview and mints the consent, never the agent | section 5 |
| Org file import into a shared subtree | outside consent | ingest is another writer; covered by the ADR 0028 crossing rules, not by consent | open question 3 |
| Agent via MCP calls an operation with a missing argument | stage 1: refused with the list of asks; stage 2: ask routed to a person | one ask model | section 7 |
| Keyboard shortcut for an operation | works | a gesture binds context places; the same transition | section 8 |
| Query / search over operations (command palette) | works | the derived descriptor carries name, entry kinds and roles | section 7 |
| Internal sync step | not offered | system-only source → `Unfillable` on every surface | section 3 |

## Every instance of the old rule (keep, derive, delete)

- `#[menu_exposure(...)]` marks in crates/holon-core/src/traits.rs and the
  macro sites (crates/holon-macros/src/attr_parser.rs, lib.rs,
  operations_trait.rs): DELETE after stage 1; membership is derived.
- `MenuExposure`, `SurfaceSet`, `NonMenuSurface` in
  crates/holon-api/src/render_types.rs: DELETE; their fail-closed property
  moves to the entry-kind trait bound.
- Hand-built `SurfaceSet` literals in tests (crates/holon-core/src/type_write_rule.rs,
  crates/holon-frontend/src/command_provider.rs, focus_path.rs, input_trigger.rs):
  DELETE with the type.
- The action-bar filter in crates/holon-frontend/src/value_fns/ops_of.rs:
  DERIVE from membership plus the order rule.
- `ParamMapping`: DELETE; role types replace it.
- `TransitionDescriptor.irreversible` and `user_gesture_only_ops`: DELETE;
  consent plans and gesture-only types replace them.
- frontends/gpui/src/share_ui.rs: DELETE; the general surfaces render share.
- `ParamCollector`, the slash-menu param phase, the Flutter param providers:
  KEEP as renderers of the one ask model.
- `BoundaryBehavior`: KEEP; widens-audience consent reads it.
- `TargetScope`: KEEP; it is the first sort key.

## Open questions

1. **Placement picker vs ADR 0028 D1.** D1 says crossings happen via
   drag-and-drop only. A placement picker is an equally deliberate choice.
   - (a) Amend D1 to "a deliberate placement: a drop or the placement picker",
     with the same confirm for a new audience. Recommended.
   - (b) The placement picker refuses targets in another container.
2. **Undo of a share.** A bearer ticket cannot be taken back.
   - (a) Undo of share is unshare (revoke) plus the D3 disclosure. Recommended.
   - (b) Share is not undoable; the undo stack shows why.
3. **Org import into a shared subtree.** Ingest writes without consent.
   - (a) Ingest stays outside consent; the ADR 0028 crossing log and the
     directional-alignment oracle cover it. Recommended.
   - (b) Ingest that would widen an audience is held until a person confirms.
4. **Usage counts for the order rule.** Per device only, or synced?
   - (a) Per device: phone and desktop habits differ. Recommended.
   - (b) Synced.
5. **"Is a user action" from the writer capability.** The writer family
   (ingest, device sync, UI/MCP, migration) could make this derived too. It
   needs the UI writer's granularity first.
6. **Share operations on the `tree` entity.** Resolve them on the focused
   block like other block operations, so the subject rule applies.

## Experiments before implementation

- A stateful two-peer PBT with one shared subtree. Oracles: the audience set
  per block, and the set of blocks undo cannot restore. Property: every
  transition that grows an audience or loses a block comes from an operation
  that declares consent, and a person saw the lost or exposed blocks. Include
  move and indent into the shared subtree, org ingest, and the race between an
  automatic consent and a concurrent add of children.
- A spike: can Loro revive a deleted subtree with its ids and order (the cheap
  path to a reversible delete)?
- Stage 2 gate: the release-build latency of one context-only operation
  through the lowered transition.
