# Operation surfaces: every user operation on every surface

Status: ruled design (holon-work #1650, rulings OPSURF1, OPSURF5-OPSURF16). Not built.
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

Line numbers refer to the base commit 7fc32bbd.

- `MenuExposure` on every `OperationDescriptor` decides membership per surface
  (`Listed { SurfaceSet { slash_menu, action_bar } }`, `PickerBacked`,
  `NotListed { … }`). A missing mark is `NotListed(ProviderDefault)`: hidden
  everywhere (crates/holon-api/src/render_types.rs:213 `MenuExposure`, :238
  `SurfaceSet`, :290 `ProviderDefault`; macro sites
  crates/holon-macros/src/operations_trait.rs:2137,2142).
- The mobile action bar shows only ops marked `action_bar`
  (crates/holon-frontend/src/value_fns/ops_of.rs:58-71,108).
- Three separate collectors fill missing arguments: the slash-menu entity
  search (crates/holon-frontend/src/command_provider.rs:620), the GPUI
  `ParamCollector` (crates/holon-frontend/src/param_collection.rs:65), and the
  Flutter gesture param providers ([GESTURE_PARAM_PROVIDERS.md](GESTURE_PARAM_PROVIDERS.md)).
- The context fills parameters by NAME (`ParamMapping { from, provides }`,
  crates/holon-api/src/render_types.rs:689; `find_operations` in
  crates/holon-core/src/traits.rs:124-141).
- The macro erases `String`, `Value`, `DateTime` and `StorageEntity` into
  `TypeHint::String` (crates/holon-macros/src/operations_trait.rs:2064-2083),
  so a closed set such as the share `retention` cannot offer its choices. The
  parser accepts only "none" today; it refuses "full" and "since"
  (crates/holon-loro/src/loro_share_backend.rs:1745), while the enum
  `HistoryRetention` still has `Full`, `Since` and `None`
  (crates/holon-loro/src/shared_tree.rs:233).
- Share operations are hidden: they carry no mark
  (crates/holon-loro/src/loro_share_backend.rs:205-239); the desktop reaches
  them through hand-made UI (frontends/gpui/src/share_ui.rs:312).
- Irreversible deletes are on the slash menu without a confirm step
  (crates/holon-core/src/traits.rs:2858,2866).
- Irreversibility is known only after the run (`UndoAction::DeclaredIrreversible`
  in the result, crates/holon-core/src/traits.rs:302).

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
  a declared closed set until the writer family exists, OPSURF14);
- every argument the context does not give can be entered on this surface.

A surface decides only ORDER and DENSITY (section 6), never membership.

### 2. Ordinary types (OPSURF5)

Parameters and results are ordinary domain types. Tests call the methods
directly. The Petri net appears only in the lowered transition that the macro
emits beside the method, never in the signature. The delete is reversible
(OPSURF7); its consent covers only the shares the delete ends. An operation
with a plan keeps its subject parameter beside the plan (OPSURF16).

```rust
#[consent(ends_shares, "Shares inside the subtree end for their recipients")]
async fn delete_subtree(&self, id: BlockId, plan: DeletePlan) -> Result<OperationResult>;
async fn move_block(&self, id: BlockId, to: Placement) -> Result<OperationResult>;
#[consent(widens_audience, "The recipient sees the subtree")]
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
| a plan type (`DeletePlan`, `SharePlan`) | CONFIRM: the operation's plan function builds the plan from the other arguments, the surface shows it, the person confirms it |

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
  `plan_delete(id) -> DeletePlan`). The plan lists what is lost and who
  gains access; it holds no copy of the subject (OPSURF16). The person
  confirms the plan. The method takes the plan as an ordinary parameter,
  computes it again inside its write transaction, and returns `Err(Stale)` if
  it differs.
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
  for effects that leave the device: audience growth (`widens_audience`),
  share revocation (`ends_shares`: an unshare, and the shares a deleted subtree
  ends), device-key replacement (`replaces_device_key`), and secrets.
- **Secrets.** `Secret<T>` is a redacted wrapper and a handle in the net. A
  secret result never enters token content, the marking, logs or an MCP read.
  The surface copies it and shows the warning. A secret input is a paste field
  that does not echo.
- **Audit.** Each consent event (who, which plan digest, when) is recorded as
  an event. The handle itself is never recorded.

### 6. Order and density (OPSURF8)

- Default order: the nearest `TargetScope` first (Block, then Page, then
  Global), then usage frequency on this device. Counts stay on the device;
  pins sync (OPSURF13).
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
| Move a block far away without dragging | works | `Placement` from the placement picker instead of a drop | OPSURF10: a placement picker crossing is deliberate; a new audience gets the D1 confirm |
| Sync: a remote delete or move arrives | outside consent | devices sync effects, not operations; consent guards local intent only | stated limit |
| Two devices: confirm "delete A (3 children)", sync adds 40 children | works | the run re-plans and returns `Stale`; the person sees a fresh plan | OPSURF6 |
| Agent asks to delete, the person approves, the agent never calls | works | consent is bound to the asking call and expires | OPSURF6 |
| Delete 50 selected blocks | works | one plan over the `Selection`, one consent | OPSURF6 |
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

## Every instance of the old rule (keep, derive, delete)

- `#[menu_exposure(...)]` marks in crates/holon-core/src/traits.rs and the
  macro sites (crates/holon-macros/src/attr_parser.rs, lib.rs,
  operations_trait.rs): DELETE after stage 1; membership is derived.
- `MenuExposure`, `SurfaceSet`, `NonMenuSurface` in
  crates/holon-api/src/render_types.rs: DELETE; their fail-closed property
  moves to the entry-kind trait bound.
- Hand-built `OperationDescriptor`s in PRODUCTION code. Each one decides
  membership per surface by hand, and some bind parameters by hand. DERIVE:
  each becomes a macro-declared operation, its membership derived (UT1), its
  hand bindings replaced by role types (UT3):
  - crates/holon/src/navigation/provider.rs:163,196,229 (go back, go
    forward, go home: action bar only, `region` bound by
    hand; the region becomes a context role of the bar);
  - crates/holon/src/core/sql_operation_provider.rs:3274 (`cycle_task_state`);
  - crates/holon/src/api/operation_engine.rs:3795 (`convert_block_to_page`,
    hand `ParamMapping` from `id` to `target`; the subject rule replaces it);
  - crates/holon-core/src/type_write_rule.rs:467 (`crud_descriptors`, the
    CRUD `delete`), and its `menu_exposure: internal()` marks at :420, :440,
    :494, :533 (internal CRUD ops are not user actions, UT1).
- Hand-built `SurfaceSet` literals in TESTS: DELETE with the type; each test
  builds its descriptor through the derived path:
  crates/holon-frontend/src/command_provider.rs:654,868,
  crates/holon-frontend/src/focus_path.rs:1436,1530,
  crates/holon-frontend/src/input_trigger.rs:401,
  crates/holon-frontend/src/reactive_view_model.rs:2591,
  crates/holon-integration-tests/src/pbt/reference_domain_state.rs:358,
  crates/holon/tests/e2e_backend_engine_test.rs:146,
  frontends/gpui/tests/popup_row_click_windowed.rs:65,
  frontends/gpui/tests/slash_command_text_hidden_windowed.rs:59.
- The macro's own `SurfaceSet` emission
  (crates/holon-macros/src/operations_trait.rs:2137,2142): DELETE with the type.
- The action-bar filter in crates/holon-frontend/src/value_fns/ops_of.rs:
  DERIVE from membership plus the order rule.
- `ParamMapping`: DELETE; role types replace it.
- `TransitionDescriptor.irreversible` and `user_gesture_only_ops`: DELETE;
  consent plans and gesture-only types replace them.
- frontends/gpui/src/share_ui.rs, classified by item (line numbers on
  7fc32bbd). The module holds share UI and app-wide UI:
  - Share UI, DELETE; the general surfaces render share (OPSURF15, UT5):
    `dispatch_share` (:980), `dispatch_accept` (:1035), `ShareTrigger` (:608),
    `ShareTicket` (:71; the result becomes `Secret<ShareTicket>`), and in
    `ShareUiState` (:312) the fields `share_modal`, `show_accept_modal`,
    `share_error`, `accept_error` with `open_share`, `open_accept`,
    `close_share`, `close_accept`, plus the share and accept modals that
    `render_overlays` (:1289) draws.
  - Toasts, KEEP (app-wide; not share UI): `DegradedToast` (:186),
    `ToastDetail` (:124), `ToastKind` (:212), `LocalToastKind` (:223),
    `DegradedToastSink` (:636), `NotifyShareUi` (:595), `toast_message`
    (:2315), `DEGRADED_TOAST_STACK` (:2403), `TOAST_LINE` (:2409),
    `PREVIOUS_RUN_TOAST` (:2415), and the toast part of `ShareUiState` and
    `render_overlays`.
  - Bridges, KEEP: `spawn_degraded_bus_bridge` (:681),
    `spawn_op_failure_toast_bridge` (:768), `PendingWritesGlobal` (:811),
    `spawn_pending_writes_bridge` (:819), `dispatch_approve` (:911).
  - Undo and redo, KEEP: `dispatch_undo` (:1228), `dispatch_redo` (:1252).
  - Banners, KEEP: `render_deferred_reimport_bar` (:1400),
    `DEFERRED_REIMPORT_BANNER` (:1494), `DEFERRED_REIMPORT_RETRY` (:1495),
    `dispatch_retry_reimport` (:1690), `QuarantineEvent` (:306),
    `render_device_key_bar` (:1563) (the device-key bar can become the
    confirm surface of `replaces_device_key`).
  - Settings and theme, KEEP: `OpenSettings` (:599), `open_settings_id`
    (:2418), `OverlayTheme` (:1279).
  - Every other `share_ui` hit of the contract Shape command uses a KEEP item
    or the `ShareUiState` entity (the `share_ui` field of the app model):
    frontends/gpui/src/lib.rs (module, entity, undo/redo key bindings,
    bridges), main.rs, search_ui.rs, views/editor_view.rs,
    render/builders/input_box.rs, render/builders/pref_field.rs and the
    windowed tests. KEEP; they follow the KEEP items when the share part goes.
- `op_button`, classified by item. All KEEP: the button fires one operation
  and shows the asks from the one ask model.
  - The renderers: crates/holon-frontend/src/shadow_builders/op_button.rs:19
    and frontends/gpui/src/render/builders/op_button.rs:71 with `OP_ICONS`
    (:555) and its `op_button_icon` element id (:119).
  - The `op_button(...)` uses in render expressions and authored views
    (crates/holon-api/src/perspective.rs, crates/holon-app/src/integrations_section.rs,
    crates/holon-frontend/src/widget_gallery.rs, advice_weaver.rs,
    shadow_builders/bottom_dock.rs, frontends/gpui/src/render/builders/bottom_dock.rs,
    table.rs) and the view-kind mapping (view_model.rs, reactive.rs,
    reactive_view.rs, reactive_view_model.rs, render_interpreter.rs).
  - The parameter phase it opens (crates/holon-frontend/src/param_collection.rs)
    and the headless services that refuse it (crates/holon-app/src/headless_builder_services.rs,
    integrations_operations.rs, crates/holon/src/core/sql_operation_provider.rs).
  - Test helpers and tests that observe the renderer: `painted_op_buttons`
    and `op_button_census` (frontends/gpui/tests/action_bar_windowed.rs:113,144),
    the tests whose names contain `op_button`, and the other windowed and
    integration tests of the Shape command.
- `ParamCollector`, the slash-menu param phase, the Flutter param providers:
  KEEP as renderers of the one ask model.
- `BoundaryBehavior`: KEEP; widens-audience consent reads it.
- `TargetScope`: KEEP; it is the first sort key.

## Rulings on the former open questions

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
  the same form (section 2). The subject rule stays one rule. Plan types have the entry
  kind CONFIRM: the operation's plan function builds the plan from the other
  arguments, the surface shows it, the person confirms it. The plan lists only
  what is lost and which audience changes; it holds no copy of the subject.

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
