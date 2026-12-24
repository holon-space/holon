# Storage Layer

*Part of [Architecture](../Architecture.md)*

## Storage Layer

```
┌─────────────────────────────────────────────────────────┐
│                     Application                         │
└─────────────────────────────────────────────────────────┘
        │ entity fields                      ▲ query rows
        ▼                                    │
┌─────────────────────────┐     ┌─────────────────────────┐
│   Cell Registry (Block) │     │   QueryableCache        │
│   Cell<T> per field     │     │   + matview reads       │
└─────────────────────────┘     └─────────────────────────┘
        │ Full mode                          ▲
        ▼                                    │
┌─────────────────────────┐     ┌─────────────────────────┐
│   Loro CRDT             │────▶│   TursoBackend          │
│   (authority for blocks)│     │   (SQLite projection)   │
└─────────────────────────┘     └─────────────────────────┘
        ▲               projects into
        │
┌─────────────────────────┐
│   FileSyncController    │
│   (file watcher,        │
│    feeds Loro)          │
└─────────────────────────┘
```

The diagram shows Full mode. In SqlOnly mode there is no Loro document: the cells, the file sync and the block operations work on Turso.

Block is the only entity type with a cell registry: `BlockCellRegistry` in Full mode (`crates/holon-loro/src/block_cell_registry.rs`), `SqlOnlyCellRegistry` in SqlOnly mode (`crates/holon-core/src/sql_cell_registry.rs`). A `QueryableCache` has more users: `Block` (`crates/holon-loro-wiring/src/event_infra_module.rs`), `File` (`crates/holon-app/src/turso_seams.rs`), the sync tokens (`crates/holon/src/storage/sync_token_store.rs`) and the entities of MCP integrations (`DbHandleCacheFactory` in `crates/holon/src/di/runtime.rs`). A second entity type with cells would add a sibling registry.

The **Cell Registry** layer gives the editor of the TUI and blit, and the chord ops, one reactive read primitive over storage. In Full mode a cell reads and writes the Loro document directly, not the SQL projection. In SqlOnly mode a cell reads the `LiveData<Block>` entity cache and writes through `SqlOperationProvider`'s `set_field`.

### Cell Registry — reactive read primitive

A `Cell<T>` is a reactive container for one entity field, keyed by `(EntityUri, FieldPath)`. Each cell exposes:

- `current() -> T` — synchronous read of the latest authority-confirmed value
- `signal() -> BoxStream<'static, T>` — reactive stream of updates (first item is the current value)
- `set(T)` — write to the cell's backing (NOT through `OperationDispatcher` — see [Operations](Operations.md))

**Location**: `crates/holon-core/src/cell.rs`, `crates/holon-core/src/cell_registry.rs`

```rust
pub struct Cell<T> {
    inner: Arc<dyn CellBacking<T>>,
}

pub trait CellBacking<T>: Send + Sync {
    fn current(&self) -> T;
    fn signal(&self) -> BoxStream<'static, T>;
    fn apply_replace(&self, v: T) -> BoxFuture<'static, Result<()>>;
    fn as_text_backing(&self) -> Option<&dyn TextCellBacking> { None }
}

pub trait TextCellBacking: CellBacking<String> {
    fn apply_text_op(&self, op: TextOp) -> Result<()>;
    fn anchor_cursor(&self, char_offset: usize, bias: CursorBias) -> CursorAnchor;
    fn resolve_cursor(&self, anchor: &CursorAnchor) -> usize;
    fn remote_deltas(&self) -> BoxStream<'static, TextDelta>;
}
```

**Per-entity registries**: each entity-type DI module wires its own `EntityCellRegistry` impl as a sibling to its `OperationProvider`. The registry picks the backing from the field name and the requested type: `content` is text, every other field is a scalar. The top-level `CellRegistryDispatcher` (lands when a second entity type registers cells; YAGNI for one) routes by `EntityUri` scheme.

**Cell backings (one per protocol)**:

`BlockCellRegistry::write_field` writes `content` and plain scalar fields through their cells. It writes `parent_id`, `source_language`, `task_state`, `marks` and the edge fields through `LoroBackend` methods, and it refuses `sort_key`: placement owns the order. It leaves `id`, `depth`, `content_type` and `source_name` to the caller's SQL path.

`SqlOnlyCellRegistry::wired` takes the `LiveData<Block>` entity cache (`read()` for `current()`, `signal_map()` for the CDC signal) and a `set_field` write path. `content` resolves an `LwwTextCellBacking` and scalars an `LwwScalarBacking<T>`. `SqlOnlyCellRegistry::new` has no such seam (tests, non-DI construction): each `live_field` call on it is an error, not a cell with a no-op backing.

| Backing | Status | Authority for | Read | Write |
|---------|--------|---------------|------|-------|
| `LoroTextCellBacking` (`crates/holon-loro/src/loro_text_cell_backing.rs`) | Implemented | block.content (rich text) | `LoroText::to_string()` | `LoroText::insert/delete/update` + commit |
| `LwwTextCellBacking` (`crates/holon-core/src/cell.rs`) | Implemented + registry-wired (Phase 2.2) | tests / SqlOnly `block.content` (LWW, no rich-text ops) | entity cache (`LiveData<Block>`) | `SqlOperationProvider`'s `set_field` |
| `LoroMetaCellBacking<T>` (`crates/holon-loro/src/loro_meta_cell_backing.rs`) | Implemented (Phase 2.1) | block scalar fields (completed, collapsed, block_type, …); T ∈ {bool, i64, String, Value} | typed decode of `meta` per-property map (H3) | per-key `update_block_fields` (only the changed key + `updated_at`) + commit |
| `LwwScalarBacking<T>` (`crates/holon-core/src/cell.rs`) | Implemented + registry-wired (Phase 2.2) | tests / SqlOnly scalar fields | entity cache (`LiveData<Block>`) | `SqlOperationProvider`'s `set_field` (immediate, no debounce) |
| `LoroTreeParent/PositionCellBacking` | Planned (Cells plan Phase 2.3, sequenced behind spec 0007's intent-vocabulary flip) | block.parent_id, block.sort_key | tree-node parent / position | `tree.move_to` / `tree.move_after` |

**Cell lifetime**: cells are `Weak`-keyed in the registry. They live while at least one consumer holds a `Cell<T>`, which owns the `Arc` of the backing; when the last `Arc` drops, the registry's `Weak` upgrade fails on next lookup and a fresh cell is constructed. Chord-op `delete` paths invoke `EntityCellRegistry::on_entity_deleted(uri)` proactively so a same-id re-create can't observe a stale cell wrapping an orphaned Loro container.

**`Cell<T>` vs raw `Mutable<T>`**: cells are for entity field state (has identity, has authority, could be persisted/queried/synced). Per-VM `Mutable<T>` (FU-1 pattern) for per-instance widget state stays — same-id rows in different render slots need independent state. Genuinely-ephemeral state (cursor blink, hover, drag offset) also stays raw `Mutable<T>`. See [UI](UI.md).

### QueryableCache

Wraps a `TypeDefinition` and `DbHandle` to provide:
- Local caching in Turso (SQLite) via the actor-based `DbHandle`
- CDC streaming of changes
- Batch ingestion of changes from sync engines via `apply_batch`

Operations (CRUD, Task, Block) are handled by separate operation structs — `SqlBlockOperations` / `SqlOperationProvider` (see [Operations](Operations.md)), not by the cache.

**Location**: `crates/holon/src/core/queryable_cache.rs`

```rust
pub struct QueryableCache<T>
where
    T: IntoEntity + TryFromEntity + Send + Sync + 'static,
{
    db_handle: DbHandle,
    type_def: TypeDefinition,
    _phantom: PhantomData<T>,
}

// Implements: DataSource<T>, EntityCache<T>, ChangeNotifications<StorageEntity>
```

#### Change Ingestion

Batches of `Change<T>` enter the cache through `apply_batch(changes, sync_token)`,
which synchronously applies a batch in a single transaction (with retry logic for
lock contention). It can save a sync token in the same transaction, but the callers
below pass none. The integration sync saves its token after the data; after a crash
between the two, it fetches the same records again.

**Live entry points for `apply_batch`:**

| Caller | File |
|--------|------|
| MCP sync engine | `crates/holon-mcp-client/src/mcp_sync_engine.rs` |
| File cache feed | `crates/holon-app/src/turso_seams.rs` |

**Implemented, unwired**: `ingest_stream(rx)` and `ingest_stream_with_metadata(rx)`
(subscribe to a `broadcast::Receiver<Vec<Change<T>>>` and apply in a background
task) have **zero call sites** today — they are reserved for future external sync
providers that push via broadcast channels.

**Event Flow (Current Architecture):**

```
Sync engine                     QueryableCache                    UI
(mcp_sync_engine /
 turso_seams feeds)
     │                               │                             │
     │        apply_batch()          │                             │
     ├──────────────────────────────>│                             │
     │                               │                             │
     │                    single atomic transaction                │
     │                               │                             │
     │                               ▼                             │
     │                        TursoBackend                         │
     │                    (SQLite write + CDC)                     │
     │                               │                             │
     │                    CDC callback fires                       │
     │                               │                             │
     │                               ▼                             │
     │                    RowChangeStream                          │
     │                               │                             │
     │                    query_and_watch()                        │
     │                               ├────────────────────────────>│
     │                               │     Stream<Change<T>>       │
     │                               │                             │
     └───────────────────────────────┴─────────────────────────────┘
```

> **Note**: An earlier design layered a unified pub/sub `EventBus` on top of
> broadcast channels; it was removed. See
> [Sync Wiring (no EventBus)](Sync.md#sync-wiring-no-eventbus).

### TursoBackend

The storage layer uses Turso Database (a Rust rewrite of SQLite with async support) for local caching. TursoBackend uses an actor-based `DbHandle` pattern for serialized database access and CDC broadcasting.

**Location**: `crates/holon-turso/src/turso.rs`

#### Architecture

```rust
pub struct TursoBackend {
    db: Arc<Database>,
    cdc_broadcast: broadcast::Sender<BatchWithMetadata<RowChange>>,
    tx: ActorSender,
    // + watch, cdc_seq, matview_stats, schema_catalog
}
```

**Key Components:**

| Component | Purpose |
|-----------|---------|
| `DbCommand` | Enum of database operations (Query, Execute, ExecuteDdl, Transaction, etc.) sent via channel |
| `DbHandle` | Lightweight clone-able handle on the actor's command channel — the primary API for all DB access |
| `StorageBackend` trait | CRUD operations: `create_entity`, `get`, `query`, `insert`, `update`, `delete` |

#### Database Access via DbHandle

All database access goes through `DbHandle`, which sends `DbCommand` messages to a single actor that owns the connection:

```rust
pub struct DbHandle {
    tx: ActorSender,
    // + cdc_broadcast, cdc_seq (so CDC subscription works from a handle)
    // + watch, matview_stats, schema_catalog
}

// Usage: callers send commands via DbHandle
let rows = db_handle.query("SELECT * FROM block WHERE id = $id", params).await?;
let _ = db_handle.execute_ddl("CREATE TABLE IF NOT EXISTS ...").await?;
```

#### Stuck-command watchdog

A command inside `turso_core` can spin or block without yielding (an IVM commit over a stored parent cycle, an endless recursive CTE). Nothing on the actor's runtime can then run, and the command cannot be stopped safely. `actor_watch.rs` watches every actor from one OS thread of its own and only reports:

- A command running past `Timings::actor_hang` (default 30 s; an embedder sets it through `SessionConfig::timings`) is logged with its command kind, its redacted SQL, the queue behind it and the last finished commands, inside the span of the code that sent it. Before the bound, WARN records with the same report come at doubling intervals. Up to four statements of a command are copied at its start, each up to its first 4 KiB. The report gives the number of statements and the full length of each copied one. A report covers only the command the watchdog read: a command that finished or was replaced since is not reported. The span prefix is redacted the same way: every `DbHandle` span, log line and refusal message carries `turso::redact_sql_for_logs`, which blanks comments, string literals and numeric literals before truncating. The one exception is the `HOLON_TRACE_SQL` opt-in, whose whole purpose is replay with real values.
- The `ConditionBus` that DI attaches (`DbHandle::disclose_stuck_commands_on`) carries `ConditionKind::DatabaseStuck` (a banner that names the command kind and the running time) until the command finishes or the actor stops. The subject names one actor (`database#<n>`), so two actors on one bus raise and clear apart.
- The watch's bookkeeping runs inside the actor's `catch_unwind`. A panic there fails that command with a logged panic, and the actor serves the next command. A poisoned watch fails every command and raises `ConditionKind::DatabaseWatchFailed` (until restart).
- The watchdog runs each actor's check inside `catch_unwind`. A check that panics stops the watch of that actor only and raises `DatabaseWatchFailed` for it; the other actors stay watched. If the thread does not start or stops on a panic, every watch raises `DatabaseWatchFailed`, after the unwind has ended. The thread is not restarted. The log and the condition are emitted with no watch lock held. A watch failure never panics: if its log or its condition panics, the other one is still emitted, and the failure is also written to stderr.
- wasm32-unknown-unknown has no threads, so it has no watchdog; it says so once in the log at startup.

The test guard (`holon::testing::database_stuck_guard`, `inv-no-database-stuck`) watches the `ConditionBus` of each session that `TestEnvironment` and the keystone start, and of a session in a `holon-app` boot test that calls `report_database_stuck_in` in its setup. `deleted_vault_profile_releases_its_claim` and `vault_file_delete_after_ingest` do not call it. A stuck command never returns to an invariant check, so the guard writes each `DatabaseStuck` report to file descriptor 2, which libtest's capture does not hold. Under `cargo test` the line appears at once. Under nextest it is in the test's captured output, which nextest prints only for a test that fails or times out (`--success-output immediate` prints it for a pass). The guard's job is to name the stuck command in the log of a run that a timeout ends; it does not decide that a run failed. Healthy commands in a loaded debug build run past the 30 s bound (a 2001-statement ingest transaction took 101 s under 6x CPU oversubscription).

The guard ends the process itself (exit 101) only where no other timeout would:

- On `DatabaseWatchFailed`, because the watch can no longer report a stuck command.
- When one command has run for 49 min (2940 s). That is the longest per-test cap in `.config/nextest.toml` (a unit test reads the file and fails if a cap grows past it), and it is longer than the keystone's 120 s wedge bound. The guard sets the end time from the first report that names the command (`now + 2940 s - running time`), so it does not depend on the doubling report schedule. The condition's clear (the command finished) cancels the end. Under nextest, and in a keystone transition, the harness ends the run first. The guard's report is then in the output if the command ran past `Timings::actor_hang` before that. The keystone sets this bound to 600 s (`keystone_boot_timings`), above its wedge bound, so a wedged transition ends without a guard report. Only a `cargo test` run with no timeout (for example a stuck command in `just hand-authored`) reaches the guard's limit.

A guard thread that stops (for example a failed stderr write) no longer counts as guarding: `assert_guarded_in` fails for its bus.

`TestEnvironment` and the keystone boot assert that a guard watches the session's `ConditionBus`.

**Platform Support:**
- **Unix-like systems** (macOS, Linux, BSD, iOS, Android): Full file-based storage via `UnixIO`
- **WASM**: a database file needs the IO that the host registers with `turso::wasm_io::register` (the browser worker registers an OPFS shim); without it, `open_database` returns an error
- **Windows**: file-based storage is unsupported — `open_database` returns an error for a file path
- **Every platform**: a `:memory:` path uses `MemoryIO`

#### SQL Execution

SQL is executed via `DbHandle` commands. Named parameters (`$param`) are automatically converted to positional placeholders:

```rust
// Named parameter binding via DbHandle
let results = db_handle.query(
    "SELECT * FROM tasks WHERE priority = $priority",
    hashmap!{ "priority" => Value::Integer(1) }
).await?;
```

The `StorageBackend` trait implementation provides standard operations:
- `create_entity(schema)` - Creates table with indexes from `TypeDefinition`
- `get(entity, id)` - Retrieves single row by primary key
- `query(entity, filter)` - Queries with `Filter` predicates (`Eq`, `In`, `And`, `Or`, `IsNull`, `IsNotNull`)
- `insert/update/delete` - Standard DML operations

### Change Data Capture (CDC)

Changes propagate from storage to UI via CDC streams:

```
Database Write → Turso CDC Callback → coalesce_row_changes() → BatchWithMetadata<RowChange> → UI Stream
```

**Location**: `crates/holon-turso/src/turso.rs` (`process_cdc_event` and `coalesce_row_changes`)

#### CDC Setup

`TursoBackend::new_with_timings` registers one change callback with the engine. After a commit, the engine calls it once per changed relation (table or matview). `process_cdc_event` turns the call into one batch, which gets the next sequence number and goes to a broadcast channel.

- `MatviewManager` (`spawn_demux` in `crates/holon-turso/src/matview_manager.rs`) reads the channel in one task and sends each batch to the watches of its view. When this task lags, it closes the streams of all watches; when the queue of one watch is full, it closes that stream. A stream with a missing batch would leave wrong rows, so the reader must watch again.
- `DbHandle::subscribe_row_changes()` gives the batches of all relations. `BackendEngine::eager_requery_stream` uses it to know when to run its query again.
- `DbHandle::row_changes()` gives the same batches as a `Stream`, for tests. After a lag it logs a warning and continues without the missed batches.

#### CDC Coalescing

The `coalesce_row_changes()` function optimizes CDC events within a batch to prevent UI flicker. "Same entity" means the same relation, watch and entity ID:

| Input Pattern | Output | Reason |
|---------------|--------|--------|
| DELETE + INSERT (same entity) | UPDATE | Prevents widget destruction/recreation |
| INSERT + DELETE (same entity) | (nothing) | Net no-op, skip both events |
| Standalone INSERT/UPDATE/DELETE | Unchanged | Pass through as-is |

This is critical for materialized views: the engine reports an update of a matview row as a DELETE+INSERT pair.

#### RowChange Structure

```rust
pub struct RowChange {
    pub relation_name: String,
    pub change: ChangeData,  // Created | Updated | Deleted
    pub watch_key: Option<String>,  // the watch a row of a shared view belongs to
}

pub type ChangeData = Change<StorageEntity>;

pub enum Change<T> {
    Created { data: T, origin: ChangeOrigin },
    Updated { id: String, data: T, origin: ChangeOrigin },
    Deleted { id: String, origin: ChangeOrigin },
    FieldsChanged { entity_id: String, fields: Vec<(String, Value, Value)>, /* … */ },
}
```

#### Change Origin Tracking

Each change carries `ChangeOrigin` for tracing and UI attribution:

```rust
pub enum ChangeOrigin {
    Remote { operation_id: Option<String>, trace_id: Option<String> },
    Local { operation_id: Option<String>, trace_id: Option<String> },
}
```

Origin is propagated via the `_change_origin` column in the database, solving cross-thread context propagation since the context travels with the data itself.

#### UI Keying Requirements

**UI widgets MUST key by entity ID, never by SQLite ROWID** — ROWIDs can be reused after DELETE.

The CDC path already enforces this: `Updated.id` is populated from the row's `id` column (the entity ID), with the ROWID only as a fallback for rows that lack one; the ROWID itself is carried separately as `data["_rowid"]`. `coalesce_row_changes` likewise pairs changes by entity ID. So consume `change.id` / `data.get("id")` as the widget key and treat `_rowid` as diagnostic only.

#### Stream Subscription

```rust
pub trait ChangeNotifications<T>: Send + Sync {
    async fn watch_changes_since(
        &self,
        position: StreamPosition,
    ) -> Pin<Box<dyn Stream<Item = Result<Vec<Change<T>>>> + Send>>;
}
```

### Command Sourcing (offline, future)

Nothing here is implemented yet, by design. The durable command log for
offline-first operation is one component: the persisted form of the upstream
intent channel. Its canonical design — log shape, `id_mappings` as the
`OwnForeign(map)` ID capability, the stop-on-first-failure batch policy, and
the invariants kept warm today — lives in
[Replication §7, "The durable form of this channel"](Replication.md#the-durable-form-of-this-channel-offline-future).
The operation log's `PendingSync`/`Synced` statuses (`OperationStatus` on `OperationLogEntry`) ([Sync](Sync.md)) are its
already-implemented today-side.
