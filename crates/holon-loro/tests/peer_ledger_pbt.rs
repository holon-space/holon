//! The ledger file of what the paired devices hold: it gives no version to trim
//! below while an enrolled device was never reached, and a restart, a failed
//! write or a damaged file never makes it forget one.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use holon_loro::fleet_roster::DeviceKey;
use holon_loro::peer_versions::FILE_NAME;
use holon_loro::peer_versions::Hello;
use holon_loro::peer_versions::PeerVersions;
use iroh::SecretKey;
use loro::VersionVector;
use proptest::prelude::*;

#[derive(Clone, Copy, Debug)]
enum Op {
    Enroll(u8),
    Reached(u8),
    /// The hello of device `.0`, which holds `.1` ops of one writer.
    Hello(u64, i32),
    Restart,
}

#[derive(Clone, Copy, Debug)]
enum End {
    Nothing,
    /// The file as a version without enrolled devices wrote it.
    OldFile,
    /// Keeps this share of the bytes, in thousandths.
    Cut(usize),
}

const WRITER: u64 = 9;

fn key(seed: u8) -> DeviceKey {
    DeviceKey(SecretKey::from_bytes(&[seed + 1; 32]).public())
}

fn version(ops: i32) -> VersionVector {
    VersionVector::from_iter([(WRITER, ops)])
}

/// A folder where the next temporary or final file has to go.
fn with_unwritable<T>(dir: &Path, act: impl FnOnce() -> T) -> T {
    let path = dir.join(FILE_NAME);
    let aside = dir.join("aside");
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir_all(path.join("in-the-way")).unwrap();
    let out = act();
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();
    out
}

fn check(ops: &[(Op, bool)], end: End) {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let mut ledger = PeerVersions::open(dir).unwrap();
    let mut known: BTreeMap<u64, i32> = BTreeMap::new();
    let mut unreached: BTreeSet<DeviceKey> = BTreeSet::new();
    let expected = |known: &BTreeMap<u64, i32>, unreached: &BTreeSet<DeviceKey>| {
        if unreached.is_empty() {
            known.values().min().map(|ops| version(*ops))
        } else {
            Some(VersionVector::new())
        }
    };
    for (op, fails) in ops {
        let act = |ledger: &PeerVersions| match op {
            Op::Enroll(d) => ledger.enroll(key(*d)),
            Op::Reached(d) => ledger.reached(key(*d)),
            Op::Hello(d, ops) => ledger.record(&Hello {
                device: Some(*d),
                vv: version(*ops).encode(),
                known: Vec::new(),
            }),
            Op::Restart => Ok(()),
        };
        if *fails && !matches!(op, Op::Restart) {
            let error = format!("{:#}", with_unwritable(dir, || act(&ledger)).unwrap_err());
            assert!(error.contains(FILE_NAME), "{error}");
        } else {
            act(&ledger).unwrap();
            match op {
                Op::Enroll(d) => drop(unreached.insert(key(*d))),
                Op::Reached(d) => drop(unreached.remove(&key(*d))),
                Op::Hello(d, ops) => {
                    let row = known.entry(*d).or_default();
                    *row = (*row).max(*ops);
                }
                Op::Restart => ledger = PeerVersions::open(dir).unwrap(),
            }
        }
        assert_eq!(ledger.floor(), expected(&known, &unreached), "after {op:?}");
    }
    let path = dir.join(FILE_NAME);
    let bytes = std::fs::read(&path).unwrap();
    match end {
        End::Nothing => {}
        End::OldFile => {
            let mut json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            json.as_object_mut().unwrap().remove("unreached").unwrap();
            std::fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
            unreached.clear();
        }
        End::Cut(share) => {
            std::fs::write(&path, &bytes[..bytes.len() * share / 1000]).unwrap();
            let error = match PeerVersions::open(dir) {
                Ok(ledger) => panic!("opened with the floor {:?}", ledger.floor()),
                Err(e) => format!("{e:#}"),
            };
            assert!(error.contains(&path.display().to_string()), "{error}");
            return;
        }
    }
    let ledger = PeerVersions::open(dir).unwrap();
    assert_eq!(ledger.floor(), expected(&known, &unreached), "at the end");
}

#[test]
fn a_ledger_gives_no_floor_past_an_unreached_device() {
    let op = prop_oneof![
        3 => (0..3u8).prop_map(Op::Enroll),
        3 => (0..3u8).prop_map(Op::Reached),
        3 => (0..3u64, 1..5i32).prop_map(|(d, ops)| Op::Hello(d, ops)),
        2 => Just(Op::Restart),
    ];
    let end = prop_oneof![
        Just(End::Nothing),
        Just(End::OldFile),
        (0..1000usize).prop_map(End::Cut),
    ];
    proptest!(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() }, |(
        ops in prop::collection::vec((op, prop::bool::weighted(0.15)), 0..12),
        end in end,
    )| {
        check(&ops, end);
    });
}
