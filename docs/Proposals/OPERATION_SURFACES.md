# Operation surfaces: every user operation on every surface

Status: ruled design (holon-work #1650, rulings OPSURF1, OPSURF5-OPSURF16,
DELREC1650, BASEDON1650). Not built.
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

- A hand-set `MenuExposure` mark on every `OperationDescriptor` decides which
  surface shows an operation: `Listed { SurfaceSet { slash_menu, action_bar } }`,
  `PickerBacked` or `NotListed { … }`. An operation without a mark is
  `NotListed(ProviderDefault)`: it is hidden on every surface.
- The mobile action bar shows only the operations marked `action_bar`.
- Two separate collectors fill missing arguments: the slash-menu entity
  search and the GPUI `ParamCollector`. The Flutter gesture param providers of
  [GESTURE_PARAM_PROVIDERS.md](GESTURE_PARAM_PROVIDERS.md) are not in this
  repository.
- The context fills parameters by NAME (`ParamMapping { from, provides }`,
  read by `find_operations`).
- The macro erases `String`, `Value`, `DateTime` and `StorageEntity` into
  `TypeHint::String`, so a closed set such as the share `retention` cannot
  offer its choices. The parser accepts only "none" today; it refuses "full"
  and "since", while the enum `HistoryRetention` still has `Full`, `Since` and
  `None`.
- Share operations are hidden because they carry no mark; the desktop reaches
  them through a hand-made share UI.
- Irreversible deletes are on the slash menu without a confirm step.
- Irreversibility is known only after the run (`UndoAction::DeclaredIrreversible`
  in the result).

## Model

One sentence: **a user operation is a typed transition; the type of a
parameter says how a person enters it, the role of a parameter says whether
the context gives it, and a surface shows what is left to ask.**

### 1. Membership (OPSURF1)

An operation is on a general surface when both hold:
- it is a user action (sync steps, internal planner steps and test ops are not;
  a declared closed set until the writer family exists, OPSURF14);
- every argument the context does not give can be entered on this surface.

Parameter types alone cannot decide membership: the internal CRUD operations
(marked `internal()`) take the same parameter types as user operations. So the first
condition is needed.

A surface decides only ORDER and DENSITY (section 6), never membership.

### 2. Ordinary types (OPSURF5)

Parameters and results are ordinary domain types. Tests call the methods
directly. The Petri net appears only in the lowered transition that the macro
emits beside the method, never in the signature. The delete is reversible
(OPSURF7): it writes a delete record, and undo removes it (DELREC1650); its
consent covers only the shares the delete ends. An operation
with a plan keeps its subject parameter beside the plan (OPSURF16).

```rust
#[consent(ends_shares, "Shares inside the subtree end for their recipients")]
async fn delete_subtree(&self, id: BlockId, plan: DeletePlan) -> Result<OperationResult>;
async fn move_block(&self, id: BlockId, to: Placement) -> Result<OperationResult>;
#[consent(widens_audience, "The recipient sees the subtree")]
#[consent(reveals_secret, "Anyone with the ticket can join the share")]
async fn share_subtree(&self, id: BlockId, retention: Retention, plan: SharePlan) -> Result<Secret<ShareTicket>>;
#[consent(ends_shares, "The recipients lose access to the subtree")]
async fn unshare(&self, id: BlockId, plan: UnsharePlan) -> Result<OperationResult>;
#[consent(replaces_device_key, "Peers must accept the new device key")]
async fn replace_device_key(&self, device: DeviceId, plan: DeviceKeyPlan) -> Result<OperationResult>;
async fn accept_shared_subtree(&self, parent: BlockId, ticket: Secret<ShareTicket>) -> Result<OperationResult>;
async fn rename(&self, id: BlockId, title: String) -> Result<OperationResult>;
```

### 3. The type says how a value is entered (OPSURF5)

Every parameter type implements one trait that names its ENTRY KIND, once per
type:

| Type | Entry kind |
|---|---|
| `BlockId` | block picker |
| an enum (the proposed `Retention` with only the values the parser accepts, task state, …) | choice |
| `String` | text field |
| a number | number field |
| `Secret<T>` | paste field that does not echo |
| `Placement { parent, after }` | placement picker ("drop by search") or a drop gesture |
| `CursorOffset` | none: only a gesture gives it |
| a system-only type | none: only the system gives it |
| a plan type (`DeletePlan`, `SharePlan`, `UnsharePlan`, `DeviceKeyPlan`) | CONFIRM: the operation's plan function builds the plan from the other arguments, the surface shows it, the person confirms it |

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

- **Consent covers a plan.** An operation with an effect from the consent
  list under "Prefer undo over confirm" (`widens_audience`, `ends_shares`,
  `replaces_device_key`, `reveals_secret`) has a pure plan function (for example
  `plan_delete(id) -> DeletePlan`). The plan lists the effects the person
  consents to: who gains access, which shares end, which device key changes,
  which secret leaves the device; it holds no copy of the subject (OPSURF16). The person confirms the plan.
  The method takes the plan as an ordinary parameter, computes it again inside
  its write transaction, and returns `Err(Stale)` if it differs.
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
  migration, tests) is refused. A catalog PBT checks that every operation
  with an effect from the consent list declares its consent kind. A local
  effect that undo cannot restore gets no consent (OPSURF7): it is a gap to
  close with an inverse, as the delete record closes it for block deletes.
- **Prefer undo over confirm** (OPSURF7). A block delete is reversible because
  it writes a delete record and undo removes that record (see "The delete
  record" below). Consent then remains only
  for effects that leave the device: audience growth (`widens_audience`),
  share revocation (`ends_shares`: an unshare, and the shares a deleted subtree
  ends), device-key replacement (`replaces_device_key`), and a secret result that
  leaves the device (`reveals_secret`: a share ticket, an exported key). A
  secret input needs no consent.
- **Secrets.** `Secret<T>` is a redacted wrapper and a handle in the net. A
  secret result never enters token content, the marking, logs or an MCP read.
  After the `reveals_secret` consent, the surface copies it and shows the
  warning. A secret input is a paste field
  that does not echo.
- **Audit.** Each consent event (who, which plan digest, when) is recorded as
  an event. The handle itself is never recorded.
- **The delete record** (DELREC1650). The ruled model:
  - A delete writes a delete record: the root, the ids of the blocks alive
    under the root when the person decided, the actor.
  - A block is deleted only if a record covers it AND it is still under that
    root.
  - A block that arrives later stays alive; it is shown as kept from the
    deleted root, with a notice to both persons.
  - Undo removes only its own record. The block ids stay; nothing is
    re-created.
  - Plain block ids: the same rule on Loro, Turso and Org files. Holon does
    not use Loro's own tree delete for blocks.
  - "Alive under the root when the person decided" means visible in the
    record's basis: under the root AND not dead there. A block that was
    already dead in the basis is not covered, so the undo of an older delete
    is never swallowed by a later delete of an ancestor (the model check
    found this; see "Experiments").
  - Deadness is derived from the records and the tree now. The result does
    not depend on the order in which a delete and a concurrent move merge.
- **The basis of an operation is an Observation** (BASEDON1650).
  - `based_on` on an Operation is a storage-neutral Observation: the id set
    plus one content hash per block, with a subtree hash as the fast
    nothing-changed check.
  - Growth: ask again. Shrink (blocks moved out): apply and report. Edited
    text in a seen block: ask again.
  - Each storage implements the Version behind one trait; Loro may use its
    frontier.
  - Plan stays a separate type for consent effects (OPSURF16 unchanged): the
    Observation records what the person saw; the plan lists the effects the
    person consents to.

### 6. Order and density (OPSURF8)

- Default order: the nearest `TargetScope` first (Block, then Page, then
  Global), then usage frequency on this device. Counts stay on the device;
  pins sync (OPSURF13).
- The user can pin and reorder; the order is stored as data.
- The end of a small surface (phone action bar, radial menu) opens the full
  command palette, so every operation stays reachable.

### 7. One ask model, many renderers

- The slash menu, action bar, radial menu, command palette and MCP render the
  same asks. The two collectors become renderers of one model (the #167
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
| Phone: share the focused block | works | subject = focused block; `retention` is an enum → choice; widens audience → plan + D1 confirm; `Secret<ShareTicket>` → `reveals_secret` consent, copy + warning | section 5 |
| Phone: accept a share under the focused block | works once the Android clipboard exists (#11) | `parent` = subject; `ticket` = paste field prefilled from the clipboard, shown before use | section 4 |
| Desktop slash menu: delete a subtree | works | the delete writes a delete record and undo removes it → no confirm; a share inside the subtree → plan + consent for the revocation | OPSURF7, DELREC1650 |
| Move a block far away without dragging | works | `Placement` from the placement picker instead of a drop | OPSURF10: a placement picker crossing is deliberate; a new audience gets the D1 confirm |
| Sync: a remote delete or move arrives | outside consent; the delete record decides deadness | devices sync effects, not operations; consent guards local intent only; a block is dead only if a record covers it and it is still under that root, in any merge order | stated limit, DELREC1650 |
| Two devices: confirm "delete A, which ends the share of B", sync adds a second share inside A | works | the run re-plans and returns `Stale`; the person sees a fresh plan | OPSURF6, OPSURF7 |
| Agent asks to unshare, the person approves, the agent never calls | works | consent is bound to the asking call and expires | OPSURF6 |
| Delete 50 selected blocks | works | the delete writes delete records for the selected blocks and undo removes them → no confirm; if the selection holds shares, one plan over the `Selection` and one consent for the shares it ends | OPSURF6, OPSURF7, DELREC1650 |
| A collaborator moves X into A after my delete of A was saved | works | X is not in my record, so X stays alive; it is shown as kept from the deleted A, with a notice to both persons | DELREC1650; display and notice: open questions |
| A block is moved out of A before my delete of A merges | works | the block is no longer under A, so it stays alive (DELREC1650 record rule); the delete applies to the rest. Whether and where this shrink is reported after the save is open: see the notice-channel open question | DELREC1650 |
| I undo my delete of A; a second person also deleted the same blocks | works | undo removes only my record; their record stays in force, so the blocks they covered stay dead | DELREC1650 |
| The same delete on Turso and on Org files | works | plain block ids: the same record rule on Loro, Turso and Org files | DELREC1650; record place per storage: open question |
| Undo a share | works | undo is unshare (revoke) with the D3 disclosure: the recipient keeps what it already received | OPSURF11 |
| Redo a consented operation | works | redo asks again; consent is taken once | section 5 |
| The subject is deleted (by sync) while an ask is open | works in stage 2 | the ask retracts; an unconsumed consent is dropped | stage 2 |
| Schema change: a new parameter type | refused at compile time until it has an entry kind | trait bound | section 3 |
| App versions differ between two devices | works | operations do not sync; the device that runs the operation builds the preview and mints the consent, never the agent | section 5 |
| Org file import into a shared subtree | outside consent | ingest is another writer; covered by the ADR 0028 crossing log and the directional-alignment oracle, not by consent | OPSURF12 |
| Agent via MCP calls an operation with a missing argument | stage 1: refused with the list of asks; stage 2: ask routed to a person | one ask model | section 7 |
| Keyboard shortcut for an operation | works | a gesture binds context places; the same transition | section 8 |
| Query / search over operations (command palette) | works | the derived descriptor carries name, entry kinds and roles | section 7 |
| Internal sync step | not offered | system-only source → `Unfillable` on every surface | section 3 |

## Mechanisms this design removes and keeps

The design removes `MenuExposure`, `SurfaceSet`, `NonMenuSurface`,
`ParamMapping`, the hand-made share UI, `TransitionDescriptor.irreversible` and
`user_gesture_only_ops`: derived membership, role types, consent plans and
gesture-only types replace them. It keeps `BoundaryBehavior` (widens-audience
consent reads it), `TargetScope` (the first sort key), and the existing
collectors and op buttons as renderers of the one ask model. The
implementation sub-issues #1656, #1657, #1658, #1659, #1660 and #1661 in
holon-space/holon-work find the instances in the code.

- The `#[menu_exposure(...)]` marks go after stage 1.
- Hand-built production descriptors become macro-declared operations: the
  navigation operations go back, go forward and go home, `cycle_task_state`,
  `convert_block_to_page` and the CRUD `delete`. Their membership is derived
  (UT1), and role types replace their hand bindings (UT3). For
  `convert_block_to_page`, the subject rule replaces the hand mapping from `id`
  to `target`.
- The `region` of the navigation bar operations becomes a context role of the
  bar.
- The action-bar filter is derived from membership plus the order rule
  (section 6).
- Tests that build a `SurfaceSet` literal build their descriptor through the
  derived path.
- The share-UI deletion removes only share UI: share and accept start from the
  general surfaces (OPSURF15), and the tests of the share and accept dispatch
  go with it. Toasts, banners, undo and redo, and the settings and theme UI
  are app-wide and stay. `ShareUiState` and `render_overlays` lose only their
  share part.
- The device-key bar can become the confirm surface of `replaces_device_key`.
- The Flutter param providers follow the same rule where a Flutter frontend
  exists.

## Rulings

- **OPSURF10 — placement picker.** A deliberate placement (a drop or the
  placement picker) may cross a container boundary; a crossing that adds a new
  audience gets the ADR 0028 D1 confirm.
- **OPSURF11 — undo of a share.** Undo is unshare (revoke) plus the ADR 0028 D3
  disclosure: the recipient keeps what it already received. The revocation
  leaves the device, so it needs consent like any revoke.
- **OPSURF12 — org import into a shared subtree.** Ingest stays outside
  consent. The ADR 0028 crossing log and the directional-alignment oracle
  cover it; a file edit can widen an audience without a confirm, logged.
- **OPSURF13 — usage counts.** Per device. Pins sync; counts do not.
- **OPSURF14 — "is a user action".** A declared closed set until the writer
  family (ingest, device sync, UI/MCP, migration) is built; derive it then.
- **OPSURF15 — share operations.** `share_subtree`, `accept_shared_subtree`
  and `unshare` move from the `tree` entity to the block entity, so the
  focused block is the subject.
- **OPSURF16 — the subject of an operation with a plan.** The subject is a
  parameter beside the plan: `delete_subtree(&self, id: BlockId, plan:
  DeletePlan)`; `share_subtree`, `unshare` and `replace_device_key` follow
  the same form (section 2). The subject rule stays one rule. Plan types have
  the entry kind CONFIRM: the operation's plan function builds the plan from
  the other arguments, the surface shows it, the person confirms it. The plan lists only
  the effects the person consents to; it holds no copy of the subject.
- **DELREC1650 — the delete record.** A delete writes a record (root, the
  blocks visible under the root when the person decided, actor); undo removes
  only its own record; the same rule on every storage. Ruling:
  https://github.com/holon-space/holon-work/issues/1650#issuecomment-7374503061 .
  Changed: section 5 and the scenarios of this document,
  [ADR 0031](../adr/0031-native-transition-catalog-and-macro-reification.md)
  UT5, [Model.md](../Architecture/Model.md) (invariant 19, "Offline").
- **BASEDON1650 — the basis is an Observation.** `based_on` is a
  storage-neutral Observation (ids, content hashes, subtree hash); growth and
  edited text ask again, shrink applies and reports; Plan stays separate. Same
  ruling link. Changed: section 5 of this document,
  [Model.md](../Architecture/Model.md) ("Offline").

## Open questions

These are not ruled. #1700 holds the options and the 3-device run.

- **Kept-block display.** How the tree view, the SQL projection, search and
  org files show a block kept under a deleted root. Options: see #1700.
- **Record place per storage.** Where a delete record lives on Loro, Turso
  and Org files, so that it syncs with the blocks it covers. Options: see
  #1700.
- **Record removal.** When old delete records are removed, when the blocks
  they cover are purged, and what happens then to an undo entry and to a kept
  block. Options: see #1700.
- **Redo of a delete.** Whether redo writes the same record again or is a new
  delete with a fresh basis. Options: see #1700.
- **The notice channel.** Where the two persons see the "kept" notice, and
  whether and where a shrink after the save (a block moved out of the
  deleted root) is reported.
  Options: see #1700.
- **The 3-device model run.** Whether the record rule holds at 3 devices
  (I1-I5); the run so far stopped without a result. Options: see #1700.

## Experiments before implementation

- A stateful two-peer PBT with one shared subtree. Oracles: the audience set
  per block, and the set of blocks undo cannot restore. Property: every
  transition that grows or shrinks an audience comes from an operation that
  declares the matching kind from the consent list (section 5), a person saw
  the exposed blocks or the ending shares, and the set of blocks undo cannot
  restore stays empty. Include
  move and indent into the shared subtree, org ingest, and the race between an
  automatic consent and a concurrent add of children.
- Done: a TLA+ model of a delete and a concurrent merge (2 devices, 4
  operations). The delete record is green on I1-I5 (only dead if seen,
  converge, order-free, undo exact, effective). A guard that refuses the
  delete before save if the subtree grew is red: a move merged after the save
  kills a block the person never saw. The model found the visibility
  correction of section 5.
- Done: a Loro spike. Loro's undo of a tree delete re-creates the subtree
  with new node ids, and Loro accepts a local move or create into a deleted
  node without an error. So Holon does not use Loro's tree delete for blocks.
- Open: the same model with 3 devices (#1700).
- Stage 2 gate: the release-build latency of one context-only operation
  through the lowered transition.
