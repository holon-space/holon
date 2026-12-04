//! Shared scaffolding for the blit integration tests.
#![allow(dead_code)]

#[cfg(feature = "desktop")]
pub mod desktop_smoke;
pub mod pbt_main;
pub mod screen_invariants;
