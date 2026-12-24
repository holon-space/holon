//! A direct sync round whose delta builds on history the receiver lacks is not
//! counted as synced: the receiver keeps the peer's old recorded version and
//! tells the user until the edits can be seen.
//!
//! The device under test is a production store and advertiser. Its peer writes
//! the frames of the protocol by hand, so it can send any span of its edits
//! and claim to have sent all of them, as dialer and as acceptor.

use std::cell::Cell;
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
use holon_loro::peer_versions::Hello;
use holon_loro::share_enrollment::CapabilitySecret;
use holon_loro::share_enrollment::ExpiryTime;
use holon_loro::share_enrollment::PeerFingerprint;
use holon_loro::share_enrollment::ShareRoster;
use holon_loro::share_enrollment::acceptor_enroll;
use holon_loro::share_enrollment::initiator_enroll;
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

    fn fingerprint(&self) -> String {
        format!(
            "{:?}",
            PeerFingerprint::from_bytes(*self.endpoint.id().as_bytes())
        )
    }

    fn hello(sent: &Range<usize>) -> Result<Vec<u8>> {
        let mut vv = VersionVector::new();
        vv.insert(PEER, sent.end as i32);
        let mut frame = HELLO_MAGIC.to_vec();
        serde_json::to_writer(
            &mut frame,
            &Hello {
                device: Some(PEER_DEVICE),
                vv: vv.encode(),
                known: Vec::new(),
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
    /// dialers do.
    async fn dial(&self, peer: &HandPeer, end: End) -> Result<()> {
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
        if let Err(e) = dialed {
            anyhow::ensure!(
                disclose_sync_refusal(&self.bus, ROOT_CONTAINER_ID, &e) || end == End::Cut,
                "the dial failed: {e:#}"
            );
        }
        Ok(())
    }

    fn visible(&self) -> Result<BTreeSet<usize>> {
        self.doc.with_read(|d| {
            Ok((0..PEER_EDITS)
                .filter(|n| d.get_map(EDITS).get(&format!("p{n}")).is_some())
                .collect())
        })
    }

    fn recorded(&self) -> Result<Option<VersionVector>> {
        Ok(self
            .store
            .peer_versions()?
            .known()
            .get(&PEER_DEVICE)
            .cloned())
    }

    /// The standing notices, `(container, peer, over_limit)`.
    fn notices(&self) -> Vec<(String, String, bool)> {
        self.bus
            .current()
            .into_iter()
            .filter_map(|c| match c.reason {
                ConditionKind::PeerEditsWaiting { peer, over_limit } => {
                    Some((c.subject, peer, over_limit))
                }
                _ => None,
            })
            .collect()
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
        let theirs = tokio::time::timeout(BUDGET, async {
            if round.peer_dials {
                peer.dial(device.addr.clone(), &round.sent, round.end).await
            } else if round.end == End::Stall {
                tokio::select! {
                    dialed = device.dial(&peer, round.end) => {
                        anyhow::bail!("the dial ended while the peer stalls: {dialed:?}")
                    }
                    theirs = peer.accept(device.addr.clone(), &round.sent, round.end) => theirs,
                }
            } else {
                let (dialed, theirs) = tokio::join!(
                    device.dial(&peer, round.end),
                    peer.accept(device.addr.clone(), &round.sent, round.end)
                );
                dialed?;
                theirs
            }
        })
        .await
        .map_err(|_| TestCaseError::fail(format!("round {n} took over {BUDGET:?}")))?
        .map_err(broken)?;

        arrived.extend(round.sent.clone());
        // Counted at the import: the history can come before the round ends.
        if any_waits(&arrived) && !waited {
            expected_raises += 1;
        }
        if round.end == End::AfterAll {
            arrived.extend(0..PEER_EDITS);
            recorded = Some(PEER_EDITS);
        }
        let prefix = first_missing(&arrived);
        let round_waits = round.sent.end > prefix;
        if !round_waits {
            recorded = Some(recorded.map_or(round.sent.end, |old| old.max(round.sent.end)));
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
            .then(|| (ROOT_CONTAINER_ID.to_string(), peer.fingerprint(), false))
            .into_iter()
            .collect();
        // Read at once: the import tells, not the end of the round.
        prop_assert_eq!(device.notices(), expected, "the notices after round {}", n);
        let version = recorded.map(|end| {
            let mut vv = VersionVector::new();
            vv.insert(PEER, end as i32);
            vv
        });
        prop_assert_eq!(
            device.recorded().map_err(broken)?,
            version,
            "the recorded version of the peer after round {}",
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
    let mut raises = 0;
    while let Ok(change) = raised.try_recv() {
        if let ConditionChange::Raised(c) = change
            && matches!(c.reason, ConditionKind::PeerEditsWaiting { .. })
        {
            raises += 1;
        }
    }
    prop_assert_eq!(
        raises,
        expected_raises,
        "one notice per wait, not per round"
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
    let round = (any::<bool>(), 0..PEER_EDITS, end)
        .prop_flat_map(|(peer_dials, from, end)| {
            (
                Just(peer_dials),
                Just(from),
                from + 1..=PEER_EDITS,
                Just(end),
            )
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
        let mut raises = 0;
        while let Ok(change) = changes.try_recv() {
            raises += usize::from(matches!(change, ConditionChange::Raised(_)));
        }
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
