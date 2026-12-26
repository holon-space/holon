//! The names and records on the disk of a whole-store join: the marker, the
//! copies and the pairing record. [`crate::join_at_start`] uses them.
//!
//! The device-local layout document is not part of a join and is never moved.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use holon_filesystem::fs_port::write_durable_blocking;
use serde::Deserialize;
use serde::Serialize;

/// Says that a complete copy waits for the next start; removed when nothing of
/// the join is owed any more.
pub const MARKER_NAME: &str = "pairing-in-progress.json";

/// Records which owner this device belongs to, written once a pair completes.
pub const RECORD_NAME: &str = "pairing.json";

use crate::loro_document_store::GLOBAL_SNAPSHOT_NAME as GLOBAL_SNAPSHOT;

/// The directory name of a copy of the owner's store, before its stamp.
pub const STAGING_PREFIX: &str = "staging-";

/// The join that the next start finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingMarker {
    /// Gets this device's own store at that start, and is then the only copy
    /// of anything the re-import does not carry.
    pub archive: PathBuf,
    /// Holds the owner's document until the store holds the whole result. Once
    /// it is gone, at most a deferred re-import is owed.
    pub staging: PathBuf,
    /// The owner's endpoint id, as the invite advertised it.
    pub owner: String,
    pub started_at: String,
}

/// The owner this device is paired to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingRecord {
    pub owner: String,
    pub paired_at: String,
    pub containers: Vec<String>,
    pub archive: PathBuf,
}

pub fn global_snapshot(dir: &Path) -> PathBuf {
    dir.join(GLOBAL_SNAPSHOT)
}

fn marker_path(store_dir: &Path) -> PathBuf {
    store_dir.join(MARKER_NAME)
}

pub(crate) fn record_path(store_dir: &Path) -> PathBuf {
    store_dir.join(RECORD_NAME)
}

/// The owner this device is already paired to, if any.
pub fn read_record(store_dir: &Path) -> anyhow::Result<Option<PairingRecord>> {
    let path = record_path(store_dir);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("{} is not a pairing record", path.display()))
}

pub fn write_record(store_dir: &Path, record: &PairingRecord) -> anyhow::Result<()> {
    let path = record_path(store_dir);
    let json = serde_json::to_vec_pretty(record).context("serializing the pairing record")?;
    write_durable_blocking(&path, &json).with_context(|| format!("writing {}", path.display()))
}

/// The marker of a join that is not finished.
pub fn read_marker(store_dir: &Path) -> anyhow::Result<Option<PairingMarker>> {
    let path = marker_path(store_dir);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let marker: PairingMarker = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not a pairing marker", path.display()))?;
    // iOS can move the store between two starts, so only the names count.
    let named = |dir: PathBuf, old: &Path| match old.file_name() {
        Some(name) => Ok(dir.join(name)),
        None => anyhow::bail!("{} names no folder: {}", path.display(), old.display()),
    };
    Ok(Some(PairingMarker {
        archive: named(store_dir.join("archive"), &marker.archive)?,
        staging: named(store_dir.to_path_buf(), &marker.staging)?,
        ..marker
    }))
}

pub fn write_marker(store_dir: &Path, marker: &PairingMarker) -> anyhow::Result<()> {
    let path = marker_path(store_dir);
    let json = serde_json::to_vec_pretty(marker).context("serializing the pairing marker")?;
    write_durable_blocking(&path, &json).with_context(|| format!("writing {}", path.display()))
}

pub fn remove_marker(store_dir: &Path) -> anyhow::Result<()> {
    let path = marker_path(store_dir);
    if !path.exists() {
        return Ok(());
    }
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))
}

/// Removes every copy of another device's store but the one that the marker
/// names.
pub fn remove_copies(store_dir: &Path) -> anyhow::Result<()> {
    let ready = read_marker(store_dir)?.map(|marker| marker.staging);
    if !store_dir.exists() {
        return Ok(());
    }
    for entry in
        std::fs::read_dir(store_dir).with_context(|| format!("listing {}", store_dir.display()))?
    {
        let path = entry?.path();
        let is_copy = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(STAGING_PREFIX));
        if is_copy && ready.as_ref() != Some(&path) {
            std::fs::remove_dir_all(&path)
                .with_context(|| format!("removing the copy {}", path.display()))?;
        }
    }
    Ok(())
}
