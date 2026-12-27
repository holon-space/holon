//! @c4 component
//! @c4 layer Adapters
//! Pattern: Adapter
//! @c4 uses holon "core orchestration" "Rust"
//! @c4 uses holon-loro "Loro CRDT backend & P2P sync" "Rust"
//! @c4 uses holon-turso "Turso storage adapter" "Rust"
//! @c4 uses holon-sharing "ADR 0028 policy overlay" "Rust"
//! @c4 uses holon-advice "runtime advice rules" "Rust"
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-core "core datasource traits" "Rust"
//! @c4 uses holon-profiles "entity profile resolution" "Rust"
//! @c4 uses holon-net "transition-net executor" "Rust"
//! @c4 uses holon-net-shell "async net driver" "Rust"
//!
//! The wiring that binds the Loro CRDT backend to the `holon` engine.
//!
//! Everything here needs BOTH `holon` and `holon-loro`; nothing in `holon`
//! needs it back. Keeping it in its own crate is what lets `holon` compile in
//! parallel with `holon-loro` instead of waiting for it.
#![recursion_limit = "256"]

#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub mod device_joins;
#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub mod device_key_net;
pub mod event_infra_module;
pub mod focus_roots_feed;
#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub mod join_net;
pub mod loro_block_query_source;
pub mod loro_module;
pub mod loro_ui_watcher;
pub mod memory_backend;
#[cfg(all(
    feature = "iroh-sync",
    not(all(target_arch = "wasm32", target_os = "unknown"))
))]
pub mod share_credential_net;
pub mod share_rehydration_hold;
pub mod typed_entity_sink;
// Pulls in proptest, which is native-only. Gated behind `testing` (or
// `#[cfg(test)]`): zero production consumers.
#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "testing")))]
pub mod pbt_infrastructure;

pub use event_infra_module::EventInfraModule;
pub use loro_module::LoroConfig;
pub use loro_module::LoroModule;
pub use loro_module::ProjectionGate;
pub use loro_module::block_sql_write_provider;
pub use memory_backend::MemoryBackend;
pub use share_rehydration_hold::ShareRehydrationHold;
