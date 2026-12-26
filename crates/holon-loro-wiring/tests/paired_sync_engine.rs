//! Paired devices with the real net, engine, stores and iroh endpoints on
//! loopback: an edit reaches the peer by itself, no device trims below what a
//! device of its list holds, a pairing that stopped halfway is still an
//! unfinished one, and a device in a swap refuses the round of its peer.

#![recursion_limit = "256"]

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::path::Path;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use holon_api::SystemClock;
use holon_api::Value;
use holon_api::sharing::Capabilities;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::container_registry::ROOT_CONTAINER_ID;
use holon_loro::fleet_roster;
use holon_loro::iroh_advertiser::IrohAdvertiser;
use holon_loro::iroh_sync_adapter::sync_on_connection_enrolled;
use holon_loro::pairing_swap;
use holon_loro::pairing_swap::PairingMarker;
use holon_loro::pairing_swap::PairingRecord;
use holon_loro::peer_versions;
use holon_loro::peer_versions::PeerVersions;
use holon_loro::share_enrollment::CapabilitySecret;
use holon_loro_wiring::paired_sync_engine::ADDRESSES_FILE;
use holon_loro_wiring::paired_sync_engine::IrohPairedSync;
use holon_loro_wiring::paired_sync_net::GLOBAL;
use holon_loro_wiring::paired_sync_net::PairedSyncEngine;
use holon_loro_wiring::paired_sync_net::PairedSyncNet;
use holon_loro_wiring::paired_sync_net::RESUME;
use holon_loro_wiring::paired_sync_net::SYNCED;
use holon_net::exec::Payload;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::SecretKey;
use loro::LoroValue;
use loro::Subscription;
use loro::VersionVector;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

const EDITS: &str = "edits";
const BUDGET: Duration = Duration::from_secs(30);
/// The time that a quit of the app gives the sync.
const STOP_LIMIT: Duration = Duration::from_secs(5);
/// Longer than the 30 s after which iroh ends a connection without traffic.
const SLEEP: Duration = Duration::from_secs(35);

/// What stops the first try of a joining device to end its swap.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Halt {
    Nothing,
    /// The device list cannot be written.
    List,
    /// The ledger cannot be written.
    Ledger,
}

#[derive(Clone, Copy, Debug)]
enum Op {
    /// With `alone`, the edit has to reach every peer without another event.
    Edit {
        device: usize,
        alone: bool,
    },
    /// Quit with a checkpoint, then start. Only the first save of a session
    /// trims, and a later save of that session writes the full history again:
    /// the second of two restarts in a row starts from a trimmed file. With
    /// `late`, the boot rounds end before the device is advertised.
    Restart {
        device: usize,
        times: u8,
        late: bool,
    },
    /// An edit reaches the peers, then the process is gone without a save.
    Kill {
        device: usize,
    },
    /// The process of `device` is gone after a round whose last edit came
    /// after the save of that round. `trims`: its peer trims before the device
    /// is back.
    KillUnsaved {
        device: usize,
        trims: bool,
    },
    /// `device` quits `after_ms` after an edit while its peer is gone, and the
    /// edit reaches the peer after the next start. The time goes over each step
    /// of a round: the wait for more edits, the save, the dial.
    QuitInRound {
        device: usize,
        after_ms: u64,
    },
    /// The device sleeps at the import of a round that it `dials` or serves,
    /// and wakes up. Only in fixed cases: one sleep takes [`SLEEP`].
    Sleep {
        device: usize,
        dials: bool,
    },
    Settle,
    /// The next joining device goes one step on: the owner enrolls it, gives
    /// it the history, or it starts.
    Join(Halt),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Unknown,
    Enrolled,
    Given,
    Started,
}

struct Running {
    store: LoroDocumentStore,
    doc: Arc<LoroDocument>,
    versions: Arc<PeerVersions>,
    advertiser: IrohAdvertiser,
    bus: Arc<ConditionBus>,
    engine: Arc<IrohPairedSync>,
    net: Arc<PairedSyncNet<IrohPairedSync>>,
    addr: EndpointAddr,
    swapping: bool,
    _at_import: Option<Subscription>,
}

impl Running {
    fn version(&self) -> Result<VersionVector> {
        self.doc.with_read(|d| Ok(d.oplog_vv()))
    }

    fn generation(&self, place: &str, subject: &str) -> Option<i64> {
        self.net.shell().read(|exec| {
            let token = exec.tokens().token(place, subject)?;
            let Payload::Record(row) = &token.payload else {
                panic!("{place} of {subject} holds {:?}", token.payload);
            };
            match row.get("generation") {
                Some(Value::Integer(n)) => Some(*n),
                other => panic!("{place} of {subject} has generation {other:?}"),
            }
        })
    }

    fn failed(&self) -> Vec<String> {
        self.net.shell().read(|exec| {
            exec.marks()
                .map(|(t, s, mark)| format!("{t} of {s}: {:?}", mark.cause))
                .collect()
        })
    }

    /// A refused update, another protocol or a failed save.
    fn no_refusal(&self) -> Result<()> {
        let bad: Vec<_> = self
            .bus
            .current()
            .into_iter()
            .filter(|c| !matches!(c.reason, ConditionKind::PeerUnreachable { .. }))
            .collect();
        ensure!(bad.is_empty(), "conditions: {bad:?}");
        Ok(())
    }
}

fn round_ended(net: &PairedSyncNet<IrohPairedSync>, peer: &str) -> bool {
    net.shell().read(|exec| {
        let synced = exec.tokens().token(SYNCED, peer).is_some();
        synced || exec.marks().any(|(_, p, _)| p.as_str() == peer)
    })
}

struct Device {
    /// The one thread of its process: a blocked one is a sleeping device.
    process: Handle,
    dir: TempDir,
    stage: Stage,
    port: Option<u16>,
    /// The version of the history the owner gave it.
    given: VersionVector,
    run: Option<Running>,
    /// Runs at the first import of its next session.
    at_import: Option<AtImport>,
}

/// Holds an import of one device until the process of its peer is gone, with
/// the disk that the peer had at the import.
struct AtImport {
    disk: PathBuf,
    copy: PathBuf,
    copied: oneshot::Sender<()>,
    gone: mpsc::Receiver<()>,
}

impl AtImport {
    fn run(self) {
        copy_dir(&self.disk, &self.copy).expect("copy the disk of the peer");
        self.copied.send(()).expect("the test waits for the copy");
        self.gone.recv().expect("the test ends the peer");
    }
}

/// Runs `work` as a part of `process`: what it spawns runs there.
async fn within<T>(process: &Handle, work: impl Future<Output = T>) -> T {
    let mut work = pin!(work);
    poll_fn(|cx| {
        let _process = process.enter();
        work.as_mut().poll(cx)
    })
    .await
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)
                .with_context(|| format!("copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn secret(device: usize) -> SecretKey {
    SecretKey::from_bytes(&[device as u8 + 1; 32])
}

fn key(device: usize) -> EndpointId {
    secret(device).public()
}

/// Puts a folder where `file` has to be written, until [`Self::remove`].
struct Obstacle(PathBuf);

impl Obstacle {
    fn put(path: PathBuf) -> Result<Self> {
        if path.exists() {
            std::fs::rename(&path, path.with_extension("aside"))?;
        }
        std::fs::create_dir_all(path.join("in-the-way"))?;
        Ok(Self(path))
    }

    fn remove(self) -> Result<()> {
        std::fs::remove_dir_all(&self.0)?;
        let aside = self.0.with_extension("aside");
        if aside.exists() {
            std::fs::rename(aside, &self.0)?;
        }
        Ok(())
    }
}

struct World {
    devices: Vec<Device>,
    /// Each edit with the device that made it.
    written: LoroValue,
    met: BTreeMap<&'static str, usize>,
}

impl World {
    async fn new(processes: Vec<Handle>) -> Result<Self> {
        let mut world = Self {
            devices: processes
                .into_iter()
                .map(|process| {
                    Ok(Device {
                        process,
                        dir: TempDir::new()?,
                        stage: Stage::Unknown,
                        port: None,
                        given: VersionVector::new(),
                        run: None,
                        at_import: None,
                    })
                })
                .collect::<Result<_>>()?,
            written: LoroValue::Map(Default::default()),
            met: BTreeMap::new(),
        };
        world.start(0, false).await?;
        world.devices[0].stage = Stage::Started;
        world.write(0)?;
        Ok(world)
    }

    fn meet(&mut self, what: &'static str) {
        *self.met.entry(what).or_default() += 1;
    }

    fn run(&self, device: usize) -> &Running {
        self.devices[device].run.as_ref().expect("the device runs")
    }

    fn started(&self) -> Vec<usize> {
        (0..self.devices.len())
            .filter(|&d| self.devices[d].stage == Stage::Started)
            .collect()
    }

    fn pending(&self) -> bool {
        let pending = [Stage::Enrolled, Stage::Given];
        self.devices.iter().any(|d| pending.contains(&d.stage))
    }

    /// The started devices that `device` keeps in sync with.
    fn peers(&self, device: usize) -> Vec<usize> {
        let started = self.started();
        started
            .into_iter()
            .filter(|&p| p != device && (p == 0 || device == 0))
            .collect()
    }

    async fn start(&mut self, d: usize, late: bool) -> Result<()> {
        let process = self.devices[d].process.clone();
        within(&process, self.boot(d, late)).await
    }

    async fn boot(&mut self, d: usize, late: bool) -> Result<()> {
        let bus = Arc::new(ConditionBus::new());
        let clock = Arc::new(SystemClock);
        let device = &mut self.devices[d];
        let store =
            LoroDocumentStore::new(device.dir.path().to_path_buf()).with_condition_bus(bus.clone());
        let advertiser = IrohAdvertiser::new_with_key(secret(d)).with_degraded_bus(bus.clone());
        let (engine, boot) = IrohPairedSync::open(
            store.clone(),
            advertiser.clone(),
            bus.clone(),
            clock.clone(),
        )
        .await?;
        let engine = Arc::new(engine);
        let at_import = device.at_import.take().map(|at| {
            let at = std::sync::Mutex::new(Some(at));
            engine.doc().subscribe_root(Arc::new(move |event| {
                if event.triggered_by.is_import()
                    && let Some(at) = at.lock().unwrap().take()
                {
                    at.run();
                }
            }))
        });
        let swapping = boot.swapping;
        let enrolled: Vec<_> = boot.enrolled.iter().map(|p| p.to_string()).collect();
        let net = Arc::new(PairedSyncNet::start(
            engine.clone(),
            engine.doc(),
            bus.clone(),
            clock,
            boot,
        ));
        if late {
            let ended = async {
                while !enrolled.iter().all(|p| round_ended(&net, p)) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(BUDGET, ended)
                .await
                .with_context(|| format!("the boot rounds of device {d} did not end"))?;
        }
        let addr = engine.advertise(&net).await?;
        let port = addr.ip_addrs().next().map(|a| a.port());
        if device.port.is_some() {
            ensure!(port == device.port, "device {d} left its port");
        }
        device.port = port;
        device.run = Some(Running {
            doc: store.get_doc(DocScope::Global).await?,
            versions: store.peer_versions()?,
            store,
            advertiser,
            bus,
            engine,
            net,
            addr,
            swapping,
            _at_import: at_import,
        });
        Ok(())
    }

    async fn stop(&mut self, d: usize) -> Result<()> {
        let run = self.devices[d].run.take().expect("the device runs");
        run.no_refusal()?;
        tokio::time::timeout(STOP_LIMIT, run.engine.stop(&run.net))
            .await
            .with_context(|| format!("device {d} did not stop"))??;
        // A round that started before the stop and has not dialled yet.
        for p in self.peers(d) {
            let round = tokio::time::timeout(STOP_LIMIT, run.engine.round(key(p)))
                .await
                .with_context(|| format!("device {d} dials {p} after its stop"))?;
            ensure!(round.is_err(), "device {d} synced with {p} after its stop");
        }
        tokio::time::timeout(BUDGET, run.advertiser.close_all())
            .await
            .with_context(|| format!("the endpoint of device {d} did not close"))??;
        run.store.checkpoint().await
    }

    /// The process of `d` is gone. What it told its peers that it has must be
    /// on its disk: they trim by that.
    async fn kill(&mut self, d: usize) -> Result<()> {
        let run = self.devices[d].run.take().expect("the device runs");
        run.no_refusal()?;
        drop(run.net);
        tokio::time::timeout(BUDGET, run.advertiser.close_all())
            .await
            .with_context(|| format!("the endpoint of device {d} did not close"))??;
        let (disk, _) = run.store.read_persisted(DocScope::Global).await?;
        let disk = disk.oplog_vv();
        for p in self.peers(d) {
            let known = self.run(p).versions.known();
            let told = known.get(&run.versions.device());
            let told = told.with_context(|| format!("device {p} heard nothing of {d}"))?;
            ensure!(
                disk.includes_vv(told),
                "device {d} told {p} of {told:?}, its disk has {disk:?}"
            );
        }
        self.meet("a process was gone");
        Ok(())
    }

    /// See [`Op::KillUnsaved`]. `d` has one peer, `p`.
    async fn kill_unsaved(&mut self, d: usize, p: usize, trims: bool) -> Result<()> {
        self.settle().await?;
        self.stop(p).await?;
        // Only `d` dials, so its one round is the only reason for it to save.
        self.forget_address(p, d)?;

        self.write(d)?;
        let saved = self.run(d).version()?;
        let end = tokio::time::Instant::now() + BUDGET;
        loop {
            let (disk, _) = self.run(d).store.read_persisted(DocScope::Global).await?;
            if disk.oplog_vv().includes_vv(&saved) {
                break;
            }
            ensure!(tokio::time::Instant::now() < end, "device {d} did not save");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.write(d)?;
        let last = self.run(d).version()?;

        let copies = TempDir::new()?;
        let copy = copies.path().join("disk");
        let from = self.devices[d].dir.path().to_path_buf();
        let (copied, is_copied) = oneshot::channel();
        let (go, gone) = mpsc::channel();
        self.devices[p].at_import = Some(AtImport {
            disk: from.clone(),
            copy: copy.clone(),
            copied,
            gone,
        });
        self.start(p, false).await?;
        tokio::time::timeout(BUDGET, is_copied)
            .await
            .context("the last edit did not arrive")??;
        let run = self.devices[d].run.take().expect("the device runs");
        drop(run.net);
        run.advertiser.close_all().await?;
        go.send(())?;
        self.until("the round is recorded", || {
            let known = self.run(p).versions.known();
            let told = known.get(&run.versions.device());
            Ok(told.is_some_and(|told| told.includes_vv(&saved)))
        })
        .await?;
        ensure!(self.run(p).version()?.includes_vv(&last));
        std::fs::remove_dir_all(&from)?;
        copy_dir(&copy, &from)?;
        let disk = LoroDocumentStore::new(from);
        let (disk, _) = disk.read_persisted(DocScope::Global).await?;
        if !disk.oplog_vv().includes_vv(&last) {
            self.meet("an edit went out unsaved");
        }
        if trims {
            for _ in 0..2 {
                self.stop(p).await?;
                self.start(p, false).await?;
                self.run(p).store.save_all().await?;
            }
            if self.run(p).doc.with_read(|d| Ok(d.is_shallow()))? {
                self.meet("a trim while the peer was gone");
            }
        }
        self.start(d, false).await?;
        self.write(d)?;
        self.first_round_again(d, p).await?;
        self.settle().await
    }

    /// `d`, which does not run, does not know where to dial `peer`.
    fn forget_address(&self, d: usize, peer: usize) -> Result<()> {
        let addresses = self.devices[d].dir.path().join(ADDRESSES_FILE);
        let mut reach: serde_json::Value = serde_json::from_slice(&std::fs::read(&addresses)?)?;
        let mut known: Vec<EndpointAddr> = serde_json::from_value(reach["peers"].take())?;
        known.retain(|a| a.id != key(peer));
        reach["peers"] = serde_json::to_value(known)?;
        Ok(std::fs::write(&addresses, reach.to_string())?)
    }

    fn unreachable(&self, d: usize, peer: usize) -> bool {
        let peer = key(peer).to_string();
        self.run(d)
            .bus
            .current()
            .iter()
            .any(|c| c.subject == peer && matches!(c.reason, ConditionKind::PeerUnreachable { .. }))
    }

    /// See [`Op::Sleep`]. `d` has one peer, `p`.
    async fn sleep(&mut self, d: usize, p: usize, dials: bool) -> Result<()> {
        self.settle().await?;
        if dials {
            self.stop(p).await?;
            self.forget_address(p, d)?;
            // It waits in the store of `p`, so the first round imports it.
            let store = LoroDocumentStore::new(self.devices[p].dir.path().to_path_buf());
            let doc = store.get_doc(DocScope::Global).await?;
            self.write_to(&doc, p)?;
            store.save_all().await?;
            self.write(d)?;
        }
        let (asleep, is_asleep) = oneshot::channel();
        let (wake, woken) = mpsc::channel::<()>();
        let once = std::sync::Mutex::new(Some((asleep, woken)));
        let doc = self.run(d).engine.doc();
        let _sleep = doc.subscribe_root(Arc::new(move |event| {
            if event.triggered_by.is_import()
                && let Some((asleep, woken)) = once.lock().unwrap().take()
            {
                asleep.send(()).expect("the test waits for the sleep");
                woken.recv().expect("the test wakes the device");
            }
        }));
        if dials {
            self.start(p, false).await?;
        } else {
            self.write(p)?;
        }
        tokio::time::timeout(BUDGET, is_asleep)
            .await
            .with_context(|| format!("device {d} imported nothing"))??;
        let awake = tokio::time::Instant::now() + SLEEP;
        self.write(p)?;
        let noticed = "the notice that the sleeping device is gone";
        self.until_within(SLEEP + BUDGET, noticed, || Ok(self.unreachable(p, d)))
            .await?;
        while tokio::time::Instant::now() < awake {
            ensure!(self.unreachable(p, d), "the notice went while {d} sleeps");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        wake.send(())?;
        self.until("the edits after the sleep arrive by themselves", || {
            let noticed = self.unreachable(p, d) || self.unreachable(d, p);
            let equal = self.run(d).version()? == self.run(p).version()?;
            ensure!(equal || noticed, "an edit waits and no notice says so");
            Ok(equal && !noticed)
        })
        .await?;
        self.write(d)?;
        self.settle().await?;
        self.meet(if dials {
            "a sleep in a dialled round"
        } else {
            "a sleep in a served round"
        });
        Ok(())
    }

    fn write(&mut self, d: usize) -> Result<()> {
        let doc = self.run(d).doc.clone();
        self.write_to(&doc, d)
    }

    fn write_to(&mut self, doc: &LoroDocument, d: usize) -> Result<()> {
        let LoroValue::Map(written) = &mut self.written else {
            unreachable!("the edits are a map");
        };
        let edit = format!("e{}", written.len());
        written.make_mut().insert(edit.clone(), (d as i64).into());
        doc.with_write(WriteOrigin::BlockOps, |doc| {
            doc.get_map(EDITS).insert(&edit, d as i64)?;
            Ok(())
        })
    }

    async fn until(&self, what: &str, done: impl Fn() -> Result<bool>) -> Result<()> {
        self.until_within(BUDGET, what, done).await
    }

    async fn until_within(
        &self,
        limit: Duration,
        what: &str,
        done: impl Fn() -> Result<bool>,
    ) -> Result<()> {
        let end = tokio::time::Instant::now() + limit;
        while !done()? {
            if tokio::time::Instant::now() > end {
                let buses: Vec<_> = self
                    .started()
                    .iter()
                    .map(|&d| (d, self.run(d).bus.current(), self.run(d).failed()))
                    .collect();
                anyhow::bail!("not after {limit:?}: {what}; conditions: {buses:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    /// One round of each device with each of its running peers.
    async fn pass(&self) -> Result<()> {
        let started = self.started();
        for &d in &started {
            self.run(d).net.resumed();
        }
        self.until("a round between each two peers", || {
            Ok(started.iter().all(|&d| {
                let due = self.run(d).generation(RESUME, GLOBAL);
                self.peers(d)
                    .iter()
                    .all(|&p| self.run(d).generation(SYNCED, &key(p).to_string()) == due)
            }))
        })
        .await
    }

    /// All running devices are equal, and each ledger knows it: a device two
    /// rounds away is heard of in the third pass.
    async fn settle(&mut self) -> Result<()> {
        let started = self.started();
        self.pass().await?;
        let mut held = self.run(0).version()?;
        for &d in &started {
            held = held.intersection(&self.run(d).version()?);
        }
        self.pass().await?;
        self.pass().await?;
        let owner = self.run(0).version()?;
        for &d in &started {
            let run = self.run(d);
            run.no_refusal()?;
            ensure!(run.version()? == owner, "device {d} differs from device 0");
            let edits = run
                .doc
                .with_read(|doc| Ok(doc.get_map(EDITS).get_deep_value()))?;
            ensure!(edits == self.written, "device {d} shows {edits:?}");
            if started.len() == 1 || self.pending() {
                continue;
            }
            let floor = run.versions.floor();
            ensure!(
                floor.as_ref().is_some_and(|f| f.includes_vv(&held)),
                "device {d} keeps history below {held:?} for nobody: its floor is {floor:?}"
            );
        }
        self.meet("settled");
        Ok(())
    }

    /// No device trims below what a device of its list holds.
    fn floors_hold(&mut self) -> Result<()> {
        for d in self.started() {
            let run = self.run(d);
            let floor = run.versions.floor().unwrap_or_default();
            let floor = floor.intersection(&run.version()?);
            let mut holders = Vec::new();
            for p in self.peers(d) {
                holders.push((p, self.run(p).version()?));
            }
            if d == 0 {
                let given = self.devices.iter().enumerate();
                let given = given.filter(|(_, p)| p.stage == Stage::Given);
                holders.extend(given.map(|(p, device)| (p, device.given.clone())));
            }
            for (p, version) in holders {
                ensure!(
                    version.includes_vv(&floor),
                    "device {d} would trim below {floor:?}, device {p} holds {version:?}"
                );
            }
        }
        if self.pending() && self.run(0).versions.known().len() == 1 {
            self.meet("one device reached, one not");
        }
        if self.run(0).doc.with_read(|d| Ok(d.is_shallow()))? {
            self.meet("the owner trimmed");
        }
        Ok(())
    }

    /// Gives `joiner` the stored history of the owner and marks its swap.
    async fn hand_out(&mut self, joiner: usize) -> Result<()> {
        let owner = self.run(0);
        let given = owner.version()?;
        owner.store.save_all().await?;
        let own = [
            peer_versions::FILE_NAME,
            fleet_roster::FILE_NAME,
            ADDRESSES_FILE,
        ];
        let to = self.devices[joiner].dir.path();
        for entry in std::fs::read_dir(self.devices[0].dir.path())? {
            let entry = entry?;
            if !own.iter().any(|name| entry.file_name() == *name) {
                std::fs::copy(entry.path(), to.join(entry.file_name()))
                    .with_context(|| format!("copy {}", entry.path().display()))?;
            }
        }
        let (at, owner) = ("2026-12-26T00:00:00Z".to_string(), key(0).to_string());
        let marker = PairingMarker {
            archive: to.join("archive"),
            staging: to.join("staging"),
            owner: owner.clone(),
            started_at: at.clone(),
        };
        pairing_swap::write_marker(to, &marker)?;
        let record = PairingRecord {
            owner,
            paired_at: at,
            containers: vec![ROOT_CONTAINER_ID.into()],
            archive: to.join("archive"),
        };
        pairing_swap::write_record(to, &record)?;
        self.devices[joiner].given = given;
        Ok(())
    }

    async fn first_start(&mut self, joiner: usize, halt: Halt) -> Result<()> {
        self.start(joiner, false).await?;
        let owner = self.run(0).addr.clone();
        let dir = self.devices[joiner].dir.path().to_path_buf();
        let file = match halt {
            Halt::Nothing => None,
            Halt::List => Some(fleet_roster::FILE_NAME),
            Halt::Ledger => Some(peer_versions::FILE_NAME),
        };
        if let Some(file) = file {
            let obstacle = Obstacle::put(dir.join(file))?;
            let run = self.run(joiner);
            let ended = run.engine.finish_swap(&run.net, owner.clone()).await;
            let marked = pairing_swap::read_marker(&dir)?.is_some();
            obstacle.remove()?;
            let error = format!("{:#}", ended.err().context("a swap without its owner")?);
            ensure!(error.contains(file), "{error} names no {file}");
            ensure!(marked, "the swap ended before its owner was on disk");
            self.stop(joiner).await?;
            self.start(joiner, false).await?;
            self.meet("a swap that stopped halfway");
        }
        let run = self.run(joiner);
        ensure!(run.swapping, "device {joiner} forgot its unfinished swap");
        run.net.enroll(key(0)).await?;
        self.refused(joiner).await?;
        run.engine.finish_swap(&run.net, owner).await?;
        ensure!(pairing_swap::read_marker(&dir)?.is_none());
        Ok(())
    }

    /// The owner dials `joiner`, which lists it and is in its swap.
    async fn refused(&self, joiner: usize) -> Result<()> {
        let (owner, joiner) = (self.run(0), self.run(joiner));
        let before = joiner.version()?;
        let doc = owner.engine.doc();
        let round = owner.advertiser.dial(
            ROOT_CONTAINER_ID,
            joiner.addr.clone(),
            None,
            move |conn| async move {
                let secret = CapabilitySecret::generate();
                let grant = Capabilities::read_write();
                sync_on_connection_enrolled(conn, &doc, &secret, ROOT_CONTAINER_ID, grant, None)
                    .await
                    .map(drop)
            },
        );
        let error = match tokio::time::timeout(BUDGET, round).await? {
            Ok(()) => anyhow::bail!("a device in its swap served a round"),
            Err(e) => format!("{e:#}"),
        };
        ensure!(error.contains("not served now"), "the dialer sees: {error}");
        ensure!(joiner.version()? == before, "a refused round changed it");
        Ok(())
    }

    /// `d` knows the address of `p`, which does not know that of `d`: `d` got
    /// through, or it says that it did not and its next resume does.
    async fn first_round_again(&mut self, d: usize, p: usize) -> Result<()> {
        let peer = key(p).to_string();
        let run = self.run(d);
        self.until("a first round or a notice that it failed", || {
            Ok(self.unreachable(d, p) || run.generation(SYNCED, &peer).is_some())
        })
        .await?;
        run.net.resumed();
        self.until("a first round after a resume", || {
            Ok(run.generation(SYNCED, &peer) == run.generation(RESUME, GLOBAL))
        })
        .await?;
        Ok(())
    }

    async fn step(&mut self, op: Op) -> Result<()> {
        match op {
            Op::Edit { device, alone } => {
                let started = self.started();
                let d = started[device % started.len()];
                self.write(d)?;
                if alone && !self.peers(d).is_empty() {
                    let wanted = self.run(d).version()?;
                    self.until(&format!("the edit of {d} reaches its peers"), || {
                        for p in self.peers(d) {
                            if !self.run(p).version()?.includes_vv(&wanted) {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    })
                    .await?;
                    self.meet("an edit arrived by itself");
                }
            }
            Op::Restart {
                device,
                times,
                late,
            } => {
                let started = self.started();
                let d = started[device % started.len()];
                if d != 0 {
                    // The hello of the owner names no device it has not
                    // reached, so another device may trim what that one builds
                    // on.
                    if self.pending() {
                        return Ok(());
                    }
                    self.settle().await?;
                }
                let mut new = self.peers(d);
                new.retain(|&p| {
                    d == 0
                        && self
                            .run(p)
                            .generation(SYNCED, &key(0).to_string())
                            .is_none()
                });
                for _ in 0..times {
                    self.stop(d).await?;
                    self.start(d, late).await?;
                }
                for p in new {
                    self.first_round_again(p, 0).await?;
                    self.meet("the owner quit before the first round");
                }
            }
            Op::Kill { device } => {
                let started = self.started();
                let d = started[device % started.len()];
                if self.pending() || started.len() == 1 {
                    return Ok(());
                }
                self.settle().await?;
                Box::pin(self.step(Op::Edit {
                    device: d,
                    alone: true,
                }))
                .await?;
                self.kill(d).await?;
                self.start(d, false).await?;
            }
            Op::KillUnsaved { device, trims } => {
                let started = self.started();
                let d = started[device % started.len()];
                let [p] = self.peers(d)[..] else {
                    return Ok(());
                };
                if !self.pending() {
                    self.kill_unsaved(d, p, trims).await?;
                }
            }
            Op::QuitInRound { device, after_ms } => {
                let started = self.started();
                let d = started[device % started.len()];
                let [p] = self.peers(d)[..] else {
                    return Ok(());
                };
                if self.pending() {
                    return Ok(());
                }
                self.settle().await?;
                self.stop(p).await?;
                self.write(d)?;
                tokio::time::sleep(Duration::from_millis(after_ms)).await;
                self.write(d)?;
                self.stop(d).await?;
                self.start(p, false).await?;
                self.start(d, false).await?;
                self.settle().await?;
                self.meet("a quit beside a round to a peer that is gone");
            }
            Op::Sleep { device, dials } => {
                let started = self.started();
                let d = started[device % started.len()];
                let [p] = self.peers(d)[..] else {
                    return Ok(());
                };
                self.sleep(d, p, dials).await?;
            }
            Op::Settle => self.settle().await?,
            Op::Join(halt) => {
                let next = self.devices.iter().position(|d| d.stage != Stage::Started);
                let Some(joiner) = next else {
                    return Ok(());
                };
                self.devices[joiner].stage = match self.devices[joiner].stage {
                    Stage::Unknown => {
                        self.run(0).net.enroll(key(joiner)).await?;
                        Stage::Enrolled
                    }
                    Stage::Enrolled => {
                        self.hand_out(joiner).await?;
                        Stage::Given
                    }
                    Stage::Given => {
                        self.first_start(joiner, halt).await?;
                        Stage::Started
                    }
                    Stage::Started => unreachable!("a started device has joined"),
                };
            }
        }
        Ok(())
    }

    async fn play(&mut self, ops: &[Op]) -> Result<()> {
        let mut end = Vec::new();
        for device in 0..self.devices.len() {
            end.push(Op::Restart {
                device,
                times: 1,
                late: false,
            });
            end.push(Op::Edit {
                device,
                alone: false,
            });
        }
        end.push(Op::Settle);
        for (n, op) in ops.iter().chain(&end).enumerate() {
            self.step(*op)
                .await
                .with_context(|| format!("op {n}, {op:?}"))?;
            self.floors_hold()
                .with_context(|| format!("after op {n}, {op:?}"))?;
        }
        for d in self.started() {
            self.stop(d).await?;
        }
        Ok(())
    }
}

type Met = BTreeMap<&'static str, usize>;

fn check(devices: usize, ops: &[Op]) -> Result<Met> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let processes = (0..devices)
        .map(|_| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
        })
        .collect::<std::io::Result<Vec<_>>>()?;
    let handles = processes.iter().map(|p| p.handle().clone()).collect();
    runtime.block_on(async {
        let mut world = World::new(handles).await?;
        world.play(ops).await?;
        Ok(world.met)
    })
}

const JOIN: Op = Op::Join(Halt::Nothing);

fn edit(device: usize) -> Op {
    Op::Edit {
        device,
        alone: false,
    }
}

fn alone(device: usize) -> Op {
    Op::Edit {
        device,
        alone: true,
    }
}

fn unsaved(device: usize, trims: bool) -> Op {
    Op::KillUnsaved { device, trims }
}

type FixedCase = (&'static str, usize, Vec<Op>);

fn sleep_cases() -> Vec<FixedCase> {
    vec![
        (
            "the phone sleeps in the middle of a round that it dialled",
            2,
            vec![
                JOIN,
                JOIN,
                JOIN,
                Op::Sleep {
                    device: 1,
                    dials: true,
                },
            ],
        ),
        (
            "the phone sleeps in the middle of a round of the owner",
            2,
            vec![
                JOIN,
                JOIN,
                JOIN,
                Op::Sleep {
                    device: 1,
                    dials: false,
                },
            ],
        ),
    ]
}

fn fixed_cases() -> Vec<FixedCase> {
    let restart = |device| Op::Restart {
        device,
        times: 1,
        late: false,
    };
    let trim = |device| Op::Restart {
        device,
        times: 2,
        late: true,
    };
    vec![
        (
            "a phone and a computer, each edit arrives by itself",
            2,
            vec![
                JOIN,
                JOIN,
                JOIN,
                alone(0),
                alone(1),
                restart(0),
                alone(1),
                alone(0),
            ],
        ),
        (
            "the owner goes on and trims while a second phone has not started",
            3,
            vec![
                JOIN,
                JOIN,
                JOIN,
                Op::Settle,
                JOIN,
                JOIN,
                edit(0),
                Op::Settle,
                restart(0),
                edit(0),
                Op::Settle,
                trim(0),
                JOIN,
                alone(2),
            ],
        ),
        (
            "the owner trims what the phone holds, and the phone goes on",
            2,
            vec![
                JOIN,
                JOIN,
                JOIN,
                edit(0),
                Op::Settle,
                restart(0),
                edit(0),
                Op::Settle,
                trim(0),
                alone(1),
                alone(0),
            ],
        ),
        (
            "each process is gone right after its edit arrived",
            2,
            vec![
                JOIN,
                JOIN,
                JOIN,
                Op::Kill { device: 0 },
                Op::Kill { device: 1 },
                alone(0),
            ],
        ),
        (
            "an edit goes out unsaved, then the process is gone",
            2,
            vec![JOIN, JOIN, JOIN, unsaved(0, false), unsaved(1, false)],
        ),
        (
            "the owner trims past an unsaved edit of a phone that is gone",
            2,
            vec![JOIN, JOIN, JOIN, unsaved(1, true)],
        ),
        (
            "a quit in a round to a peer that is gone",
            2,
            [0, 500, 510]
                .iter()
                .enumerate()
                .map(|(device, &after_ms)| Op::QuitInRound { device, after_ms })
                .fold(vec![JOIN; 3], |ops, op| [ops, vec![op]].concat()),
        ),
        (
            "the owner quits right after the phone started",
            2,
            vec![JOIN, JOIN, JOIN, restart(0), alone(0), alone(1)],
        ),
        (
            "the device list cannot be written at the end of the swap",
            2,
            vec![JOIN, JOIN, Op::Join(Halt::List), alone(1)],
        ),
        (
            "the ledger cannot be written at the end of the swap",
            2,
            vec![JOIN, JOIN, Op::Join(Halt::Ledger), alone(1)],
        ),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let halt = prop_oneof![
        3 => Just(Halt::Nothing),
        1 => Just(Halt::List),
        1 => Just(Halt::Ledger),
    ];
    prop_oneof![
        3 => (0..3usize, any::<bool>()).prop_map(|(device, alone)| Op::Edit { device, alone }),
        2 => (0..3usize, 1..3u8, any::<bool>()).prop_map(|(device, times, late)| Op::Restart { device, times, late }),
        1 => (0..3usize).prop_map(|device| Op::Kill { device }),
        1 => (0..3usize, any::<bool>()).prop_map(|(device, trims)| unsaved(device, trims)),
        1 => (0..3usize, 0..1200u64).prop_map(|(device, after_ms)| Op::QuitInRound { device, after_ms }),
        1 => Just(Op::Settle),
        4 => halt.prop_map(Op::Join),
    ]
}

const RUNNERS: u32 = 8;

fn cases() -> u32 {
    match std::env::var("PAIRED_ENGINE_CASES") {
        Err(std::env::VarError::NotPresent) => 8,
        Ok(v) => v
            .parse()
            .unwrap_or_else(|e| panic!("PAIRED_ENGINE_CASES={v}: {e}")),
        Err(e) => panic!("PAIRED_ENGINE_CASES: {e}"),
    }
}

fn count(met: &mut Met, more: Met) {
    for (what, n) in more {
        *met.entry(what).or_default() += n;
    }
}

/// Runs `cases` at the same time; together they meet each of `wanted`.
fn check_fixed(cases: Vec<FixedCase>, wanted: &[&str]) -> Met {
    let mut met = Met::new();
    let mut failures = Vec::new();
    std::thread::scope(|scope| {
        let runs: Vec<_> = cases
            .into_iter()
            .map(|(name, devices, ops)| (name, scope.spawn(move || check(devices, &ops))))
            .collect();
        for (name, run) in runs {
            match run.join().expect("a fixed case panicked") {
                Ok(more) => count(&mut met, more),
                Err(e) => failures.push(format!("fixed case, {name}: {e:#}")),
            }
        }
    });
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("FIXED {met:?}");
    for what in wanted {
        assert!(met.contains_key(what), "no fixed case met: {what}");
    }
    met
}

/// A test of its own, because it takes longer than [`SLEEP`]. Its cases are
/// not drawn for the same reason; the test of the net draws the waits.
#[test]
fn a_phone_that_slept_in_a_round_syncs_again_by_itself() {
    let wanted = ["a sleep in a dialled round", "a sleep in a served round"];
    check_fixed(sleep_cases(), &wanted);
}

#[test]
fn paired_devices_keep_in_sync_by_themselves() {
    let wanted = [
        "settled",
        "an edit arrived by itself",
        "a swap that stopped halfway",
        "one device reached, one not",
        "a process was gone",
        "an edit went out unsaved",
        "a trim while the peer was gone",
        "a quit beside a round to a peer that is gone",
        "the owner trimmed",
        "the owner quit before the first round",
    ];
    let fixed = check_fixed(fixed_cases(), &wanted);
    let met = Mutex::new(Met::new());
    let ops = (0..=6usize, prop::collection::vec(op(), 0..14))
        .prop_map(|(joins, ops)| [vec![JOIN; joins], ops].concat());
    let drawn = (2..=3usize, ops);
    // A case mostly waits, so several run at once.
    let failures: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..RUNNERS)
            .map(|_| {
                scope.spawn(|| {
                    let mut runner = TestRunner::new(ProptestConfig {
                        cases: cases().div_ceil(RUNNERS),
                        max_shrink_iters: 40,
                        failure_persistence: None,
                        ..ProptestConfig::default()
                    });
                    runner.run(&drawn, |(devices, ops)| {
                        let more = check(devices, &ops)
                            .map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
                        count(&mut met.lock().unwrap(), more);
                        Ok(())
                    })
                })
            })
            .collect();
        runs.into_iter()
            .filter_map(|run| run.join().expect("a runner panicked").err())
            .map(|e| e.to_string())
            .collect()
    });
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    println!("DRAWN {:?}, FIXED {fixed:?}", met.lock().unwrap());
}
