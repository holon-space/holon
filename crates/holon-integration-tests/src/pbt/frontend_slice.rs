//! The frontend (ViewModel/Renderer) composed PBT slice — a real **headless**
//! `FrontendSession` + `ReactiveEngine` over a Turso `BackendEngine`, built
//! through the production DI path (`holon_app::new_from_config_with_di`) but
//! windowless. The ViewModel/Renderer slice of the future `E2ESut` replacement.
//!
//! Its `HeadlessFrontendComponent` provides `SutRenderer` (over the real
//! CDC→watch→`interpret_pure` render path) + `SutBackend` (over `block_raw`),
//! so the renderer invariants *and* the block-tree catalog both run over it.
//!
//! @pbt kind slice-mod
//! @pbt covers frontend-slice — modules + builders for the headless FE arm.

pub mod block_query_component;
pub mod builders;
pub mod components;
mod live_query_rows;
pub mod peer_image_data;

#[cfg(test)]
mod code_as_typed;

#[cfg(test)]
mod integration_tests;

#[cfg(test)]
mod late_answer;

#[cfg(test)]
mod navigation_pbt;

#[cfg(test)]
pub(crate) mod restart_reads_file;

#[cfg(test)]
mod typed_over_line;

#[cfg(test)]
mod structural_pbt;

pub use builders::frontend_wide;
pub use components::AfterStop;
pub use components::HeadlessFrontendComponent;
