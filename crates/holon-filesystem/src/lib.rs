//! @c4 component
//! @c4 layer Core
//! Pattern: Adapter
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-core "core datasource traits" "Rust"
//! @c4 uses holon-macros "entity/operation derive macros" "Rust"
//! @c4 uses planted-faults "planted test faults" "Rust"
//!
//! FileSystem + FileChangeSource ports with in-memory and notify-based adapters
//! (ADR 0011).
//!
//! This crate provides the filesystem port traits and their adapters used by
//! other Holon crates.

// Native-only half: filesystem/watcher adapters (tokio::fs / notify are
// rejected on wasm targets). The wasm surface is the port traits consumed by
// holon-loro.
#[cfg(not(target_arch = "wasm32"))]
pub mod base_sidecar;
#[cfg(not(target_arch = "wasm32"))]
pub mod change_source;
#[cfg(all(feature = "crash-injection", not(target_arch = "wasm32")))]
pub mod crash_injection;
pub mod error;
pub mod file;
pub mod folder_id;
#[cfg(not(target_arch = "wasm32"))]
pub mod fs_port;
#[cfg(not(target_arch = "wasm32"))]
pub mod in_memory;
#[cfg(not(target_arch = "wasm32"))]
pub mod state_dir;
pub mod sync_conflict;
pub mod sync_ports;
#[cfg(not(target_arch = "wasm32"))]
pub mod undone_deletions_file;
#[cfg(not(target_arch = "wasm32"))]
pub mod vault_filter;
pub mod vault_path;
#[cfg(not(target_arch = "wasm32"))]
pub mod writeback_render;

use std::path::Path;

#[cfg(not(target_arch = "wasm32"))]
pub use change_source::FileChange;
#[cfg(not(target_arch = "wasm32"))]
pub use change_source::FileChangeKind;
#[cfg(not(target_arch = "wasm32"))]
pub use change_source::FileChangeSource;
#[cfg(not(target_arch = "wasm32"))]
pub use change_source::NotifyWatcher;
#[cfg(not(target_arch = "wasm32"))]
pub use change_source::RawFsSignal;
#[cfg(not(target_arch = "wasm32"))]
pub use change_source::RenamePairing;
pub use error::FilesystemError;
pub use file::File;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::FileMeta;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::FileStamp;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::FileSystem;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::RealFileSystem;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::ScannedEntries;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::StampedRead;
#[cfg(not(target_arch = "wasm32"))]
pub use fs_port::WriteBack;
#[cfg(not(target_arch = "wasm32"))]
pub use in_memory::InMemoryFileSystem;
#[cfg(not(target_arch = "wasm32"))]
pub use in_memory::PathCase;
pub use sync_conflict::is_sync_conflict_artifact;
pub use sync_ports::AliasRegistrar;
pub use sync_ports::BlockReader;
pub use sync_ports::BlockRowMemo;
pub use sync_ports::DocumentManager;
pub use sync_ports::ImageDataProvider;
pub use sync_ports::MemoSeam;
pub use sync_ports::MountKind;
pub use sync_ports::PageAncestor;
pub use sync_ports::PageWalkBreak;
pub use sync_ports::ShareFileHolds;
pub use sync_ports::SharesRehydrated;
pub use sync_ports::TextMergeOutcome;
pub use sync_ports::ThreeWayTextMerge;
pub use sync_ports::nearest_page_ancestor;
pub use sync_ports::page_at_position;
#[cfg(not(target_arch = "wasm32"))]
pub use vault_filter::VaultFilter;
#[cfg(not(target_arch = "wasm32"))]
pub use vault_path::CanonicalRefusal;
pub use vault_path::PathCollisionKey;
pub use vault_path::VaultPath;
#[cfg(not(target_arch = "wasm32"))]
pub use writeback_render::WritebackRenderer;

/// Filesystem utilities
pub struct Filesystem;

impl Filesystem {
    /// Check if a path exists
    pub fn exists<P: AsRef<Path>>(path: P) -> bool {
        path.as_ref().exists()
    }

    /// Check if a path is a directory
    pub fn is_dir<P: AsRef<Path>>(path: P) -> bool {
        path.as_ref().is_dir()
    }

    /// Check if a path is a file
    pub fn is_file<P: AsRef<Path>>(path: P) -> bool {
        path.as_ref().is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filesystem_exists() {
        // Test with a path that should exist (current directory)
        assert!(Filesystem::exists("."));
    }
}
