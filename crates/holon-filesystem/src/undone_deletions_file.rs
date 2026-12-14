//! The undone deletions of the vault, kept in
//! `undone-deletions.json` in a folder that the caller gives: with every
//! config of today, the vault's `.loro` folder ([`in_org_folder`]),
//! which `SyncFolders::of_org_folder` gives.
//!
//! An undone deletion is a relation between vault files — the user deleted a
//! block from its own file while other files held a copy of it — so it is
//! vault state. The database is derived and rebuilt from the files, and would
//! lose the record on exactly the boots that rebuild it.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use holon_core::CanonicalPath;

use crate::fs_port::FileSystem;

/// The file's name inside the folder of the undone deletions.
pub const FILE_NAME: &str = "undone-deletions.json";

/// One undone deletion. Paths are relative to the vault root.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UndoneDeletionRecord {
    /// The block whose deletion Holon undid.
    pub block: String,
    /// The copied heading the block is under.
    pub root: String,
    /// The block's own file.
    pub file: PathBuf,
    /// The files whose copy held the block when the record was written.
    pub copy_files: Vec<PathBuf>,
    /// The fingerprint of the version Holon put back: the deletion removes
    /// only that version.
    pub put_back: String,
}

/// The folder of the undone deletions of a vault whose store is in its org
/// folder: `<canonical org folder>/.loro`.
pub fn in_org_folder(org_folder: &Path) -> PathBuf {
    CanonicalPath::new(org_folder).into_path_buf().join(".loro")
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// The records in `dir`; none when the file does not exist.
pub async fn load(fs: &dyn FileSystem, dir: &Path) -> Result<Vec<UndoneDeletionRecord>> {
    let path = path(dir);
    if !fs.exists(&path) {
        return Ok(Vec::new());
    }
    let text = fs
        .read_to_string(&path)
        .await
        .with_context(|| format!("read the undone deletions at {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("parse the undone deletions at {}", path.display()))
}

/// Replace the records in `dir` (an atomic write).
pub async fn save(fs: &dyn FileSystem, dir: &Path, records: &[UndoneDeletionRecord]) -> Result<()> {
    let path = path(dir);
    fs.create_dir_all(dir)
        .await
        .with_context(|| format!("create {}", dir.display()))?;
    let text = serde_json::to_string_pretty(records).expect("records serialize");
    fs.write(&path, text.as_bytes())
        .await
        .with_context(|| format!("write the undone deletions to {}", path.display()))
}
