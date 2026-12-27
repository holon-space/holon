//! @c4 component
//! @c4 layer Composition
//! Pattern: Composition Root
//! @c4 uses holon "core orchestration" "Rust"
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-core "core datasource traits" "Rust"
//! @c4 uses holon-file-sync "file sync core" "Rust"
//! @c4 uses holon-file-sync-ports "disk, stores and records" "Rust"
//! @c4 uses holon-filesystem "filesystem ports" "Rust"
//! @c4 uses holon-frontend "frontend session abstraction" "Rust"
//! @c4 uses holon-mcp-client "MCP client providers" "Rust"
//! @c4 uses holon-orgmode "org-mode sync I/O" "Rust"
//! @c4 uses holon-loro "Loro CRDT backend & P2P sync" "Rust"
//! @c4 uses holon-profiles "entity profile resolution" "Rust"
//! @c4 uses holon-capability "format capability profiles" "Rust"
//! @c4 uses holon-kitchen "kitchen domain: recipes & shopping" "Rust"
//! @c4 uses holon-loro-wiring "Loro-to-engine wiring" "Rust"
//! @c4 uses holon-turso "Turso storage adapter" "Rust"
//!
//! DI assembly crate (composition root) — owns every wiring that names concrete
//! backends: Turso/Loro/OrgMode modules, MCP integrations, and
//! `FrontendSession`.
//!
//! Owns all DI assembly that names concrete backends: the Turso
//! `BackendEngine` stack ([`wiring`]), the no-Turso Loro stack ([`no_turso`]),
//! config-driven session construction ([`session`]) and default-layout seeding
//! ([`seed`]). `holon-frontend` (the shared ViewModel) and `holon-orgmode`
//! stay storage-agnostic: they expose capability traits and
//! `FrontendSession::from_parts`; this crate supplies the implementations.
//!
//! Only frontends that assemble backends depend on this crate (gpui, tui,
//! mcp, integration tests) — never the storage-agnostic layers, and never
//! the wasm frontends (which bring their own wiring).
#![recursion_limit = "256"]

pub mod boot_error;
#[cfg(any(unix, windows))]
pub mod boot_wait;
pub mod consolidator_epoch;
pub mod file_sync;
pub mod headless_builder_services;
pub mod integration_projection;
pub mod integrations_operations;
pub mod integrations_section;
pub mod integrations_settings;
pub mod introduced_secrets;
pub mod loro_seams;
pub mod mcp_integrations;
pub mod move_guard;
pub mod no_turso;
#[cfg(test)]
mod no_turso_test;
pub mod ordered_block_crud;
pub mod read_only_format_gate;
pub mod rehome_entity;
pub mod remote_list;
pub mod seed;
pub mod session;
#[cfg(any(unix, windows))]
pub mod stop_signal;
pub mod turso_seams;
pub mod type_admission;
pub mod type_table_remedy;
pub mod unsaved_text;
#[cfg(not(target_arch = "wasm32"))]
pub mod vault_lock;
mod waiting_notices;
pub mod wiring;
pub mod writeback_remedy;

pub use boot_error::BootComponent;
pub use boot_error::BootError;
pub use boot_error::BootStage;
pub use headless_builder_services::HeadlessBuilderServices;
// Re-export the connector pending-write types (leases/read-write ruling,
// increment 4c) so the GPUI frontend — which depends on holon-app, not on the
// holon-mcp-client adapter directly — can resolve the shared store from DI and
// render/approve the pending-writes panel.
pub use holon_mcp_client::PendingState;
pub use holon_mcp_client::PendingWriteEvent;
pub use holon_mcp_client::PendingWriteEventKind;
pub use holon_mcp_client::PendingWriteStore;
pub use holon_mcp_client::PendingWriteView;
pub use holon_mcp_client::SharedPendingWrites;
pub use mcp_integrations::IntegrationSupervisor;
pub use mcp_integrations::McpIntegrationsModule;
pub use no_turso::from_block_query_source;
pub use no_turso::register_block_query_frontend;
pub use seed::seed_default_layout;
#[cfg(all(feature = "crash-injection", not(target_arch = "wasm32")))]
pub use session::kill_session;
pub use session::new_from_config;
pub use session::new_from_config_with_di;
#[cfg(not(target_arch = "wasm32"))]
pub use session::quit_session;
pub use session::session_database;
pub use session::shutdown_session;
pub use wiring::ConfigDir;
pub use wiring::FrontendInjectorExt;
pub use wiring::HolonFrontendModule;
pub use wiring::LockedKeys;
