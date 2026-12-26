//! The device list: the devices of one person that keep each other in sync.
//!
//! Unsigned first version. Records only grow, and a list that cannot be read
//! is an error that names the file, never "no paired device".

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use iroh::EndpointId;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;

use crate::pairing_swap;
use crate::share_enrollment::CapabilitySecret;
use crate::share_enrollment::ExpiryTime;
use crate::share_enrollment::PeerFingerprint;
use crate::share_enrollment::ShareRoster;

pub const FILE_NAME: &str = "fleet-roster.json";

const VERSION: u32 = 1;

/// The network identity of a device, which the transport authenticates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceKey(pub EndpointId);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceRecord {
    /// `added_at` is in milliseconds since the Unix epoch.
    Enrolled { device: DeviceKey, added_at: i64 },
}

impl DeviceRecord {
    pub fn device(&self) -> DeviceKey {
        let Self::Enrolled { device, .. } = self;
        *device
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    v: u32,
    devices: Vec<DeviceRecord>,
}

pub struct DeviceList {
    path: PathBuf,
    records: Mutex<Vec<DeviceRecord>>,
}

impl DeviceList {
    /// The list stored in `store_dir`. A device that finished a pairing has
    /// its owner in the list; one that does not must pair again.
    pub fn open(store_dir: &Path) -> Result<Self> {
        let path = store_dir.join(FILE_NAME);
        let records = match std::fs::read(&path) {
            Ok(bytes) => {
                parse(&bytes).with_context(|| format!("the device list {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(e).with_context(|| format!("read the device list {}", path.display()));
            }
        };
        if pairing_swap::read_marker(store_dir)?.is_none()
            && let Some(pairing) = pairing_swap::read_record(store_dir)?
        {
            anyhow::ensure!(
                records
                    .iter()
                    .any(|r| r.device().0.to_string() == pairing.owner),
                "pair this device again: {} names the owner {}, and the device list {} does not",
                store_dir.join(pairing_swap::RECORD_NAME).display(),
                pairing.owner,
                path.display()
            );
        }
        Ok(Self {
            path,
            records: Mutex::new(records),
        })
    }

    /// Lists `device`, on disk when this returns. A listed device keeps its
    /// first record.
    pub fn enroll(&self, device: DeviceKey, now_ms: i64) -> Result<()> {
        let mut records = self.records.lock();
        if records.iter().any(|r| r.device() == device) {
            return Ok(());
        }
        let mut devices = records.clone();
        devices.push(DeviceRecord::Enrolled {
            device,
            added_at: now_ms,
        });
        let stored = Stored {
            v: VERSION,
            devices,
        };
        holon_filesystem::fs_port::write_durable_blocking(
            &self.path,
            &serde_json::to_vec(&stored)?,
        )
        .with_context(|| format!("write the device list {}", self.path.display()))?;
        *records = stored.devices;
        Ok(())
    }

    pub fn records(&self) -> Vec<DeviceRecord> {
        self.records.lock().clone()
    }

    /// The gate of the paired round for `container`: it admits the listed
    /// devices, and nobody can join through it.
    pub fn roster(&self, container: &str) -> ShareRoster {
        let enrolled: Vec<_> = self
            .records
            .lock()
            .iter()
            .map(|r| PeerFingerprint::from_bytes(*r.device().0.as_bytes()))
            .collect();
        ShareRoster::rehydrate(
            container,
            CapabilitySecret::generate(),
            ExpiryTime(0),
            enrolled.len(),
            enrolled,
            None,
        )
    }
}

/// The devices that the store in `store_dir` is paired with: the listed ones,
/// and the owner of a pairing that is not finished.
pub fn paired_devices(store_dir: &Path) -> Result<Vec<DeviceKey>> {
    // The marker first: a pairing that finishes between the two reads is then
    // still found.
    let marker = pairing_swap::read_marker(store_dir)?;
    let mut devices: Vec<_> = DeviceList::open(store_dir)?
        .records()
        .iter()
        .map(DeviceRecord::device)
        .collect();
    if let Some(marker) = marker {
        let owner = DeviceKey(marker.owner.parse().with_context(|| {
            format!(
                "{} names the owner {:?}",
                store_dir.join(pairing_swap::MARKER_NAME).display(),
                marker.owner
            )
        })?);
        if !devices.contains(&owner) {
            devices.push(owner);
        }
    }
    Ok(devices)
}

fn parse(bytes: &[u8]) -> Result<Vec<DeviceRecord>> {
    let stored: Stored = serde_json::from_slice(bytes).context("is damaged")?;
    anyhow::ensure!(
        stored.v == VERSION,
        "has version {}, this program reads version {VERSION}",
        stored.v
    );
    let mut seen = BTreeSet::new();
    for record in &stored.devices {
        let DeviceKey(key) = record.device();
        anyhow::ensure!(seen.insert(key), "is damaged: it lists {key} twice");
    }
    Ok(stored.devices)
}
