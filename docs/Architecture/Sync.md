# Sync Infrastructure

*Part of [Architecture](../Architecture.md). Reconciled with code on 2026-09-03.*



The Loro CRDT and device sync live in `crates/holon-loro`, their wiring in `crates/holon-loro-wiring`, file sync in `crates/holon-filesystem` and `crates/holon-orgmode`, and the sync of external systems in `crates/holon-mcp-client`.

The core architectural pattern is **Authority + Projection**: each entity type has exactly one *authority* (the system that can refuse a write); Turso is uniformly downstream as a query-shaped projection of that authority. For blocks the authority is **Loro** (post the 2026-05 authority-flip — see the Cells plan); for external systems (Todoist, JIRA) the authority is the third-party API; for a file of a read-only format the authority is the file on disk.

Reads flow `authority → LoroProjection/BlockConsolidator → Turso → CDC → UI`. Writes flow `UI / MCP → OperationDispatcher → authority → LoroProjection/BlockConsolidator → Turso`. The UI never queries an authority directly; it reads cells, which read the projection. The code differs today: the UI reads the rows of matviews, and a content cell reads the authority. The one exception to both flows is an editor that uses a content cell (`Cell<String>`): the cell reads and writes the block's `LoroText` itself. The TUI and the blit frontend install the cell registry when Loro is on (`install_block_cell_registry` in `crates/holon-app/src/loro_seams.rs`). The GPUI app does not: its editor dispatches a `set_field` operation for each text change.

When Loro is disabled (SqlOnly mode), `LwwTextCellBacking` (implemented, `crates/holon-core/src/cell.rs`) substitutes the Loro-backed text cell with last-write-wins semantics — same cell interface, different protocol. `LwwScalarBacking` (scalar fields, `crates/holon-core/src/cell.rs`) is implemented and wired: `SqlOnlyCellRegistry` (`crates/holon-core/src/sql_cell_registry.rs`) resolves scalar SqlOnly cells to a live `LwwScalarBacking`.

### Loro CRDT Integration Overview

Convergence is not preservation: devices agree on which container won, so the loss of a lazily created container is silent (pin: `crates/holon-loro/tests/slot_loro_mechanics.rs`, step 0 (e); rule: Replication §9, invariant 8).

**What is Loro?**

[Loro](https://loro.dev) is a high-performance Conflict-free Replicated Data Type (CRDT) library written in Rust. CRDTs enable multiple users to edit the same data simultaneously without coordination, automatically merging changes in a mathematically consistent way. Loro provides rich data structures (text, lists, maps, trees) optimized for real-time collaboration.

**Why Loro?**

Holon uses Loro for **user-owned content** (notes, blocks, internal tasks) because:

1. **Offline-First Editing**: Users can work without network connectivity; changes merge automatically when reconnected
2. **Automatic Conflict Resolution**: Concurrent edits from multiple devices/users merge deterministically without manual intervention
3. **Peer-to-Peer Sync**: No central server required—devices can sync directly via Iroh P2P
4. **Strong Eventual Consistency**: All replicas converge to the same state regardless of operation order
5. **Performance**: Loro is optimized for large documents with efficient delta sync
6. **Small projection writes**: a Loro commit writes only the changed blocks to Turso, and a commit that changes no projected field writes no row

**How Loro Fits into Holon's Architecture (post-Phase-2)**

Holon uses a **hybrid data model** where different storage technologies are used for different types of data. The core architectural insight is **Authority + Projection**: Loro is the *authority* for blocks (the system that can refuse a write); Turso is the *projection* of authoritative state into a queryable SQL surface; a cell is the in-memory read and write handle of one block field.

```
┌────────────────────────────────────────────────────────────────┐
│                       UNIFIED VIEW LAYER                        │
│         (UI reads the projection; an editor cell reads Loro)    │
└───────────────┬──────────────────────────────┬─────────────────┘
                │                              │
┌───────────────▼──────────────────┐  ┌───────▼──────────────────┐
│     OWNED DATA                   │  │  EXTERNAL DATA           │
│                                  │  │  (QueryableCache + APIs) │
│  Reactive rows (CDC)             │  ├──────────────────────────┤
│         ▲                        │  │ • Todoist tasks          │
│         │ project from           │  │ • JIRA issues (future)   │
│  ┌──────┴──────────────────────┐ │  │ • Gmail emails (future)  │
│  │  Turso (projection only)    │ │  │                          │
│  │  - matviews, IVM, query     │ │  │ ✓ Server-authoritative   │
│  │  - written by               │ │  │ ✓ Writes by MCP tool call│
│  │    BlockConsolidator        │ │  │ ✓ Turso projection       │
│  └──────┬──────────────────────┘ │  └──────────────────────────┘
│         ▲ projects from           │
│         │ changed nodes           │
│  ┌──────┴──────────────────────┐ │
│  │  Loro CRDT (authority)      │ │
│  │  - all block writes commit  │ │
│  │  - on_loro_changed drives   │ │
│  │    the projection           │ │
│  └──────┬──────────────────────┘ │
│         ▲                        │
│  Sync Adapters (transport only): │
│  ┌──────┴───┐  ┌──────────────┐ │
│  │ Iroh P2P │  │ Local persist│ │
│  └──────────┘  └──────────────┘ │
│                                  │
│  Data Sources/Sinks:             │
│  ┌──────────┐  ┌──────────────┐ │
│  │ OrgMode  │  │  UI / chord  │ │
│  │ (ingest  │  │  ops (write  │ │
│  │  → Loro) │  │  → Loro)     │ │
│  │          │  │              │ │
│  └──────────┘  └──────────────┘ │
└──────────────────────────────────┘
```

**Key Distinctions**:

- **Loro = the authoritative block adapter under the default wiring** (post-2026-05 authority-flip; the block *domain* remains canonical per [ADR 0004](../adr/0004-domain-adapter-actor-split.md) — authority is a DI choice, not a permanent property of Loro). Block writes land in the LoroDoc, fire `on_loro_changed`, and are projected to Turso by `LoroProjection` / `BlockConsolidator`. `LoroBlockOperations` serves the CRUD operations; `SqlBlockOperations` serves the structural operations and org ingest, and writes to Loro through `BlockCellRegistry`. **Exceptions in `BlockCellRegistry::write_field`** (`crates/holon-loro/src/block_cell_registry.rs`): it does not handle the fields `id`, `depth`, `content_type` and `source_name` or the `_expected_*` control fields, and `SqlBlockOperations::set_field` then writes them to SQL. Turso may hold the values of these fields without a Loro write. A write to a block that the Loro tree does not hold is refused with `BlockNotInWriteAuthority`; it does not fall back to SQL.
- **Turso = projection only** for blocks (with above carve-outs). The `block` table is downstream of Loro; matviews built on top of `block` (focus_roots, blocks_with_paths, etc.) project from there. Direct SQL writes to the `block` table outside `BlockConsolidator` and the startup-seed path are forbidden (archlint-enforced via the `sole_block_writer` smell — see [Archlint.md](Archlint.md)). The code differs today: `SqlOperationProvider` and (in SqlOnly mode) `SqlBlockOperations` write it too, and the lint allows them.
- **Sync Adapters (Iroh, local file persist)**: Transport-only. Iroh syncs Loro CRDT documents between devices via P2P. Local persistence serializes Loro state to disk. These are independently optional.
- **Org ingest** writes to Loro, at boot and at runtime: it creates, places, updates and deletes blocks through `BlockOrdering` (`SqlBlockOperations`), which writes to Loro through `BlockCellRegistry`. Only the fields that `write_field` does not handle go to SQL.
- **External Systems (right)**: Third-party data where the external API is authoritative. A change is sent as an MCP tool call, which the external system may reject. Their cell registries (Phase F5 follow-up) will give consumers the same uniform read interface.

**Component Decomposition and Independence**

Loro and OrgMode are independently toggleable via environment variables. Iroh is a cargo feature:

| Component | Env Var | Default |
|-----------|---------|---------|
| OrgMode | `HOLON_VAULT_ROOT` (path) | OFF |
| Loro | `HOLON_CRDT_ENABLED` (truthy) | ON (`HolonConfig::crdt_enabled` in `crates/holon-frontend/src/config.rs`, ruling D69.a) |
| Iroh | none (cargo feature `iroh-sync`) | compiled in on native builds; it opens an endpoint only for a share or a pairing |

> **Vault contract (Model.md invariant 11):** the `HOLON_VAULT_ROOT` directory
> must not be under a byte-level file syncer (Syncthing/iCloud/Dropbox) while
> Loro P2P is active — a file replica belongs to exactly one consolidator;
> cross-device convergence travels through Loro. See
> [Replication](Replication.md) §6/§9 and the README warning.

All 4 combinations of OrgMode × Loro are valid:

| OrgMode | Loro | Behavior |
|---------|------|----------|
| OFF | OFF | Core app, Turso-direct writes via SqlOperationProvider, LWW (degraded mode for tests/SqlOnly) |
| ON | OFF | Org file sync, Turso-direct writes, LWW |
| OFF | ON | Loro authority, no org file watching, full cell layer |
| ON | ON | Full pipeline: org ingest and UI writes → Loro → projector → Turso → CDC → UI |

**Lost Update Prevention**

When Loro is enabled (the production configuration), block writes — from org ingest, UI, MCP, or P2P — land in Loro first, except the few fields that `BlockCellRegistry::write_field` leaves to SQL (see Key Distinctions). This is critical because:

1. Org file changes are coarse-grained ("block content is now X"), not character-level diffs
2. If org writes bypassed Loro and went directly to Turso, concurrent P2P changes could be silently overwritten
3. By routing through Loro, the CRDT diffs the incoming content against known state and applies character-level operations (RGA), preserving concurrent remote edits
4. The `BlockCellRegistry` returns `LoroTextCellBacking` for `content`, ensuring chord-op text writes (split, join, embed) preserve op-level merge fidelity

When Loro is disabled (SqlOnly mode), `LwwTextCellBacking` substitutes the Loro-backed text cell with last-write-wins semantics for direct cell writes. There is no P2P sync in this mode; conflicts can only arise from OrgMode file changes racing with UI operations.

### An outside edit of a file against a change in Holon

One rule holds with and without Loro. The ingest of an org file compares the file with its Base (the content both sides last agreed on, held in the `BaseStore` and, across a restart, in `.holon/bases`), never with the store, and merges per field:

- A field only one side changed takes that side's value. A field the file removed is a change.
- Text without formatting that both sides changed is merged base-3-way through a transient `LoroText` (the merge *function* only; nothing of it is stored). With Loro, the current text is read, merged and written under one hold of the document's write lock, and only the difference from the current text becomes ops. When both sides insert text into one word, or an edit is too large to merge, it is a conflict as below.
- Tags and other fields without an order take the adds and removes of both sides.
- Where both sides changed one field apart (a task state, a property, formatted text, the place), Holon's value stays, the `FileEditOverruled` condition names the field and the file's value, and a conflict copy keeps the whole file. A move in the file that Holon's move or deletion makes impossible is such a conflict.
- A block that Holon deleted or moved out of the page stays deleted or moved. If the file edited it, or added a block below a deleted one, the `FileEditOverruled` condition and a conflict copy keep the file's version. If the file held only a copy of a block that another page owned and Holon deleted, the block comes back as a block of that file, and `DeletedBlockKeptInFile` names it.
- A block the file deleted is deleted, unless Holon changed it or a block below it since the Base. Then it stays, the write-back puts it back, and the `DeletedBlockChangedInHolon` condition names the deleted block closest to the change. If another file holds a copy of the block, the deletion does not remove it. The block moves to that file. If only a block below the copied heading was deleted, that block comes back, and `DeletionUndoneBlockInOtherFile` names it until no copy holds it; then the deletion takes effect. If the block was edited, moved or got new children after Holon put it back, the deletion ends, the block stays, and `DeletionEndedByEdit` names it. If the copy and Holon's version were edited apart, both stay, and `BlockEditedInTwoFiles` names the block. The user's next deletion of the block from its own file decides: the copy wins, and `HolonEditOverruled` with a conflict copy keeps Holon's version. A page whose heading the file removed is not deleted. A block the file deleted from a copy also comes back when Holon then moves the copied block to the file's page, and `DeletedBlockChangedInHolon` names it. Holon keeps in memory only which blocks a copy had, so after a restart between the deletion and the move the block comes back without that condition.

A file without a Base, which Holon neither read nor wrote before, is read over the store's version of the page: the file's values win, and a block that the file lacks is deleted. If the store has a text that the file lacks, a conflict copy keeps the store's version and the `HolonEditOverruled` condition names the page. Text that Holon ships in a bundled asset does not count.

If the Base that the `file` row records is missing or does not match it, the file is also read over the store's version. `WritebackDegraded` says so, and no conflict copy is made. The file of a shared page is held instead ([ADR 0037](../adr/0037-shared-page-file-takes-outside-edits.md)).

Without Loro, SqlOnly keeps no record of a delete. At the first read of a file after a restart, a block that the store lacks comes back from the file, unless the `file` row says that the file was behind the store (an empty `content_hash`) and the Base holds the block. Then the delete stands.

**Loro Data Model in Holon**

Loro stores hierarchical block data in a `LoroTree` named `"blocks"` (constant `TREE_NAME` in `crates/holon-loro/src/loro_backend.rs`). The replicated global document and the device-local layout document (`DocScope` in `loro_document_store.rs`) each hold one such tree, and so does each shared subtree document. Each tree node carries a meta map for block fields. The old adjacency-list model (`blocks_by_id` / `children_by_parent` maps) was replaced with the tree structure.

| Container | Type | Purpose |
|-----------|------|---------|
| `"blocks"` tree | `LoroTree` | One tree per document; each node = one block; parent/child structure is native to the tree |

Each block contains:
- `content_type`, `content_raw` (or `source_*` for code blocks)
- `id` – the stable block id; the parent is the parent node in the tree, not a field
- `created_at`, `updated_at` – timestamps
- `properties_map` – a nested `LoroMap` with one JSON-encoded value per custom property

**Implementation Components**

| Component | Location | Purpose |
|-----------|----------|---------|
| `LoroModule` | `crates/holon-loro-wiring/src/loro_module.rs` | Standalone DI module for Loro services (registers `LoroBlockOperations`, cell backings) |
| `LoroBlockOperations` | `crates/holon-loro/src/loro_block_operations.rs` | `OperationProvider` for `entity_name="block"` — primary writer; translates set_field/create/delete to Loro mutations |
| `BlockCellRegistry` | `crates/holon-loro/src/block_cell_registry.rs` | Cell registry of the Loro mode: `LoroTextCellBacking` for `content`, `LoroMetaCellBacking` for the other fields. SqlOnly mode uses `SqlOnlyCellRegistry` |
| `LoroTextCellBacking` | `crates/holon-loro/src/loro_text_cell_backing.rs` | Wraps `LoroText` for `content`; produces TextOps + commit |
| `LoroSyncController` / `LoroProjection` | `crates/holon-loro/src/loro_sync_controller.rs` | Observes Loro doc commits (`subscribe_root`), drains the commit's dirty facts and re-reads only the changed nodes (event-driven, `O(changed)`), diffing against the in-memory `live` snapshot and projecting the delta into SQL. A full-document walk runs only to (re)seed `live`: cold boot, reseed-on-unsettled, and unarmed/oversized-batch bootstrap. `live`/watermark advance only after the sink write succeeds (atomic base advance) |
| `BlockConsolidator` | `crates/holon-loro/src/consolidator.rs` | The single writer that applies projected ops to Turso `block_raw`, through `SqlOperationProvider` |
| `LoroDocumentStore` | `crates/holon-loro/src/loro_document_store.rs` | Manages Loro CRDT documents on disk |
| `SqlOperationProvider` | `crates/holon/src/core/sql_operation_provider.rs` | Writes non-block entities, the SQL rows that `BlockConsolidator` projects, and blocks in SqlOnly mode |

**Data Flow: Authority + Projection (Loro enabled)**

```
  Chord op / UI / MCP
        │
        ▼
  OperationDispatcher (the TUI and blit editors: Cell<String>.apply_text_op, straight to LoroText)
        │
        ▼
  LoroBlockOperations / BlockCellRegistry → Loro mutation + commit ←── Iroh P2P
        │
        ▼ (on_loro_changed observes commit, diffs vs base)
  LoroProjection + BlockConsolidator (single writer)
        │
        ▼ (raw write; _change_origin carries the writing span's trace context)
  Turso block_raw INSERT/UPDATE/DELETE
        │
        ▼
  Turso commit updates the matviews (IVM), then CDC reports their changed rows
        │
        ├──▶ LiveData<Block> (BlockFeed) → OrgMode re-render
        ▼
  watch stream of each query → ReactiveRowSet → UI re-renders
```

**Data Flow: SqlOnly mode (degraded, tests / no-Loro builds)**

```
  UI edit / split / join (split and join read the text through a cell)
        ↓
  set_field
        ↓
  SqlOperationProvider → Turso (LWW) → CDC → UI
```

**There is no SQL→Loro path.** At boot, the file-sync controller ingests the vault files into the LoroDoc. The file-sync controller is **format-agnostic** (it speaks only to a `FileFormatAdapter` through the `FormatRegistry`) — the vault registry holds org plus the bundled wasm format plugins (`.cook`), and only org is written back (see the `FileFormatAdapter` section below).

**P2P Sync Flow (Iroh)**

```
Device A (initiator)                 Device B (acceptor)
       │                                  │
       │──── hello: version vector ──────>│
       │                                  │
       │<─── updates A lacks + hello ─────│
       │                                  │
       │──── updates B lacks ────────────>│
       │                                  │
       ▼                                  ▼
Loro CRDTs converge → materialize to Turso → CDC → UI
```

See [ADR 0001: Hybrid Sync Architecture](../adr/0001-hybrid-sync-architecture.md) for the complete architectural rationale.

### P2P Transport (Iroh)

`CollaborativeDoc` was removed. P2P transport is now handled by three focused components:

| Component | Location | Purpose |
|-----------|----------|---------|
| `SharedTreeSyncManager` / `sync_doc_*` | `crates/holon-loro/src/iroh_sync_adapter.rs` | `SharedTreeSyncManager` is the registry of the loaded shared documents. The `sync_doc_*` functions exchange version vectors and updates over an `iroh` connection |
| `IrohAdvertiser` | `crates/holon-loro/src/iroh_advertiser.rs` | Owns the one `iroh::Endpoint` that serves and syncs shares: serves every share by its ALPN and dials from the same endpoint; the pairing dial has its own ([Device endpoint](../Reference/SUBTREE_SHARING.md#device-endpoint)) |
| `LoroShareBackend` | `crates/holon-loro/src/loro_share_backend.rs` | Coordinates document sharing over P2P; produces / consumes Loro export bytes |
| `multi_peer` (module) | `crates/holon-loro/src/multi_peer.rs` | Multi-peer sync infrastructure for property-based tests (`DirectSync`, `PeerState`, `GroupState`); no product code uses it |

Iroh P2P is optional at compile time (cargo feature `iroh-sync`). On WASM, Iroh is unavailable and documents operate in local-only mode.

**History trim rule.** Each sync handshake (protocol `holon-sync`, version 3) carries the sender's version vector and its map `device -> last known version vector` (`crates/holon-loro/src/peer_versions.rs`); the receiver merges it, per device the larger vector, after it imported the sender's delta, and persists it beside the store. The global document's compacting snapshot trims only below the meet of that map and its own version, so no paired device can send an update that depends on trimmed history. A device with no recorded peer does not trim. A peer the store would still refuse (one that joined after a trim without adopting the history, or one that speaks an older protocol) raises a `PeerUpdateRefused` or `SyncProtocolMismatch` condition on the refusing device.

**One exchange, its parts and its limits.** Shares and the pairing use the same exchange (protocol `holon-sync`, version 3, `crates/holon-loro/src/iroh_sync_adapter.rs`). Each side sends one hello and one update. An update is its total length and then its parts; the reader takes memory for the part that comes next, never for the length that the peer names. It imports an update only when all parts are there, so a cut leaves each document as it was or with the complete update; the next round starts again from the versions. Only the first exchange of an accept has a limit for all of it; any other copy has none, because a large store on a slow link needs minutes:

| Limit | Value | What it bounds | When it ends the exchange |
|---|---|---|---|
| `CONNECT_TIMEOUT` | 30 s | the dial until the connection stands | the dial fails; a share tries again later |
| `accept_limit` (`loro_share_backend.rs`) | 30 s | the dial and the whole first exchange of an accept, which runs inside the operation | the accept fails with a message and leaves nothing new |
| `PART_TIMEOUT` | 30 s | one part of an update, one hello, the opening and the close of the stream | `PeerSilent` |
| `ANSWER_TIMEOUT` | 5 min | the time in which the peer imports one update and exports the next, when no byte can arrive | `PeerSilent` |
| idle limit of the connection | 30 s without any packet (`iroh`) | a link or a device that is gone | the connection is lost |
| `MAX_HELLO` | 1 MiB | one hello | an error |
| `MAX_UPDATE` | 1 GiB | one update, checked by the sender and by the reader before it takes memory | `UpdateTooLarge`; the peer learns the length from the close of the connection |

`PeerSilent` and `UpdateTooLarge` raise a `SyncStopped` condition with the reason, and a share is not dialed again at once for an update that is too large. A peer that speaks another protocol version gets nothing, and this device raises `SyncProtocolMismatch`, whichever side dialed.

**Paired-device sync.** Two devices of one owner keep the whole global document equal after the pair: one worker per device runs one bidirectional round with every paired device after a local commit (debounced), at start and at resume; imports never start a round; an unreachable peer raises a sticky condition. The worker reads the ONE device list that #1671 owns. Model, scenarios and the impl cards: [ADR 0033 §8](../adr/0033-own-device-pairing-whole-store-replication.md) (rulings SEC1670 = a, SHARES1670 = a, ORGFILES1670 = a, DEVLIST1691, S2PAIR1665 = a). Proposed, not built: today the pair copies the store once and no round runs after it.

### LoroBackend (Document Repository)

The high-level repository implementation that provides the primary API for block document operations. `LoroBackend` wraps `LoroDocument` (an internal thin wrapper around `loro::LoroDoc`) and implements the repository trait hierarchy.

**Location**: `crates/holon-loro/src/loro_backend.rs`

```rust
pub struct LoroBackend {
    collab_doc: Arc<LoroDocument>,   // thin wrapper around loro::LoroDoc
    layout_doc: Option<Arc<LoroDocument>>,   // the device-local layout document
    subscribers: ChangeSubscribers<Block>,
    event_log: Arc<Mutex<EventRing<Change<Block>>>>,
    shared_trees: Option<Arc<dyn SharedTreeStore>>,
    mount_cache: MountCache,
    condition_bus: Option<Arc<ConditionBus>>,
    clock: Arc<dyn Clock>,
}
```

Stable id → `TreeID` lookups go through the doc's stable-id index
(`crates/holon-loro/src/stable_id_index.rs`): one per `LoroDoc`, kept in the
doc-lock registry entry, complete (a miss means no live node carries the id),
fed by the doc's tree events plus `write_stable_id` (the only production writer
of `STABLE_ID`, pinned by an architecture rule); duplicates answer the smallest
`TreeID`.

**Trait Implementations:**

| Trait | Purpose |
|-------|---------|
| `CoreOperations` | CRUD operations: `get_block`, `create_block`, `update_block`, `delete_block`, `move_block` |
| `Lifecycle` | Document lifecycle: `create_new`, `open_existing`, `dispose` |
| `P2POperations` | Stubs: `connect_to_peer` and `accept_connections` return an error |
| `ChangeNotifications<Block>` | Reactive updates: `watch_changes_since`, `get_current_version` |

**Responsibilities:**

1. **Block Operations**: Creates, updates, moves, and deletes blocks in the Loro document
2. **Tree Management**: Maintains parent-child relationships via the `LoroTree`
3. **Change Notification**: Emits changes to subscribers for reactive UI updates
4. **Cycle Detection**: Prevents moving a block under its own descendant with `BlockMutation::validate`
5. **Batch Operations**: Supports `get_blocks`, `create_blocks`, `delete_blocks` for efficiency

`LoroBackend` does no P2P work: `LoroShareBackend` and `IrohAdvertiser` do.

**Component Interaction (Authority + Projection):**

```
┌──────────────────────────────────────────────────────────────────────────────┐
│                         Frontend (GPUI / TUI / MCP)                           │
└──────────────────────────────────┬───────────────────────────────────────────┘
                                   │
            ┌──────────────────────┼──────────────────────┐
            ▼                      ▼                      ▼
┌────────────────────┐  ┌───────────────────┐  ┌──────────────────┐
│ OrgMode Adapter    │  │ UI / Chord ops    │  │ Iroh P2P Sync    │
│ (file watcher/     │  │ via Operation-    │  │ (sync_doc_*)     │
│  writer; ingest    │  │ Dispatcher        │  │                  │
│  at boot and at    │  │                   │  │                  │
│  runtime)          │  │                   │  │                  │
└────────┬───────────┘  └────────┬──────────┘  └────────┬─────────┘
         │                       │                       │
         └───────────────────────┼───────────────────────┘
                                 ▼
┌──────────────────────────────────────────────────────────────────────────────┐
│                    Authority + Projection                                     │
│  ┌────────────────────────────────────────────────────────────────────────┐  │
│  │ Loro CRDT (authority for blocks, when Loro enabled)                    │  │
│  │ • LoroBlockOperations: set_field/create/delete → Loro mutations        │  │
│  │ • LoroBackend underneath: tree, text, meta containers                  │  │
│  │ • CRDT merge: concurrent edits resolved automatically                  │  │
│  │ • on_loro_changed observes commits → drives the projection             │  │
│  ├────────────────────────────────────────────────────────────────────────┤  │
│  │ LoroProjection / BlockConsolidator (when Loro enabled)                 │  │
│  │ • Reads the changed nodes and diffs them against its `live` snapshot   │  │
│  │ • Applies to Turso via raw INSERT/UPDATE/DELETE                        │  │
│  │ • The ONLY runtime writer to `block`, but for the fields left to SQL   │  │
│  ├────────────────────────────────────────────────────────────────────────┤  │
│  │ SqlOperationProvider (SqlOnly mode — Loro disabled, tests / dev)       │  │
│  │ • Direct SQL writes to Turso (last-write-wins)                         │  │
│  │ • Replaced by LoroBlockOperations when Loro is enabled                 │  │
│  ├────────────────────────────────────────────────────────────────────────┤  │
│  │ Turso (always present — SQL projection + matview + CDC)                │  │
│  │ • Projection of resolved authority state                               │  │
│  │ • CDC fires on every projector write → reactive rows → UI              │  │
│  └────────────────────────────────────────────────────────────────────────┘  │
└──────────────────────────────────────────────────────────────────────────────┘
```

**Change Notification Pattern:**

LoroBackend emits changes to subscribers after each mutation:

```rust
// After create_block, update_block, delete_block, move_block:
self.emit_change(Change::Created { data: block, origin: ChangeOrigin::Local { ... } });

// Subscribers receive via watch_changes_since():
let stream = backend.watch_changes_since(StreamPosition::Beginning).await;
stream.for_each(|batch| {
    for change in batch {
        match change {
            Change::Created { data, .. } => { /* new block */ }
            Change::Updated { id, data, .. } => { /* modified block */ }
            Change::Deleted { id, .. } => { /* deleted block */ }
        }
    }
}).await;
```

**Helper Trait:**

LoroBackend uses one helper trait for cleaner Loro container access:

| Trait | Purpose |
|-------|---------|
| `LoroMapExt` | `get_typed()` for type-safe value extraction from LoroMap |

**Content Serialization:**

Block content is a `BlockContent` enum:

```rust
// crates/holon-api/src/block.rs
pub enum BlockContent {
    Text { raw: String },
    RichText { text: String, marks: ... },
    Source(SourceBlock),
    Image { path: String },
}

pub struct SourceBlock {
    language: Option<String>,
    source: String,
    name: Option<String>,
    header_args: HashMap<String, Value>,
}
```

Helper functions serialize content to/from Loro maps:

| Function | Purpose |
|----------|---------|
| `read_content_from_meta(meta)` | Deserializes `BlockContent` from Loro fields (handles backward compatibility with old string format) |
| `write_content_to_meta(meta, content)` | Serializes `BlockContent` fields (`content_type`, `content_raw`, or `source_*` fields) |
| `read_properties_from_meta(meta)` | Deserializes custom `properties` from the nested properties map |

Property writes have no symmetric helper — they go through `update_block_fields` into the per-property nested `LoroMap` (per-key LWW; see BlockEventStorm H3).

**Block Storage Fields:**

| Field | Type | Description |
|-------|------|-------------|
| `content_type` | String | "text", "source" or "image" |
| `content_raw` | LoroText | Raw text (for text blocks), or the path (for image blocks) |
| `source_language` | String? | Language (for source blocks) |
| `source_code` | LoroText | Code content (for source blocks) |
| `source_name` | String? | Optional name (for source blocks) |
| `source_header_args` | JSON? | Header arguments (for source blocks) |
| `properties_map` | LoroMap | User-defined custom properties, one JSON-encoded value per key |
| `created_at` | i64 | Unix timestamp (ms) |
| `updated_at` | i64 | Unix timestamp (ms) |

The parent and the sibling order are the node's place in the `LoroTree`. A delete removes the node from the tree and empties its content containers. The execution results of a source block are not stored in Loro.

**Cycle Detection in `move_block`:**

Moving a block must not create a cycle in the tree hierarchy. The check lives in the backend-agnostic mutation layer, not in LoroBackend:

```rust
// crates/holon-api/src/block_mutation.rs
fn is_ancestor_or_self(ancestor: &EntityUri, start: &EntityUri, tree: &impl BlockTreeView) -> bool {
    // Walk from `start` up via tree.parent_of, with a seen-set against parent loops
}
```

Before moving block `A` under new parent `B`, the algorithm checks:
1. Walk from `B` up to root via parent links
2. If `A` is found during the walk → cycle detected → reject with error
3. Otherwise → move is safe → proceed

### Repository Trait Architecture

The repository pattern splits responsibilities across focused traits that backends can implement selectively:

**Location**: `crates/holon-api/src/repository.rs` (`ChangeNotifications<T>` in `crates/holon-api/src/streaming.rs`; `crates/holon/src/api/repository.rs` is a re-export shim)

```rust
// Core trait hierarchy
pub trait CoreOperations: Send + Sync { /* CRUD and batch operations */ }
pub trait Lifecycle: Send + Sync { /* Document creation and disposal */ }
pub trait P2POperations: Send + Sync { /* P2P networking */ }
pub trait ChangeNotifications<T>: Send + Sync { /* Real-time change streams */ }

// Supertrait combining all four
pub trait DocumentRepository:
    CoreOperations + Lifecycle + ChangeNotifications<Block> + P2POperations {}

// Blanket implementation - any type implementing all four automatically implements DocumentRepository
impl<T> DocumentRepository for T where
    T: CoreOperations + Lifecycle + ChangeNotifications<Block> + P2POperations {}
```

**Trait Details:**

| Trait | Key Methods | Use Case |
|-------|-------------|----------|
| `CoreOperations` | `get_block`, `create_block`, `update_block`, `delete_block`, `move_block`, batch variants | Required for all backends |
| `Lifecycle` | `create_new`, `open_existing`, `dispose` | Required for all backends |
| `P2POperations` | `get_node_id`, `connect_to_peer`, `accept_connections` | Optional - only for networked backends |
| `ChangeNotifications<Block>` | `watch_changes_since`, `get_current_version` | Optional - only for reactive backends |

**Backend Implementation Examples:**

```rust
// Backend without networking
struct MemoryBackend { /* ... */ }
impl CoreOperations for MemoryBackend { /* ... */ }
impl Lifecycle for MemoryBackend { /* ... */ }
impl ChangeNotifications<Block> for MemoryBackend { /* ... */ }

// Full-featured backend (LoroBackend)
struct LoroBackend { /* ... */ }
impl CoreOperations for LoroBackend { /* ... */ }
impl Lifecycle for LoroBackend { /* ... */ }
impl ChangeNotifications<Block> for LoroBackend { /* ... */ }
impl P2POperations for LoroBackend { /* ... */ }
// LoroBackend automatically implements DocumentRepository via blanket impl
```

**CoreOperations Methods:**

| Method | Purpose |
|--------|---------|
| `get_block(id)` | Retrieve single block by ID |
| `get_all_blocks(traversal)` | Get all blocks with depth filtering |
| `list_children(parent_id)` | Get ordered child IDs |
| `create_block(parent_id, content, id?)` | Create new block |
| `update_block(id, content)` | Update block content |
| `delete_block(id)` | Delete the block and its subtree |
| `move_block(id, new_parent, after?)` | Reparent block with position |
| `get_blocks(ids)` | Batch get |
| `create_blocks(blocks)` | Batch create (atomic) |
| `delete_blocks(ids)` | Batch delete |

### FileFormatAdapter (file-backed sync)

File-backed adapters share the parse-watch-write-echo-suppress loop. The format-specific surface is captured as the `FileFormatAdapter` trait in `crates/holon-core/src/file_format.rs`; the shape below is abridged:

```rust
pub trait FileFormatAdapter: Send + Sync {
    fn extensions(&self) -> &'static [&'static str];
    fn write_tier(&self) -> WriteTier;
    fn parse(&self, path: &Path, content: &str, parent_dir_id: &EntityUri, root: &Path)
        -> Result<FileFormatParseResult>;
    fn render_document(&self, doc: &Block, blocks: &[Block], file_path: &Path, file_id: &EntityUri)
        -> Result<Rendered>;
    fn render_blocks(&self, blocks: &[Block], file_path: &Path, file_id: &EntityUri) -> Result<Rendered>;
    fn doc_id_from_content(&self, content: &str) -> Result<Option<EntityUri>>;
}
```

`write_tier` has no default: an adapter that says nothing about its write half would inherit "writable" by silence, and be found out only by overwriting a user's file.

`FileSyncController` holds `formats: Arc<FormatRegistry>` (`crates/holon-filesystem/src/file_sync_controller.rs`) and routes parse + render through the trait; the watcher and the echo suppression (the per-file write-back net) stay generic, so no new sync controller is needed per format.

| Impl | Crate | Extensions | Write tier | In the vault registry |
|---|---|---|---|---|
| `OrgFormatAdapter` | `holon-orgmode/src/file_format.rs` | `org` | read-write | yes |
| `PluginFormatAdapter` | `holon-plugin-host/src/adapter.rs` | declared by each plugin sidecar (`cook` for the bundled cooklang plugin) | the sidecar's `write_tier` (`read_only` for cooklang) | yes, one per bundled plugin |
| `LogseqMarkdownAdapter` | `holon-markdown/src/logseq.rs` | `md`, `markdown` | read-only | no |
| `ObsidianMarkdownAdapter` | `holon-markdown/src/obsidian.rs` | `md`, `markdown` | read-only | no |

The app has one vault `FormatRegistry`, built from `OrgFormatAdapter` and the bundled `PluginFormatAdapter`s (`crates/holon-app/src/wiring.rs`). A container that binds no registry gets an org-only one (`resolve_format_registry` in `crates/holon-orgmode/src/di.rs`). Holon therefore reads no markdown vault today: only tests construct the two adapters of `crates/holon-markdown`, and the vault scan does not ingest a `.md` file. The two markdown adapters are held out deliberately: both claim `md`, and the registry refuses a duplicate extension at construction until a vault-flavor discriminator picks between them (ruling D56.a, comment at the registry construction in `wiring.rs`).

**Cooklang front matter.** Each front-matter key except `title` becomes one document property whose value is one text. A scalar keeps its own text and a list of scalars joins with `", "`. A nested value (a map, or a list holding a map or list) is stored as canonical JSON: source key order, integers and floats kept apart. A value JSON cannot hold losslessly (a non-string map key, a YAML tag, NaN or infinity) inside a nested value refuses the whole recipe by name with the path to the value. At top level a YAML tag, a non-string key and an empty (null) value, also inside a scalar list, are refused the same way, while a scalar or scalar list that holds NaN or infinity is kept as its YAML text. The unclosed-component-brace guard scans the body only, because a wrapped flow map in the front matter legitimately leaves a `{` open at a line end. No `.cook` writer exists. A future writer emits a nested value as block YAML (a small leaf map may use flow style), never as the embedded JSON string, and builds it from `yaml_from_property_text` in `guests/cooklang/src/metadata.rs`. `crates/holon-plugin-host/tests/cook_metadata_pbt.rs` pins the round trip. The code differs today: a key that differs from `title` only in letter case, and a `title` value that is not a string, become no property and are not refused, and the page takes its title from the file name unless a string `title` key exists. The code differs today: the brace guard skips the front matter only when its opening `---` is the first line of the file, while the cooklang parser also accepts front matter that starts later.

**Foreign markdown vaults are never written.** Both adapters report `WriteTier::ReadOnly`, and three layers enforce it: `FileSyncController` checks the write tier before it writes (`refuses_projection_change`), the adapter's `writeback_drops` refuses, and its render functions return an error. Pinned by `crates/holon-markdown/tests/write_guard.rs`; ingest is pinned by `logseq_ingest.rs` and `obsidian_ingest.rs`.

**A write-back never overwrites a change it did not read (ruling D70.d).** A write-back of a share mount file exchanges the two texts in one atomic step (`FileSystem::write_swapping`) and puts the user's text back when it is not the one that Holon read. Every other write-back is compare-and-rename: `FileSystem::read_stamped` returns the text with a `FileStamp` (inode, size, mtime, or "absent") taken from the open handle, and `FileSystem::write_if_unchanged` stages the new bytes in a temp file, re-checks the target against that stamp, and renames only on a match (`crates/holon-filesystem/src/fs_port.rs`). Only `holon-filesystem` can make a stamp, and there only the file-system adapters do, so a write-back takes the stamp of the read it is based on. A stamp is not content: a touch, a no-op save or a sync client's rewrite gives the file a new stamp over the same bytes. The write-back of each document is the per-file write-back net (ADR 0032 §9.5, `crates/holon-filesystem/src/writeback_net.rs`, effects in `crates/holon-filesystem/src/file_sync_controller/writeback.rs`): after a write that the stamp check rejects, or that another save replaced, the controller reads the file again. A new text puts `DiskChanged`, `ReadDisk` reads it, and `CatchUpIngest` fires on the new `OnDisk`. The same text as before the write is a disclosed `CatchUpWrite` failure with a retry. A write the disk does not take is a `CatchUpWrite` failure mark with a retry timer (100 ms, bounded) — the construction net revision 2 retires in favour of `tries` on the token (planned, not in the code; ADR 0032 §9.1, §9.5): the file stays Behind, `WritebackDisclosure::writeback_stalled` names it, and the retry or the next input clears it, and an external edit meanwhile is ingested at once because the ingest has its own retry; a rename moves the disclosure to the new path. A file whose stamp Holon owes (an id-less file the ingest normalized) stays Behind until the stamp lands, and a file whose hash did not change is not parsed again, so its blocks keep their ids. An ingest is the 3-way merge of the base, the store and the file, so a disk edit after a stalled write keeps the store's edit. The controller keeps the path tracked (`schedule_reingest`), at the last projection or, without one, at the text it read, so the watcher, the poll backstop or the next block-driven write-back re-ingests the user's change or cascades the delete. That tracking can put a path Holon never projected into `last_projection`, with `""` for a path read as absent; `poll_new_files` then skips it and `poll_tracked_files` picks it up. A block-driven write-back or re-render whose pending-external-change ingest wrote the file re-reads it before it writes. The remaining window is the interval between the re-check and the rename. A delete is not stamp-guarded. When a page's home moves, `materialize_page_identity_file` removes the old home file if it still carries the page's `#+ID:`, even when its bytes differ from Holon's last projection (store-wins), so a user edit made to the old home in that window is lost. Pinned by `crates/holon-orgmode/tests/writeback_compare_and_rename.rs`. A page the store no longer holds (a delete, or the undo of convert-to-page) leaves no file: its catch-up write removes the file instead of writing 0 bytes, under the same ownership proof (the bytes are Holon's last projection or still carry the page's `#+ID:`), and forgets the path's alias, home and last projection, so an undo writes the file anew. It refuses a file where another page has its home and a read-only file, and a path outside the vault never resolves. Pinned by `crates/holon-orgmode/tests/a_deleted_page_leaves_no_file.rs`.

#### Deferred adapter responsibilities (informed by the second impl)

Phase 1 of `docs/Plans/0006-pre-velocity-refactors.md` deferred two responsibilities to "decide once a markdown adapter exists." Now that it does, the verdict:

- **Image handling** (`materialize_images` + `ingest_images` in `FileSyncController`): stays in the controller. An image child is a `ContentType::Image` block with a relative file path on `block.content`; the disk-side materialize/ingest is format-agnostic. The format-specific bit is only the *syntax* (org's `[[file:path.png]]`), which lives in the adapter's parser/renderer. The markdown adapters produce no image blocks. No optional adapter method is needed.
- **`post_write_hook`** (renamed from `post_org_write_hook`): kept on the controller. Same shape applies to a vault (e.g. trigger an Obsidian plugin reload). The user-facing config key stays `hooks.post_org_write`. `PostWriteCommand` (`crates/holon-filesystem/src/post_write_command.rs`) runs it as a small net: a write puts its path into the one token `WriteWantsCommand`, and `RunCommand` takes that token and `CommandFree`, so there is at most one run at a time and always a whole run after the last write. Runs beside each other are not safe: concurrent `jj new` runs with the jj setting `snapshot.auto-update-stale=true` put older bytes back into the vault, which Holon then reads as an outside save. A failed run, or one that takes longer than 60 seconds, is the `post-write-command-failed` condition until the next good run. A write never waits for the command; a quit waits up to 5 seconds and never stops it.

### Sync Wiring (no EventBus)

There is **no EventBus**. An earlier design routed every change through a
`TursoEventBus` (publish/subscribe over an `events` table); it was decommissioned
once each source was wired to its sink directly. The authority (Loro for blocks)
projects into Turso through a single writer, and reactive consumers read the
projection back through a CDC-driven mirror.

The reactive read side downstream of CDC (matviews, `LiveData` and its
combinators, render caches, UI snapshots) is governed by the **derived-data
contract** — every derived holder equals a live recomputation at quiescence;
see [Reactivity.md](Reactivity.md) for the contract, its corollaries
(stateful re-grouping via `LiveData::group_by`, retraction-before-assertion,
atomic re-snapshot, combinator error policy) and its enforcement invariants.

**Location**: `crates/holon-loro/src/{loro_sync_controller,consolidator}.rs`,
`crates/holon-api/src/live_data.rs`. The residual `crates/holon-loro/src/event_bus.rs`
keeps only shared vocabulary (re-exports of `EventOrigin`, `PublishErrorTracker`, and the
`POSITION_AFTER_BLOCK_ID_PARAM` / `ROUTING_DOC_URI_KEY` param keys) — no bus.

**Block Flow (Authority → Projection → Reactive read):**

```
┌──────────────────────────────────────────────────────────────────────────────┐
│                              Block Sync Flow                                   │
└──────────────────────────────────────────────────────────────────────────────┘

  Org ingest / UI operation             Iroh P2P receives change
        │                                         │
        │                                         │
        ▼                                         ▼
  LoroBlockOperations /                   sync_doc_* / Iroh apply
  BlockCellRegistry
  (Loro mutation + commit)                (CRDT merge into LoroDoc)
        │                                         │
        └──────────────────┬──────────────────────┘
                           ▼
                  LoroSyncController.on_loro_changed
                  (observes commit, diffs vs base)
                           │
                           ▼
          LoroProjection / BlockConsolidator      ← single writer
          (writes block_raw; _change_origin carries the trace context)
                           │
                           ▼
        Turso commit → block matview → watch views (IVM)
                           │
                           ▼
        CDC → MatviewManager (one stream per watch)
                           │
            ┌──────────────┴──────────────────┐
            ▼                                 ▼
   LiveData<Block> (BlockFeed)         enrich_batch → ReactiveRowSet
            │                          (the UI rows of one query)
            ▼
   OrgMode re-render (FileSyncController,
   base-diff suppresses its own echoes)
```

A watched query reads a matview (`watch_view_*`), which the watches of the same statement share. `BlockFeed` is such a watch over `SELECT * FROM block`. A query that the engine cannot maintain as a matview has no watch view: `BackendEngine::eager_requery_stream` runs it again after CDC batches and sends the difference.

A Loro-backed cell does not wait for this stream: `Cell.signal()` fires from the commits of the LoroDoc.

`block_links` is not fed from this stream: `SqlOperationProvider::block_link_statements` derives its rows from the block's `marks` at the write boundary.

**Loop Prevention:** the `_change_origin` CDC column carries the trace context of
the writing span (`ChangeOrigin` in `crates/holon-api/src/streaming.rs`). It does
not carry the `EventOrigin` of a batch: `SqlOperationProvider` ignores that
argument. `FileSyncController` skips no ingest because the bytes equal its
`last_projection` map; that map holds the text of `Base`, the merge base. Holon's own write
puts `Base` and `OnDisk` at the written hash, so its watcher event reads an
unchanged `OnDisk` and enables nothing, and its own row writes render to the
recorded `Base.authority` (ADR 0032 §9.5, see [Replication](Replication.md) §3). The chain also terminates because CRDT
convergence makes re-applied writes no-ops.

**Disk at the base, store ahead:** the store wins (ADR 0032 §9, WB-restore.a).
Known limit: a user restore of the exact pre-edit bytes, made after a crash
between Holon's write and the stamp of its hash, is overwritten at the next boot.

**External caches (files, MCP integrations such as Todoist)** bypass blocks entirely:
they write their rows with `QueryableCache::apply_batch`. A task feeds the file cache
from the broadcast of `OrgModeSyncProvider` (`crates/holon-app/src/turso_seams.rs`),
and `McpSyncEngine` feeds the integration caches. They have no
shared feed like `BlockFeed`. The UI watches a query over these rows like a query
over blocks, so a changed row reaches the screen through the same CDC stream.

**Startup Sequencing:**

At startup, pending changes may exist in multiple sources. The defined sequence
prevents lost updates:

1. Turso loads from disk (instant, local)
2. Loro loads CRDT state from disk (includes offline P2P changes)
3. The initial scan compares each vault file with its Base and writes the file's changes to Loro
4. The scan flushes the projection. Its first pass diffs Loro against the SQL rows (`SinkReader`) and writes the difference to `block_raw`
5. After the scan, or after a time limit with an error in the log, `LoroSyncController` starts its reconcile loop (`wait_for_boot_gate`)
6. The file writer updates the .org files that are behind the store

Step 2 before step 3 ensures that Loro's P2P state is known before the file changes arrive.

External systems remain server-authoritative via the QueryableCache pattern above.

### Undo and redo

Two separate things carry the word "operation log" in this tree, and only one
of them answers cmd-z.

#### What runs: the in-process inverse journal

`OperationEngine` keeps an `UndoStack` of `UndoEntry` values in memory
(`crates/holon/src/api/operation_engine.rs`). A dispatched operation whose
`OpOrigin` is `User` journals the ops that reverse it (`journal_step`), unless
its provider declares it irreversible, or it reports field changes and none of
them changes a value. The operation holds its admission claim until the entry is in
the journal, so for operations with overlapping footprints the journal's order
is the write order (`crates/holon-api/src/admission.rs`). `undo()` pops the top entry, checks a precondition
against current state, and replays the inverse ops; a stale entry is dropped
with an error rather than approximated.

The stack does not survive a restart. Every journaled step writes a JSON
snapshot through the `UndoStore` trait. At boot,
`DispatchingOperationEngine::new_persistent` reads the snapshot only to count its
entries, starts with an empty stack, and the `UndoHistoryClearedAtBoot` condition
tells the user. The scope is the whole replica, and nothing about it is synced.

#### What also exists: the `operation` audit table

`OperationLogStore` and `OperationLogObserver`
(`crates/holon/src/core/operation_log.rs`, registered in
`crates/holon/src/di/registration.rs`) write an `operation` row per
executed operation of the user (`OpOrigin::User`), with its inverse, a status and denormalised display
columns. This table is real and is written in production.

It is **not** what undo reads. Nothing outside that module's own tests calls
`mark_undone` or `mark_redone`, so the status lifecycle
(`PendingSync` → `Synced` → `Undone` → `Cancelled`) never advances past the
initial state and the redo semantics the columns describe are unexercised.
Treat the table as an audit log, not as the undo mechanism. No frontend reads
it.

#### Target: text undo through the CRDT (Option A, ratified)

An inverse journal cannot undo typing safely. Its inverse is a value captured
at write time, so replaying it after a peer's characters merged into the same
line deletes the peer's characters as collateral damage. Only the CRDT can
take back one peer's characters and leave another's in place.

The ratified target (D115.A) therefore keeps ONE user-facing stack — the
journal — and delegates one entry kind to Loro:

- the journal stays the single order across both write legs;
- a **text-epoch marker** entry stands where a burst of typing happened, and
  its inverse is "ask the Loro `UndoManager` to undo one step";
- markers correspond 1:1 to the manager's undo groups (its merge interval),
  not to keystrokes;
- undo does **not** survive a restart (D116.a). The persisted journal is
  cleared at boot with a disclosed banner, which removes the
  marker-without-manager state by construction.

Today steps 0 to 4 are built (`crates/holon-loro/src/text_undo.rs`,
`UndoEntry::text_epoch`). Text undo through Loro works where the editor uses a
content cell: the TUI and blit. The GPUI app does not use the cell leg (step 5):
its undo of text replays the inverse `set_field`. The increments:

| # | Step |
|---|---|
| 0 | Honest Loro write origins: every seam names itself (`WriteOrigin`), so non-user writes can be excluded from an undo manager |
| 1 | Construct the `UndoManager` over the vault document, exclude the system origin prefix, set a merge interval — wire nothing |
| 2 | The text-epoch entry kind and the delegation in `OperationEngine::undo`/`redo` |
| 3 | Un-gate the keystone `undo_last_mutation` transition for Loro slices |
| 4 | Restart policy: clear the journal at boot, disclosed |
| 5 | Diagnose the windowed pre-keystroke hang, then flip the production cell leg |

**Compaction conflict, measured.** `LoroDocument::export_compact_snapshot`
exports a shallow snapshot and discards operation history before the current
frontier. A Loro-based undo depends on that history, so the two policies could
collide. Measured (`crates/holon-loro/tests/undo_history_trim_probe.rs`): they
do not collide in-process — a live `UndoManager` still reports `can_undo()`
after a compact export and its `undo()` produces the pre-typing text. A
manager built after reloading a compacted snapshot starts empty, which is
exactly the restart case D116.a already rules out of scope.

