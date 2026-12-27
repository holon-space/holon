//! @c4 component
//! @c4 layer Adapters
//! Pattern: Adapter
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-core "core datasource traits" "Rust"
//!
//! `holon-turso` — the Turso (SQLite-IVM) storage adapter.
//!
//! This crate owns everything specific to the Turso substrate: the
//! [`TursoBackend`](turso::TursoBackend) actor + `DbHandle`, the
//! materialized-view manager, the SQL parser/transform layer, the GQL
//! graph-schema registry, and the `SchemaModule` lifecycle contract. The
//! adapter-agnostic storage abstractions it builds on (`StorageBackend`,
//! `Filter`, `Resource`, `StorageError`) live in `holon-core`, so a wiring
//! without Turso need not depend on this crate at all (ADR 0004 Phase 9 — Turso
//! is one of four storage adapters).
#![recursion_limit = "256"]

mod actor_watch;
pub mod block_table_names;
pub mod commit_event;
pub mod db_open;
pub mod dbsp_state;
pub mod derived_reconciler;
pub mod durable_state;
pub mod dynamic_schema_module;
pub mod engine_functions;
pub mod graph_schema;
pub mod matview_lease;
pub mod matview_manager;
pub mod planned_transaction;
pub mod scalar_fns;
pub mod schema_catalog;
pub mod schema_module;
pub mod schema_modules;
pub mod sql_parser;
pub mod sql_utils;
pub mod table_classes;
pub mod table_shape;
pub mod turso;
pub mod turso_actor_stats;
pub mod turso_adapter;
pub mod util;
pub mod watch_view_rebuild;

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use actor_watch::running_commands;
