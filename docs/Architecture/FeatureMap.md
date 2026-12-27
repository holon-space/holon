# Holon Feature Map

GENERATED — edit [`featuremap.yaml`](featuremap.yaml), then run `python3 scripts/featuremap.py generate`. `python3 scripts/featuremap.py check` fails when this file and the pin sources disagree.

The one-page answer to *"which features could this change impact?"*. Rows are user-visible features and cross-cutting aspects; columns say where each one is **pinned** (what test fails if you break it), **ruled** (which decision governs it), and **entered** (the one file to open first).

## How to use this

- **Before a refactoring discussion**, scan the area tables for anything your
  change touches. A row with a pin is safe to change boldly — the keystone will
  tell you. A row in [Unpinned features](#unpinned-features) is one you must
  reason about by hand.
- **Pins are the currency.** A "Pinned by" cell names either a keystone
  *transition* (what drives the feature) or an *invariant id* (what observes it).
  Both are verbatim from code. Grep the name and you land on the test.
- **This is a map of pointers, not a spec.** Every cell should be one clause.
  If you want the detail, follow the link.

## How to keep it current

- A discussion that adds a feature adds a row to
  [`featuremap.yaml`](featuremap.yaml) and regenerates.
- A new transition or invariant needs no edit to be visible: it appears under
  [Unclaimed by any row](#unclaimed-by-any-row) until a row claims it.
- A row that moves out of [Unpinned features](#unpinned-features) is a small
  celebration — note it in the PR that added the pin.
- **Stale links are bugs, and here they are fatal.** Generation refuses a row
  naming a path, a link target, a transition, an invariant id, or a known-red
  key that no longer resolves.

## Legend

| Column | What it holds |
|---|---|
| **Pinned by** | Keystone transition struct names (`SplitBlock`) and/or invariant ids (`inv-no-orphan-blocks`), verbatim from code. Transitions are declared by `declare_e2e_transitions!` in `crates/holon-integration-tests/src/pbt/transitions/`; invariant ids are declared by their bodies and correspondence families and assembled in `crates/holon-integration-tests/src/pbt/composed/catalog.rs`. |
| **Ruled by** | An ADR under [`docs/adr/`](../adr/), or an invariant number from [Model.md](Model.md). |
| **Mode axes** | Which of [Model.md](Model.md)'s four orthogonal axes the feature's behaviour varies on: **Storage** (Loro store on/off), **File adapter** (org/none), **Merge fidelity** (op-CRDT / base-3-way / LWW), **Transport** (iroh P2P on/off). `—` means the feature behaves the same everywhere. *Headless vs windowed* is a test-slice axis, not a product mode; it is called out in prose where it matters. |

The composed keystone is [`general_e2e_composed_pbt.rs`](../../crates/holon-integration-tests/tests/general_e2e_composed_pbt.rs). Its alphabet is 132 transitions; the repo declares 108 invariant ids plus 17 correspondence-family ids. Open reds are registered in [KeystoneKnownReds.md](../Testing/KeystoneKnownReds.md) — a red listed there is a pass-with-note, anything else is a regression.

---

## Block editing

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Typing / text edit | Character keystrokes into a block's `MutableText` | `TypeChars`, `DeliverBlockContent`; `inv-editor-text/mirror`, `inv-block-content/block_raw` | Model.md inv 12 (every field write resolves a cell backing) | Merge fidelity (op-CRDT vs LWW text backing) | `crates/holon-core/src/cell_registry.rs` |
| Caret movement | Cursor keystrokes against `InputState` | `MoveCursor`, `ArrowNavigate`; `inv-editor-caret/mirror` | [0010](../adr/0010-focus-authority-in-memory-signal.md) — focus is in-memory, never persisted | — | `crates/holon-frontend/src/reactive_view_model.rs` |
| Split block | Enter at cursor splits a block in two | `SplitBlock`; `inv-birth-contract-satisfied` | [0030](../adr/0030-birth-atomicity-authority-and-mirror-contract.md) — births fire in the authority | Storage (Loro mints vs SQL mints) | `crates/holon-integration-tests/src/pbt/transitions/split_block.rs` |
| Join / backspace-merge | Backspace at start merges into the previous visible block | `JoinBlock`, `DeleteBackward` | [0030](../adr/0030-birth-atomicity-authority-and-mirror-contract.md) | Storage | `crates/holon-core/src/traits.rs` (`BlockOperations`) |
| Indent / outdent | Chords reparenting a block among its siblings | `Indent`, `Outdent`; `inv-no-parent-cycles`, `inv-no-orphan-blocks` | [0005](../adr/0005-children-as-ordered-list.md) — `sort_key` is an adapter detail | Storage | `crates/holon-core/src/traits.rs` |
| Reorder (chord + drag) | Alt+Up/Down and pointer drag move a block among siblings | `MoveUp`, `MoveDown`, `DragDropBlock`; `inv-birth-contract-satisfied` | Model.md inv 2, 3 — the consolidator mints every fractional index; intent carries `after_sibling`, never an order key | Storage (Loro-fi vs `gen_key_between`) | `crates/holon-loro/src/loro_block_operations.rs` |
| Structural ops as commit points | Pending editor text flushes through the merge path before a structural op runs | `Indent`, `Outdent`, `SplitBlock`; all preceded by the flush | Model.md inv 8 | Merge fidelity | [UI.md](UI.md) |
| Undo | Engine undo restores the pre-mutation block tree | `UndoLastMutation`; `inv-undo-redo-reference-heal` | [0031](../adr/0031-native-transition-catalog-and-macro-reification.md) | Storage | `crates/holon-core/src/undo.rs`, `crates/holon/src/core/operation_log.rs` |
| Redo | Redo re-executes the forward op and mints a **fresh** id | `Redo`; `inv-undo-redo-reference-heal` | [0031](../adr/0031-native-transition-catalog-and-macro-reification.md) | Storage | `crates/holon/src/core/operation_log.rs` |
| Slash commands | Slash-menu keystroke sequence resolving to a command | `TriggerSlashCommand`; `inv-viewmodel-editable-text-triggers` | [0024](../adr/0024-unified-action-execution.md) | — | `crates/holon-frontend/src/popup_menu.rs` |
| Templates | A canned inline template instantiates into real blocks | `InstantiateTemplate` | [0024](../adr/0024-unified-action-execution.md) | — | `crates/holon-frontend/src/popup_menu.rs` |

Open reds here: `editor-text-mirror`, `editor-caret-mirror`, `movecursor-unopened-editor`, `split-id-no-pairing`, `syn-real-mint`, `split-on-decision-without-options-refused-dc1`.

`syn-real-mint` is a block-loss detector, not a minting defect.

## Outline, rendering & widgets

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Render pipeline | query → rows → `EntityProfile.resolve` → ViewModel tree → platform view | `inv-viewmodel-root-matches-render-expr`, `inv-viewmodel-snapshot`, `inv-frontend-root-not-error` | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | `crates/holon-api/src/entity_profile.rs` |
| Widget catalog | Per-widget shadow builders (`board`, `card`, `state_toggle`, …) | `inv-viewmodel-no-error-widgets`, `inv-displayed-text/viewmodel` | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | `crates/holon-frontend/src/shadow_builders/` |
| `op_button` | A row-bound button dispatching a named op with its params | *(none — see Unpinned)* | [0024](../adr/0024-unified-action-execution.md) | — | `crates/holon-frontend/src/shadow_builders/op_button.rs` |
| `pie_menu` | Radial menu overlay; exempt from layout containment | *(only the layout-slice `assert_layout_ok` overflow allowance)* | [0026](../adr/0026-attention-environment-architecture.md) | — | `crates/holon-frontend/src/shadow_builders/pie_menu.rs` |
| Popups | One `PopupMenu` behind slash commands, wiki-links, mentions | `TriggerSlashCommand`; `inv-viewmodel-editable-text-triggers` | [0024](../adr/0024-unified-action-execution.md) | — | `crates/holon-frontend/src/popup_menu.rs` |
| Collapse / expand | Chevron and click gestures flip a block's collapsed gate | `ToggleCollapse`, `ExpandToggle`; `inv-embedded-page-collapsed-lazy` | Model.md — `Mutable<T>` is per-render-slot, never registry-keyed | — | `crates/holon-frontend/src/reactive_view_model.rs` |
| Drawers | Property/metadata drawer open-close | `ToggleDrawer`; `inv-drawer-open-matches-ref` | — | — | `crates/holon-frontend/src/shadow_builders/` |
| Inline text styling | Bold/italic/underline/strike/code/link marks at paint level | `inv-paint-text-styling`, `inv-mark-bounds-within-content` | — | — | `crates/holon-org-format/src/models.rs` |
| Virtual slots / lazy rows | Off-screen rows are slots, not materialized widgets | `inv-viewmodel-tree-virtual-slots`, `inv-journal-feed-viewport-lazy` | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | `crates/holon-frontend/src/reactive_view_model.rs` |
| Scroll & sticky headers | Two-mode wheel motion, occlusion routing, sticky accordion | `WheelScroll`; `inv-wheel-two-mode-motion-law`, `inv-wheel-occlusion-routing`, `inv-sticky-accordion-spec` | [0026](../adr/0026-attention-environment-architecture.md) | — | `frontends/gpui/src/` (windowed slice only) |
| Advice weave | Top-K suppression-filtered advice rows woven at each anchor | `inv-advice-rows-woven` | [0021](../adr/0021-advice-suppression-storage-and-readonly-v1.md), [0022](../adr/0022-runtime-definable-advice-rules.md), [0023](../adr/0023-two-stage-relevance-app-layer-reranker.md) | — | `crates/holon/src/api/ui_watcher.rs` |
| Display placement | A row shown somewhere it does not canonically live | `inv-display-placement-canonical-inert`; env-gated on `HOLON_PBT_DISPLAY_PLACED` | [0015](../adr/0015-computed-placement-and-curated-state-primitives.md) *(Proposed, not implemented)* | — | [ADR 0015](../adr/0015-computed-placement-and-curated-state-primitives.md) |

Open reds here: `lib-displayed-text-nested-content-skipped`.

## Navigation, focus & panes

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Click-to-focus | Pointer click resolves a click intent and moves focus | `ClickBlock`, `FocusEditableText`; `inv-focus-matches-ref`, `inv-navigation-focus` | [0010](../adr/0010-focus-authority-in-memory-signal.md) | — | `crates/holon-frontend/src/operations.rs` |
| Page navigation | Navigating a region to a new focus root | `NavigateFocus`; `inv-focus-roots`, `inv-main-panel-rows-match-focus` | [0016](../adr/0016-occurrence-keyed-focus-authority.md) *(Proposed)* | — | `crates/holon-frontend/src/operations.rs` |
| Back / forward / home | Per-region navigation history | `NavigateBack`, `NavigateForward`, `NavigateHome` | [0010](../adr/0010-focus-authority-in-memory-signal.md) | — | `crates/holon-frontend/src/operations.rs` |
| Open in tab | Cmd+click a sidebar page into a new tab | `OpenTabViaModifierClick` | [0026](../adr/0026-attention-environment-architecture.md) | — | `frontends/gpui/src/views/render_entity_view.rs` |
| Pin to sidebar | Shift+click a bullet pins it to the right sidebar | `PinBlock`, `UnpinBlock`; *no invariant observes pinned state* | [0026](../adr/0026-attention-environment-architecture.md) | — | `assets/default/types/block_profile.yaml` (`shift_action` wiring) |
| Sidebar | Page list, watch-seeded, click routes to the main panel | `SwitchView`; `inv-sidebar-page-tag-preserved` | — | — | `crates/holon-frontend/src/shadow_builders/` |
| View modes | Switching a region's view mode (outline / board / …) | `SwitchViewMode`, `SwitchView`; the derived pair `inv_pair_view_selection_current_view()` | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | `crates/holon-frontend/src/reactive_view_model.rs` |

Open reds here: `lib-nav-history-shift-action-region`, `lib-pin-block-right-sidebar-probe`, `lib-unpin-block-probe`, `lib-focus-roots-mismatch-right-sidebar`, `lib-right-sidebar-renders-pins`, `lib-sut-only-pin-not-caught`, `pinblock-unrendered-target`.

The pin / right-sidebar cluster is the largest open family in the registry: one region-literal typo (`right` vs `right_sidebar`) accounts for all of it.

## Queries & projections

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Query languages | PRQL / GQL / SQL, all compiled to plain SQL | `inv-viewmodel-decompiled-rows-match-query` | [Architecture.md §Multi-Language Query Support](../Architecture.md) | — | `crates/holon-api/src/types.rs` (`QueryLanguage`) |
| Degraded no-query mode | With no query engine, a block shows its source | `inv-viewmodel-shows-source-when-no-query`, `inv-source-language-iff-source` | — | — | `crates/holon-frontend/src/render_interpreter.rs` |
| Filters | `holon_filter` source blocks resolving to a typed `FilterSpec` | `inv-filter-spec-resolves` | — | — | `crates/holon-turso/src/` |
| Matviews / IVM | Incrementally maintained materialized views over blocks | `inv-matview-consistent-with-recompute`, `inv-typed-matview-matches-ref`, `inv-matview-consistent-with-ref/root_layout` | Model.md layer 3 — exactly one writer, verbatim and total | Storage | `crates/holon-turso/src/matview_manager.rs` |
| CDC → LiveData | Convergent-state stream feeding cells and the ViewModel | `inv-live-children-match-ref`, `inv-live-tree-matches-fresh`, `inv-frontend-engine` | [0018](../adr/0018-reactive-engine-viewmodel.md); Model.md layer 4 | Storage | `crates/holon-api/src/live_data.rs` |
| Block history | An op-grounded history table over block writes | `inv-history-no-phantom-rows/block_history`, `inv-history-records-all-creates/block_history` | [0025](../adr/0025-op-grounded-projections.md) | Storage | [Schema.md](Schema.md) |
| Schema & typed entities | Runtime-declared types projected into their own matviews | `DeclareTypedSchema`, `CreateTypedEntity`, `RegisterEntityScheme`, `ConcurrentSchemaInit`; `inv-typed-matview-matches-ref`, `inv-typed-operations-reach-profiles` | [0029](../adr/0029-entity-identity-single-minting-authority.md) | — | `crates/holon-turso/src/dynamic_schema_module.rs` |

Open reds here: `history-ingest-create-unrecorded`.

## Rules & automation

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| PN action language | Petri-net transitions are the sole action surface; Rhai-compiled guards | *(no keystone transition drives net firing directly)* | [0024](../adr/0024-unified-action-execution.md), [0017](../adr/0017-petri-net-task-ranking-engine.md) | — | `crates/holon-engine/src/` |
| `holon_rule` blocks | Single-block YAML rules with `when:`/`emit:` arcs | `AdvanceDay`; `inv-journal-one-per-day` | [0024 §7.2](../adr/0024-unified-action-execution.md) | — | `crates/holon/src/api/holon_rule_watcher.rs` |
| Query watches | Registering a query watch and its CDC subscription | `SetupWatch`, `RemoveWatch`; `inv-active-watches-match-ref`, `inv-watch-rows-match-ref` | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | `crates/holon/src/api/action_watcher.rs` |
| Task ranking | Task blocks materialized into a Petri net for WSJF ranking | *(no keystone invariant)* | [0017](../adr/0017-petri-net-task-ranking-engine.md) | — | `crates/holon-petri/src/lib.rs` |
| Task state cycle | `state_toggle` click cycles a task through its states | `ToggleState`; `inv-task-state-matches-ref`, `inv-task-state-storage-coherence`, `inv-viewmodel-state-toggle-correct` | [0024](../adr/0024-unified-action-execution.md) | Storage (the coherence twin needs the Loro task-state cap) | `crates/holon-frontend/src/shadow_builders/state_toggle.rs` |

Open reds here: `task-state-storage-coherence`, `state-toggle-row-absent`.

## Storage & sync

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Loro CRDT store | Durable replica with op history and frontiers | `SimulateRestart`, `CreateStaleLoro`; `inv-blocks-match-ref/loro`, `inv-loro-children-match-ref`, `inv-loro-no-errors` | [0003](../adr/0003-all-in-lorotree-architecture.md) + [amendment](../adr/0003-amendment-multi-tree.md) | Storage; Merge fidelity | `crates/holon-loro/src/loro_sync_controller.rs` |
| Turso projection | Single-writer, total, verbatim projection of the consolidated tree | `inv-blocks-match-ref/block_raw`, `inv-blocks-match-ref/matview`, `inv-block-parent/block_raw` | Model.md inv 4, 5 | Storage | `crates/holon-turso/src/turso.rs` |
| SqlOnly mode | Loro store off; Turso-LWW is the consolidator | *(whole keystone runs in both arms; SqlOnly deselects the Loro-cap invariants — disclosed, not faked)* | Model.md §Four orthogonal mode axes | Storage; Merge fidelity | `crates/holon/src/core/sql_operation_provider.rs` |
| Consolidator epoch guard | A mode flip without a base re-seed is refused at startup | `EpochFlipRejected` | Model.md inv 10 | Storage | `crates/holon-app/src/consolidator_epoch.rs` |
| Org file round-trip | Disk org → parse → blocks → render → byte-identical disk org | `WriteOrgFile`, `BulkExternalAdd`, `DenseProjectionEdit`; `inv-org-render-fixed-point`, `inv-blocks-match-ref/org` | [0014](../adr/0014-doc-scheme-retirement.md); [ORG_SYNTAX.md](../Reference/ORG_SYNTAX.md) | File adapter | `crates/holon-org-format/src/models.rs` |
| 3-way diff ingest | Inbound intent is `diff(base, current)` per replica | `StaleExternalRewrite`, `ExternalWriteWhileFocused`, `ExternalWriteSameBlockFocused` | Model.md inv 1, 6 | File adapter; Merge fidelity | `crates/holon-orgmode/src/` |
| Page identity / name chains | A page's file path is its chain of **page** ancestors | `RenamePage`, `BlockToPage`, `CreatePageAtFreedPath`; `inv-no-page-under-non-page`, `inv-every-page-has-its-own-file`, `inv-companion-has-no-child-page-headings` | [Model.md §Page identity](Model.md) (Martin ruled Option A, keep-the-refusal) | File adapter | `crates/holon-filesystem/src/sync_ports.rs` |
| Documents & directories | Creating, renaming, deleting docs and dirs on disk | `CreateDocument`, `RenameDocument`, `DeleteDocument`, `CreateDirectory`; `inv-no-write-outside-vault-root` | [0011](../adr/0011-filesystem-port-trait.md) | File adapter | `crates/holon-filesystem/src/` |
| Tombstones | A tombstone outlives every registered replica's base | *(no keystone invariant)* | Model.md inv 9 | Storage | [Replication.md](Replication.md) |
| P2P sync | Iroh transport carrying Loro deltas between devices | `AddPeer`, `PeerEdit`, `PeerCharEdit`, `SyncWithPeer`, `MergeFromPeer`, `SyncNow` | [0001](../adr/0001-hybrid-sync-architecture.md); Model.md inv 11 | Transport | `crates/holon-loro/src/iroh_sync_adapter.rs`, `crates/holon-loro/src/iroh_advertiser.rs` |
| Git / jj vault init | Initializing version control over the vault directory | `GitInit`, `JjGitInit` | — | File adapter | `crates/holon-filesystem/src/` |

Open reds here: `org-blocks-ref-diverge`, `page-without-own-file`, `loro-frontier-height`.

`org-blocks-ref-diverge` is half fixed — cause A (undo over-reverting file-ingested content) is locked by a keystone regression; cause B, the `::img::0` sub-block id remap, is open.

## Homes & re-homing

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Home / capability profiles | Which durable format an entity lives in, derived (never stored) | `inv-home-profile-matches-derived` | [0012](../adr/0012-reference-model-capability-contract.md), [0019](../adr/0019-capmap-dependency-injection.md) | File adapter | `crates/holon-capability/src/home.rs` |
| `rehome_entity` | Moving a file-homed leaf into Holon's own storage | `RehomeEntity`; `inv-home-profile-matches-derived` | [0019](../adr/0019-capmap-dependency-injection.md) | File adapter | `crates/holon-app/src/rehome_entity.rs` |
| Profile assets | The declarative profiles shipped with the app | *(consumed by every profile-resolving invariant)* | [RenderPipeline.md](RenderPipeline.md) | — | `assets/default/types/`, `assets/default/capability/holon-native.yaml` |

## Integrations

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| MCP client sidecars | YAML-declared external connectors bridged to `OperationProvider` | `EmitMcpData`; CDC re-eval / duplicate detection only | [0001](../adr/0001-hybrid-sync-architecture.md), [0006](../adr/0006-actor-terminology-and-mcp-dual-role.md) | — | `crates/holon-mcp-client/src/mcp_sidecar.rs` |
| Integration connect timing | An enabled integration whose peer answers instantly, only after the session resolved, or never — its write is routable once connected and refused naming it until then | `ReleaseIntegrationPeer`; `inv-integration-op-routable-or-refused`, `inv-integration-operations-reach-profiles`; deferred timings drawn only under `HOLON_PBT_INTEGRATION_TIMING=1`; `=after` / `=never` pin one | [Integrations.md](Integrations.md) | — | `crates/holon-app/src/mcp_integrations.rs` |
| Todoist | The reference connector: MCP over HTTP, static token, oauth false, sync policy, undo | *(none — see Unpinned)* | [Integrations.md](Integrations.md) | — | `assets/integrations/todoist.yaml` |
| Remote list connections | A sidecar's `holon.list_sync` block mirrors a remote LIST through one generic reconciler — identity is the declared `key` expression, so a peer that issues row ids and one that does not reach the same code | `crates/holon-connections/tests/remote_list_reconcile_pbt.rs` (both key shapes) + `crates/holon-app/tests/shopping_pull_mock.rs` (the round over a mock peer) | [0034](../adr/0034-low-code-connections-formats-and-systems-as-sidecars.md) | — | `crates/holon-connections/src/reconcile.rs` |
| Other sidecars | gcal, gmail, claude-history, jsonplaceholder | *(none)* | [Integrations.md](Integrations.md) | — | `assets/integrations/` |
| Write authorization | What an integration is permitted to write back | *(none in the keystone)* | [0028](../adr/0028-sharing-policy-overlay.md) (adjacent) | — | `crates/holon-mcp-client/src/write_authorization.rs` |
| LogSeq DB import | Reads a LogSeq DB graph (Transit-JSON in SQLite `kvs`) into blocks | *(standalone test `logseq_db_import_store.rs`, not the keystone)* | — | File adapter | `crates/holon-logseq-db/src/ingest.rs` |
| LogSeq write-back | Pushes title and `:block/tags` changes back as LogSeq tail transactions | *(standalone tests only)* | — | File adapter | `crates/holon-logseq-db/src/kvs_writer.rs` |

## Journals, tags & properties

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Daily journal pages | The `daily_journal` rule emits exactly one page per calendar day | `AdvanceDay`; `inv-journal-one-per-day` | [0024 §6](../adr/0024-unified-action-execution.md) | File adapter | `crates/holon/src/api/holon_rule_watcher.rs` |
| Journals feed | Day pages expand exactly while inside the rendered window | `inv-journal-feed-viewport-lazy` | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | *(windowed slice only)* |
| Tags | `Block.tags`, an edge field backed by the `block_tags` junction | `SetEdgeField`; `inv-block-tags-references-exist` | [0005](../adr/0005-children-as-ordered-list.md) | — | `crates/holon-api/src/block.rs` |
| The `Page` tag | The literal tag that makes a block a page | `inv-sidebar-page-tag-preserved`, `inv-no-page-under-non-page` | [Model.md §Page identity](Model.md) | File adapter | `crates/holon-api/src/block.rs` |
| Org properties | Drawer key/values round-tripping through the store | `inv-blocks-match-ref/org` | [CompassConventions.md](../Reference/CompassConventions.md) | File adapter | `crates/holon-org-format/src/models.rs` |

Known hazards, not bugs to re-discover: `_`-prefixed property **keys** are erased on write-back, and an empty property value drops its key entirely (`crates/holon-org-format/src/models.rs`). Authored drawer order **survives** both production write legs via the `_drawer_order` carrier.

## Sharing

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Policy overlay | Sharing is a policy overlay over aligned containers | `ShareContainer`; `inv-audience-never-over-approximates` | [0028](../adr/0028-sharing-policy-overlay.md) | Transport | `crates/holon-sharing/src/policy.rs` |
| Two-instance convergence | The receiver holds exactly what the owner's policy sanctions | `SyncNow`; `inv-two-instance-convergence`; *two-instance slice only* | [0028](../adr/0028-sharing-policy-overlay.md) | Transport | `crates/holon-integration-tests/tests/two_instance_composed_pbt.rs` |
| Fixed-id twins across devices | A key both devices mint offline stays one block with every child of each carrier reachable | `CreateFixedIdOffline`; `inv-twin-key-one-sql-row`, `inv-twin-key-fields-agree`, `inv-twin-children-reachable`; the twin PBT `fixed_id_twins_keep_every_child_reachable_without_a_drain` covers all three, not the gate slice | [BlockCarriers](../Testing/ModelChecking/BlockCarriers.tla) | Transport | `crates/holon-integration-tests/tests/two_instance_composed_pbt/vault_replication.rs` |
| Drain of fixed-id twins | A test-side reference drain moves every child of an extra carrier under the canonical one, moves an entry back out of a carrier deleted without seeing the drain, and issues a user op it raced again | `CreateFixedIdOffline`, `UndoLastMutation`; `inv-twin-key-one-sql-row`, `inv-twin-key-fields-agree`, `inv-twin-children-reachable`; the drain PBTs `fixed_id_twins_keep_every_child_reachable_under_the_drain` and `a_users_move_or_delete_survives_a_drain_it_raced`, and the static examples `an_entry_drained_into_a_carrier_deleted_unseen_is_rescued`, `an_entry_stranded_before_a_restart_is_rescued_after_it`, `an_entry_drained_under_a_block_the_peer_deleted_unseen_is_rescued` and `a_delete_raced_by_a_drain_into_a_deleted_carrier_stays_deleted`, with their controls without a drain `a_move_out_of_a_block_the_peer_deleted_keeps_the_childs_row` and `a_delete_inside_a_deleted_carrier_without_a_drain_stays_deleted`; the drain is test-side until the production drain card | [BlockCarriers](../Testing/ModelChecking/BlockCarriers.tla) | Transport | `crates/holon-integration-tests/tests/two_instance_composed_pbt/vault_replication.rs` |
| Page deleted while the peer writes under it | A write under a page the other device deleted is kept or disclosed | `DeletePage`; the P2 PBT `an_entry_written_under_a_page_the_peer_deleted_is_kept_or_disclosed` | [BlockCarriers](../Testing/ModelChecking/BlockCarriers.tla) | Transport | `crates/holon-integration-tests/tests/two_instance_composed_pbt/vault_replication.rs` |
| Settled pair is quiet | A settle of both devices writes no file and no op; the receiver's org render is a fixed point | `inv-pair-settle-writes-nothing`, `inv-receiver-org-render-fixed-point`; *two-instance slice only* | Model.md inv 11 | Transport; File adapter | `crates/holon-integration-tests/src/pbt/composed/two_instance.rs` |
| Crossing log & arbitration | Owner-scoped totally-ordered log with deterministic conflict resolution | `tests/inc4_pbt.rs` (crate-local, not the keystone) | [0028](../adr/0028-sharing-policy-overlay.md) | — | `crates/holon-sharing/src/log.rs` |
| Alias ledger | Owner-private old-id → new-id succession chains | `tests/inc56_pbt.rs` (crate-local) | [0028](../adr/0028-sharing-policy-overlay.md) | — | `crates/holon-sharing/src/alias_ledger.rs` |
| Mount boundary | A writable shared page's org file takes outside edits; Holon writes it by swap against a persisted Base and holds it only at boot without a Base or for a foreign id | `crates/holon-orgmode/tests/a_registered_mount_file_takes_edits_after_boot.rs` (crate-local) | Model.md inv 11; [0037](../adr/0037-shared-page-file-takes-outside-edits.md) | Transport; File adapter | `crates/holon-filesystem/src/file_sync_controller.rs` |
| Page-share placement | A shared page keeps its identity on every peer; where a peer hangs it is that peer's own placement record | `SharePage`, `MovePlacedRoot`; `inv-share-mount-carries-page-identity`, `inv-overlay-placement-local`; *two-instance slice only* | Model.md inv 11; [Overlay proposal](../Proposals/Overlay-2026-09-23.md) (D198.a, D201.a) | Transport | `crates/holon-loro/src/loro_share_backend.rs` |
| Encrypted relay | Server-blind relay transport | *(design only)* | [EncryptedRelaySync.md](EncryptedRelaySync.md) — design discussion captured 2026-07-20 | Transport | *(not implemented)* |

Ratified design; increments 4–6 exist in code, the end-to-end feature does not ship yet.

## Latency & budgets

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| Interaction latency SLO | p95 interaction → projection-visible under 200ms, scored per clock origin (UI and facade samples never pooled — D119.a) | `inv-settle-budget` | Project rule (CLAUDE.md): a breach is a **bug**, triaged into the bug funnel | Storage | `crates/holon-integration-tests/src/pbt/invariants/bodies/settle_budget.rs` |
| SQL / wall / RSS budget | Per-transition resource ceiling | `inv-sql-budget`; `otel-testing` feature | — | Storage | `crates/holon-integration-tests/src/pbt/transition_budgets.rs` |
| Complexity-class trend | An O(1)-claiming transition must not grow with sequence position | `inv-complexity-class-trend`; *observe-only until `HOLON_TREND_BUDGET=1`* | — | — | `crates/holon-integration-tests/src/pbt/complexity_trend.rs` |
| Steady-state reseed | No interactive transition triggers an O(N) full reseed | `inv-no-steady-reseed-leak`; *observe-only until `HOLON_PBT_RESEED_ORACLE=enforce`*; soak rung `soak_reseed_reproduction` | — | Storage | `crates/holon-integration-tests/src/pbt/composed/reseed_observer.rs` |
| Navigation at vault scale | Cold focus-descendant matview cost at ~2000 blocks | soak rung `soak_nav_latency` | — | Storage | `crates/holon-integration-tests/tests/general_e2e_composed_pbt.rs` |
| Swallowed errors | No ERROR-level event or panic escaped a transition | `inv-no-errors`, `inv-no-observed-errors`, `inv-no-declared-column-absent`; *the last observe-only* | CLAUDE.md — never swallow errors | — | `crates/holon-integration-tests/src/pbt/invariants/bodies/no_errors.rs` |

The keystone's own scale is small (a 3-block focus doc), so the vault-scale behaviours above are only reachable through the soak rungs. That is the single biggest structural blind spot in the pin coverage.

## Frontends

| Feature | What it is | Pinned by | Ruled by | Mode axes | Key entry point |
|---|---|---|---|---|---|
| GPUI desktop (macOS) | The primary frontend | Windowed slice: `inv-frontend-bounds-rendered`, `inv-window-focus-matches-engine-focus`, `inv-live-block-shell-present`, `inv-inline-row-mount-present`, `inv-paint-text-styling`, `inv-displayed-text/widget` | [0026](../adr/0026-attention-environment-architecture.md) | — | `frontends/gpui/src/` |
| iOS | GPUI core in a native shell | *(none in the keystone)* | — | — | `frontends/gpui/ios/` |
| Android | GPUI core in a native shell with a Java text-input view | *(none in the keystone)* | — | — | `frontends/gpui/android/` |
| Dioxus web | Backend + engine in a Web Worker, DOM on the main thread | `tests/web_arm_keystone.rs` | — | — | `frontends/dioxus-web/` |
| MCP server frontend | Every frontend launches one; also the live-PBT driver | `general_e2e_composed_pbt_live_mcp` *(gated on `HOLON_PBT_LIVE_MCP`)* | [0006](../adr/0006-actor-terminology-and-mcp-dual-role.md) | — | `frontends/mcp/src/tools.rs` |
| TUI | Terminal frontend | *(none)* | — | — | `frontends/tui/` |
| Shared ViewModel layer | The platform-agnostic layer all frontends consume | The whole headless keystone | [0018](../adr/0018-reactive-engine-viewmodel.md) | — | `crates/holon-frontend/src/reactive_view_model.rs` |

Open reds here: `tui-focus-propagate`.

---

## Unpinned features

Rows above whose coverage a human judged incomplete. No automated test drives these — a change here is only as safe as the reasoning behind it.

- **`op_button`** — the widget that dispatches a named op with its params. No keystone transition clicks one and no invariant observes the dispatch. Given [ADR 0024](../adr/0024-unified-action-execution.md) makes ops the sole action language, this is the most load-bearing unpinned row in the map.
- **`pie_menu`** — only the layout slice touches it, and only as an *exemption* from the containment assertion. Nothing checks that it renders correctly.
- **Display placement** — [ADR 0015](../adr/0015-computed-placement-and-curated-state-primitives.md) is Proposed and unimplemented; the invariant exists but is inert unless `HOLON_PBT_DISPLAY_PLACED` is set.
- **Pin to sidebar** — `PinBlock`/`UnpinBlock` drive the op, but no invariant reads pinned state back. The open `lib-*pin*` known-reds live in exactly this hole.
- **PN action language** — the Petri-net engine has no keystone transition or invariant. Only `holon_rule` blocks (the YAML rule surface) are pinned, via the journal rule.
- **Task ranking** — WSJF ranking over the task net is exercised by nothing in the keystone.
- **Tombstones** — stated as an invariant of the system (Model.md invariant 9), checked by no invariant of the test suite. A premature GC would resurrect deleted blocks on a stale replica's next diff.
- **Todoist** — `EmitMcpData` covers CDC re-emission only. Nothing exercises the reference connector's sync, auth, write-back, or undo.
- **Remote list connections** — the keystone drives no configured connection, so nothing there fails if a round stops reconciling. The dedicated PBT and the mock-peer round are the only pins; see `docs/Testing/bugfunnel/entries/2026-09-14-remote-list-sync-keystone-unreachable.md`.
- **Other sidecars** — the same hole as Todoist, once per connector.
- **Write authorization** — no keystone coverage of what a connector may write back.
- **LogSeq DB import** — covered by standalone crate tests, not by the keystone, so no cross-subsystem interaction is exercised.
- **LogSeq write-back** — the write leg has the same standalone-only coverage as the import leg.
- **Encrypted relay** — design only, nothing built.
- **iOS** — the native shell has no automated coverage; the shared GPUI core is covered only through the macOS windowed slice.
- **Android** — same as iOS, plus the Java text-input view no test drives.

## Unclaimed by any row

Declared in the sources, claimed by no row above. A new transition or invariant lands here automatically, so a coverage gap never depends on someone remembering to write it down.

### Transitions

- `AcceptRemoval` — an accepted removal deletes the blocks only when the store did not change after the refusal; otherwise the store content goes back to the file
- `ApplyMutation` — org vs Loro ingress the shrinker can localize
- `ArmWriteChurn` — churn only delays a write-back; the end state after `DisarmWriteChurn` is the one without churn
- `ArmWriteFailure` — a refused write only leaves the file BEHIND its store (the same end state a churn delays), never ahead of it
- `AttemptIngestCompoundOnReadOnly` — a compound's constituents must be judged under the COMPOUND's provenance, not re-judged as a user's edit
- `AttemptReadOnlyEdit` — the write the dispatcher must refuse, without which `inv-read-only-home-refuses-writes` can only prove that nothing tried
- `AuthorMalformedRender` — a render source that does not parse draws an error naming the block and the parse error, never a silent `table()`
- `AuthorRenderOnlyBlock` — a block whose only source child is a render draws that render, not a bare entity leaf
- `AuthorSelfPageRule` — a rule names the page that holds it, resolved to the nearest page ancestor when it fires
- `BreakIngestedRecipe` — a file that ingested and is then refused joins its format's group like a file that never ingested (D71.b)
- `CrashRestart` — a crash must not let a stale file revert what the store already holds
- `CreateBlockUnderFocus` — creation-slot gesture mint under focus root
- `DelayAdmissions` — descending delays reverse dispatches that admit on their spawned tasks, and leave dispatches that admit at the call in order
- `DeleteHeadlineWhileOff` — a headline deleted on disk while the app is off is gone from the store and from the file after the boot
- `DeleteLineFromFile` — a child deleted from its own file is put back while a copy holds it, and the put-back is disclosed; the same deletion in the copy lets it stand (D229.b)
- `DeletePlacedRoot` — a recipient delete of a placed page, which leaves the share on the receiver and never deletes the owner's page.
- `DeletePlacementParent` — a recipient delete of a block the placed page hangs under, which leaves the page's share exactly as a delete of the page does and never deletes the owner's page.
- `DeletePlacementRecord` — a recipient delete naming a page's mount rather than the page, which leaves the page's share exactly as a delete of the page does and never deletes the owner's page.
- `DeleteRefusedRecipe` — a file that is gone leaves its format's group; the last one out clears the condition (D71.b)
- `DeleteTypedEntity` — a deleted entity leaves the matview.
- `DisarmWriteChurn` — once no file churns, every owed write-back has landed and no stall is disclosed any more
- `DispatchUnschemedBlockId` — the id form that let the write leg and the read legs key on different strings
- `DropNextWatcherEvent` — a watcher event is only a hint; the file still converges without it
- `EditBlockCopy` — a copy edited on disk while Holon edits the same block: the later release merges both, or refuses and discloses when both changed the keyword apart (D229.b)
- `EditDecisionPairHeld` — a judged write holds the decision subtree it judged until it has written, so a second write on that subtree is judged against the first one's result, never beside it
- `EditDecisionSubtree` — a Holon-side write whose result the decision block adapter refuses must be refused before it lands, and a write whose result it accepts must land, even when only the whole gesture is legal
- `ExternalLineEdit` — a line edited on disk keeps its block's id, a line deleted on disk leaves the store, and the later observed of a store edit and a disk edit of the same line wins; an edit of another line of the block keeps both
- `FailNextDispatch` — the ops that depend on a failed op are cancelled with one disclosure
- `FinishCutPaste` — the later save resolves a block held by two files: adopted and merged with Holon's edits, refused when both were edited apart (the next deletion decides), or left with its owner (D229.b)
- `FullSync` — a full re-sync leaves every live watch rendering the synced state
- `HoldDispatch` — an op that overlaps a held op waits for it instead of overtaking it
- `JoinPlacedRoot` — a join that takes a placed page off the receiver without leaving its share, and an undo that brings the page back as a local block carrying the owner's id.
- `JumpToSearchHit` — after a jump the caret is live INSIDE the new root: on the destination's first child, or on the destination's creation affordance when it has no children. Never on the destination itself, which renders through the editor-less `page_title` variant and leaves the keyboard dead (docs/Testing/bugfunnel/entries/ 2026-09-08-quick-open-enter-navigation-leaves-no-editable-focus.md).
- `MoveBlockBetweenFiles` — no save order loses the block; a block held by two files at once stays in both, is disclosed naming both, and is resolved by the later save (D229.b)
- `Nothing` — no-op interleaving for schedule diversity
- `PasteBlockCopy` — the invariants run while both files hold the block: both copies stay on disk, Holon's edits reach both files, and a condition names the block, its owner's file and the file with the copy (D229.b)
- `PlaceUnderOwnDescendant` — a cyclic move is refused on the SQL placement path as on the Loro one, so no store holds a parent cycle
- `PressKey` — raw key chord -> bubble_input resolution
- `Reboot` — what survives a real restart
- `RebootAfterUpgrade` — an upgrade changes nothing a user can see: every row the database held survives, in both storage modes
- `RebootWhileDatabaseHeld` — the boot projects into memory and discloses the held database
- `RebootWithBacklogHeld` — the org files are ingested and the watch loop runs while the read-only backlog has not moved (D108.a)
- `RebuildViews` — a watch opened before a `rebuild_views` keeps receiving changes after it and holds what its rebuilt view holds
- `ReceiverCreateBlock` — a peer-authored block under an owner-authored parent, and its arrival on the owner after a reverse round.
- `ReleaseBacklog` — the backlog the boot left behind is ingested by the watch loop once its files can be read
- `ReleaseDatabaseAndRestart` — the restart after the release opens the real database and the held condition ends
- `ReleaseHeld` — see `HoldDispatch`
- `RemoteListSync` — the round drives the REAL [`holon_connections::sync_once`] over a fixture peer and the real mirror table; the invariant then asserts the mirror equals the peer's list.
- `RenameRefusedRecipe` — a renamed refused file leaves its format's group under the old path and stays in it under the new one, whether or not it has a document (D71.b)
- `RewriteFromStore` — the file gets the store's content back and the store keeps every block
- `SaveRefusedRecipe` — every refused file of one format is ONE `vault-ingest-failed` condition that counts them and names the first few (D71.b)
- `Search` — the hit set equals the reference model's literal substring match over block content and the searchable fields of every type declaring search, folded by Unicode simple case folding, with pattern metacharacters matching themselves and an empty query returning nothing. Each hit shows its title's first line, and under it the other lines of the matched field that contain the query.
- `SecondWriterRefused` — a second session on a held vault is refused by the writer lock, names the holder and writes nothing
- `SetHome` — Go Home follows the setting: another page, a dangling id, or no setting (the `home-not-set` condition)
- `SetTypedEntityField` — a `set_field` lands in the matview.
- `StartApp` — application startup + seeded sidebar watch
- `StructuralKeyBurst` — a structural op decides on the block and parent that earlier admitted keys produced, not on a projection that has not caught up with them
- `TouchFile` — a new stamp without new bytes changes nothing in the store
- `UnsharePage` — `unshare` on the owner: the page, its lines and its org file stay the owner's, the mark goes, and the receiver keeps the copy it has. The file is in step at the end, or carries an outside edit Holon has not read, or is held: then the end is refused until the user leaves the hold.
- `WritePrivateFieldGenerically` — `parent_id` and `sort_key` are written only by `move_block` and its family, so no generic write can store a parent cycle or a sibling-order break

### Invariant ids

- `inv-advice-matview-matches-ref/matview`
- `inv-block-content/sql`
- `inv-block-ids-match-ref` — SQL projection block-id set vs ref non-seed block ids (coarse set equality)
- `inv-boundary-respected` — a cross-instance sharpening of `inv-audience-never-over-approximates`: that one asserts alignment inside ONE model, this one asserts it across a real second SUT.
- `inv-conditions-match-ref` — a transition that fails on purpose must leave a condition raised, not merely decline to write
- `inv-copies-stay-on-disk` — the state between the two saves of a cut & paste, where both files hold the block, with Holon writing to both (D229.b)
- `inv-crash-history-matches-ref` — the records a prior crash or a task panic leave, before and after a restart moves this run's record among the unshown ones (D-crash-history.a)
- `inv-crash-restore-copies-match-ref` — the store wins the restore, so the copy is the only place the file's version from before the save survives
- `inv-decompiled-rows-rendered`
- `inv-drawn-sibling-order` — the rows of every drawn collection vs the order the store gives their siblings, live queries included
- `inv-editable-text-has-draggable` — every editable_text/rendered_text in a block-profile subtree paired with a same-id draggable
- `inv-editor-caret-matches-ref`
- `inv-engine-views-match-reference` — a feed the projection never posted, a feed whose rows and cover disagree, and an engine that stopped
- `inv-frontend-no-error-widgets` — no Error widget in the laid-out BoundsRegistry (authoritative) or, absent geometry, the ViewModel tree
- `inv-loro-snapshot-covers-projection` — a Loro write that reached SQL but not the on-disk snapshot, so a crash or quit rolls Loro back behind SQL
- `inv-loro-ui-rows-match-ref` — the Loro render path's row vs the reference: resolved `is_page_row` for every ref-known block, and the edge fields (tags/requires/advice_suppressed/contributes_to) for non-seed blocks
- `inv-main-panel-shows-home` — after a first launch or a Go Home, and after a restart that keeps Main on Home, the Main panel root is the page the `:home:` setting names
- `inv-net-totality` — an operation the system can fire that the derived net does not describe, so every net-based analysis (conflicts, cycles, the marking oracle) silently reports on a partial world
- `inv-no-database-stuck` — a command that spins or blocks inside the engine, which freezes every later read and write of the session, and a failed watch that can no longer report one
- `inv-no-machine-keychain-access` — a harness that resolves the OS store instead of the injected in-memory one
- `inv-offered-ops-pass-the-write-tier` — the operations offered on a block whose document is homed in a `WriteTier::ReadOnly` file
- `inv-read-only-home-refuses-writes` — a store-origin write against a block whose document is homed in a `WriteTier::ReadOnly` file
- `inv-remote-list-mirror-matches-ref` — the `RemoteListSync` transition runs the production round over the fixture peer and writes the local intents into the real mirror table; this compares that table, projected to the peer-authoritative columns, against the peer's list in the reference model.
- `inv-remote-list-peer-matches-ref` — the `RemoteListSync` transition runs the production round against the fake list app; this compares the app's stored entries against the reference model's app.
- `inv-render-only-block-draws-its-render` — a block whose only source child is a render draws that render, not a bare entity leaf
- `inv-self-page-ref-resolves` — a query block that names its own page yields exactly that page: the nearest page ancestor of the block that holds the query, also after the page is renamed.
- `inv-shape-gate-refuses-illegal-writes` — a Holon-side edit of a `decision` subtree, legal or not, one gesture at a time
- `inv-shape-sim-matches-authority` — every block write any transition makes near a tagged block, through any op the dispatcher routes
- `inv-shows-source-when-no-query`
- `inv-state-toggle-toy`
- `inv-two-writer-peer-writes-land` — generic ComposedSut StateMachineTest: per-tick reconcile + catalog check + non-vacuity floor
- `inv-typed-loro-matches-ref` — each type's live entities read straight off the Loro map vs `RefTypedEntities::expected_stored_typed_entity_rows`.
- `inv-unparseable-render-is-error-node` — a render source that does not parse draws an error naming the block and the parse error, never a silent `table()`
- `inv-value-fn-provider-arg-variance-13` — the ReactiveEngine / interpret_pure / ProviderCache coupling drops rows, churns Arc identity, or flickers
- `inv-value-fn-provider-identity` — a transient wrong StateToggle in an intermediate emission that a later structural re-render masks
- `inv-view-model-matches-store-at-quiescence` — a delta the commit point published but never projected, a delta the projection wrote but never published, and a reseed that leaves the read model holding rows Loro retracted
- `inv-viewmodel-entity-ids-subset-of-data` — a rendered entity id that is neither a root query-data row nor a ref-known block
- `inv-viewmodel-task-rows-have-state-toggle` — a rendered collection row backed by a task block carries no `state_toggle` in its own row scope (the flat-live-query page_title misfire: bugfunnel 2026-08-25-flat-query-task-rows-render-as-page-title-blobs)
- `inv-watch-context-rows-owned` — no `watch_context` row outlives the watch that registered it

### Known reds

- `accordion-backlink-rows-short-paint`
- `adoption-missing-owner-disclosure-load`
- `advice-dismiss-prod-session-row-missing`
- `advice-gate-weave-row-missing`
- `bad-render-quick-open`
- `blur-rung-vacuous-no-cell-leg`
- `boot-status-test-reaches-platform-store`
- `broken-copies-page-gets-new-file-at-boot`
- `bulk-add-sibling-order`
- `catalog-advice-step6-weave-dismiss`
- `cmd-click-open-tab-integration-state-write`
- `concurrent-keystroke-undo-steps-load`
- `cook-vault-rename-refusal-load-flake`
- `cooklang-read-only-split-block-refusal`
- `cooklang-read-only-write-refusal-any-op`
- `crash-restore-window-not-disclosed`
- `create-sql-read-repeat-budget`
- `cut-paste-duplicate-block-id`
- `decision-plain-text-properties-line-unencodable`
- `deletebackward-sql-reads-budget`
- `deleted-file-recreated-by-stale-page-mirror`
- `deleted-line-back-at-a-second-deletion`
- `deleted-page-rewritten-from-stale-page-mirror-pin`
- `dense-patch-cross-document-session-temp-dir-gone`
- `dense-patch-cross-document-write-back-late-load`
- `dense-patch-org-file-misses-agent-text`
- `dense-patch-readback-rolls-back-valid-patch-load`
- `dense-patch-tags-content-property-missing-load`
- `dogfood-replay-load-timeout`
- `drain-reassert-delete-no-fixed-point`
- `drain-rescue-child-sql-row-missing`
- `edited-copy-cut-paste-raises-unedited-two-files`
- `entry-under-peer-deleted-page-lost`
- `external-rewrite-drops-page-body`
- `failed-slot-create-loro-dispatch-keystrokes-run-anyway`
- `failed-slot-create-sqlonly-keystrokes-run-anyway`
- `focus-mismatch-ref-vs-engine`
- `folder-companion-subdir-fileless-page-not-homed-load`
- `fs-watcher-move-out-lost-remove`
- `fs-watcher-rename-no-pair-in-seen-list`
- `fs-watcher-stall`
- `fts-query-block-watch-view-create-fails`
- `half-born-node-never-settles`
- `hand-authored-renamed-recipe-refusal-not-disclosed-load`
- `holon-move-lost-at-a-rename`
- `holon-move-lost-at-a-rename-full-app`
- `identity-transfer-in-place-edit-misbound-load`
- `indent-writes-no-loro-op`
- `integration-toggle-load`
- `invite-refusal-unmapped-focus-root`
- `iroh-accept-drain-recv-stream`
- `iroh-accept-peer-never-closed`
- `iroh-init-drain-recv-stream`
- `iroh-nat-traversal-address-set`
- `iroh-proptest-fork-parent-aborted-before-first-case-load`
- `iroh-reverse-leg-imports-nothing-at-owner`
- `join-then-stale-second-join`
- `journal-feed-main-panel-still-loading`
- `journals-sibling-order-after-paste-copy`
- `kill-session-acknowledged-edit-lost`
- `lib-type-chars-home-profile-derived`
- `logseq-parity-caret-fold-lost-loro`
- `logseq-parity-corpus-replay-load-timeout`
- `logseq-parity-slash-menu-offers-no-delete`
- `loro-backend-change-count`
- `loro-move-false-cycle-duplicate-id`
- `metamorphic-undo-facet-unchanged`
- `metamorphic-undo-snapshot-missing`
- `mirror-two-projections-side-by-side`
- `mirrored-entity-authority-ops-missing`
- `mount-retitled-in-hold-after-refused-write-stays`
- `mount-save-after-exchange-loses-holon-change`
- `multiline-property-create-block-missing-load`
- `no-proptest-regressions-seed-file-under-load`
- `open-tab-panel-keeps-empty-cursor-subtree`
- `org-deep-text-ratio-under-load`
- `org-render-not-fixed-point-rationale-read-back`
- `org-render-not-fixed-point-rationale-read-back-timeout`
- `org-writeback-stream-dies-at-delete-document`
- `outside-save-replaced-by-page-write-back`
- `outside-write-without-loro-replaces-typed-text`
- `owner-heavy-indent-join-receiver-not-converged`
- `pairing-conflict-badge-conflict-copy-content-unpainted`
- `pairing-conflict-badge-long-copy-content-unpainted`
- `pairing-conflict-badge-long-copy-load-timeout`
- `pairing-conflict-badge-page-copy-unbadged`
- `paste-block-copy-sql-read-repeat-budget`
- `pinblock-lazy-day-page-shell`
- `proptest-sm-shrink-seen-transitions`
- `quarantine-named-table-row-missing-after-remedy`
- `quick-open-vault-scale-timeout`
- `read-model-never-seeded-sql-rows`
- `read-only-home-refuses-writes-moved-recipe`
- `readable-save-notice-given-twice`
- `reaper-deletes-saved-headless-newborn`
- `ref-diverge-content-ref-empty`
- `ref-diverge-content-text-drift`
- `ref-diverge-parent-reparent`
- `refused-file-corrected-line-lost`
- `refused-file-test-reads-a-renamed-file`
- `refused-profile-fix-clears-refusal-load-timeout`
- `restart-render-reads-budget`
- `returned-line-without-notice`
- `shadow-clock-ahead-of-fed-height`
- `shell-effect-stubborn-member-pid-race`
- `shell-log-paths-plant-under-a-planted-file`
- `shell-restart-pbt-load-timeout`
- `shell-restart-pid-file-held-by-live-runner`
- `shell-restart-readonly-pid-dir-ends-run`
- `shopping-mapping-cost-slo`
- `shutdown-orphans-late-file-event`
- `slot-reconcile-props-before-rebuild-under-load`
- `slot-withdrawn-last-claim-no-retraction`
- `snapshot-boot-restored-boot-timeout-under-load`
- `snapshot-boot-template-of-another-key-refusal`
- `split-doc-root-setup-org-sync-under-load`
- `split-on-decision-without-options-swallowed-dc1`
- `split-overtakes-held-set-field`
- `splitblock-caret-past-dense-projection-content`
- `stale-editor-buffer-drops-synced-edit`
- `structural-fileless-page-writeback-not-materialized-load`
- `task-state-clear-lost-across-cut-paste`
- `text-undo-manager-load`
- `todo-typed-after-search-jump-task-state`
- `toggle-state-sql-read-repeat-budget`
- `tui-dead-terminal-draw-panic-skips-shutdown`
- `tui-dead-terminal-shutdown-over-60s-load`
- `tui-inline-row-mount-unsettled-frame`
- `tui-refused-write-back-missing-from-log`
- `turso-block-query-source-round-trip`
- `twin-key-children-out-of-reach`
- `two-instance-one-way-share-receiver-org-missing`
- `two-instance-receiver-outside-sanctioned-audience`
- `typechars-no-focused-block`
- `typechars-sql-reads-budget`
- `typed-link-in-pasted-decision-block-file-disagrees`
- `typed-text-gone-after-focus-move-under-load`
- `typed-word-lost-when-its-line-becomes-a-page`
- `undo-concurrent-keystrokes-tail-lost-load`
- `undo-create-sibling-order`
- `undo-leaves-equal-letters-of-two-writers`
- `undo-prod-session-did-not-revert`
- `undone-option-delete-predicted-at-the-end`
- `vault-scale-main-panel-delivery`
- `view-order-ignores-query-order-and-direction`
- `wb-d6-stall-resurrects-deleted-line`
- `wb-d7-stall-splits-edited-line`
- `wide-e2e-shrinker-list-app-item-missing`
- `windowed-banner-toast-paint-load-flake`
- `windowed-breadcrumb-home-bar-keeps-view-root`
- `windowed-chrome-one-row-timeout-load`
- `windowed-clickblock-bounds-under-load`
- `windowed-empty-page-slot-first-key-not-consumed`
- `windowed-entity-not-in-bounds-under-load`
- `windowed-keyword-surface-stale-done-text`
- `windowed-nested-page-no-chevron-under-load`
- `windowed-page-empty-after-second-navigation`
- `windowed-previous-run-toast-box-under-load`
- `windowed-quick-open-enter-slot-pre-warm-timeout`
- `windowed-quick-open-fresh-slot-first-key-lost`
- `windowed-quick-open-fresh-slot-pre-warm-timeout`
- `windowed-quick-open-typing-slot-pre-warm-timeout`
- `windowed-reboot-misses-observability-caps`
- `windowed-seeded-secret-pre-warm-timeout`
- `windowed-selectable-block-of-height-zero`
- `windowed-setfield-popup-pre-warm-timeout`
- `windowed-shape-gate-split-anchor-not-simulated`
- `windowed-splitblock-no-editable-surface`
- `writeback-churning-file-stall-disclosed-twice`
- `writeback-undone-deletion-prune-deadline-load-flake`
- `writeorgfile-sql-reads-budget`

## Sources

Every derived part of this page, and where it comes from.

| Content | Source of truth |
|---|---|
| The transition list | `declare_e2e_transitions!` in `crates/holon-integration-tests/src/pbt/transitions/mod.rs` — an arch test already asserts one file per variant. |
| One-clause descriptions of unclaimed names | the `@pbt covers <slug> — <clause>` annotation of the module that declares the transition or the invariant id. |
| The invariant id universe | every `InvariantId("inv-…")` body, `capability_pair!` id override, and correspondence-family `id: "inv-…"` under `crates/`. |
| Open reds per area | [KeystoneKnownReds.md](../Testing/KeystoneKnownReds.md) — a key is listed only while its `Status` is `known-red`. |
| Path and link freshness | the working tree; a cell naming a file that does not exist fails generation. |

What stays hand-written in [`featuremap.yaml`](featuremap.yaml): the grouping of transitions and invariants into features Martin would name, the one-clause descriptions, and the "Ruled by" column linking each to its decision.
