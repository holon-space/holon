//! A device's history trim never cuts away history a paired device still
//! builds on: every exchange after any trims and restarts imports, and all
//! devices end with the text of a document that saw every edit untrimmed.
//!
//! No network and no store: an exchange follows the hello and delta order of
//! `iroh_sync_adapter`, with the real [`PeerVersions`] ledger, and a trim is
//! the production export of a save, loaded as the next start loads it.

use std::cell::RefCell;
use std::collections::BTreeMap;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use holon_loro::LoroDocument;
use holon_loro::WriteOrigin;
use holon_loro::fleet_roster::DeviceKey;
use holon_loro::loro_document::SaveExport;
use holon_loro::peer_versions::Hello;
use holon_loro::peer_versions::PeerVersions;
use loro::Frontiers;
use loro::LoroDoc;
use loro::VersionVector;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const TEXT: &str = "text";

#[derive(Clone, Copy, Debug)]
enum Op {
    /// `len` characters typed as one commit.
    Edit {
        device: usize,
        at: usize,
        len: usize,
    },
    Delete {
        device: usize,
        at: usize,
    },
    /// `to` dials `from`. A cut exchange ends after `to` imported, so `from`
    /// neither gets the edits of `to` nor records its version.
    Exchange {
        from: usize,
        to: usize,
        cut: bool,
    },
    /// A trimming save whose file the running session does not load.
    TrimSave {
        device: usize,
    },
    /// A trimming save below the meet of two versions some device had at any
    /// time, so also below a version no ledger of the run would give.
    TrimSaveBelow {
        device: usize,
        past: [usize; 2],
    },
    /// A trimming save, then a start from its file under a new Loro peer id.
    TrimRestart {
        device: usize,
    },
    /// A kill, then a start from the last trimming save and the updates logged
    /// since, under a new Loro peer id. Nothing without such a save.
    Kill {
        device: usize,
    },
}

#[derive(Clone, Debug)]
struct Case {
    devices: usize,
    /// The owner never heard the last device after it gave out the history:
    /// it knows only that it enrolled the device.
    late: bool,
    ops: Vec<Op>,
}

/// What the trims of a run met, by the relation of the device's own heads to
/// the version every recorded peer holds.
#[derive(Debug, Default)]
struct Seen(BTreeMap<&'static str, usize>);

impl Seen {
    fn count(&mut self, what: &'static str) {
        *self.0.entry(what).or_default() += 1;
    }
}

struct Device {
    doc: LoroDocument,
    versions: PeerVersions,
    /// The file of the last trimming save and the version it holds.
    saved: Option<(Vec<u8>, VersionVector)>,
}

fn late_key() -> DeviceKey {
    DeviceKey(iroh::SecretKey::from_bytes(&[7; 32]).public())
}

fn load(bytes: &[u8], peer: u64) -> Result<LoroDocument> {
    let doc = LoroDocument::new_with_peer_id("doc".into(), Some(peer))?;
    doc.apply_update(bytes)
        .context("a fresh document refuses the saved file")?;
    Ok(doc)
}

impl Device {
    fn vv(&self) -> Result<VersionVector> {
        self.doc.with_read(|d| Ok(d.oplog_vv()))
    }

    fn updates_since(&self, vv: &VersionVector) -> Result<Vec<u8>> {
        self.doc
            .with_read(|d| Ok(d.export(loro::ExportMode::updates(vv))?))
    }

    fn hello(&self) -> Result<Hello> {
        Ok(self.versions.hello(&self.vv()?))
    }

    fn floor(&self) -> Result<VersionVector> {
        let known = self.versions.floor().context("a device without a peer")?;
        Ok(known.intersection(&self.vv()?))
    }

    /// The saved bytes and where their history starts; empty for all of it.
    fn trim_save(&self, floor: &VersionVector, seen: &mut Seen) -> Result<(Vec<u8>, Frontiers)> {
        self.doc.with_read(|d| {
            if d.is_shallow() {
                seen.count("already trimmed");
            }
            if floor.is_empty() {
                seen.count("empty floor");
            }
            let ahead: i32 = d
                .oplog_vv()
                .sub_iter(floor)
                .map(|span| span.counter.end - span.counter.start)
                .sum();
            if ahead == 1 {
                seen.count("one op ahead of the floor");
            }
            let heads = d.oplog_frontiers();
            if heads.len() > 1 {
                seen.count("several own heads");
            }
            for head in heads.iter() {
                let head = d.frontiers_to_vv(&head.into()).context("an own head")?;
                seen.count(if head == *floor {
                    "own head at the floor"
                } else if head.includes_vv(floor) {
                    "own head above the floor"
                } else {
                    "own head beside the floor"
                });
            }
            Ok(())
        })?;
        let bytes = self
            .doc
            .export_for_save(SaveExport::CompactSnapshotBelow(floor))?
            .bytes;
        let file = LoroDoc::new();
        file.import(&bytes)
            .context("a fresh document refuses the saved file")?;
        let (text, loaded) = (self.doc.get_text(TEXT)?, file.get_text(TEXT).to_string());
        ensure!(
            loaded == text,
            "the saved file changed the text from {text:?} to {loaded:?}"
        );
        let start = file.shallow_since_frontiers();
        let before = self.doc.with_read(|d| Ok(d.shallow_since_frontiers()))?;
        if start == before {
            seen.count("no new cut");
        } else {
            seen.count("new cut");
            ensure!(
                start.iter().all(|id| floor.includes_id(id)),
                "cut at {start:?}, above the floor {floor:?}"
            );
        }
        Ok((bytes, start))
    }
}

/// Import `delta` of `from` and check that nothing of it stays outside.
fn import(into: &Device, delta: &[u8], from: &VersionVector) -> Result<()> {
    into.doc.apply_update(delta)?;
    ensure!(
        into.vv()?.includes_vv(from),
        "the import left edits out: {:?} lacks some of {from:?}",
        into.vv()?
    );
    Ok(())
}

struct Run {
    devices: Vec<Device>,
    /// Holds every edit from the moment it is made, and is never trimmed.
    archive: LoroDocument,
    next_peer: u64,
    late: Option<usize>,
    /// Every version a device had after an op.
    past: Vec<VersionVector>,
}

impl Run {
    /// Device 0 writes, every other device adopts its history, and each pair
    /// is recorded as pairing records it.
    fn open(devices: usize, late: bool) -> Result<Self> {
        let owner = Device {
            doc: LoroDocument::new_with_peer_id("doc".into(), Some(1))?,
            versions: PeerVersions::in_memory(100),
            saved: None,
        };
        let mut run = Self {
            devices: vec![owner],
            archive: LoroDocument::new_with_peer_id("archive".into(), Some(99))?,
            next_peer: 2,
            late: late.then_some(devices - 1),
            past: Vec::new(),
        };
        run.write(0, |text| text.insert(0, "base"))?;
        let adopted = run.devices[0].doc.export_snapshot()?;
        for d in 1..devices {
            let joiner = Device {
                doc: load(&adopted, run.next_peer)?,
                versions: PeerVersions::in_memory(100 + d as u64),
                saved: None,
            };
            run.next_peer += 1;
            if run.late == Some(d) {
                run.devices[0].versions.enroll(late_key())?;
            } else {
                run.devices[0].versions.record(&Hello {
                    device: Some(joiner.versions.device()),
                    vv: VersionVector::new().encode(),
                    known: Vec::new(),
                })?;
            }
            joiner.versions.record(&run.devices[0].hello()?)?;
            run.past.push(joiner.vv()?);
            run.devices.push(joiner);
        }
        Ok(run)
    }

    fn write(
        &mut self,
        device: usize,
        edit: impl FnOnce(&loro::LoroText) -> loro::LoroResult<()>,
    ) -> Result<()> {
        let device = &self.devices[device];
        let before = device.vv()?;
        device.doc.with_write(WriteOrigin::BlockOps, |d| {
            edit(&d.get_text(TEXT))?;
            Ok(())
        })?;
        self.past.push(device.vv()?);
        self.archive.apply_update(&device.updates_since(&before)?)
    }

    fn exchange(&mut self, from: usize, to: usize, cut: bool) -> Result<()> {
        let reaches_late =
            !cut && (from == 0 || to == 0) && self.late.is_some_and(|l| l == from + to);
        let (from, to) = (&self.devices[from], &self.devices[to]);
        let (from_hello, to_hello) = (from.hello()?, to.hello()?);
        let (from_vv, to_vv) = (from.vv()?, to.vv()?);
        import(to, &from.updates_since(&to_vv)?, &from_vv).context("the dialer")?;
        to.versions.record(&from_hello)?;
        self.past.push(to.vv()?);
        if !cut {
            import(from, &to.updates_since(&from_vv)?, &to_vv).context("the acceptor")?;
            from.versions.record(&to_hello)?;
        }
        if reaches_late {
            self.devices[0].versions.reached(late_key())?;
        }
        Ok(())
    }

    /// A device that the owner did not tell of the late one does not trim: the
    /// hello names no device without a row, so its ledger cannot hold it back.
    fn trim(&mut self, device: usize, seen: &mut Seen) -> Result<()> {
        if let Some(late) = self.late {
            let knows = |d: usize| {
                let known = self.devices[d].versions.known();
                known.contains_key(&self.devices[late].versions.device())
            };
            if device == 0 && !knows(0) {
                seen.count("a device not reached yet");
            } else if device != late && !knows(device) {
                return Ok(());
            }
        }
        let (bytes, start) =
            self.devices[device].trim_save(&self.devices[device].floor()?, seen)?;
        for (other, peer) in self.devices.iter().enumerate() {
            let vv = peer.vv()?;
            for id in start.iter() {
                ensure!(
                    vv.includes_id(id),
                    "device {device} cut at {id}, which device {other} at {vv:?} lacks"
                );
            }
        }
        let vv = self.devices[device].vv()?;
        self.devices[device].saved = Some((bytes, vv));
        Ok(())
    }

    /// Start `device` from its last trimming save and the updates since.
    fn start(&mut self, device: usize) -> Result<()> {
        let peer = self.next_peer;
        self.next_peer += 1;
        let device = &mut self.devices[device];
        let Some((bytes, vv)) = &device.saved else {
            return Ok(());
        };
        let (text, logged) = (device.doc.get_text(TEXT)?, device.updates_since(vv)?);
        device.doc = load(bytes, peer)?;
        device
            .doc
            .apply_update(&logged)
            .context("the saved file refuses the updates logged since")?;
        let loaded = device.doc.get_text(TEXT)?;
        ensure!(
            loaded == text,
            "the restart changed the text from {text:?} to {loaded:?}"
        );
        Ok(())
    }

    fn step(&mut self, op: Op, seen: &mut Seen) -> Result<()> {
        match op {
            Op::Edit { device, at, len } => self.write(device, |text| {
                text.insert(at % (text.len_unicode() + 1), &"abc"[..len])
            }),
            Op::Delete { device, at } => self.write(device, |text| match text.len_unicode() {
                0 => Ok(()),
                n => text.delete(at % n, 1),
            }),
            Op::Exchange { from, to, cut } => self.exchange(from, to, cut),
            Op::TrimSave { device } => self.trim(device, seen),
            Op::TrimSaveBelow { device, past } => {
                let device = &self.devices[device];
                let [a, b] = past.map(|n| &self.past[n % self.past.len()]);
                let floor = a.intersection(b).intersection(&device.vv()?);
                device.trim_save(&floor, seen).map(drop)
            }
            Op::TrimRestart { device } => {
                self.trim(device, seen)?;
                self.start(device)
            }
            Op::Kill { device } => self.start(device),
        }
    }

    /// Trim and restart every device, then exchange until each edit has
    /// crossed every pair.
    fn settle(&mut self, seen: &mut Seen) -> Result<()> {
        for device in 0..self.devices.len() {
            self.step(Op::TrimRestart { device }, seen)?;
        }
        for _ in 0..2 {
            for from in 0..self.devices.len() {
                for to in from + 1..self.devices.len() {
                    self.exchange(from, to, false)
                        .with_context(|| format!("final exchange of {from} and {to}"))?;
                }
            }
        }
        let expected = self.archive.get_text(TEXT)?;
        for (d, device) in self.devices.iter().enumerate() {
            let text = device.doc.get_text(TEXT)?;
            ensure!(text == expected, "device {d}: {text:?}, not {expected:?}");
        }
        Ok(())
    }
}

fn check(case: &Case, seen: &mut Seen) -> Result<()> {
    let mut run = Run::open(case.devices, case.late)?;
    for (n, op) in case.ops.iter().enumerate() {
        run.step(*op, seen)
            .with_context(|| format!("op {n}, {op:?}"))?;
    }
    run.settle(seen)
}

fn op(devices: usize) -> impl Strategy<Value = Op> {
    let device = 0..devices;
    let pair = (0..devices, 1..devices).prop_map(move |(from, by)| (from, (from + by) % devices));
    prop_oneof![
        5 => (device.clone(), 0..1000usize, 1..=3usize)
            .prop_map(|(device, at, len)| Op::Edit { device, at, len }),
        1 => (device.clone(), 0..1000usize)
            .prop_map(|(device, at)| Op::Delete { device, at }),
        4 => (pair, prop::bool::weighted(0.25))
            .prop_map(|((from, to), cut)| Op::Exchange { from, to, cut }),
        1 => device.clone().prop_map(|device| Op::TrimSave { device }),
        1 => (device.clone(), prop::array::uniform2(0..1000usize))
            .prop_map(|(device, past)| Op::TrimSaveBelow { device, past }),
        2 => device.clone().prop_map(|device| Op::TrimRestart { device }),
        1 => device.prop_map(|device| Op::Kill { device }),
    ]
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (2..=4usize, any::<bool>()).prop_flat_map(|(devices, late)| {
        prop::collection::vec(op(devices), 0..24).prop_map(move |ops| Case { devices, late, ops })
    })
}

fn static_examples() -> Vec<(&'static str, Case)> {
    let edit = |device| Op::Edit {
        device,
        at: 0,
        len: 1,
    };
    let sync = |from, to| Op::Exchange {
        from,
        to,
        cut: false,
    };
    let pull = |from, to| Op::Exchange {
        from,
        to,
        cut: true,
    };
    // The owner's write, three joiners, three edits, two pulls.
    const DEVICE_3_AFTER_BOTH_PULLS: usize = 8;
    let restart = |device| Op::TrimRestart { device };
    let case = |devices, ops| Case {
        devices,
        late: false,
        ops,
    };
    vec![
        (
            "the owner trims before it ever heard the last device",
            Case {
                devices: 3,
                late: true,
                ops: vec![
                    edit(0),
                    sync(0, 1),
                    edit(0),
                    sync(0, 1),
                    edit(2),
                    restart(0),
                ],
            },
        ),
        (
            // Loro panics on the peer's edit when the cut is this one op.
            "one op after the last sync, then a trim, and the peer wrote apart",
            case(2, vec![edit(0), sync(0, 1), edit(0), edit(1), restart(0)]),
        ),
        (
            // Loro refuses the peer's edit when the cut is the second op.
            "two edits after the last sync, then a trim, and the peer wrote apart",
            case(
                2,
                vec![edit(0), sync(0, 1), edit(0), edit(0), edit(1), restart(0)],
            ),
        ),
        (
            "the same with a restart before the next edit",
            case(
                2,
                vec![
                    edit(0),
                    sync(0, 1),
                    restart(0),
                    edit(0),
                    edit(1),
                    restart(0),
                ],
            ),
        ),
        (
            "a kill after a peer's edit from before the save arrived",
            case(
                2,
                vec![
                    edit(0),
                    sync(0, 1),
                    edit(0),
                    edit(1),
                    Op::TrimSave { device: 0 },
                    sync(0, 1),
                    Op::Kill { device: 0 },
                ],
            ),
        ),
        (
            "one of three devices is far behind",
            case(
                3,
                vec![
                    sync(0, 1),
                    sync(0, 2),
                    edit(0),
                    sync(0, 1),
                    edit(0),
                    edit(2),
                    sync(0, 1),
                    restart(0),
                    restart(1),
                ],
            ),
        ),
        (
            "a second trim with nothing new on the peer",
            case(
                2,
                vec![
                    edit(0),
                    sync(0, 1),
                    restart(0),
                    restart(0),
                    edit(0),
                    restart(0),
                ],
            ),
        ),
        (
            // The common ancestor of the own heads is device 2's edit, which
            // device 3 lacks.
            "two own heads beside the floor, both on an edit the floor lacks",
            case(
                4,
                vec![
                    edit(0),
                    edit(1),
                    edit(2),
                    pull(0, 3),
                    pull(1, 3),
                    pull(2, 0),
                    edit(0),
                    pull(2, 1),
                    edit(1),
                    pull(1, 0),
                    Op::TrimSaveBelow {
                        device: 0,
                        past: [DEVICE_3_AFTER_BOTH_PULLS; 2],
                    },
                ],
            ),
        ),
        (
            // The cut is one both devices hold, and the text changes at the
            // second restart.
            "two devices wrote apart, met, and one restarts, writes and restarts",
            case(
                2,
                vec![
                    Op::Edit {
                        device: 0,
                        at: 0,
                        len: 2,
                    },
                    edit(1),
                    sync(1, 0),
                    sync(1, 0),
                    restart(1),
                    edit(1),
                    restart(1),
                ],
            ),
        ),
        (
            // Loro moves an insert whose base is trimmed away.
            "an own insert made beside the last edit of the floor",
            case(
                2,
                vec![
                    Op::Edit {
                        device: 0,
                        at: 2,
                        len: 2,
                    },
                    Op::Edit {
                        device: 1,
                        at: 2,
                        len: 1,
                    },
                    sync(0, 1),
                    edit(0),
                    pull(1, 0),
                    Op::Delete { device: 1, at: 1 },
                ],
            ),
        ),
    ]
}

#[test]
fn every_edit_is_taken_after_any_trim() {
    let seen = RefCell::new(Seen::default());
    let mut failures: Vec<String> = static_examples()
        .iter()
        .filter_map(|(name, case)| {
            let e = check(case, &mut seen.borrow_mut()).err()?;
            Some(format!("static example, {name}: {e:#}"))
        })
        .collect();
    let mut runner = TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    if let Err(e) = runner.run(&case_strategy(), |case| {
        check(&case, &mut seen.borrow_mut()).map_err(|e| TestCaseError::fail(format!("{e:#}")))
    }) {
        failures.push(format!("generated (shrunk): {e}"));
    }
    let seen = seen.into_inner().0;
    println!("trims: {seen:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    for what in [
        "already trimmed",
        "empty floor",
        "several own heads",
        "own head at the floor",
        "own head above the floor",
        "own head beside the floor",
        "one op ahead of the floor",
        "new cut",
        "no new cut",
        "a device not reached yet",
    ] {
        assert!(seen.contains_key(what), "no trim met: {what}");
    }
}

/// Who writes in one round of a session in sync.
#[derive(Clone, Copy, Debug)]
enum Writer {
    One(usize),
    Both,
}

/// Two devices that exchange after every round shed the history of the
/// session at every trimming save. After two rounds with one writer each, the
/// start is not before them; while both write, no op is a base of all later
/// ones, and the start waits.
#[test]
fn a_long_session_in_sync_gets_a_shorter_history() {
    const ROUNDS_PER_SAVE: usize = 8;
    let writer = prop_oneof![(0..2usize).prop_map(Writer::One), Just(Writer::Both)];
    let counts = RefCell::new((0usize, 0usize, 0usize));
    let mut runner = TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&prop::collection::vec(writer, 32..96), |rounds| {
            let session = || -> Result<()> {
                let mut run = Run::open(2, false)?;
                let mut seen = Seen::default();
                let mut ends = Vec::new();
                for (n, writer) in rounds.iter().enumerate() {
                    let writers = match writer {
                        Writer::One(device) => vec![*device],
                        Writer::Both => vec![0, 1],
                    };
                    for device in writers {
                        run.write(device, |text| text.insert(0, "ab"))?;
                    }
                    run.exchange(n % 2, 1 - n % 2, false)?;
                    ends.push(run.devices[0].vv()?);
                    if (n + 1) % ROUNDS_PER_SAVE == 0 {
                        for device in &run.devices {
                            let (_, start) = device.trim_save(&device.floor()?, &mut seen)?;
                            let mut counts = counts.borrow_mut();
                            counts.0 += 1;
                            counts.1 += usize::from(start.is_empty());
                            if let [Writer::One(_), Writer::One(_)] = rounds[n - 1..=n] {
                                let version = device.doc.with_read(|d| {
                                    d.frontiers_to_vv(&start).context("the start is an own op")
                                })?;
                                counts.2 += 1;
                                ensure!(
                                    version.includes_vv(&ends[n - 2]),
                                    "round {n}: the history starts at {start:?}, before {:?}",
                                    ends[n - 2]
                                );
                            }
                        }
                    }
                }
                Ok(())
            };
            session().map_err(|e| TestCaseError::fail(format!("{e:#}")))
        })
        .unwrap();
    let (saves, full, one_writer) = counts.into_inner();
    println!(
        "trimming saves in sync: {saves}, of them with the full history: {full}, after two rounds with one writer: {one_writer}"
    );
    assert!(
        one_writer > 0,
        "no save came after two rounds with one writer"
    );
    assert_eq!(full, 0, "of {saves} trimming saves kept the full history");
}
