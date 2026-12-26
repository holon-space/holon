# ADR 0003: All-in-LoroTree Architecture

**Status:** Accepted (2026-03-26) — **Amended 2026-07-21** by [ADR 0003 Amendment: Per-container LoroTrees + stitching layer](0003-amendment-multi-tree.md) (the single-global-tree decision is reopened for the multi-container sharing shape; see ADR 0028 §5/§7)
**Deciders:** Martin
**Context:** Cross-device sync, collaboration, block/document unification

## Problem

Without this decision there is a hard boundary between Documents and Blocks:
- Documents = org files, each backed by one LoroDoc with blocks as LoroMaps
- Sharing granularity is per-file (too coarse for collaboration)
- Moving blocks across files loses Loro history
- Promoting block→document requires migration (table change, URI rewrites, child updates)
- URI scheme complexity: `block:`, `doc:`, `holon-doc://` across 30+ files

## Options Considered

1. **Status quo** (one LoroDoc per file, blocks as LoroMaps) — can't share subtrees
2. **Block-as-LoroDoc** (each block is its own LoroDoc) — fragmented undo, no tree invariants
3. **LoroTree per file** — better tree ops but still per-file, can't share subtrees
4. **LoroTree for structure + per-block content LoroDocs** — two layers, complex
5. **All-in-LoroTree** (chosen) — one global LoroTree, all data in `get_meta()`, tree splitting for sharing

## Decision: All-in-LoroTree

One global LoroTree in a single LoroDoc. Each tree node's `get_meta()` LoroMap stores all block data: content (as nested LoroText), properties, timestamps. Documents are just blocks with the tag `Page`.

Today `LoroDocumentStore` (`crates/holon-loro/src/loro_document_store.rs`) holds two documents: the replicated global document and a device-local layout document. Each share has its own LoroDoc.

### Why not per-block content LoroDocs?

- Per-block undo history is not useful to users in practice
- Unified undo (structure + content in one LoroDoc) is more intuitive — validated by spike
- Lazy loading benefit is marginal (initial sync is infrequent)
- The two-layer architecture adds significant complexity (LRU cache, split-brain, content doc store)

### Sharing model

Collaboration uses **fork-and-prune**: fork the global tree, reparent the target subtree to root, delete everything else, shallow_snapshot, import into a shared LoroDoc. Mount nodes in the personal tree reference shared trees.

**Critical finding from spike:** Must reparent subtree to root BEFORE deleting its parent. LoroTree.delete() hides all descendants — if the parent is deleted first, the subtree becomes invisible.

### Spike validation (experiments/lorotree-spike/)

37/37 tests pass, confirming:
- LoroTree CRUD with nested LoroText containers
- Fork-and-prune with reparent-first approach
- Unified UndoManager across structure + content operations
- Two-peer sync with concurrent edit merge and cycle resolution
- Shallow snapshot GC: 68% size reduction after subtree extraction
- 10k nodes with content: 368 KB snapshot

### Tree node metadata layout

```
get_meta() LoroMap:
├── id: String (stable block id, the SQL primary key)
├── content_raw: LoroText (CRDT text content)
├── source_code: LoroText (for source blocks)
├── content_type: String ("text" | "source" | "image")
├── source_language: String
├── source_name: String
├── source_header_args: String
├── properties_map: LoroMap (one key per property: task_state, priority, etc.)
├── tags: String (JSON array; the tag `Page` marks a page)
├── requires, advice_suppressed, contributes_to: String (JSON arrays of block ids)
├── created_at: i64
└── updated_at: i64
```

### What's eliminated

- `document` table in Turso
- `Document` entity type
- `doc:` and `holon-doc://` URI schemes (pages use `block:`)
- `EntityUri::doc()`, `is_doc()`, `is_document()`, `doc_uri_map`
- `LoroDocumentStore` per-file HashMap (replaced by single global LoroDoc)
- Manual cycle detection, children list management, tombstone logic
- `blocks_by_id` and `children_by_parent` LoroMap containers

### What's gained

- Block↔document promotion = one metadata change (the `Page` tag)
- Cross-file moves = native LoroTree.mov() with history preserved
- Subtree sharing via fork-and-prune (content history preserved)
- Native CRDT cycle detection, cascading delete, fractional indexing
- Unified undo across structure + content (today through one undo stack, `crates/holon-core/src/undo.rs`, not through one Loro `UndoManager`: the stack replays inverse operations and hands text typed into an editor with a content cell (TUI and blit) to Loro's undo manager, `crates/holon-loro/src/text_undo.rs`)
- Single URI scheme for blocks and pages

### Implementation findings

**Reintegration requires full CRDT history.** When unsharing a subtree and merging collaborative edits back into the personal tree, the shared doc must have been extracted with `HistoryRetention::Full` (or `Since`). Shallow snapshots (`None`) create a new CRDT base state with no shared operation lineage — edits made in the shared doc won't merge back. This means:
- One-time "export and forget" sharing → `None` is fine (smallest snapshot)
- Collaboration where you might unshare later → must use `Full` or `Since`

Today the product shares only with `None` (`Retention` in `crates/holon-loro/src/loro_share_backend.rs`), and it calls neither `unmount` nor `gc_after_extraction`. An owner who unshares keeps the page without a merge: `unshare` copies the current lines into the main document (`crates/holon-loro/src/subtree_copy.rs`), which needs no history.

**Reparent before delete is mandatory.** `LoroTree.delete()` hides all descendants. The subtree root must be moved to the tree root *before* deleting its parent in the fork-and-prune algorithm.

**Production code:** `crates/holon-loro/src/shared_tree.rs` — `extract_subtree`, `share_subtree`, `create_mount_node`, `is_mount_node`, `read_mount_info`, `unmount`, `gc_after_extraction`.

### Iroh 0.96 sync findings

**ALPN registration required on both sides.** Both the initiator and acceptor endpoints must register the ALPNs they use via `Endpoint::builder(preset).alpns(vec![...]).bind()`. Without this, the QUIC handshake fails with "peer doesn't support any known protocol."

**QUIC connection lifetime is critical.** When using bidirectional streams, the initiator's `Connection` must be kept alive until the acceptor has finished reading. If the initiator drops the `Connection` after calling `send.finish()`, the QUIC connection is torn down before the acceptor can read the last frame. So both sides drain the receive stream to its end, and then the initiator closes the connection. The caller can drop the returned `Connection` at once.

**Relay mode disabled.** `create_endpoint()` and `create_endpoint_with_key()` use `RelayMode::Disabled`, which avoids interference from Iroh's relay infrastructure during tests. The product uses the same functions today. NAT traversal needs a relay.

**Tests must run serialized.** Iroh endpoints bind to random ports, but concurrent test runs can interfere via the relay or discovery system. All Iroh sync tests use `#[serial_test::serial]`.

**Incremental sync protocol (VV-based):**
1. Initiator sends its hello: the protocol name, its VersionVector and what it knows about the versions of its paired devices
2. Acceptor receives the hello, computes delta (updates the initiator is missing), sends delta + its own hello
3. Initiator applies delta, computes its delta using peer's VV, sends it
4. Acceptor applies initiator's delta
5. Both sides converge — bidirectional concurrent edits merge correctly via Loro CRDT

**Production code:** `crates/holon-loro/src/iroh_sync_adapter.rs` — `sync_doc_initiate_enrolled`, `sync_doc_handle_connection`, `create_endpoint`, `make_alpn`, `SharedTreeSyncManager`.

## References

- [Loro LoroTree](https://loro.dev/blog/movable-tree) — Kleppmann's movable tree CRDT
- [Loro Protocol](https://loro.dev/blog/loro-protocol) — multi-room multiplexed sync
- [LogSeq DB version](https://github.com/logseq/docs/blob/master/db-version.md) — block/page unification precedent
- Spike code: `experiments/lorotree-spike/src/tests/`
