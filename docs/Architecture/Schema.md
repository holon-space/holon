# Schema Reference

*Part of [Architecture](../Architecture.md). Table/view-level reference for
the Turso projection — see [Model](Model.md) for the five-layer mental model
and [Storage](Storage.md) for the Cell/QueryableCache/CDC machinery that
reads and writes these objects. Reconciled with code on 2026-09-03.*

## Shape of the projection

There is no `documents` table and no `doc:` / `holon-doc://` entity scheme.
Everything is a block: pages are blocks tagged `Page`, tasks are blocks with
a `task_state` property, properties live in a nested JSON column. The only
non-`block:` scheme that appears in `parent_id` is the root sentinel,
`sentinel:no_parent` — root detection is `parent_id LIKE 'sentinel:%'`, full
stop (the legacy `doc:%`-prefix branch was dropped from
`blocks_with_paths.sql`; see the
`crates/holon-turso/sql/schema/blocks_with_paths.sql` history).

With Loro enabled, the block tables in Turso are a **projection**, not an
authority (Model §Five layers, row 3): exactly one writer, verbatim, never
re-merged, ephemeral by contract. Without Loro, the database is the durable
store (`DatabaseRole` in `crates/holon/src/di/lifecycle.rs`). In both modes
some tables hold state that nothing else restores, for example the navigation
history and `sync_states`; `crates/holon-turso/src/table_classes.rs` gives the
class of each table.

Base tables hold structural truth; materialized views (matviews) hydrate them for
readers. Turso's incremental view maintenance (IVM) fires CDC only on
matviews, not on base tables — chained matviews (a matview selecting from
another matview) are supported and used deliberately (`block_requirement_edges`
joins the `block` matview, not `block_raw`).

## Module registry

Every table/view in the table below is owned by exactly one `SchemaModule`
(trait in `crates/holon-turso/src/schema_module.rs`). Some tables have no
module and are created by the code that uses them, for example `undo_log`
(`crates/holon/src/api/undo_persistence.rs`) and `local_ui_state`
(`crates/holon/src/storage/local_state.rs`). `provides()`/`requires()`
resources are FluxDI `DbReady<R>` markers; the concrete module impls live in
`crates/holon-turso/src/schema_modules.rs` and are run via
`run_schema_module` by the `DbReady<R>` providers in
`crates/holon/src/di/schema_providers.rs`. Dependency ordering — e.g.
`block_with_path` after the `block` matview — is resolved by FluxDI's
`resolve_all_eager()`, not by a hand-rolled topological sort. Note the
import path: consumers import `holon_turso::schema_modules` directly (as
`schema_providers.rs` does) — `crates/holon/src/storage/mod.rs` re-exports
the `schema_module` trait module, `dynamic_schema_module`, `turso`,
`resource`, etc., but **not** `schema_modules`, so there is no
`crate::storage::schema_modules` path.

The table below mirrors `crates/holon-turso/src/schema_modules.rs` in file order —
regenerate it from that file's `impl SchemaModule` blocks rather than editing it
by hand.

| Module (`name()`) | Provides | Requires | Kind |
|--------|----------|----------|------|
| `CoreSchemaModule` (`core`) | `block_raw`, `file`, `clock`, `clock_reader`, `integration_cache`, `type_declaration` | (none) | base tables |
| `BlockSchemaModule` (`block_junction`) | `block_requires`, `block_tags`, `advice_suppressed`, `block_contributes_to` | `block_raw` | junction tables |
| `BlockMatviewSchemaModule` (`block_matview`) | `block`, plus one edge-aggregate view per `block_edge_fields()` entry | `block_raw`, plus each edge field's join table | matview (provides/requires computed from the edge-field descriptors) |
| `BlockRequirementEdgesSchemaModule` (`block_requirement_edges`) | `block_requirement_edges` | `block`, `block_requires` | chained matview |
| `TrustProposalsSchemaModule` (`trust_proposals`) | `trust_proposals` | `block_raw` | matview |
| `BlockHierarchySchemaModule` (`block_hierarchy`) | `block_with_path` | `block` | matview (recursive CTE) |
| `NavigationSchemaModule` (`navigation`) | `navigation_history`, `navigation_cursor`, `current_focus`, `focus_roots`, `watch_context` | `block` | 3 tables + 2 matviews |
| `SyncStateSchemaModule` (`sync_state`) | `sync_states` | (none) | base table |
| `IntegrationStateSchemaModule` (`integration_state`) | `integration_state` | (none) | base table |
| `OperationsSchemaModule` (`operations`) | `operation` | (none) | base table |
| `HistorySchemaModule` (`history`) | `block_history` | (none) | base table |
| `BlockDerivedSchemaModule` (`block_derived`) | `block_derived` | (none) | base table |
| `AutomationsJournalSchemaModule` (`automations_journal`) | `automations_journal` | `block_history` | matview |
| `JournalDayPagesSchemaModule` (`journal_day_pages`) | `journal_day_pages` | `block`, `block_tags` | matview |
| `JournalFeedSchemaModule` (`journal_feed`) | `journal_feed` | `journal_day_pages` | chained matview |
| `LinkSchemaModule` (`links`) | `block_links`, `block_redirects`, `backlinks` | `block_raw` | 2 base tables + matview (`block_links` written by `SqlOperationProvider::block_link_statements` at the write boundary, not by a SQL view) |
| `IdentitySchemaModule` (`identity`) | `canonical_entity`, `entity_alias`, `proposal_queue` | (none) | base tables |

**Types from a `TypeDefinition`**: `DynamicSchemaModule`
(`crates/holon-turso/src/dynamic_schema_module.rs`) builds a `SchemaModule`
from a `TypeDefinition` and creates one table with its indexes. The table's id
references another table only when the type sets `id_references`. It has two
callers. `TursoAdapter` (`crates/holon-turso/src/turso_adapter.rs`) creates a
`<name>_raw` table and a `<name>` read matview for a free-standing type: at
boot through `DbReady<FreeStandingTypeViews>`, and at runtime through the
`declare_type` operation. The MCP `create_entity_type`
tool (`frontends/mcp/src/tools.rs`) creates a plain `<name>` table at
tool-call time, outside the startup provider graph: it constructs the module,
runs `ensure_schema`, and calls `mark_available(provides())` so the resource
marker still lands. There is also a lower seam,
`StorageBackend::create_entity` (`crates/holon-turso/src/turso.rs`), which
runs `to_create_table_sql` DDL directly with no module ownership and no
resource marker.

## Block: base table, junctions, and hydration matview

`block_raw` is the structural base table. Writes always target it directly.
Reads that need the edge-typed fields go through the `block` matview. Below it
stand one aggregate matview per junction table (`<junction>_agg`, a
`json_group_array(...)` grouped by the source id) and a chain of narrow
matviews that hold only a block's id and its lists: `block_ids`, then one
`block_ids_<field>` per edge field, each a LEFT JOIN of the one before with one
aggregate, `'[]'` when a block has no row in that junction. `block` is one
inner join of `block_raw` with the last of them. Each view below `block` has
one LEFT JOIN at most and an index on `source_id`: the engine keeps the result
of a join before another one without an index, so a second LEFT JOIN in the
same view reads every block for one new edge. `block_ids` leaves out the
`sentinel:no_parent` row, which exists in `block_raw` only as the foreign-key
target of root blocks:

| Table/view | Columns | Role |
|---|---|---|
| `block_raw` | `id`, `parent_id`, `sort_key`, `content`, `content_type`, `source_language`, `source_name`, `properties`, `property_kinds`, `marks`, `collapsed`, `widget_only`, `block_type` (nullable; NULL = untyped), `created_at`, `updated_at`, `_change_origin`, `write_seq` | Base table. Owned by `CoreSchemaModule`; its columns derive from `holon_api::schema::BLOCK`. All structural writes land here. |
| `block_tags` | `block_id`, `tag` (PK on both, FK `block_id → block_raw(id)` cascade) | Junction table for the `tags` edge field. Owned by `BlockSchemaModule`. |
| `block_requires` | `block_id`, `required_id` (PK on both, FK `block_id → block_raw(id)` cascade; `required_id` has no FK, because the target can be absent) | Junction table for the `requires` edge field. Owned by `BlockSchemaModule`. |
| `advice_suppressed` | `anchor_id`, `lesson_id` (PK on both, FK `anchor_id → block_raw(id)` cascade) | Junction table for the `advice_suppressed` edge field. Owned by `BlockSchemaModule`. |
| `block_contributes_to` | `block_id`, `target_id` (PK on both, FK `block_id → block_raw(id)` cascade) | Junction table for the `contributes_to` edge field. Owned by `BlockSchemaModule`. |
| `block` (matview) | all `block_raw` columns + `tags`, `requires`, `advice_suppressed`, `contributes_to` (JSON arrays) | Hydrated read surface. Owned by `BlockMatviewSchemaModule`. GQL/PRQL queries and `block_requirement_edges` read from here. Readers that need no edge field read `block_raw` directly, for example `backlinks`, `trust_proposals` and `block_with_path`: over `block`, one new edge can compute the paths of all blocks below again. |
| `block_requirement_edges` (matview) | `block_id`, `required_id`, `required_content` | `JOIN`s `block_requires` against the `block` matview (chained matview — the join target is itself a matview). Owned by `BlockRequirementEdgesSchemaModule`. |

The junction tables hold **edge fields**: multi-valued fields that
project to a junction table instead of folding into the `properties` blob.
`BlockSchemaModule::edge_fields()` returns one `EdgeFieldDescriptor` per
field (`entity`, `field`, `join_table`, `source_col`, `target_col`) —
consumed both by the write path (`SqlOperationProvider` routes a
`Value::Array` payload for a matching field through DELETE+INSERT against
`join_table` instead of `properties`) and by the read path
(`graph_schema::build()` wires a `JoinTableEdgeResolver`). They participate
in CDC/change detection like any other column: a tag add/remove is a
`block_tags` row insert/delete, which the `block` matview's CDC propagates
as a changed `block` row.

`DROP TABLE IF EXISTS task_blockers` runs before `block_requires` is
(re)created — `task_blockers` is the pre-rename name for the junction table
and is dropped rather than migrated, since matviews and edge-field
descriptors all reference `block_requires` now.

### Row → `Block` at the boundary

SQL rows never flow into the app as untyped maps. The code differs today for
the rows of a live query: their columns are free, so they stay `DataRow` maps
(`crates/holon-api/src/widget_spec.rs`). `impl TryFrom<StorageEntity>
for Block` (`crates/holon-api/src/block.rs`) parses each column explicitly —
an absent `parent_id` key is a reader bug (hard error naming the column and
block id), a `NULL` `parent_id` is the legal root case
(`EntityUri::no_parent()`), and a malformed `content_type`/`source_language`
fails loud with the offending value in the message. The wire DTO,
`BlockWire`, converts `Block ↔ BlockWire` at the process boundary (MCP,
serialization) — internal code passes `Block`, never a raw row, past the
`TryFrom` boundary.

## Hierarchy: `block_with_path`

`block_with_path` (`crates/holon-turso/sql/schema/blocks_with_paths.sql`,
owned by
`BlockHierarchySchemaModule`) is a recursive-CTE matview over the `block`
matview (not `block_raw`) — another chained matview. Root detection is
`parent_id LIKE 'sentinel:%'`; the recursive case joins a block to its
parent's row in the CTE and appends `/id` to the accumulated `path`:

| Column | Description |
|---|---|
| `id`, `parent_id`, `sort_key`, `content`, `content_type`, `source_language`, `source_name`, `properties`, `property_kinds`, `collapsed`, `widget_only`, `created_at`, `updated_at`, `write_seq` | Passed through from `block`. |
| `path` | `/` + `/`-joined ancestor chain, e.g. `/root_id/.../id`. |
| `root_id` | The root block's id, carried down through every recursive step. |

Path-prefix matching against this view (`path LIKE '<prefix>%'`) is how
`from descendants` context queries work — see `prql_stdlib.prql`. The
`roots` PRQL stdlib function that used to wrap sentinel-root filtering was
deleted (2026-07-02); callers filter `parent_id LIKE 'sentinel:%'` directly
or query `block_with_path` where `root_id == id`.

## Navigation

Owned by `NavigationSchemaModule` (requires `block`; the DI provider
accordingly depends on `DbReady<BlockMatviewView>` — `schema_providers.rs`).
`navigation_history` is a log
of navigation events per region; `closed_at IS NULL` marks the still-open
entries (soft-close, not delete, so back/forward history survives closing a
tab). Back and forward open a closed row again. `focus` on another block (also
through `go_home`) deletes the forward rows of its region and prunes its oldest
closed rows; `open_tab`, `new_tab` and `focus_pin` delete no row.
`navigation_cursor` holds, per region, which history row is "current".
Two matviews derive read-optimized views from these tables:

| Table/view | Columns | Role |
|---|---|---|
| `navigation_history` | `id`, `region`, `block_id`, `timestamp`, `closed_at` | Navigation history. `block_id IS NULL` rows record "navigated home". |
| `navigation_cursor` | `region` (PK), `history_id` (FK) | Current position per region. |
| `current_focus` (matview) | `region`, `block_id`, `timestamp` | `navigation_cursor JOIN navigation_history`: the currently-focused block per region. |
| `focus_roots` (matview) | `region`, `root_id`, `added_ts`, `history_id` | Open (`closed_at IS NULL`), non-home (`block_id IS NOT NULL`) history rows. Consumers `CHILD_OF*0..N` from `root_id` to render focus + descendants; `history_id` is the sidebar's close-button handle. |
| `watch_context` | `watch_key` (PK), `context_id`, `kind`, `nonce` | Context of the live watches that share one view. Emptied at each boot. |

The editor caret/cursor is **not** persisted here — that was removed
(`editor_cursor` table + `current_editor_focus` matview deleted, ADR 0010) as
pure in-memory UI state.

## Sync, operations, links, identity

| Table | Columns | Role |
|---|---|---|
| `sync_states` | `provider_name` (PK), `sync_token`, `updated_at`, `_change_origin` | One row per external sync provider (Todoist, etc.); owned by `SyncStateSchemaModule`. |
| `operation` | `id`, `operation`, `inverse`, `status`, `created_at`, `display_name`, `entity_name`, `op_name`, `_change_origin` | Log of executed operations with their inverses; owned by `OperationsSchemaModule`. Undo itself runs from the undo stack, not from this table. Schema must match `OperationLogEntry` in `holon-core/src/operation_log.rs`. Part of the command-sourcing seam kept warm for future offline (see Model.md "Offline (future)"). |
| `block_links` | `source_block_id`, `target`, `kind`, `resolved_id` (PK `source_block_id, target, kind`) | Link junction derived from each block's Link marks, rewritten in the same transaction as the block row. `kind` classifies the target: `page` (wiki name), `block` (block-id URI), `tag`, or `entity` (registered integration scheme, e.g. `cc-session:`). `resolved_id` holds the resolved target id — filled at parse time for `block`, `tag` and `entity` targets, looked up by page name for `page` targets, `NULL` for a dangling page link. Soft targets by design: no foreign keys, because a link may name a page that does not exist yet. The `backlinks` matview keys on `resolved_id` regardless of scheme. |
| `canonical_entity` | `id` (PK), `kind`, `primary_label`, `created_at` | Cross-system entity identity. |
| `entity_alias` | `canonical_id` (FK), `system`, `foreign_id`, `confidence` (PK `system, foreign_id`) | Foreign-system aliases for a canonical entity. |
| `proposal_queue` | `id` (PK), `kind`, `evidence_json`, `status`, `created_at` | Pending merge/identity proposals. |

`canonical_entity`/`entity_alias`/`proposal_queue` are owned by
`IdentitySchemaModule` and are empty by default. `IdentityProvider`
(`crates/holon/src/identity/provider.rs`) writes them through its merge,
propose-merge and accept/reject-proposal operations. The tables are the one
schema seam for identity, so that no ad-hoc identity columns grow elsewhere.

## Generic graph: `graph_eav` (removed)

`graph_eav` — a generic entity-attribute-value store (`nodes`, `edges`,
`node_labels`, `property_keys`, `*_props_*`) — was removed under BG-5: the
typed tables plus their per-type matviews are the model, and GQL resolves
nodes and edges over those typed tables (`MappedNodeResolver` /
`ForeignKeyEdgeResolver`, `crates/holon-turso/src/graph_schema.rs`). See
[BlockGeneralization](../Plans/BlockGeneralization.md).

A database written before the removal may still carry the (always empty)
tables. They are deliberately NOT dropped at boot, and nothing needs them to
be: a MATCH shape with no typed resolver is refused at COMPILE time by
`validate_typed_shape` (`crates/holon-turso/src/graph_schema.rs`), before any
SQL is generated. Fresh and legacy databases therefore answer every query
identically — no table sniffing, and no query that errors on one install while
silently returning zero rows on another.

The two shapes that used to reach the EAV tables are refused by name: an
unregistered node label (`label X is not a registered type`) and an untyped
relationship `-[]->` (which names the supported typed-edge forms). Both were
empty on every database that ever existed, so refusing them removes no working
behaviour.

## Directories and files

`file` (owned by `CoreSchemaModule` alongside `block_raw` and `clock`,
`crates/holon-turso/sql/schema/files.sql`) tracks the on-disk vault layout
independent of block content. Directories have no table and no entity:
`parent_id` is the relative path of the containing folder from the vault root,
a plain string and not an entity id.

| Table | Columns |
|---|---|
| `file` | `id` (PK), `name`, `parent_id`, `content_hash`, `document_id`, `read_only_blocks`, `base_hash`, `ingest_refusal`, `exchange_inode`, `properties`, `property_kinds`, `_change_origin` |

## Key files

| Path | Description |
|------|-------------|
| `crates/holon-turso/src/schema_module.rs` | `SchemaModule` trait, `EdgeFieldDescriptor` |
| `crates/holon-turso/src/dynamic_schema_module.rs` | `DynamicSchemaModule` (runtime-defined types) |
| `crates/holon-turso/src/schema_modules.rs` | Concrete built-in module implementations (imported as `holon_turso::schema_modules` directly — not re-exported via `crates/holon/src/storage/mod.rs`) |
| `crates/holon/src/storage/resource.rs` | Re-export of `Resource` (now in `holon-core`) |
| `crates/holon/src/di/schema_providers.rs` | FluxDI `DbReady<R>` wiring, dependency ordering |
| `crates/holon-turso/sql/schema/*.sql` | DDL for the tables/matviews in the module table, except `block_derived`, the `block` matview with its aggregates, and `backlinks`, whose SQL is in `schema_modules.rs` |
| `crates/holon/sql/prql_stdlib.prql` | `children`/`siblings`/`descendants`/context-aware PRQL helpers over `block`/`block_with_path` |
| `crates/holon-api/src/block.rs` | `Block`, `BlockWire`, `TryFrom<StorageEntity> for Block` |

See [Storage](Storage.md) for how these tables/views feed the Cell Registry
and CDC pipeline, and [Model](Model.md) for the invariants (verbatim
projection, single writer, sinks never re-merge) that constrain everything
in this file.
