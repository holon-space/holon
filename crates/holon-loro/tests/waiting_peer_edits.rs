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
use holon_loro::iroh_sync_adapter::clear_waiting_notice;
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

    async fn dial(&self, addr: EndpointAddr, sent: &Range<usize>) -> Result<Vec<u8>> {
        let conn = self
            .endpoint
            .connect(addr, &make_alpn(ALPN_PREFIX, ROOT_CONTAINER_ID))
            .await?;
        initiator_enroll(&conn, &self.cap, ROOT_CONTAINER_ID).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        write_frame(&mut send, &Self::hello(sent)?).await?;
        let theirs = read_frame(&mut recv).await?;
        read_frame(&mut recv).await?;
        write_frame(&mut send, &self.delta(sent)?).await?;
        send.finish()?;
        recv.read_to_end(0).await.context("the acceptor's end")?;
        conn.close(0u32.into(), b"sync complete");
        Ok(theirs)
    }

    async fn accept(&self, sent: &Range<usize>) -> Result<Vec<u8>> {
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
    async fn dial(&self, peer: &HandPeer) -> Result<()> {
        let doc = self.doc.doc();
        let versions = self.store.peer_versions()?;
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
        match dialed {
            Ok(_) => clear_waiting_notice(&self.bus, ROOT_CONTAINER_ID, &doc)?,
            Err(e) => {
                anyhow::ensure!(
                    disclose_sync_refusal(&self.bus, ROOT_CONTAINER_ID, &e),
                    "the dial failed: {e:#}"
                );
            }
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

    /// The notices once they equal `expected`, or the ones that stand when the
    /// budget ends. The acceptor tells the user after the peer closed.
    async fn settled_notices(
        &self,
        expected: &[(String, String, bool)],
    ) -> Vec<(String, String, bool)> {
        let wait = async {
            loop {
                let mut subscription = self.bus.subscribe();
                if self.notices() == expected {
                    return;
                }
                let _ = subscription.changes.recv().await;
            }
        };
        let _ = tokio::time::timeout(BUDGET, wait).await;
        self.notices()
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
    let last = Round {
        peer_dials: true,
        sent: 0..PEER_EDITS,
    };
    for (n, round) in rounds.iter().chain([&last]).enumerate() {
        let theirs = tokio::time::timeout(BUDGET, async {
            if round.peer_dials {
                peer.dial(device.addr.clone(), &round.sent).await
            } else {
                let (dialed, theirs) = tokio::join!(device.dial(&peer), peer.accept(&round.sent));
                dialed?;
                theirs
            }
        })
        .await
        .map_err(|_| TestCaseError::fail(format!("round {n} took over {BUDGET:?}")))?
        .map_err(broken)?;

        arrived.extend(round.sent.clone());
        let prefix = (0..PEER_EDITS)
            .find(|n| !arrived.contains(n))
            .unwrap_or(PEER_EDITS);
        let round_waits = round.sent.end > prefix;
        if !round_waits {
            recorded = Some(recorded.map_or(round.sent.end, |old| old.max(round.sent.end)));
        }
        let waits = arrived.last().is_some_and(|last| *last >= prefix);
        if waits && !waited {
            expected_raises += 1;
        }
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
        prop_assert_eq!(
            device.settled_notices(&expected).await,
            expected,
            "the notices after round {}",
            n
        );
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
    let round = |peer_dials, sent| Round { peer_dials, sent };
    vec![
        vec![round(true, 2..4)],
        vec![round(false, 2..4)],
        // The peer repeats its fault, from either side.
        vec![round(true, 2..4), round(true, 2..4), round(false, 2..4)],
        // The history comes in two parts; the first does not end the wait.
        vec![round(true, 2..4), round(false, 0..1), round(false, 1..2)],
        // An honest round before the fault: its version stays recorded.
        vec![round(false, 0..1), round(false, 2..4)],
    ]
}

fn rounds() -> impl Strategy<Value = Vec<Round>> {
    let round = (any::<bool>(), 0..PEER_EDITS)
        .prop_flat_map(|(peer_dials, from)| (Just(peer_dials), Just(from), from + 1..=PEER_EDITS))
        .prop_map(|(peer_dials, from, to)| Round {
            peer_dials,
            sent: from..to,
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
