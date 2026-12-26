# Architectural Principles

This document describes the foundational architectural decisions that guide the design of Holon. These principles are stable and should not require frequent updates as the implementation evolves.

For detailed technical documentation, see `Architecture.md`.

## Foundational Goal: Trust Enables Flow

Every architectural decision ultimately serves one purpose: enabling users to achieve **flow states** through **trust**.

- Trust that nothing is forgotten
- Trust that the right thing is being worked on
- Trust that relevant context is accessible

This shapes our priorities: reliability over features, transparency over magic, user control over automation.

---

## Core Principle: External Systems as First-Class Citizens

Unlike traditional PKM tools that treat external systems as import/export targets, Holon treats them as primary data sources with full operational capability.

**Implications:**

1. **Lossless Storage**: Data from external systems is stored in a format as close to the source as possible. Deviations must be bijective (reversible), such as column renaming. This ensures:
   - All operations available in the external system can be performed locally
   - All data from the external system can be displayed without loss
   - Round-trip fidelity when syncing back

2. **Operations, Not Just Data**: We expose every useful operation that the external system's API provides, not just CRUD. Users can mark tasks complete, change priorities, move items between projects—all without leaving the app.

3. **Unified View, Diverse Sources**: Items from different systems can appear in the same query result and view. A project page can show Todoist tasks alongside JIRA issues alongside internal notes, each with its native capabilities intact.

---

## State Ownership

Every piece of state lives in the store whose owner authors it.

- **User-authored state** — blocks, their positions, tags, notes, properties —
  lives in the user's stores: org files and the CRDT document. Only there does
  it get the guarantees user data needs: it survives re-ingest, replicates
  across devices, participates in sharing, and answers to undo.
- **Provider-authored state** — the fields of an external entity — lives in
  that integration's cache table, refetchable from the source. Copying it
  into user stores would create a second copy with no answer to "which one
  wins" when the provider changes it.

The two meet through references, not through mixing: a block *links to* an
entity by its URI, and queries join the two stores on that key. What the user
says *about* an entity is user-authored and therefore lives in blocks; what
the entity *is* stays provider-authored in the cache. Putting user-authored
state anywhere else (for example, rows in a derived SQL table only) silently
demotes it to second-class data that a re-ingest or sync will drop; putting
provider-authored state into blocks turns every provider update into a
conflict.

---

## The Three Modes

Capture, Orient, and Flow are to ship as **default layout and profile configuration** (overridable by users), which is why no mode enum exists in the production codebase. The modes are a design vocabulary and a default set of layouts/profiles — not a built-in state machine. The default assets hold no layout or profile for a mode yet.

The UI architecture is organized around three modes that match how humans actually work:

### Capture Mode

**Purpose**: Quick input, get it out of my head

**Architectural Requirements**:

- Sub-100ms input latency for block creation
- Works offline with instant local commit
- Keyboard-driven quick add (global hotkey, command palette)
- Capture to current context (project/task) or to inbox
- Inbox that processes to zero

**Out of Scope**: Mobile-optimized capture, voice notes, email forwarding. These are better handled by integrated tools (Todoist, etc.). Holon's strength is integration, not competing on every feature.

### Orient Mode

**Purpose**: Big picture, daily/weekly reviews
**Architectural Requirements**:

- Watcher Dashboard with cross-system synthesis
- Efficient aggregation queries across all data sources
- CDC-driven real-time updates
- Risk/deadline/dependency analysis
- "Nothing forgotten" completeness guarantees

### Flow Mode

**Purpose**: Deep focus on present task

**Architectural Requirements**:

- Context Bundle assembly (related items across systems)
- Selective loading (only relevant context)
- Distraction hiding (non-relevant items filtered)
- Single-task view with all needed context
- Minimal UI chrome

---

## Context Bundles

When a user focuses on a project or task, the system assembles a **Context Bundle** (target, not built):

```
Context Bundle for "Project X"
├── Native Holon blocks about X
├── Todoist tasks in project X
├── JIRA issues linked to X
├── Calendar events tagged X
├── Gmail threads about X
└── Related items (via embeddings)
```

**Architectural Principles**:

1. Context Bundles are computed, not stored (derived from links + queries)
2. Links are explicit (user-created) or inferred (AI-generated with confidence scores)
3. Bundle assembly must be fast (<200ms for typical project)
4. Bundles update reactively as underlying data changes

---

## Data Flow Architecture

### Reactive Sync Pattern

Operations flow one-way without blocking the UI for responses:

```
User Action → Operation Dispatch → External/Internal System
                                          ↓
UI ← CDC Stream ← QueryableCache ← Sync Provider
```

**Key aspects:**

- Operations are "fire and forget"—the UI thread doesn't wait for a response. A caller that must show a failure awaits the result in a task
- Effects are observed through sync with the external system
- Changes propagate through the QueryableCache as a stream
- Internal and external modifications are treated identically

### Change Data Capture (CDC)

Changes propagate from storage to UI via CDC streams:

```
Database Write → Turso CDC → BatchWithMetadata<RowChange> → UI Stream
```

This architecture enables:

- Real-time UI updates without polling
- Distributed tracing through the entire pipeline
- Consistent handling of local and remote changes

### Trace Context Propagation

The Loro projection and an integration sync store trace context with each row that they create or update:

```
Frontend (trace_id) → Operation → Database (_change_origin column)
                                        ↓
                     CDC Callback reads trace context
                                        ↓
                     Change event includes origin trace
```

One Loro projection pass can write several commits; its rows carry the trace of the newest one. A delete, and a single-field write without Loro, stores no trace: its CDC event carries the trace that the row had.

This enables debugging, audit trails, and understanding causation across async boundaries.

---

## AI Services Architecture

> **Status: target architecture — not yet implemented.**

The Watcher, Integrator, and Guide are not hard-coded Rust services. They are realized as **declarative Petri-Net configuration**: AI agents are tokens placed on the net, and transitions like "Research" consume them. The Watcher/Integrator/Guide roles become the *default configuration* of tokens and transitions shipped with Holon — user-overridable, not wired in code. See [Vision/PetriNet.md](../Vision/PetriNet.md) §AI for how trust levels attach to transitions.

The three roles and their responsibilities remain the same conceptually:

- **Watcher** — monitoring, alerts, synthesis, conflict detection
- **Integrator** — cross-system linking, context assembly, confirmation stream, search
- **Guide** — patterns, insights, growth tracking, shadow self

### AI Architectural Principles

1. **Async & Non-Blocking**: AI operations never block the UI thread
2. **Local-First**: Embeddings, search, and classification run on-device
3. **Progressive Trust**: AI earns autonomy through demonstrated accuracy
4. **Transparent Reasoning**: Every AI suggestion includes explanation
5. **Easy Override**: User can always undo or correct AI decisions
6. **Learning Loop**: Corrections feed back into training data

### Trust Ladder

AI autonomy is gated by demonstrated competence:

| Level | Behavior | Gate |
| ------- | ---------- | ------ |
| Passive | Answers when asked | Default |
| Advisory | Suggests, user decides | >80% acceptance |
| Agentic | Acts with permission | Low correction rate |
| Autonomous | Acts within bounds | Extended track record + opt-in |

Trust is tracked **per-feature**, not globally. In the Petri-Net model, trust levels attach to individual transitions rather than to a global AI state.

---

## Privacy & Deployment Architecture

Three deployment models with different privacy/capability tradeoffs (target: Holon runs and calls no AI model yet):

### Option 1: Fully Local (Maximum Privacy)

```
┌─────────────────────────────────────────┐
│              User Device                │
│  ┌─────────────────────────────────┐   │
│  │  Holon App                      │   │
│  │  • All data local               │   │
│  │  • GGUF models (llama.cpp)      │   │
│  │  • Zero cloud dependency        │   │
│  └─────────────────────────────────┘   │
└─────────────────────────────────────────┘
```

### Option 2: Hybrid (Recommended)

```
┌─────────────────────────────────────────┐
│              User Device                │
│  ┌─────────────────────────────────┐   │
│  │  Holon App                      │   │
│  │  • All data local               │   │
│  │  • Embeddings local             │   │
│  │  • Classification local         │   │
│  └──────────────┬──────────────────┘   │
└─────────────────┼───────────────────────┘
                  │ Opt-in, minimal context
                  ▼
┌─────────────────────────────────────────┐
│           Cloud LLM (GPT-4/Claude)      │
│  • Complex reasoning only               │
│  • User controls what is sent           │
└─────────────────────────────────────────┘
```

### Option 3: Self-Hosted

```
┌─────────────────────────────────────────┐
│              User Device                │
│  ┌─────────────────────────────────┐   │
│  │  Holon App                      │   │
│  └──────────────┬──────────────────┘   │
└─────────────────┼───────────────────────┘
                  │
                  ▼
┌─────────────────────────────────────────┐
│        User's LLM Server                │
│  (Ollama, vLLM, etc.)                   │
│  • Full control                         │
│  • Good model quality                   │
└─────────────────────────────────────────┘
```

### Privacy Architectural Principles

1. **Data Never Leaves Without Consent**: All data stays local by default
2. **Minimal Context**: When cloud AI is used, send minimum necessary context
3. **User Visibility**: Clear indication of what goes where
4. **Graceful Degradation**: App fully functional without cloud AI

---

## Query and Render Architecture

### Declarative Queries with PRQL

Users specify what data they want in a query block (PRQL, GQL or SQL). A sibling `render` block says how to show it:

```org
#+BEGIN_SRC render
list(#{item_template: row(text(col("content")))})
#+END_SRC
#+BEGIN_SRC holon_prql
from block
select {id, content}
#+END_SRC
```

The `render` block is a declarative UI specification. It is parsed on its own; it is not part of the query.

### Automatic Operation Discovery

The system automatically determines which operations are available for each rendered item:

1. **Descriptors**: the profile of the row's entity type gives the operations
2. **Operation Matching**: `crates/holon-frontend/src/operation_matcher.rs` compares each operation's `required_params` with the parameters that the context holds
3. **UI Annotation**: the view-model node carries the available operations (`Vec<OperationWiring>`)

An operation whose required parameters are all in the context can run at once. For another one the UI asks for the missing parameters.

For multi-widget operations (e.g., `move_block` requiring `parent_id` from a drop target), **Gesture-Scoped Parameter Providers** extend this system. Widgets declare what params they provide, and gestures accumulate params into a context. A parameter takes its value by its name or by its role (`ParamRole`: the subject, a placement from a drop position, or an ask). The matcher reads a drop position from the context; no widget puts one there yet. See `docs/Proposals/GESTURE_PARAM_PROVIDERS.md` and its successor `docs/Proposals/OPERATION_SURFACES.md` for details.

### RenderSpec Tree

A `render` block parses to a `RenderExpr` tree, a data structure that describes what to render:

```
RenderExpr::FunctionCall("list", ...)
└── RenderExpr::FunctionCall("row", ...)
    ├── RenderExpr::FunctionCall("checkbox", checked: ColumnRef("completed"))
    └── RenderExpr::FunctionCall("text", content: ColumnRef("content"))
```

The frontend interprets this tree to create native UI components. The operations are on the view-model nodes, not in the tree.

---

## Storage Architecture

### Authority + Projection (Layered Model)

Holon's data flow is layered. Each layer has one job:

```
┌─────────────────────────────────────────────────────────────────┐
│  Layer 4 — Chord ops + UI                                       │
│    (multi-step ops, frontend interactions; reads cells, writes  │
│     via OperationProvider OR cells)                             │
└──────────────┬──────────────────────────────────┬───────────────┘
               │ read                             │ write
               ▼                                  ▼
┌─────────────────────────────────────────────────────────────────┐
│  Layer 2 — Cells (reactive read primitive, in-memory)           │
│    Cell<T> per (EntityUri, field, T); current() / signal() /    │
│    set(); rich-op handles for text (Cell<String>)               │
└──────────────┬──────────────────────────────────┬───────────────┘
               │ project from                     │ dispatch to
               ▼                                  ▼
┌──────────────────────────────┐   ┌─────────────────────────────┐
│  Layer 3 — Matviews / IVM    │   │  Authority (per entity type)│
│    (Turso, derived,          │   │    Loro for blocks          │
│     incrementally maintained)│   │    Todoist API for tasks    │
│                              │   │    JIRA API for issues      │
│    Query-shaped, durable     │   │                             │
└──────────────────────────────┘   └─────────────────────────────┘
                  ▲                                │
                  │                                │
                  │  emits CDC / projection events │
                  └────────────────────────────────┘
                  │
┌─────────────────┴───────────────────────────────────────────────┐
│  Layer 1 — Change log (Loro oplog + Turso CDC + WAL)             │
│    Durable, ordered, identity-bearing record of every change.   │
└─────────────────────────────────────────────────────────────────┘
```

**Authority + Projection rule**: each entity type has exactly one *authority* (the system that can refuse a write). Turso is uniformly downstream — it never holds state the authority hasn't accepted. The UI never queries an authority directly; it always reads cells (Layer 2), which project from the authority through the event log (Layer 1) and matviews (Layer 3). The code differs today: the UI renders the rows of matviews, only the text editor of the TUI and blit reads a cell, and with Loro that cell reads the Loro document itself; the GPUI editor has no cell and dispatches `set_field`.

> The concrete names in these diagrams — *Loro* for the block authority, *Turso* for the projection cache — are the **default `StorageSelector` wiring**, not structural facts. They are pluggable adapters behind the `StorageBackend` / `OperationProvider` ports (and `FileFormatAdapter` for the file layer); the composition root selects them. See [§Authority by Data Type](#authority-by-data-type-default-wiring) below and [ADR 0004 — Domain/Adapter/Actor split](../adr/0004-domain-adapter-actor-split.md).

### Unified Query Cache (Turso, projection only)

```
┌─────────────────────────────────────────────────────────────────┐
│                    UNIFIED TURSO CACHE (projection)             │
│            (SQLite-compatible, single query surface)            │
│                                                                 │
│    PRQL/GQL/SQL queries run here against ALL data uniformly     │
│    Writes flow Authority → Event Log → Turso projection        │
└───────────────────┬─────────────────────────┬───────────────────┘
                    ▲                         ▲
            projects from               projects from
                    │                         │
            ┌───────┴───────┐         ┌───────┴───────────┐
            │  LORO CRDT    │         │  THIRD-PARTY      │
            │  (authority   │         │  APIs             │
            │   for blocks) │         │  (authorities for │
            │               │         │   their entities) │
            └───────────────┘         └───────────────────┘
```

**Key insight**: Except for the editor cell named above, the UI never queries Loro or external APIs directly. Everything else goes through the unified Turso cache (Layer 3). This enables:

- The same query languages (PRQL, GQL, SQL) for all data
- Consistent CDC stream for all changes
- Uniform reactive read primitive (`Cell<T>`) regardless of authority (built for blocks only)

### Authority by Data Type (default wiring)

Per [ADR 0004](../adr/0004-domain-adapter-actor-split.md) the block **domain** (the
knowledge graph itself) is the only *canonical* projection; Loro / Org / Markdown / Turso
are peer serialization adapters. The table below names which adapter is **authoritative**
for each data type under the **default DI wiring** — authority is a wiring choice, not a
permanent property of any adapter.

| Data Type | Authority (default wiring) | Turso Role |
| ----------- | ----------- | ------------ |
| Owned blocks (content, structure, metadata) | Loro CRDT | Projection only — never written directly |
| External system data (Todoist, JIRA, etc.) | External API | Projection — populated by polling / webhooks |
| User metadata on external items | Loro CRDT | Projection |
| AI embeddings (target, not built) | Generated on-device | Projection (computed → Turso) |
| Pattern/conflict logs (target, not built) | Local only | Stored locally (no upstream authority) |

**Rationale**: CRDTs excel at collaborative editing of owned data. External systems are server-authoritative—we cache their data and send operations to them, but don't pretend to own it. Either way, Turso is downstream of the authoritative system.

### Reactive Read: Cell Registry

Cells (`Cell<T>`) are the system's universal reactive read primitive. Each cell is identified by `(EntityUri, field name, T)` and exposes:

- `current() -> T` — synchronous read of the latest value
- `signal() -> impl Signal<Item = T>` — reactive stream of updates
- `set(T)` — write that goes straight to the block authority: the Loro document, or the SQL `set_field` in SqlOnly mode. It does NOT go through `OperationDispatcher` — that would re-enter dispatch and double-log undo/trace

The text cell is `Cell<String>` with rich-op methods (`apply_text_op(TextOp)`, cursor anchors, `remote_deltas()`). A CRDT-backed text cell (Loro in the default wiring) supplies rich behaviour natively; an LWW backing supports `set` only, and returns an error for a rich op.

Per-entity-type cell registries hold the cells; only blocks have one today. `BlockCellRegistry` knows how to construct each block field's backing — meta-backed for `collapsed` and other scalars, text-backed for `content`. In SqlOnly mode `SqlOnlyCellRegistry` takes its place, with LWW backings. The backing kind is a wiring choice, not a property of the field. Cells are `Weak`-keyed: held alive while consumers reference them; reaped when the last consumer drops.

**Cells vs `Mutable<T>`**: `Cell<T>` is for entity field state (has identity, has authority, could be persisted/queried/synced). Per-VM `Mutable<T>` (FU-1 pattern) is for per-instance widget state (tree-item `expanded`, view-mode-switcher selection) — same-id entities in different render slots need independent state. Not everything on a `Mutable<T>` is per-instance, though: `focused_block` is a **window-global `UiState` singleton** (`Mutable<Option<EntityUri>>`, `UiState` in `crates/holon-frontend/src/reactive.rs`), deliberately NOT per-instance — exactly one focused block per window, moved atomically, so two editors can't both believe they hold focus (see [UI.md](UI.md) app-level UI singletons and ADR 0010). Genuinely-ephemeral state (cursor blink, hover, drag offset) stays raw `Mutable<T>` too.

### Plain-Text File Layer

Local files (Org Mode, and read-only formats from bundled plugins) provide an additional interface to owned data:

```
┌─────────────────────────────────────────┐
│           External Editors              │
│     (Vim, Emacs, VS Code, etc.)         │
└────────────────┬────────────────────────┘
                 │ reads/writes
                 │
┌────────────────▼────────────────────────┐
│         Plain-Text Files                │
│    (Org Mode, plugin formats)           │
└────────────────┬────────────────────────┘
                 │ bidirectional sync
                 │
┌────────────────▼────────────────────────┐
│            Loro CRDT                    │
│     (default authority for owned)       │
└─────────────────────────────────────────┘
```

The "bidirectional sync" arrow is not a direct file↔Loro coupling: it runs through ports. A format-agnostic `FileSyncController` (in `holon-filesystem`) drives the sync, parsing/rendering each file through a `FileFormatAdapter` (`OrgFormatAdapter`, `PluginFormatAdapter`) and writing through ports such as `BlockOrdering` and `DocumentManager` — so file formats are peers, and the CRDT box is the default-wired backend, both swappable. `crates/holon-markdown` holds read-only Markdown adapters that are not registered. See [Sync.md §FileFormatAdapter](Sync.md) and [ADR 0004](../adr/0004-domain-adapter-actor-split.md).

**Capabilities**:

- Files act as a bidirectional cache of owned (CRDT-backed, in the default wiring) content
- External edits to files are detected and merged through the file-sync engine
- Enables interop with other tools
- Provides human-readable backup and portability

**Reconciliation strategy (shipped)**: every file replica keeps a per-replica **base** in `SyncBaseStore` (`crates/holon-filesystem/src/sync_base_store.rs`); an external file edit becomes inbound intent as `diff(base, current)` (conflict detection in `sync_conflict.rs`, ports in `sync_ports.rs`), driven by the format-agnostic `FileSyncController`. The consolidator resolves it as a 3-way merge against the base; per-field merge fidelity degrades down the ladder **op-CRDT ≻ base-limited 3-way ≻ LWW**, with text getting real op-level merges from states alone via `TransientLoroTextMerge` (`crates/holon-loro/src/text_merge_provider.rs`). See [Replication.md](Replication.md) §3/§9 and [Model.md](Model.md) invariants 9–11. The goal holds: you can always edit your notes in any text editor, and Holon incorporates those changes.

### Sync Token Management

The integration sync saves the sync token after the data, in a separate write to
`sync_states`. After a crash between the two, it fetches the same records again and
writes them again, so no record is lost. The file provider saves its token after it
sent the changes to the file cache, which writes them in its own task.

---

## Operation System Architecture

Two complementary write surfaces, with a clear cut between them:

| Path | Use case | Reflective? |
|------|----------|-------------|
| **Cells** (`cell.set(v)` / `cell.apply_text_op(op)`) | Single-field write where the caller already has the value. Today: typing in the TUI and blit editor, and the `content` and plain scalar writes inside block operations. Toggles and the GPUI editor dispatch `set_field`. | No — direct write to the authority. Lives at Layer 2. |
| **OperationProvider / OperationDispatcher** | Multi-param ops, runtime-discovered ops, schema-introspectable ops (`move_block`, `split_block`, `embed_entity`, third-party ops, MCP). | Yes — `find_operations` discovers shape, params gathered from drag&drop / search / clipboard / etc. |

Both paths end at the same authority, so the projection carries both kinds of write to Turso.

### Trait-Based Operations

Operations are defined via traits, not string-based dispatch:

```rust
// crates/holon-core/src/traits.rs
#[holon_macros::operations_trait]
#[async_trait]
pub trait RenameOperations<T>: MaybeSendSync
where
    T: MaybeSendSync + 'static,
{
    /// Rename an entity
    #[holon_macros::affects("name")]
    async fn rename(&self, id: &str, name: String) -> Result<OperationResult>;
}
```

The `#[operations_trait]` procedural macro generates `OperationDescriptor` metadata from these traits.

### Operation Descriptors

Each operation is described with metadata for UI generation:

```rust
OperationDescriptor {
    entity_name: "todoist-task",
    name: "set_completion",
    required_params: ["id", "completed"],
    affected_fields: ["completed"],
    // Relational guard (ADR 0031 P6=A) parsed from `#[require("…")]` at
    // macro-expansion time. Parameter validity lives in the params' TypeHints,
    // never here. Ops declaring nothing carry `OpGuard::None`.
    guard: OpGuard::parse("has_tag(\"Page\") and parent(not has_tag(\"Page\"))"),
}
```

The UI uses this to:

- Show only applicable operations (based on available params)
- Wire operation callbacks to widgets
- Validate before dispatch
- Discover operations from runtime-loaded third-party sources (the macro-reified shape is the only thing the UI needs to know about an op)

### Composite Operation Dispatch

`OperationDispatcher` aggregates multiple `OperationProvider` implementations:

```
OperationDispatcher
├── LoroBlockOperations (authority for blocks)
├── SqlBlockOperations (structural block operations)
├── McpOperationProvider (one per connected integration)
└── ...
```

Operations are routed by entity and operation name to the first registered provider that offers them. In the default wiring `LoroBlockOperations` is the authority for the `block` entity — block writes go through Loro first, Turso projects via `LoroSyncController` + `BlockConsolidator`.

### Cells bypass the dispatcher (typed-method path)

A cell write goes to the authority through the cell's backing (`LoroTextCellBacking`, `LoroMetaCellBacking`, or the SQL `set_field` in SqlOnly mode), NOT through `OperationDispatcher::execute_operation`. Inside a chord op, the chord op is already the dispatched operation; nesting another dispatch would double-log to the operation log (`OperationLogStore`), duplicate the trace span, and fork the undo stack.

---

## UI Architecture

### Frontend Agnosticism

The backend exposes a small service surface that any frontend can drive; frontends resolve it via DI as `FrontendSession` (`crates/holon-frontend/src/lib.rs`). Abbreviated signatures:

```rust
// crates/holon/src/api/holon_service.rs — compile without executing
pub fn compile_query(&self, query: &str, language: QueryLanguage) -> Result<String>;

// crates/holon-core/src/traits.rs — OperationProvider
async fn execute_operation(&self, entity_name: &EntityName, op_name: &str,
    params: StorageEntity) -> Result<OperationResult>;

// crates/holon-frontend/src/lib.rs — FrontendSession: a stream of `UiEvent`s
pub async fn watch_ui(&self, block_id: &EntityUri) -> Result<WatchHandle>;
```

This enables:

- GPUI frontend (current primary — desktop; mobile via the optional `mobile` feature, which pulls the `gpui-mobile` dep)
- TUI frontend (keyboard-driven)
- `dioxus-web` frontend (prototype; out-of-workspace, wasm32-only, built via `trunk build`)
- `blit` frontend (`frontends/blit`: terminal and desktop window; `linuxfb` in it draws on a Linux framebuffer)
- MCP server frontend
- Experimental prototypes: `waterui`, `holon-worker` (out-of-workspace wasm worker)

### Reactive Updates

Frontends subscribe to change streams and update reactively. A sketch, not an API:

```rust
// GPUI signals (holon-frontend ReactiveViewModel)
let mut stream = watch_changes(block_id.clone());
while let Some(change) = stream.next().await {
    ui_signal.set(change.data);
}
```

No explicit refresh calls—UI state derives from the change stream.

---

## Trust & Flow Observability

The system exposes observable properties that support trust and flow. This section is the target. Built today: the status of each integration (`integration_state`) and the conditions ([Model.md](Model.md)).

### Sync Status (Trust)

Every external item has visible sync status:

- ✓ Synced (matches external system)
- ⏳ Pending (local changes queued)
- ⚠️ Conflict (requires resolution)
- ❌ Error (sync failed)

### Completeness Indicators (Trust)

Orient mode shows system completeness:

- All systems connected and synced
- No unprocessed inbox items
- All reviews completed
- No stuck/overdue items (or explicit count)

### Focus Metrics (Flow)

Flow mode tracks:

- Time in current focus session
- Context switches (should be zero)
- Interruption count

---

## Functional Core, Imperative Shell

Each decision is a pure step function. The code around it does only I/O, time
and scheduling.

```rust
fn step(state: &S, input: Input) -> (S, Vec<Effect>)
```

- **Core:** synchronous and deterministic. It does not await, lock, spawn,
  read the clock, read the file system, or query a store. Time and every
  outside fact arrive as `Input`. Each change to the world leaves as an
  `Effect` value.
- **Shell:** reads the world and turns it into `Input`, calls the core, and
  carries out each `Effect`. It makes no domain decision. "Is the read model
  caught up?", "which rows does this merge write?" and "which tests does this
  change reach?" are core questions.
- **Tests:** a test calls the core when the core can observe the behaviour.
  Such a test has no `settle`, no quiescence wait and no deadline. It is fast,
  it does not depend on machine load, and its input list replays it. Only the
  shell's own contract (it delivers every input, it carries out every effect,
  in order) needs a test through the running pipeline.
- **Values from a moving world** (the tip of `main`, the latest CDC sequence)
  are read once by the shell and passed in. A core that reads such a value
  itself gives a different answer for the same input.

**In the Petri net.** The net is the functional core of coordination. Domain
cores are plain pure functions. The engines (Loro, Turso) own the domain
state; the marking holds coordination state only. A pure transition is a core
step; an effectful transition is the shell's effect. The sans-IO executor in
`petri-workflow` (`exec`, [PetriNetLayers.md](PetriNetLayers.md)) is the house
example of the sans-IO shape; the Time rule below is not built into it yet. The
companion rules for places, tokens and guards are in
[Vision-PetriNetCoordination.md §5](Vision-PetriNetCoordination.md#5-engines-as-substitution-transitions).

**Effect bodies.** An effect body observes or acts and returns what happened
as data, including domain results such as `Absent`. It decides nothing. Pure
decisions sit before it and after it (for example "is this my own write?"
compares the result hash with `LastWritten[path]`).

**Read-modify-write.** A read-modify-write runs the pure plan inside the
engine transaction: `doc.transact(|view| plan(text, view))`.

- Reason: there is no staleness window and no conflict path, and the plan
  stays a pure function that a property test calls directly.
- A split into separate plan and apply transitions needs a reify reason: a
  visible plan (dry run, human approval).
- A split then needs all of these: a base version on the plan token, a
  conditional apply, a conflict returned as data, and a re-plan bound that
  ends in a disclosure.

**Time.** Time enters the net only through `Tick(now)`.

- The driver fires `Tick(now)`. The guard of `Tick` refuses a time older than
  the Clock place, so the time never goes back.
- The executor reads no clock. No other call takes a `now` parameter, and no
  clock object is injected.
- The executor outputs when it next needs the time (a next-due output), so
  the driver arms one timer for it and never polls with a sleep. A test drives
  time by firing `Tick`.
- A pure transition that only needs the date reads a coarse `Today` place, not
  `Clock`.

Built today: the next-due output. `Executor::next_due` reads the same list of
timers that a step fires from; after a call that ran out of rounds the net is due
at once. `Shell::due` of `holon-net-shell` waits for it, for
a due time of the owner, or for a queued effect, and netd waits on it with the due
time of its probes. Not built: the `Tick` transition. The `petri-workflow` executor
takes `now: Duration` on each call that can move time. The other bullets above are
the target. The places and transitions that this section and
the companion rules name (`Tick`, `Clock`, `Today`, `Dirty`, `LastWritten`,
`Poisoned`) are design names, not built items.

Limit: an external engine (Turso IVM, the Loro CRDT) is not our core. There
the core is the contract that the engine's result must satisfy (the derived-data
contract, [Reactivity.md](Reactivity.md)), and the shell still waits for one
quiescence event.

New code follows this rule when it is written. Existing code moves inside out,
one decision at a time; there is no rewrite in one step.

---

## Dependency Injection

The system uses **fluxdi** (`Injector`, `Module`, `Provider`, `Shared`) for service registration and resolution. Modules implement the `Module` trait and register providers; a second `provide` for the same type panics (`override_provider` replaces a registration), and `provide_into_set` collects several providers of one trait. The composition root is `crates/holon-app/src/wiring.rs` (`FrontendInjectorExt::add_frontend`), which conditionally registers Loro and OrgMode modules based on runtime config. The Turso-free stack is assembled in `crates/holon-app/src/no_turso.rs`.

```rust
// Registration via Module trait (fluxdi), abbreviated
impl Module for OrgModeModule {
    fn configure(&self, injector: &Injector) -> Result<(), fluxdi::Error> {
        injector.provide::<dyn BlockReader>(Provider::root_async(|resolver| async move {
            let block_cache = resolver.resolve_async::<QueryableCache<Block>>().await;
            Arc::new(CacheBlockReader::new(block_cache)) as Arc<dyn BlockReader>
        }));
        Ok(())
    }
}

// Extension trait of the MCP server (frontends/mcp)
injector.add_mcp_server(8520)?;

// Resolution
let session = injector.resolve_async::<FrontendSession>().await;
```

Conditional registration: when the CRDT layer is on (the default), `LoroModule` registers `LoroBlockOperations` as the authority for blocks and `LoroTextCellBacking` for `content` cells. With `crdt.enabled = false`, `SqlOperationProvider` + LWW cell backings are registered instead. The same `FrontendSession` resolution path works for both — the DI container is the switch, not runtime branches.

This enables:

- Testability (mock providers, in-memory filesystem)
- Modularity (add providers without changing core code)
- Configuration (different providers for different environments — Loro on/off, Turso on/off)
- Automatic dependency resolution (services declare what they need, DI wires it)

### Async DI Pattern (Spec 0007 Phase 3.5)

The converged pattern:

1. **Database first**: `open_and_register_core` (a sync function) opens Turso
   and has the `DbHandle` before it registers the core services.
2. **Sync factories capture clones**: `Provider::root` factories receive owned
   clones of `DbHandle`, `Arc<...>`, etc. — they never call `block_in_place`.
3. **Async work uses `Provider::root_async`**: fluxdi rejects sync resolution of
   an async provider loudly (fail-loud, no silent deadlock).
4. **The mcp_vtable `block_in_place`**
   (`crates/holon-mcp-client/src/mcp_vtable.rs`) is a deliberate Turso-FFI
   boundary on the runtime that connects the integration — it is NOT the
   DI-deadlock class.
   (Test-side `block_in_place` bridging proptest's multi-thread tokio into
   async is test infrastructure, not DI.)

The conversion/deletion history (which factories moved when) lives in
spec 0007 and the devlog, not here.

---

## Extension Points

### Adding a New External System

Write a declarative sidecar (YAML), not a crate, and list it in
`crates/holon-mcp-client/src/bundled_sidecars.rs`. The connector engine in
`crates/holon-mcp-client` reads it and gives the sync, the cache tables and the
operations. The format is in `assets/integrations/README.md`; the decision is
[ADR 0034](../adr/0034-low-code-connections-formats-and-systems-as-sidecars.md).

### Adding a New Operation

1. Add method to appropriate trait (or create new trait)
2. Annotate with `#[affects("field1", "field2")]`
3. Implement in relevant providers
4. Macros auto-generate operation descriptor

### Adding a New UI Widget Type

1. Add a builder file under `crates/holon-frontend/src/shadow_builders/`
2. Implement the widget in each frontend; it receives a view-model node with the available operations

See [RenderPipeline.md](RenderPipeline.md) for the widget registry seam.

### Adding a New AI Capability

1. Model it as a Petri-Net transition (or a configuration of transitions) — AI agents are tokens consumed by transitions
2. Define the trust level for the transition (see Trust Ladder above)
3. Add it to the default configuration (user-overridable)
4. Ensure the transition's outputs are observable (fail loud if the agent cannot complete)
5. Include reasoning/explanation in the output token

---

## Consistency Guarantees

### Local Consistency

Within a single client:

- Database transactions ensure atomic updates
- CDC delivers changes in commit order
- UI follows committed state. The text editor shows its own buffer while the user types, and the GPUI tab strip shows a switch or a close before the commit

### External Consistency

With external systems:

- Eventually consistent; the delay is the poll interval of the connection, or a short debounce after a notification when the MCP server supports resource subscriptions
- Last-write-wins for concurrent edits in a connected service: a write call carries no version check, and a sync replaces the cached row
- An entity with a `cursor` in its sidecar stores a sync token after each applied batch and fetches only the later changes; any other entity fetches the full list and writes only the differences
- AI-assisted conflict detection and resolution (target, not built)

### P2P Consistency (Future)

Between devices. Built today: subtree shares sync while both devices run, and pairing copies the whole store once.

- Loro CRDTs ensure convergence
- No central server required
- Works offline, syncs when connected

---

## Related Documents

- [docs/Vision/LongTerm.md](../Vision/LongTerm.md) — Philosophical foundation and product vision
- [docs/Vision.md](../Vision.md) — Technical vision and roadmap
- [docs/Vision/AI.md](../Vision/AI.md) — AI feature specifications
- [docs/Vision/PetriNet.md](../Vision/PetriNet.md) — Petri-Net model and AI trust configuration
- [docs/Architecture.md](../Architecture.md) — Detailed technical architecture
- [docs/Architecture/RenderPipeline.md](RenderPipeline.md) — Query/render pipeline details
