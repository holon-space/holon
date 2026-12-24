Target Architecture: Persistent Reactive ViewModel (MVVM with FRP)

Core principle: A hierarchy of reactive ViewModel nodes, built once, updated in place via `Mutable<T>` (UI-local state — per-instance widget state and app-level singletons) and `Cell<T>` (entity field state). Every node handles its own part of a reactive update and pushes everything else down to its children.

## Three kinds of reactive state

The UI layer holds three distinct kinds of reactive state, with a clear cut between them:

| State kind | Tool | Examples | Authority |
|------------|------|----------|-----------|
| **Per-instance widget state** | `Mutable<T>` on the ViewModel node | tree-item `expanded`, view-mode-switcher selection, `on_hover` state, compose draft | None — UI-local. Lost on reload. Fold state is the exception: a chevron click also writes the block's `collapsed` field, and a tree item takes its first `expanded` value from that field. |
| **App-level UI singletons** | `Mutable<T>` on `UiState` (`crates/holon-frontend/src/reactive.rs`) | `focused_block`, `pending_caret_seed`, viewport | None — UI-local, but window-global: exactly one focused block per window, and focus must move atomically. Per-instance homes would let two editors both believe they hold focus. |
| **Entity field state** | `Cell<T>` from the per-entity cell registry | block `content`, block `completed`, block `parent_id` | The entity's authority (for blocks Loro, or SQL in SqlOnly mode; for a todoist-task the Todoist API, etc.) — see [Sync](Sync.md). Only blocks have a cell registry today, and the UI takes a cell only for the text of the TUI and blit editors. Nodes read every other field from their row data. |

**Why not one or the other?** Per-instance widget state needs *per-render-slot* identity: two same-id rows in different trees / regions / panes legitimately need independent expansion state, view mode, etc. (FU-1 lesson — migrating these to a `(uri, field)` registry would collapse them and reintroduce a same-id-collision bug class.) Entity field state needs *cross-consumer* identity: every consumer of `block.completed` for the same `block_uri` must see the same value, which is exactly what a `(uri, field)`-keyed registry gives.

The bar for `Cell<T>` is "has identity (uri+field), could be queried/persisted/synced." The bar for raw `Mutable<T>` is "per-instance widget state, no entity identity." Fail loud when this is mistaken.

## ViewModel principles

The ViewModel IS the per-instance state. Expand/collapse, view mode, and almost every other frontend state (except view sizes) is a ViewModel concern — a `Mutable<...>` field on the node that owns it. Not a rendering concern pushed to the platform, not a centralized HashMap. Exceptions: `UiState` keeps the `expand_toggle` fold state by target id, because a rebuilt tree must find it again; the session keeps the open state and width of a drawer by widget id; and scroll position lives in the frontend (GPUI `ListState`). A node writes no entity field state: it reads its row through the read-only `data` handle, and a TUI or blit editor resolves its text through the cell registry by `(uri, field)`.

Push-down updates (target): When an input changes (row data, template change, UI interaction), the affected node receives it and decides locally what to do. It updates itself and pushes changes down to its children. No external tree walk, no reconciliation, no "old tree vs new tree." Today, when a row changes, the collection driver interprets that row again (a sorted or grouped list: all its rows) and replaces its node; leaf nodes such as `text` and `state_toggle` also subscribe to the row's `data` handle and update their own props. A UI interaction sets a `Mutable` on the node that owns it.

One-way sync to frontends: The reactive ViewModel is shared by the native UIs (GPUI, TUI, blit) and the tests. GPUI subscribes to its Mutables and renders accordingly; TUI and blit draw frames from the current tree. Dioxus web and MCP get serialized `ViewModel` snapshots of it. Frontends don't own state — the ViewModel + cells do.

Minimal change propagation: Any change to one of the inputs triggers only the minimal changes throughout the computation DAG — computed columns, profile selection, per-row interpretation. Not a global re-interpretation of all blocks.

Change sources: row changes, cell signals (text of the TUI and blit editors) and per-VM Mutables (UI interactions). Each watched block has one `watch_ui` stream; its `Data` events carry the CDC of the block's own query into the block's `ReactiveRowSet`. All flow through the same signal-based reactive graph.

Item template (target): A collection's item template is a `Mutable<RenderExpr>` shared by its item nodes, so setting it once makes all items interpret themselves again. Today it is a plain `RenderExpr` in the collection's `ReactiveView`. A changed template arrives as a new render expression for the block, which builds a new `ReactiveView`.

Per-node state: Each node owns `Mutable<RenderExpr>` (its template) + `ReadOnlyMutable<Arc<DataRow>>` (its data; the handle of its row in `ReactiveRowSet`). The read-only type is load-bearing: the sole writable handle to a row lives inside `ReactiveRowSet` and `apply_change` is the sole writer, so a node `.set()`-ing its own data is a compile error — data flows in only; the node's writable surface is its template and its per-instance widget Mutables. Target: the node interprets itself from both signals. Today the collection driver interprets template and row into the node.

Structural changes (target): When the backend sends a new RenderExpr for a block, the root node handles the diff locally — keep matching children, create new ones, drop removed ones, recursively. Today the engine interprets a new tree and the GPUI `ReactiveShell` replaces its current tree with it; the shell's entity cache keeps the views whose keys the new tree still names. Inside a collection, `RenderEntityView` merges a new row node into the mounted one with `ReactiveViewModel::with_update`: it keeps matching children with their widget state, creates new ones and drops removed ones, recursively.

Implementation status: This architecture is IMPLEMENTED — `ReactiveViewModel` (`crates/holon-frontend/src/reactive_view_model.rs`) is the target, reusing the old name; it replaced the earlier snapshot-based `ReactiveViewModel` + `ReactiveViewKind` enum, and [RenderPipeline](RenderPipeline.md) cites it as the canonical shared-VM boundary. `ReactiveView` (`crates/holon-frontend/src/reactive_view.rs`) is part of the design, not a leftover: it is the reactive collection backing a node's children (`ReactiveViewModel.collection`). Sanctioned remainders: `UiState` (`crates/holon-frontend/src/reactive.rs`) holds the app-level UI singletons from the table above, and `UiState::viewport_generation` makes every watched tree interpret again. Viewport changes, `expand_toggle` fold changes and drawer toggles bump it — focus changes deliberately do NOT, so no global cascade on focus moves.

## Editable text in the UI

Text-editing widgets (`editable_text` builder, `EditorView`, etc.) consume `Cell<String>` returned by `BuilderServices::editable_text(uri, field)`. Today only `TuiModule`, which boots the TUI and blit, installs the registry behind it (`install_block_cell_registry`, with Loro on). The GPUI app has no editor cell, also with Loro on, because a write through the cell has no undo: its editor dispatches each text change as a `set_field`. The cell exposes:

- `current() -> String` — synchronous read of the live merged text
- `apply_text_op(TextOp)` — character-level insert/delete; Loro-backed cells preserve RGA history, LWW backings return an error
- `anchor_cursor` / `resolve_cursor` — cursor anchors that survive remote edits (Loro-backed); LWW backings return an error. Without an anchor the GPUI editor keeps the byte offset
- `remote_deltas() -> Stream<TextDelta>` — stream of remote-origin changes; editors use each item only as a wake-up and read `current()` again. An LWW backing sends an item with no ops for each value change

Chord ops (split, join, embed) read from the cell (`read_content_via_cells` → `cell.current()`) and write through the single `set_field` content-write seam, which routes through `BlockCellRegistry::write_field` (its `content` arm calls `cell.set`; in SqlOnly mode the write falls through to the SQL `set_field`); they never read the SQL projection directly for content. This dissolved the `BlockContentResolver` hatch from Phase 0+1 — cells ARE the live text source by construction (`BlockContentResolver` no longer exists; archlint bans its return).

See [Storage](Storage.md) for cell internals and [Operations](Operations.md) for the cells-vs-reflective-ops cut.

## Field authority and intent capture

> **The UI is responsible for displaying fields and capturing intent on them — not for their values.**

Ownership of values sits with the entity's authority, because display is many-to-one but authority can't be: two views showing the same block would otherwise both "own" its content. The editor is structurally just another replica with uncommitted local changes — same as a peer, a webhook, or a file reload. Its only legitimate privilege is the **optimistic fast path**: its changes apply locally without a round-trip because the user is watching. The moment an op signature accepts the UI's view of a field as truth-by-assertion (e.g. "split, and here is the full content"), the UI becomes a special replica whose changes overwrite instead of merge — and the asymmetry bites as soon as a second change source exists. Under Loro it is strictly worse: whole-content writes convert a CRDT merge into last-writer-wins.

A structural op decomposes into three responsibilities with three owners (worked example: splitting a Todoist task into two):

| Responsibility | Owner | Todoist-split example |
|---|---|---|
| **Intent capture** — live text deltas, caret, "split here" | UI | only the editor knows the caret and the in-flight keystrokes |
| **Distribution policy** — what the op does to each field | domain op on the **local authority** | new task inherits priority, status resets to open, subtasks stay |
| **Remote materialization** — turning the result into API calls | connector | `add-tasks` + `update-tasks` tool calls, rate limits, retries |

Two contracts follow:

1. **Structural ops are commit points.** Any pending editor state flushes through the normal merge path *before* the op executes, in one ordered dispatch (a single task awaiting commit then op — two fire-and-forget dispatches can reorder). The op then always computes against the authority's current state. Canonical failure from violating this: `Split position 8 exceeds content length 3` (2026-06-11) — `split_block` computed against backend content (`"797"`) using the editor's cursor byte into its pending text (`"ßñ😀中797"`); a commit only on blur leaves the two divergent until a blur fires.

   `FrontendSession` keeps this order for all frontends that write through operations (`crates/holon-frontend/src/typed_writes.rs`):
   - Of each block at most one typed write is on the way. Keys typed meanwhile join into one waiting write, whose `before` is the last text the store was sent.
   - An operation starts after the typed text of the blocks that it names. Undo, redo and `join_block` wait for the typed text of all blocks.
   - A refused text goes again with the next key, and at once when the caret leaves the block or an operation needs it. After a second refusal the person sees a notice with the whole text, and the waiting operations on that block fail.
   - A text whose write failed after the writer had started (`MayBeWritten`) is not sent again. The person sees a notice, because the text can be in the store already.
   - A write without an answer is shown after `ANSWER_LIMIT`. It is neither cut off nor sent again.

   The MCP server and the browser worker do not go through the session, so their undo does not wait for typed text. The TUI and blit editors write into the cell and have no answer to wait for.

2. **Sync-boundary batching lives in connectors, not widgets.** Batching keystrokes inside the editor until blur implements a sync-boundary transaction inside a UI widget — the cursor then indexes a revision the authority has never seen. The transaction belongs at the authority↔external boundary (a connector batches toward its API; Loro batches via the CRDT), while UI→local-authority stays per-keystroke (debounce is a write-path detail, not an ownership change). Blur becomes a flush *hint*, not the commit mechanism.

Intents that reference positions should carry an **anchor** (the revision the position was measured against, or a CRDT cursor via `anchor_cursor`), so the authority can transform the position if a merge landed in between — a bare byte offset is the same stale-pointer bug in miniature.