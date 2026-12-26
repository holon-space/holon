//! The device list on disk: every enrolled device is there after a restart,
//! and a list that lost anything is an error that names its file.

use std::path::Path;

use holon_loro::fleet_roster::DeviceKey;
use holon_loro::fleet_roster::DeviceList;
use holon_loro::fleet_roster::DeviceRecord;
use holon_loro::fleet_roster::FILE_NAME;
use holon_loro::pairing_swap;
use holon_loro::pairing_swap::PairingMarker;
use holon_loro::pairing_swap::PairingRecord;
use holon_loro::share_enrollment::PeerFingerprint;
use iroh::SecretKey;
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Damage {
    /// Keeps this share of the bytes, in thousandths.
    Cut(usize),
    /// Changes the bits `mask` of the byte at this share of the file.
    Flip(usize, u8),
    /// The first record stands there twice.
    Twice,
    /// A file of another version.
    Version(u32),
    /// The file is gone, or was never written.
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pairing {
    Never,
    /// The marker of the swap is on disk.
    Unfinished,
    Finished,
}

fn key(seed: u8) -> DeviceKey {
    DeviceKey(SecretKey::from_bytes(&[seed + 1; 32]).public())
}

fn write_pairing(dir: &Path, pairing: Pairing, owner: DeviceKey) {
    if pairing == Pairing::Never {
        return;
    }
    let owner = owner.0.to_string();
    pairing_swap::write_record(
        dir,
        &PairingRecord {
            owner: owner.clone(),
            paired_at: "2026-12-26T00:00:00Z".into(),
            containers: vec!["holon_tree".into()],
            archive: dir.join("archive"),
        },
    )
    .unwrap();
    if pairing == Pairing::Unfinished {
        pairing_swap::write_marker(
            dir,
            &PairingMarker {
                archive: dir.join("archive"),
                staging: dir.join("staging"),
                owner,
                started_at: "2026-12-26T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
}

fn refused(dir: &Path) -> String {
    let error = match DeviceList::open(dir) {
        Ok(list) => panic!("opened with {:?}", list.records()),
        Err(e) => format!("{e:#}"),
    };
    let path = dir.join(FILE_NAME).display().to_string();
    assert!(error.contains(&path), "{error} names no {path}");
    error
}

/// `devices` are enrolled in this order, with a restart behind each `true`.
/// `owner` is the device that `pairing` names.
fn check(devices: &[(u8, bool)], owner: u8, pairing: Pairing, damage: Option<&Damage>) {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut list = DeviceList::open(dir).unwrap();
    let mut model: Vec<DeviceRecord> = Vec::new();
    for (at, (seed, restart)) in devices.iter().enumerate() {
        let device = key(*seed);
        let added_at = at as i64;
        list.enroll(device, added_at).unwrap();
        if model.iter().all(|r| r.device() != device) {
            model.push(DeviceRecord::Enrolled { device, added_at });
        }
        if *restart {
            list = DeviceList::open(dir).unwrap();
        }
        assert_eq!(list.records(), model);
    }
    let roster = list.roster("holon_tree");
    for seed in 0..5 {
        assert_eq!(
            roster.is_enrolled(&PeerFingerprint::from_bytes(*key(seed).0.as_bytes())),
            model.iter().any(|r| r.device() == key(seed)),
            "the gate admits the listed devices only"
        );
    }
    assert!(
        roster.expires_at().is_expired_at(0) || roster.expires_at().is_expired_at(1),
        "nobody joins through the gate"
    );

    let owner = key(owner);
    write_pairing(dir, pairing, owner);
    let owner_missing = |listed: &[DeviceRecord]| {
        pairing == Pairing::Finished && listed.iter().all(|r| r.device() != owner)
    };
    let path = dir.join(FILE_NAME);
    let Some(damage) = damage else {
        if owner_missing(&model) {
            assert!(refused(dir).contains("pair this device again"));
        } else {
            assert_eq!(DeviceList::open(dir).unwrap().records(), model);
        }
        return;
    };
    if let Damage::Gone = damage {
        if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
        if owner_missing(&[]) {
            assert!(refused(dir).contains("pair this device again"));
        } else {
            assert_eq!(DeviceList::open(dir).unwrap().records(), []);
        }
        return;
    }
    if model.is_empty() {
        return;
    }
    let mut bytes = std::fs::read(&path).unwrap();
    match damage {
        Damage::Cut(share) => bytes.truncate(bytes.len() * share / 1000),
        Damage::Flip(share, mask) => {
            let at = bytes.len() * share / 1000;
            bytes[at] ^= mask;
        }
        Damage::Twice => {
            let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let devices = json["devices"].as_array_mut().unwrap();
            devices.push(devices[0].clone());
            bytes = serde_json::to_vec(&json).unwrap();
        }
        Damage::Version(v) => {
            let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            json["v"] = (*v).into();
            bytes = serde_json::to_vec(&json).unwrap();
        }
        Damage::Gone => unreachable!("returned above"),
    }
    std::fs::write(&path, bytes).unwrap();
    if let Damage::Flip(..) = damage {
        // A flipped digit can still be a time or a key.
        if let Ok(list) = DeviceList::open(dir) {
            assert_eq!(list.records().len(), model.len(), "a device got lost");
            return;
        }
    }
    refused(dir);
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![
        3 => (0..1000usize).prop_map(Damage::Cut),
        3 => (0..1000usize, 1..=255u8).prop_map(|(at, mask)| Damage::Flip(at, mask)),
        1 => Just(Damage::Twice),
        1 => prop_oneof![Just(0), 2..9u32].prop_map(Damage::Version),
        2 => Just(Damage::Gone),
    ]
}

#[test]
fn a_device_list_keeps_every_device_or_refuses() {
    let two = [(0, true), (1, false), (0, true)];
    for pairing in [Pairing::Never, Pairing::Unfinished, Pairing::Finished] {
        check(&[], 0, pairing, None);
        check(&two, 1, pairing, None);
        check(&two, 3, pairing, None);
        for damage in [
            Damage::Cut(0),
            Damage::Cut(999),
            Damage::Twice,
            Damage::Version(2),
            Damage::Gone,
        ] {
            check(&two, 1, pairing, Some(&damage));
        }
    }
    proptest!(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() }, |(
        devices in prop::collection::vec((0..4u8, any::<bool>()), 0..7),
        owner in 0..5u8,
        pairing in prop_oneof![
            Just(Pairing::Never),
            Just(Pairing::Unfinished),
            Just(Pairing::Finished)
        ],
        damage in prop::option::of(damage()),
    )| {
        check(&devices, owner, pairing, damage.as_ref());
    });
}
