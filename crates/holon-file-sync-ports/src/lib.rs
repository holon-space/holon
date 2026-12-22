//! The real stores and the real disk behind the ports of `holon-file-sync`.

#![recursion_limit = "256"]

#[cfg(unix)]
pub mod disk;
pub mod record_store;
pub mod sql_store;
