//! Foreign-file-syncer tripwire — fail-loud enforcement of Model.md invariant
//! 11 ("one consolidator per file replica").
//!
//! Cross-device convergence must travel through Loro/P2P, never through a
//! byte-level file syncer (Syncthing / iCloud / Dropbox) on the vault. When two
//! devices each project the tree to disk and a byte syncer ships those bytes
//! back, each device re-ingests the other's projection as fresh user intent:
//! duplicated ops with wrong attribution, order oscillation, and — the worst
//! case — `.sync-conflict` copies ingested as duplicate-ID documents.
//!
//! We can't stop a syncer, but we can detect its fingerprint: the conflict
//! artifacts it drops into the vault. The file sync does not read such a file
//! in and tells the user about it.

use std::path::Path;

/// Does this path look like a byte-syncer conflict artifact? Matches the three
/// common syncers' naming schemes:
///
/// - Syncthing: `<base>.sync-conflict-<date>-<time>-<device>.<ext>`
/// - Dropbox:   `<base> (<user>'s conflicted copy <date>).<ext>`
/// - iCloud:    `<base>.<ext>.icloud` placeholder for a not-yet-downloaded file
pub fn is_sync_conflict_artifact(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.contains(".sync-conflict-")
        || name.contains("conflicted copy")
        || name.ends_with(".icloud")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_syncthing_dropbox_icloud() {
        assert!(is_sync_conflict_artifact(Path::new(
            "/v/foo.sync-conflict-20260701-120000-ABCDEF.org"
        )));
        assert!(is_sync_conflict_artifact(Path::new(
            "/v/notes (Martin's conflicted copy 2026-07-01).org"
        )));
        assert!(is_sync_conflict_artifact(Path::new("/v/notes.org.icloud")));
    }

    #[test]
    fn ignores_normal_files() {
        assert!(!is_sync_conflict_artifact(Path::new("/v/notes.org")));
        assert!(!is_sync_conflict_artifact(Path::new("/v/journals/2026.md")));
    }
}
