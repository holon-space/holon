//! A direct sync round whose delta builds on history the receiver lacks is not
//! counted as synced: the receiver keeps the peer's old recorded version and
//! tells the user until the edits can be seen.
//!
//! The device under test is a production store and advertiser. Its peer writes
//! the frames of the protocol by hand, so it can send any span of its edits
//! and claim to have sent all of them, as dialer and as acceptor.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use holon_api::sharing::Capabilities;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionKind;
use holon_loro::ContainerRegistry;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::container_registry::ROOT_CONTAINER_ID;
use holon_loro::iroh_advertiser::ALPN_PREFIX;
use holon_loro::iroh_advertiser::Endpoint;
use holon_loro::iroh_advertiser::EndpointAddr;
use holon_loro::iroh_advertiser::IrohAdvertiser;
use holon_loro::iroh_advertiser::SharedRoster;
use holon_loro::iroh_sync_adapter::create_endpoint;
use holon_loro::iroh_sync_adapter::disclose_sync_refusal;
use holon_loro::iroh_sync_adapter::make_alpn;
use holon_loro::iroh_sync_adapter::sync_doc_initiate_enrolled;
use holon_loro::peer_import::PeerEditsWait;
use holon_loro::peer_versions::Hello;
use holon_loro::share_enrollment::CapabilitySecret;
use holon_loro::share_enrollment::ExpiryTime;
use holon_loro::share_enrollment::ShareRoster;
use holon_loro::share_enrollment::acceptor_enroll;
use holon_loro::share_enrollment::initiator_enroll;
use holon_loro::waiting_edits::MAX_WAITING_BYTES;
use loro::LoroDoc;
use loro::VersionVector;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use serial_test::serial;
use tempfile::TempDir;

const EDITS: &str = "edits";
const PEER: u64 = 77;
const PEER_DEVICE: u64 = 7_700;
/// A device that the peer says holds all its edits.
const THIRD_DEVICE: u64 = 7_800;
const PEER_EDITS: usize = 4;
const BUDGET: Duration = Duration::from_secs(20);
const HELLO_MAGIC: &[u8] = b"holon-sync/2\n";

/// The peer sends its edits `sent` and claims to hold everything below
/// `sent.end`.
#[derive(Clone, Debug)]
struct Round {
    peer_dials: bool,
    sent: Range<usize>,
    end: End,
}

/// How the peer ends a round after the device imported its edits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Clean,
    /// It closes the connection without the end of its stream, as a clean end
    /// looks when the close overtakes it.
    Cut,
    /// A second connection brings all its edits before this one ends.
    AfterAll,
    /// It holds the connection open for ever; a device that dialed gives up,
    /// as at its connect timeout.
    Stall,
}

async fn write_frame(stream: &mut iroh::endpoint::SendStream, body: &[u8]) -> Result<()> {
    stream.write_all(&(body.len() as u32).to_be_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

async fn read_frame(stream: &mut iroh::endpoint::RecvStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

/// The peer that writes its frames by hand.
struct HandPeer {
    endpoint: Endpoint,
    doc: LoroDoc,
    cap: CapabilitySecret,
    stalled: Mutex<Vec<iroh::endpoint::Connection>>,
}

impl HandPeer {
    async fn new(cap: CapabilitySecret) -> Result<Self> {
        let doc = LoroDoc::new();
        doc.set_peer_id(PEER)?;
        for n in 0..PEER_EDITS {
            doc.get_map(EDITS).insert(&format!("p{n}"), 1)?;
            doc.commit();
        }
        Ok(Self {
            endpoint: create_endpoint(vec![make_alpn(ALPN_PREFIX, ROOT_CONTAINER_ID)]).await?,
            doc,
            cap,
            stalled: Mutex::default(),
        })
    }

    fn hello(sent: &Range<usize>) -> Result<Vec<u8>> {
        let mut frame = HELLO_MAGIC.to_vec();
        serde_json::to_writer(
            &mut frame,
            &Hello {
                device: Some(PEER_DEVICE),
                vv: version(sent.end).encode(),
                known: vec![(THIRD_DEVICE, version(PEER_EDITS).encode())],
            },
        )?;
        Ok(frame)
    }

    fn delta(&self, sent: &Range<usize>) -> Result<Vec<u8>> {
        Ok(self
            .doc
            .export(loro::ExportMode::updates_in_range(vec![loro::IdSpan::new(
                PEER,
                sent.start as i32,
                sent.end as i32,
            )]))?)
    }

    async fn dial(&self, addr: EndpointAddr, sent: &Range<usize>, end: End) -> Result<Vec<u8>> {
        let conn = self
            .endpoint
            .connect(addr.clone(), &make_alpn(ALPN_PREFIX, ROOT_CONTAINER_ID))
            .await?;
        initiator_enroll(&conn, &self.cap, ROOT_CONTAINER_ID).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(&mut send, &Self::hello(sent)?).await?;
        let theirs = read_frame(&mut recv).await?;
        read_frame(&mut recv).await?;
        write_frame(&mut send, &self.delta(sent)?).await?;
        if end != End::Cut {
            send.finish()?;
        }
        recv.read_to_end(0).await.context("the acceptor's end")?;
        if end == End::AfterAll {
            self.send_all(addr).await?;
        }
        if end == End::Stall {
            self.stalled.lock().unwrap().push(conn);
            return Ok(theirs);
        }
        conn.close(0u32.into(), b"sync complete");
        Ok(theirs)
    }

    async fn send_all(&self, addr: EndpointAddr) -> Result<()> {
        Box::pin(self.dial(addr, &(0..PEER_EDITS), End::Clean)).await?;
        Ok(())
    }

    async fn accept(&self, device: EndpointAddr, sent: &Range<usize>, end: End) -> Result<Vec<u8>> {
        let conn = self
            .endpoint
            .accept()
            .await
            .context("the endpoint closed")?
            .await?;
        let mut roster = roster(&self.cap);
        acceptor_enroll(&conn, &mut roster, chrono::Utc::now().timestamp()).await?;
        let (mut send, mut recv) = conn.accept_bi().await?;
        read_frame(&mut recv).await?;
        write_frame(&mut send, &self.delta(sent)?).await?;
        write_frame(&mut send, &Self::hello(sent)?).await?;
        let theirs = read_frame(&mut recv).await?;
        if end == End::Cut {
            conn.close(0u32.into(), b"cut");
            return Ok(theirs);
        }
        if end == End::Stall {
            self.stalled.lock().unwrap().push(conn);
            return Ok(theirs);
        }
        if end == End::AfterAll {
            self.send_all(device).await?;
        }
        send.finish()?;
        recv.read_to_end(0).await.context("the dialer's end")?;
        conn.closed().await;
        Ok(theirs)
    }
}

fn version(edits: usize) -> VersionVector {
    let mut vv = VersionVector::new();
    vv.insert(PEER, edits as i32);
    vv
}

fn roster(cap: &CapabilitySecret) -> ShareRoster {
    ShareRoster::new(
        ROOT_CONTAINER_ID,
        cap.clone(),
        ExpiryTime(chrono::Utc::now().timestamp() + 3600),
        64,
    )
}

struct Device {
    _dir: TempDir,
    bus: Arc<ConditionBus>,
    store: LoroDocumentStore,
    doc: Arc<LoroDocument>,
    advertiser: IrohAdvertiser,
    addr: EndpointAddr,
    dialer: Endpoint,
}

impl Device {
    async fn open(cap: &CapabilitySecret) -> Result<Self> {
        let dir = TempDir::new()?;
        let bus = Arc::new(ConditionBus::new());
        let store = LoroDocumentStore::new(dir.path().to_path_buf())
            .with_peer_id(Some(1))
            .with_condition_bus(bus.clone());
        let doc = store.get_doc(DocScope::Global).await?;
        doc.with_write(WriteOrigin::Reconcile, |d| {
            d.get_map(EDITS).insert("own", 1)?;
            Ok(())
        })?;
        let advertiser = IrohAdvertiser::new().with_degraded_bus(bus.clone());
        let shared: SharedRoster = Arc::new(tokio::sync::Mutex::new(roster(cap)));
        let advertised = ContainerRegistry::new(store.clone())
            .replicate_all(&advertiser, shared)
            .await?;
        let [(_, addr)] = advertised.as_slice() else {
            anyhow::bail!("expected the root container alone, advertised {advertised:?}");
        };
        Ok(Self {
            _dir: dir,
            bus,
            addr: addr.clone(),
            store,
            doc,
            advertiser,
            dialer: create_endpoint(vec![make_alpn(ALPN_PREFIX, ROOT_CONTAINER_ID)]).await?,
        })
    }

    /// Dial the peer and tell the user what came of it, as the production
    /// dialers do. Returns whether the round says that edits wait.
    async fn dial(&self, peer: &HandPeer, end: End) -> Result<bool> {
        let doc = self.doc.doc();
        let versions = self.store.peer_versions()?;
        self.doc.tell_waiting_edits(&self.bus, ROOT_CONTAINER_ID)?;
        let dialed = sync_doc_initiate_enrolled(
            &self.dialer,
            &doc,
            &make_alpn(ALPN_PREFIX, ROOT_CONTAINER_ID),
            peer.endpoint.addr(),
            &peer.cap,
            ROOT_CONTAINER_ID,
            Capabilities::read_write(),
            Some(&versions),
        )
        .await;
        let Err(e) = dialed else { return Ok(false) };
        anyhow::ensure!(
            disclose_sync_refusal(&self.bus, ROOT_CONTAINER_ID, &e) || end == End::Cut,
            "the dial failed: {e:#}"
        );
        Ok(e.is::<PeerEditsWait>())
    }

    fn visible(&self) -> Result<BTreeSet<usize>> {
        self.doc.with_read(|d| {
            Ok((0..PEER_EDITS)
                .filter(|n| d.get_map(EDITS).get(&format!("p{n}")).is_some())
                .collect())
        })
    }

    fn recorded(&self, device: u64) -> Result<Option<VersionVector>> {
        Ok(self.store.peer_versions()?.known().get(&device).cloned())
    }
}

/// The standing notices, `(container, over_limit)`.
fn notices(bus: &ConditionBus) -> Vec<(String, bool)> {
    bus.current()
        .into_iter()
        .filter_map(|c| match c.reason {
            ConditionKind::PeerEditsWaiting { over_limit } => Some((c.subject, over_limit)),
            _ => None,
        })
        .collect()
}

/// What a window shows of the notice: closing it there tells the bus nothing.
#[derive(Default)]
struct Screen {
    shows: bool,
}

impl Screen {
    /// Takes in what the bus sent since the last call, which is one step;
    /// returns how often the notice was raised.
    fn draw(&mut self, changes: &mut tokio::sync::broadcast::Receiver<ConditionChange>) -> usize {
        let mut raises = 0;
        let mut ended = false;
        while let Ok(change) = changes.try_recv() {
            match change {
                ConditionChange::Raised(c)
                    if matches!(c.reason, ConditionKind::PeerEditsWaiting { .. }) =>
                {
                    assert!(!ended, "the notice ends and rises again in one step");
                    self.shows = true;
                    raises += 1;
                }
                ConditionChange::Cleared(key) if key.kind == ConditionKind::PEER_EDITS_WAITING => {
                    self.shows = false;
                    ended = true;
                }
                _ => {}
            }
        }
        raises
    }
}

#[derive(Default)]
struct Witness {
    waits_as_dialer: Cell<usize>,
    waits_as_acceptor: Cell<usize>,
    healed: Cell<usize>,
}

fn broken(e: anyhow::Error) -> TestCaseError {
    TestCaseError::fail(format!("{e:#}"))
}

async fn check(rounds: &[Round], witness: &Witness) -> Result<(), TestCaseError> {
    let cap = CapabilitySecret::generate();
    let device = Device::open(&cap).await.map_err(broken)?;
    let peer = HandPeer::new(cap).await.map_err(broken)?;
    let mut raised = device.bus.subscribe().changes;
    let mut expected_raises = 0;
    let mut arrived = BTreeSet::new();
    let mut waited = false;
    let mut recorded: Option<usize> = None;
    let mut recorded_third = false;
    let first_missing = |arrived: &BTreeSet<usize>| {
        (0..PEER_EDITS)
            .find(|n| !arrived.contains(n))
            .unwrap_or(PEER_EDITS)
    };
    let any_waits = |arrived: &BTreeSet<usize>| {
        arrived
            .last()
            .is_some_and(|last| *last >= first_missing(arrived))
    };
    let last = Round {
        peer_dials: true,
        sent: 0..PEER_EDITS,
        end: End::Clean,
    };
    for (n, round) in rounds.iter().chain([&last]).enumerate() {
        let (told, theirs) = tokio::time::timeout(BUDGET, async {
            if round.peer_dials {
                let theirs = peer.dial(device.addr.clone(), &round.sent, round.end);
                Ok((None, theirs.await?))
            } else if round.end == End::Stall {
                tokio::select! {
                    dialed = device.dial(&peer, round.end) => {
                        anyhow::bail!("the dial ended while the peer stalls: {dialed:?}")
                    }
                    theirs = peer.accept(device.addr.clone(), &round.sent, round.end) => {
                        Ok((None, theirs?))
                    }
                }
            } else {
                let (dialed, theirs) = tokio::join!(
                    device.dial(&peer, round.end),
                    peer.accept(device.addr.clone(), &round.sent, round.end)
                );
                let told = dialed?;
                Ok(((round.end != End::Cut).then_some(told), theirs?))
            }
        })
        .await
        .map_err(|_| TestCaseError::fail(format!("round {n} took over {BUDGET:?}")))?
        .map_err(broken)?;

        let news: Vec<_> = round
            .sent
            .clone()
            .filter(|n| !arrived.contains(n))
            .collect();
        arrived.extend(round.sent.clone());
        // Counted at the import: the history can come before the round ends.
        if news.iter().any(|n| *n >= first_missing(&arrived)) {
            expected_raises += 1;
        }
        if let Some(told) = told {
            prop_assert_eq!(
                told,
                (first_missing(&arrived)..round.sent.end).any(|edit| arrived.contains(&edit)),
                "whether round {} ends with waiting edits",
                n
            );
        }
        if round.end == End::AfterAll {
            arrived.extend(0..PEER_EDITS);
            recorded = Some(PEER_EDITS);
            recorded_third = true;
        }
        let prefix = first_missing(&arrived);
        let round_waits = round.sent.end > prefix;
        if !round_waits {
            recorded = Some(recorded.map_or(round.sent.end, |old| old.max(round.sent.end)));
            recorded_third |= prefix == PEER_EDITS;
        }
        let waits = any_waits(&arrived);
        if round_waits {
            let side = if round.peer_dials {
                &witness.waits_as_acceptor
            } else {
                &witness.waits_as_dialer
            };
            side.set(side.get() + 1);
        }
        if waited && !waits {
            witness.healed.set(witness.healed.get() + 1);
        }
        waited = waits;

        prop_assert_eq!(
            device.visible().map_err(broken)?,
            (0..prefix).collect::<BTreeSet<_>>(),
            "the visible edits after round {}",
            n
        );
        let expected: Vec<_> = waits
            .then(|| (ROOT_CONTAINER_ID.to_string(), false))
            .into_iter()
            .collect();
        // Read at once: the import tells, not the end of the round.
        prop_assert_eq!(
            notices(&device.bus),
            expected,
            "the notices after round {}",
            n
        );
        prop_assert_eq!(
            device.recorded(PEER_DEVICE).map_err(broken)?,
            recorded.map(version),
            "the recorded version of the peer after round {}",
            n
        );
        prop_assert_eq!(
            device.recorded(THIRD_DEVICE).map_err(broken)?,
            recorded_third.then(|| version(PEER_EDITS)),
            "the recorded version of the third device after round {}",
            n
        );
        let echo = LoroDoc::new();
        echo.import(&theirs)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(
            echo.get_map(EDITS).get("own").is_some(),
            "round {} did not carry the device's own edit",
            n
        );
    }
    device
        .advertiser
        .drop_share(ROOT_CONTAINER_ID)
        .await
        .map_err(broken)?;
    let mut screen = Screen::default();
    prop_assert_eq!(
        screen.draw(&mut raised),
        expected_raises,
        "one notice per round that brings new waiting edits"
    );
    Ok(())
}

fn fixed_cases() -> Vec<Vec<Round>> {
    let ends = |peer_dials, sent, end| Round {
        peer_dials,
        sent,
        end,
    };
    let round = |peer_dials, sent| ends(peer_dials, sent, End::Clean);
    vec![
        vec![round(true, 1..2)],
        vec![round(true, 2..4)],
        vec![round(false, 2..4)],
        // The peer repeats its fault, from either side.
        vec![round(true, 2..4), round(true, 2..4), round(false, 2..4)],
        // The history comes in two parts; the first does not end the wait.
        vec![round(true, 2..4), round(false, 0..1), round(false, 1..2)],
        // An honest round before the fault: its version stays recorded.
        vec![round(false, 0..1), round(false, 2..4)],
        // The connection breaks after the import of edits that wait.
        vec![ends(true, 2..4, End::Cut)],
        vec![ends(false, 2..4, End::Cut)],
        // It breaks after the import of the missing history.
        vec![round(true, 2..4), ends(true, 0..2, End::Cut)],
        vec![round(true, 2..4), ends(false, 0..2, End::Cut)],
        // The peer claims what waits and sends nothing.
        vec![round(false, 2..4), round(false, 4..4), round(true, 4..4)],
        // It claims less than what waits.
        vec![round(false, 2..4), round(false, 0..1), round(false, 1..1)],
        // The history arrives while the round whose edits wait still ends.
        vec![ends(false, 2..4, End::AfterAll)],
        vec![ends(true, 2..4, End::AfterAll)],
        // The time limit of the device ends the round after the import.
        vec![ends(false, 2..4, End::Stall)],
        vec![ends(true, 2..4, End::Stall)],
        vec![round(true, 2..4), ends(false, 0..2, End::Stall)],
        vec![round(true, 2..4), ends(true, 0..2, End::Stall)],
    ]
}

fn rounds() -> impl Strategy<Value = Vec<Round>> {
    let end = prop_oneof![
        3 => Just(End::Clean),
        1 => Just(End::Cut),
        1 => Just(End::AfterAll),
        1 => Just(End::Stall),
    ];
    let round = (any::<bool>(), 0..=PEER_EDITS, end)
        .prop_flat_map(|(peer_dials, from, end)| {
            (Just(peer_dials), Just(from), from..=PEER_EDITS, Just(end))
        })
        .prop_map(|(peer_dials, from, to, end)| Round {
            peer_dials,
            sent: from..to,
            end,
        });
    prop::collection::vec(round, 1..5)
}

#[test]
#[serial]
fn a_round_that_leaves_edits_waiting_is_not_synced() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let witness = Witness::default();
    let failures: Vec<String> = fixed_cases()
        .iter()
        .filter_map(|case| {
            runtime
                .block_on(check(case, &witness))
                .err()
                .map(|e| format!("{case:?}: {e}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));

    TestRunner::new(ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&rounds(), |case| runtime.block_on(check(&case, &witness)))
    .unwrap_or_else(|e| panic!("{e}"));

    let counts = [
        ("rounds that wait, dialed", witness.waits_as_dialer.get()),
        (
            "rounds that wait, accepted",
            witness.waits_as_acceptor.get(),
        ),
        ("waits that ended", witness.healed.get()),
    ];
    println!("{counts:?}");
    assert!(counts.iter().all(|(_, n)| *n > 0), "vacuous: {counts:?}");
}

/// Rounds of a peer that first leaves edits waiting, then claims all of its
/// edits while it sends none.
fn claims_without_edits() -> impl Strategy<Value = Vec<Round>> {
    (any::<bool>(), any::<bool>(), 1..PEER_EDITS).prop_map(|(first, second, from)| {
        let round = |peer_dials, sent| Round {
            peer_dials,
            sent,
            end: End::Clean,
        };
        vec![
            round(first, from..PEER_EDITS),
            round(second, PEER_EDITS..PEER_EDITS),
        ]
    })
}

#[test]
#[serial]
fn a_round_without_edits_does_not_record_a_version_whose_edits_wait() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let witness = Witness::default();
    TestRunner::new(ProptestConfig {
        cases: 8,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&claims_without_edits(), |case| {
        runtime.block_on(check(&case, &witness))
    })
    .unwrap_or_else(|e| panic!("{e}"));
}

/// Per round, which of two peers brings its waiting edit again.
fn rounds_of_two_peers() -> impl Strategy<Value = Vec<usize>> {
    prop::collection::vec(0usize..2, 1..9)
}

#[test]
fn two_peers_whose_edits_wait_raise_no_notice_in_each_round() {
    let update = |peer: u64| {
        let doc = LoroDoc::new();
        doc.set_peer_id(peer).unwrap();
        doc.get_map(EDITS).insert("first", 1).unwrap();
        doc.commit();
        let first = doc.oplog_vv();
        doc.get_map(EDITS).insert("second", 1).unwrap();
        doc.commit();
        doc.export(loro::ExportMode::updates(&first)).unwrap()
    };
    let updates = [update(11), update(12)];
    TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&rounds_of_two_peers(), |rounds| {
        let bus = Arc::new(ConditionBus::new());
        let mut changes = bus.subscribe().changes;
        let doc = LoroDocument::new("page".into()).unwrap();
        doc.tell_waiting_edits(&bus, "page").unwrap();
        for peer in &rounds {
            let _ = doc
                .with_write(WriteOrigin::SyncImport, |txn| {
                    txn.import_from(&format!("peer {peer}"), &updates[*peer])
                })
                .unwrap();
        }
        let raises = Screen::default().draw(&mut changes);
        let peers = rounds.iter().collect::<BTreeSet<_>>().len();
        prop_assert!(
            raises <= peers,
            "{} peers wait, {} notices in rounds {:?}",
            peers,
            raises,
            rounds
        );
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
}

/// An update that reaches the document of [`check_updates`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Update {
    /// The first edit of author A.
    A0,
    /// A's second.
    A1,
    /// The first edit of author B.
    B0,
    /// The second edits of A and of B in one update.
    SecondOfBoth,
    /// Two edits of author C: one that needs nothing, and one over the limit
    /// that needs A's first.
    Large,
    /// Both edits of A, on history that nobody has.
    FalseClaim,
}

const LARGE: usize = 11 * 1024 * 1024;

fn updates() -> BTreeMap<Update, Vec<u8>> {
    let author = |peer: u64, edits: &[&str]| {
        let doc = LoroDoc::new();
        doc.set_peer_id(peer).unwrap();
        for edit in edits {
            doc.get_map(EDITS).insert(edit, 1).unwrap();
            doc.commit();
        }
        doc
    };
    let span = |doc: &LoroDoc, spans: &[(u64, i32, i32)]| {
        let spans = spans
            .iter()
            .map(|(p, from, to)| loro::IdSpan::new(*p, *from, *to));
        doc.export(loro::ExportMode::updates_in_range(
            spans.collect::<Vec<_>>(),
        ))
        .unwrap()
    };
    let take = |doc: &LoroDoc, update: &[u8]| {
        let _ = doc.import(update).unwrap();
    };
    let a = author(1, &["a0", "a1"]);
    let b = author(2, &["b0", "b1"]);
    let a0 = span(&a, &[(1, 0, 1)]);
    let both = LoroDoc::new();
    take(&both, &a.export(loro::ExportMode::all_updates()).unwrap());
    take(&both, &b.export(loro::ExportMode::all_updates()).unwrap());
    let c = author(3, &["c0"]);
    take(&c, &a0);
    let noise: Vec<u8> = (0..LARGE).map(|_| rand::random()).collect();
    c.get_map(EDITS).insert("c1", noise).unwrap();
    c.commit();
    let liar = LoroDoc::new();
    liar.set_peer_id(1).unwrap();
    take(
        &liar,
        &author(99, &["nobody has this"])
            .export(loro::ExportMode::all_updates())
            .unwrap(),
    );
    for lie in ["l0", "l1"] {
        liar.get_map(EDITS).insert(lie, 1).unwrap();
        liar.commit();
    }
    BTreeMap::from([
        (Update::A1, span(&a, &[(1, 1, 2)])),
        (Update::A0, a0),
        (Update::B0, span(&b, &[(2, 0, 1)])),
        (Update::SecondOfBoth, span(&both, &[(1, 1, 2), (2, 1, 2)])),
        (Update::Large, span(&c, &[(3, 0, 2)])),
        (Update::FalseClaim, span(&liar, &[(1, 0, 2)])),
    ])
}

/// The ids of the edits in `update`, but for those that need nothing.
fn ids(update: Update) -> &'static [(u64, i32)] {
    match update {
        Update::A0 | Update::B0 => &[],
        Update::A1 => &[(1, 1)],
        Update::SecondOfBoth => &[(1, 1), (2, 1)],
        Update::Large => &[(3, 1)],
        Update::FalseClaim => &[(1, 0), (1, 1)],
    }
}

/// Imports `order` and compares after each update what can be seen, the
/// notice, and how often it was raised. With `true` beside an update the
/// person closes the notice after it.
fn check_updates(
    order: &[(Update, bool)],
    updates: &BTreeMap<Update, Vec<u8>>,
) -> Result<(), TestCaseError> {
    let bus = Arc::new(ConditionBus::new());
    let mut changes = bus.subscribe().changes;
    let doc = LoroDocument::new("page".into()).map_err(broken)?;
    doc.tell_waiting_edits(&bus, "page").map_err(broken)?;
    let plain = LoroDoc::new();
    let mut arrived = BTreeSet::new();
    let mut large_seen = false;
    let mut notice: Option<bool> = None;
    let mut screen = Screen::default();
    let mut shows = false;
    let mut told_of: BTreeSet<(u64, i32)> = BTreeSet::new();
    for (n, (update, closes)) in order.iter().enumerate() {
        let outcome = doc
            .with_write(WriteOrigin::SyncImport, |txn| {
                txn.import_from(&format!("sender {n}"), &updates[update])
            })
            .map_err(broken)?;
        arrived.insert(*update);
        let has = |update| arrived.contains(&update);
        // Loro alone shows the same, but for the edit over the limit, which it
        // keeps and this document does not.
        let _ = plain
            .import(&updates[update])
            .map_err(|e| broken(e.into()))?;
        let reached = |peer, edits| plain.oplog_vv().get(&peer).is_some_and(|n| *n >= edits);
        large_seen |= *update == Update::Large && reached(1, 1);
        let shown = |d: &LoroDoc| -> BTreeSet<&str> {
            ["a0", "a1", "b0", "b1", "c0", "c1", "l0", "l1"]
                .into_iter()
                .filter(|edit| d.get_map(EDITS).get(edit).is_some())
                .collect()
        };
        let mut expected = shown(&plain);
        if !large_seen {
            expected.remove("c1");
        }
        let seen = doc.with_read(|d| Ok(shown(d))).map_err(broken)?;
        prop_assert_eq!(seen, expected, "the visible edits after update {}", n);

        let seconds = [Update::A1, Update::SecondOfBoth, Update::FalseClaim];
        let of_a = seconds.into_iter().any(has) && !reached(1, 2);
        let of_b = has(Update::SecondOfBoth) && !reached(2, 2);
        let large = has(Update::Large) && !large_seen;
        let waits = of_a || of_b || large;
        let update_waits = match update {
            Update::A0 | Update::B0 => false,
            Update::A1 | Update::FalseClaim => of_a,
            Update::SecondOfBoth => of_a || of_b,
            Update::Large => large,
        };
        prop_assert_eq!(
            outcome.waiting.map(|left| left.over_limit),
            update_waits.then_some(*update == Update::Large),
            "what the import of update {} says",
            n
        );
        let new = ids(*update)
            .iter()
            .filter(|(peer, edit)| !reached(*peer, edit + 1) || (*update == Update::Large && large))
            .filter(|_| update_waits)
            .filter(|id| told_of.insert(**id))
            .count()
            > 0;
        notice = match notice {
            _ if !waits => None,
            _ if new => Some(large),
            stands => stands,
        };
        if notice.is_none() {
            told_of.clear();
        }
        let bus_says: Vec<bool> = notices(&bus).into_iter().map(|(_, over)| over).collect();
        prop_assert_eq!(
            bus_says,
            notice.into_iter().collect::<Vec<_>>(),
            "the notice after update {}",
            n
        );
        prop_assert_eq!(
            screen.draw(&mut changes),
            usize::from(new),
            "the raises at update {}",
            n
        );
        shows = waits && (shows || new);
        prop_assert_eq!(screen.shows, shows, "the window after update {}", n);
        if *closes {
            screen.shows = false;
            shows = false;
        }
    }
    Ok(())
}

#[test]
fn updates_in_any_order_show_and_tell_what_the_document_holds() {
    use Update::*;
    let updates = updates();
    let fixed: [&[Update]; 8] = [
        // The history of one of two authors ends nothing.
        &[SecondOfBoth, A0, B0],
        // A refusal is told although a notice stands.
        &[SecondOfBoth, Large, Large],
        // The usable edit of a refused update stays.
        &[Large, A0, Large],
        &[A1, Large, A0, Large],
        // A false claim hides nothing, before or after the honest edit.
        &[FalseClaim, A1, A0],
        &[A1, FalseClaim, A0],
        &[FalseClaim, FalseClaim, SecondOfBoth, A0, B0],
        // One import ends a wait and starts another.
        &[FalseClaim, A0, SecondOfBoth],
    ];
    for order in fixed {
        for closes in [false, true] {
            let order: Vec<_> = order.iter().map(|update| (*update, closes)).collect();
            check_updates(&order, &updates).unwrap_or_else(|e| panic!("{order:?}: {e}"));
        }
    }
    let update = prop_oneof![
        3 => Just(A0),
        3 => Just(A1),
        3 => Just(B0),
        3 => Just(SecondOfBoth),
        1 => Just(Large),
        2 => Just(FalseClaim),
    ];
    TestRunner::new(ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &prop::collection::vec((update, any::<bool>()), 1..9),
        |order| check_updates(&order, &updates),
    )
    .unwrap_or_else(|e| panic!("{e}"));
}

/// Edits of one author in [`check_cuts`]; the first arrives last.
const CUT_EDITS: usize = 7;
const CUT_EDIT_BYTES: usize = 1024 * 1024;

/// Sends the edits of one author in the cuts `cuts`, all without the first
/// edit, then the first. Returns whether the document refused a cut.
fn check_cuts(author: &LoroDoc, cuts: &[(Range<usize>, bool)]) -> Result<bool, TestCaseError> {
    let export = |edits: &Range<usize>| {
        author
            .export(loro::ExportMode::updates_in_range(vec![loro::IdSpan::new(
                PEER,
                edits.start as i32,
                edits.end as i32,
            )]))
            .map_err(|e| broken(e.into()))
    };
    let bus = Arc::new(ConditionBus::new());
    let mut changes = bus.subscribe().changes;
    let doc = LoroDocument::new("page".into()).map_err(broken)?;
    doc.tell_waiting_edits(&bus, "page").map_err(broken)?;
    let import = |n: usize, update: &[u8]| {
        doc.with_write(WriteOrigin::SyncImport, |txn| {
            txn.import_from(&format!("sender {n}"), update)
        })
        .map_err(broken)
    };
    let shown = || {
        doc.with_read(|d| {
            Ok((0..CUT_EDITS)
                .filter(|n| d.get_map(EDITS).get(&format!("p{n}")).is_some())
                .collect::<BTreeSet<_>>())
        })
        .map_err(broken)
    };
    let mut screen = Screen::default();
    let mut shows = false;
    let mut kept: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut refused: Vec<Range<usize>> = Vec::new();
    for (n, (cut, closes)) in cuts.iter().enumerate() {
        let update = export(cut)?;
        // One range names the refused edits of an author, with what lies
        // between.
        let refused_from = refused.iter().map(|r| r.start).min().unwrap_or(0);
        let refused_to = refused.iter().map(|r| r.end).max().unwrap_or(0);
        let new = cut.clone().any(|edit| {
            !(refused_from..refused_to).contains(&edit)
                && !kept.keys().any(|(from, to)| (*from..*to).contains(&edit))
        });
        let left = import(n, &update)?.waiting;
        let Some(left) = left else {
            return Err(TestCaseError::fail(format!("cut {n} does not wait")));
        };
        if left.over_limit {
            refused.push(cut.clone());
        } else {
            kept.insert((cut.start, cut.end), update.len());
        }
        let bytes: usize = kept.values().sum();
        prop_assert!(
            bytes <= MAX_WAITING_BYTES,
            "{} bytes are kept after cut {}",
            bytes,
            n
        );
        prop_assert_eq!(notices(&bus).len(), 1, "the notice after cut {}", n);
        prop_assert_eq!(
            screen.draw(&mut changes),
            usize::from(new),
            "raises at {}",
            n
        );
        shows |= new;
        prop_assert_eq!(screen.shows, shows, "the window after cut {}", n);
        if *closes {
            screen.shows = false;
            shows = false;
        }
    }
    let _ = import(cuts.len(), &export(&(0..1))?)?;
    // The edits that `cuts` hold without a gap after the first.
    let reach = |cuts: &[Range<usize>]| {
        let mut to = 1;
        while let Some(cut) = cuts.iter().find(|cut| cut.contains(&to)) {
            to = cut.end;
        }
        (0..to).collect::<BTreeSet<_>>()
    };
    let mut held: Vec<_> = kept.keys().map(|(from, to)| *from..*to).collect();
    prop_assert_eq!(shown()?, reach(&held), "what the kept cuts show");
    refused.sort_by_key(|cut| cut.start);
    for (n, cut) in refused.iter().enumerate() {
        let _ = import(n, &export(cut)?)?;
    }
    held.extend(refused.iter().cloned());
    prop_assert_eq!(shown()?, reach(&held), "with the refused cuts sent again");
    Ok(!refused.is_empty())
}

#[test]
fn the_same_edits_in_other_cuts_stay_below_the_limit_and_none_is_lost() {
    let author = LoroDoc::new();
    author.set_peer_id(PEER).unwrap();
    for n in 0..CUT_EDITS {
        let noise: Vec<u8> = (0..CUT_EDIT_BYTES).map(|_| rand::random()).collect();
        author
            .get_map(EDITS)
            .insert(&format!("p{n}"), noise)
            .unwrap();
        author.commit();
    }
    let fixed: [&[Range<usize>]; 2] = [
        // Parts that together name the edits of the whole.
        &[1..3, 3..5, 1..5, 2..4],
        // Copies of kept edits fill the limit; then a new edit is refused.
        &[1..6, 1..5, 6..7, 2..7],
    ];
    for cuts in fixed {
        for closes in [false, true] {
            let cuts: Vec<_> = cuts.iter().map(|cut| (cut.clone(), closes)).collect();
            check_cuts(&author, &cuts).unwrap_or_else(|e| panic!("{cuts:?}: {e}"));
        }
    }
    let cut = (1..CUT_EDITS)
        .prop_flat_map(|from| (Just(from), from + 1..=CUT_EDITS))
        .prop_map(|(from, to)| from..to);
    let refusing = Cell::new(0);
    TestRunner::new(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(
        &prop::collection::vec((cut, any::<bool>()), 1..12),
        |cuts| {
            refusing.set(refusing.get() + usize::from(check_cuts(&author, &cuts)?));
            Ok(())
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    println!("cases that refuse a cut: {}", refusing.get());
    assert!(refusing.get() > 0, "vacuous: no cut was refused");
}
