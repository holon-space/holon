//! One iroh endpoint per device serves every share.
//!
//! The state-machine property drives a real `IrohAdvertiser` against two rig
//! peers on loopback. Hold points (`iroh_advertiser::holds`) force the orders
//! of two operations that a race would rarely produce.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use holon_api::sharing::Capabilities;
use iroh::TransportAddr;
use iroh::endpoint::Connection;
use iroh::endpoint::ConnectionError;
use loro::LoroDoc;
use loro::VersionVector;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use serial_test::serial;

use crate::iroh_advertiser::DialStopped;
use crate::iroh_advertiser::EndpointAddr;
use crate::iroh_advertiser::EndpointStopped;
use crate::iroh_advertiser::IrohAdvertiser;
use crate::iroh_advertiser::OnPeerConnected;
use crate::iroh_advertiser::SHARE_STOPPED_CODE;
use crate::iroh_advertiser::SharedRoster;
use crate::iroh_advertiser::holds::Hold;
use crate::iroh_advertiser::holds::HoldPoint;
use crate::iroh_advertiser::holds::arm_import;
use crate::iroh_sync_adapter::create_endpoint;
use crate::iroh_sync_adapter::make_alpn;
use crate::iroh_sync_adapter::sync_on_connection_enrolled;
use crate::share_enrollment::CapabilitySecret;
use crate::share_enrollment::Challenge;
use crate::share_enrollment::ENROLLMENT_FAILED_CODE;
use crate::share_enrollment::ENROLLMENT_REFUSED_CODE;
use crate::share_enrollment::EnrollmentProofMsg;
use crate::share_enrollment::ExpiryTime;
use crate::share_enrollment::PeerFingerprint;
use crate::share_enrollment::ShareRoster;
use crate::share_enrollment::initiator_enroll;

const SHARES: usize = 3;
const PEERS: usize = 2;
/// A side of an overlap or a step that does not end within this hangs.
const BOUND: Duration = Duration::from_secs(20);
/// iroh drops an idle path after 15 s, so a stop must win well before that.
const STOP_BOUND: Duration = Duration::from_secs(5);
/// Scheduler turns that let every spawned task of a current-thread runtime
/// run until it waits.
const SETTLE_TURNS: usize = 32;

fn share_id(s: usize) -> String {
    format!("share-{s}")
}

fn roster(id: &str, cap: &CapabilitySecret) -> SharedRoster {
    Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
        id.to_string(),
        cap.clone(),
        ExpiryTime(chrono::Utc::now().timestamp() + 3600),
        4,
    )))
}

fn rw() -> Capabilities {
    Capabilities::read_write()
}

fn edit(doc: &LoroDoc, key: &str) {
    doc.get_map("m").insert(key, key).expect("map insert");
    doc.commit();
}

fn has(doc: &LoroDoc, key: &str) -> bool {
    doc.get_map("m").get(key).is_some()
}

fn ipv4_ports(addr: &EndpointAddr) -> BTreeSet<u16> {
    addr.addrs
        .iter()
        .filter_map(|t| match t {
            TransportAddr::Ip(sa) if sa.is_ipv4() => Some(sa.port()),
            _ => None,
        })
        .collect()
}

fn ipv4_port(addr: &EndpointAddr) -> u16 {
    let ports = ipv4_ports(addr);
    assert_eq!(ports.len(), 1, "one IPv4 port expected: {ports:?}");
    *ports.first().expect("one port")
}

fn fingerprint(key: &iroh::SecretKey) -> PeerFingerprint {
    PeerFingerprint::from_bytes(*key.public().as_bytes())
}

async fn bounded<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(BOUND, work)
        .await
        .unwrap_or_else(|_| panic!("deadlock in {what}"))
}

async fn within<T>(limit: Duration, what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(limit, work)
        .await
        .unwrap_or_else(|_| panic!("{what} did not end within {limit:?}"))
}

/// Polls a condition that must become true; a timeout is a failure.
async fn eventually(what: &str, cond: impl Fn() -> bool) {
    bounded(what, async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

async fn settle() {
    for _ in 0..SETTLE_TURNS {
        tokio::task::yield_now().await;
    }
}

/// Releases a drop held at `DropWaiting` while an import of its share is held
/// and a start runs. With another share served, the start is Ok before the
/// release; with none, it waits for the close, which comes after the import.
async fn release_drop_with_start(
    waiting: Arc<HoldPoint>,
    import: Arc<HoldPoint>,
    dropping: &tokio::task::JoinHandle<Result<()>>,
    starting: tokio::task::JoinHandle<Result<EndpointAddr>>,
    other_served: bool,
) -> EndpointAddr {
    async fn started(starting: tokio::task::JoinHandle<Result<EndpointAddr>>) -> EndpointAddr {
        bounded("start", starting)
            .await
            .expect("start task")
            .unwrap_or_else(|e| panic!("start: {e:#}"))
    }
    let (early, late) = if other_served {
        (Some(started(starting).await), None)
    } else {
        settle().await;
        (None, Some(starting))
    };
    waiting.release();
    settle().await;
    assert!(
        !dropping.is_finished(),
        "I5: the drop returned while an import of the share was held"
    );
    import.release();
    match (early, late) {
        (Some(addr), None) => addr,
        (None, Some(starting)) => started(starting).await,
        _ => unreachable!("exactly one of the start results"),
    }
}

fn closed_with(e: &ConnectionError, code: u32) -> bool {
    matches!(e, ConnectionError::ApplicationClosed(frame) if frame.error_code == code.into())
}

async fn read_frame(recv: &mut iroh::endpoint::RecvStream) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    recv.read_exact(&mut len).await?;
    let mut data = vec![0u8; u32::from_be_bytes(len) as usize];
    recv.read_exact(&mut data).await?;
    Ok(data)
}

async fn write_frame(send: &mut iroh::endpoint::SendStream, data: &[u8]) -> Result<()> {
    send.write_all(&(data.len() as u32).to_be_bytes()).await?;
    send.write_all(data).await?;
    Ok(())
}

#[derive(Debug)]
enum Verdict {
    Admitted,
    Refused {
        closed: ConnectionError,
        error: String,
    },
}

/// What a rig peer presents when it dials a share of the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cap {
    Own,
    /// The capability of another share of the device, proved for this one.
    OtherShare,
    /// This share's capability, proved for another share's id.
    WrongTree,
    /// This share's capability id with a proof made by another share's secret.
    MixedProof,
    /// The capability of another share of the device, proved for that share's
    /// id.
    ForeignProof,
    Random,
}

#[derive(Clone, Copy, Debug)]
enum During {
    Handshake,
    Import,
    Sync,
    OutboundDial,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopBy {
    Caller,
    DropShare,
    CloseAll,
}

#[derive(Clone, Copy, Debug)]
enum Pair {
    StartStart(usize, usize),
    StartFailsStart(usize, usize),
    StartCloseAll(usize),
    DropLastStart(usize, usize),
    DropLastDialUnserved(usize, usize),
    DropDrop(usize),
    DropImportHeldStart(usize, usize),
    CloseAllCloseAll,
    DropStartSame(usize),
    DialUnservedStart(usize, usize),
}

#[derive(Clone, Debug)]
enum Op {
    Start(usize),
    Drop(usize),
    CloseAll,
    NewLife {
        port_taken: bool,
    },
    PeerDial {
        peer: usize,
        share: usize,
        cap: Cap,
    },
    Dial {
        share: usize,
        peer: usize,
    },
    CloseWindow {
        share: usize,
        at_peer: Option<usize>,
    },
    Revoke {
        share: usize,
        peer: usize,
    },
    ForeignAlpn {
        peer: usize,
    },
    RawFrame {
        peer: usize,
        share: usize,
    },
    SyncLegFails {
        peer: usize,
        share: usize,
    },
    DropDuring {
        share: usize,
        at: During,
    },
    KeepOther {
        held: usize,
        other: usize,
    },
    PanicInTask {
        share: usize,
        by_close_all: bool,
    },
    StartBindFails(usize),
    DialNoHandshake {
        share: usize,
        by: StopBy,
    },
    DialTimesOut(usize),
    AbortedDrop(usize),
    TwoUnserved(usize, usize),
    Overlap(Pair),
    BeforeCloseThenBind {
        by_close_all: bool,
        dial: bool,
    },
    GateHeld,
    CloseDuringBind {
        dial: bool,
    },
}

struct Share {
    id: String,
    doc: Arc<LoroDoc>,
    roster: SharedRoster,
    cap: CapabilitySecret,
}

struct Peer {
    adv: IrohAdvertiser,
    docs: Vec<Arc<LoroDoc>>,
    rosters: Vec<SharedRoster>,
    caps: Vec<CapabilitySecret>,
    connected: Arc<AtomicUsize>,
}

impl Peer {
    async fn new(p: usize) -> Result<Self> {
        let key = iroh::SecretKey::generate();
        let adv = IrohAdvertiser::new_with_key(key.clone());
        let connected = Arc::new(AtomicUsize::new(0));
        let (mut docs, mut rosters, mut caps) = (Vec::new(), Vec::new(), Vec::new());
        for s in 0..SHARES {
            let id = share_id(s);
            let doc = Arc::new(LoroDoc::new());
            edit(&doc, &format!("marker-peer{p}-{s}"));
            let cap = CapabilitySecret::generate();
            let r = roster(&id, &cap);
            let count = connected.clone();
            let on_connected: OnPeerConnected = Arc::new(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
            });
            adv.start_share_gated(
                id,
                doc.clone(),
                r.clone(),
                rw(),
                Some(on_connected),
                None,
                None,
            )
            .await?;
            docs.push(doc);
            rosters.push(r);
            caps.push(cap);
        }
        Ok(Self {
            adv,
            docs,
            rosters,
            caps,
            connected,
        })
    }

    fn addr(&self) -> EndpointAddr {
        self.adv.endpoint_addr().expect("a rig peer stays bound")
    }
}

#[derive(Default)]
struct Model {
    served: BTreeSet<usize>,
    stopped: bool,
    stored_port: Option<u16>,
    /// A socket of another program on the stored port, until the next bind.
    taken: Option<std::net::UdpSocket>,
    dev_window_closed: [bool; SHARES],
    /// The rig peer is pinned in the device roster of the share.
    enrolled: [[bool; SHARES]; PEERS],
    peer_window_closed: [[bool; SHARES]; PEERS],
    /// The device is pinned in the rig peer's roster of the share.
    pinned_at_peer: [[bool; SHARES]; PEERS],
    revoked: [[bool; SHARES]; PEERS],
    /// The last close reported a task panic; `closed()` repeats it until a
    /// bind.
    close_panicked: bool,
}

type Counts = Arc<Mutex<BTreeMap<String, usize>>>;

struct Rig {
    key: iroh::SecretKey,
    dev: IrohAdvertiser,
    shares: Vec<Share>,
    peers: Vec<Peer>,
    m: Model,
    edits: usize,
    counts: Counts,
}

impl Rig {
    async fn new(counts: Counts) -> Result<Self> {
        let key = iroh::SecretKey::generate();
        let shares = (0..SHARES)
            .map(|s| {
                let id = share_id(s);
                let doc = Arc::new(LoroDoc::new());
                edit(&doc, &format!("marker-dev-{s}"));
                let cap = CapabilitySecret::generate();
                Share {
                    roster: roster(&id, &cap),
                    id,
                    doc,
                    cap,
                }
            })
            .collect();
        let (p0, p1) = tokio::join!(Peer::new(0), Peer::new(1));
        Ok(Self {
            dev: IrohAdvertiser::new_with_key(key.clone()),
            key,
            shares,
            peers: vec![p0?, p1?],
            m: Model::default(),
            edits: 0,
            counts,
        })
    }

    fn count(&self, kind: impl Into<String>) {
        *self.counts.lock().unwrap().entry(kind.into()).or_default() += 1;
    }

    fn fresh_key(&mut self, side: &str) -> String {
        self.edits += 1;
        format!("{side}-{}", self.edits)
    }

    fn dev_admits(&self, s: usize, p: usize, cap: Cap) -> bool {
        self.m.enrolled[p][s] || (cap == Cap::Own && !self.m.dev_window_closed[s])
    }

    fn peer_admits(&self, s: usize, p: usize) -> bool {
        !self.m.revoked[p][s] && (self.m.pinned_at_peer[p][s] || !self.m.peer_window_closed[p][s])
    }

    async fn dev_roster(&self, s: usize) -> Vec<PeerFingerprint> {
        self.shares[s].roster.lock().await.enrolled_peers().to_vec()
    }

    async fn peer_roster(&self, p: usize, s: usize) -> Vec<PeerFingerprint> {
        self.peers[p].rosters[s]
            .lock()
            .await
            .enrolled_peers()
            .to_vec()
    }

    fn dev_addr(&self) -> EndpointAddr {
        self.dev
            .endpoint_addr()
            .expect("the device endpoint is bound")
    }

    /// Checks a start or bind result against the stored port and records it.
    fn bound(&mut self, addr: &EndpointAddr, fresh: bool) {
        assert_eq!(
            addr.id,
            self.key.public(),
            "the device endpoint answers under another key"
        );
        self.m.close_panicked &= !fresh;
        let port = ipv4_port(addr);
        if !fresh {
            assert_eq!(
                Some(port),
                self.m.stored_port,
                "a share answers on another port than the bound endpoint"
            );
            return;
        }
        match (self.m.taken.take(), self.m.stored_port) {
            (Some(_), Some(stored)) => {
                assert_ne!(port, stored, "bound a port another program holds");
                self.m.stored_port = Some(port);
            }
            (None, Some(stored)) => assert_eq!(
                port, stored,
                "the endpoint did not bind the stored port, so an old endpoint still held it"
            ),
            (_, None) => self.m.stored_port = Some(port),
        }
    }

    async fn start_raw(
        &self,
        s: usize,
        on_connected: Option<OnPeerConnected>,
    ) -> Result<EndpointAddr> {
        let share = &self.shares[s];
        self.dev
            .start_share_gated(
                share.id.clone(),
                share.doc.clone(),
                share.roster.clone(),
                rw(),
                on_connected,
                self.m.stored_port,
                None,
            )
            .await
    }

    async fn start_with(&mut self, s: usize, on_connected: Option<OnPeerConnected>) {
        let fresh = self.m.served.is_empty();
        let result = bounded("start", self.start_raw(s, on_connected)).await;
        if self.m.served.contains(&s) {
            let e = result.expect_err("a second start of a served share");
            assert!(
                format!("{e:#}").contains("already being advertised"),
                "{e:#}"
            );
            self.count("Start/refused");
            return;
        }
        let addr = result.unwrap_or_else(|e| panic!("start of {s} failed: {e:#}"));
        self.bound(&addr, fresh);
        self.m.served.insert(s);
        self.m.stopped = false;
    }

    async fn start(&mut self, s: usize) {
        self.start_with(s, None).await;
    }

    async fn drop_share(&mut self, s: usize) {
        let held = BlockingHeld::take().await;
        let result = bounded("drop", self.dev.drop_share(&self.shares[s].id)).await;
        self.port_free_when_unbound("a drop");
        held.release().await;
        if self.m.served.remove(&s) {
            result.unwrap_or_else(|e| panic!("drop of {s} failed: {e:#}"));
        } else {
            let e = result.expect_err("a drop of a share that is not served");
            assert!(format!("{e:#}").contains("no active share"), "{e:#}");
        }
    }

    async fn close_all(&mut self) {
        let held = BlockingHeld::take().await;
        bounded("close_all", self.dev.close_all())
            .await
            .unwrap_or_else(|e| panic!("close_all failed: {e:#}"));
        self.port_free_when_unbound("close_all");
        held.release().await;
        self.m.served.clear();
        self.m.stopped = true;
    }

    /// Serves exactly `s`.
    async fn only(&mut self, s: usize) {
        for t in self.m.served.clone() {
            if t != s {
                self.drop_share(t).await;
            }
        }
        if !self.m.served.contains(&s) {
            self.start(s).await;
        }
    }

    async fn serve_nothing(&mut self) {
        for t in self.m.served.clone() {
            self.drop_share(t).await;
        }
    }

    /// I1, I6 and the served set.
    async fn check(&self) {
        for s in 0..SHARES {
            assert_eq!(
                self.dev.is_active(&self.shares[s].id).await,
                self.m.served.contains(&s),
                "share {s} served state differs from the model"
            );
        }
        match self.dev.endpoint_addr() {
            Some(addr) => {
                assert!(
                    !self.m.served.is_empty(),
                    "the endpoint is bound with nothing served and no dial running"
                );
                assert_eq!(addr.id, self.key.public(), "endpoint under another key");
                assert_eq!(Some(ipv4_port(&addr)), self.m.stored_port, "endpoint port");
            }
            None => {
                assert!(self.m.served.is_empty(), "shares served but no endpoint");
                let closed = bounded("endpoint close", self.dev.closed()).await;
                if self.m.close_panicked {
                    let e = closed.expect_err("the close keeps its panic");
                    assert!(format!("{e:#}").contains("planted panic"), "{e:#}");
                } else {
                    closed.unwrap_or_else(|e| panic!("{e:#}"));
                }
                self.port_free_when_unbound("the check");
            }
        }
    }

    /// I6: with nothing bound, the stored port is free.
    fn port_free_when_unbound(&self, after: &str) {
        if self.dev.endpoint_addr().is_some() {
            return;
        }
        if let (Some(port), None) = (self.m.stored_port, &self.m.taken) {
            std::net::UdpSocket::bind(("0.0.0.0", port)).unwrap_or_else(|e| {
                panic!("port {port} stays taken after {after} with nothing bound: {e}")
            });
            self.count(format!("I6/after {after}"));
        }
    }

    fn dev_dial(
        &self,
        s: usize,
        peer: EndpointAddr,
    ) -> impl Future<Output = Result<Verdict>> + Send + 'static {
        let p = self
            .peers
            .iter()
            .position(|q| q.adv.endpoint_addr().map(|a| a.id) == Some(peer.id));
        let cap = p.map_or_else(CapabilitySecret::generate, |p| {
            self.peers[p].caps[s].clone()
        });
        let doc = self.shares[s].doc.clone();
        let id = self.shares[s].id.clone();
        let dev = self.dev.clone();
        let port = self.m.stored_port;
        async move {
            dev.dial(
                &id.clone(),
                peer,
                port,
                move |conn: Connection| async move {
                    Ok(
                        match sync_on_connection_enrolled(conn.clone(), &doc, &cap, &id, rw(), None)
                            .await
                        {
                            Ok(_) => Verdict::Admitted,
                            Err(e) => Verdict::Refused {
                                closed: conn.closed().await,
                                error: format!("{e:#}"),
                            },
                        },
                    )
                },
            )
            .await
        }
    }

    fn peer_dial(
        &self,
        p: usize,
        s: usize,
        cap: Cap,
    ) -> impl Future<Output = Result<Verdict>> + Send + 'static {
        let other = (s + 1) % SHARES;
        let (present, proof_id) = match cap {
            Cap::Own | Cap::MixedProof => (self.shares[s].cap.clone(), share_id(s)),
            Cap::OtherShare => (self.shares[other].cap.clone(), share_id(s)),
            Cap::WrongTree => (self.shares[s].cap.clone(), share_id(other)),
            Cap::ForeignProof => (self.shares[other].cap.clone(), share_id(other)),
            Cap::Random => (CapabilitySecret::generate(), share_id(s)),
        };
        let forger = self.shares[other].cap.clone();
        let doc = self.peers[p].docs[s].clone();
        let id = share_id(s);
        let adv = self.peers[p].adv.clone();
        let to = self.dev_addr();
        async move {
            adv.dial(&id.clone(), to, None, move |conn: Connection| async move {
                let result = if cap == Cap::MixedProof {
                    mixed_proof(&conn, &present, &forger, &id).await
                } else {
                    sync_on_connection_enrolled(conn.clone(), &doc, &present, &proof_id, rw(), None)
                        .await
                        .map(drop)
                };
                Ok(match result {
                    Ok(()) => Verdict::Admitted,
                    Err(e) => Verdict::Refused {
                        closed: conn.closed().await,
                        error: format!("{e:#}"),
                    },
                })
            })
            .await
        }
    }

    async fn run(&mut self, op: &Op) {
        match *op {
            Op::Start(s) => {
                self.count("Start");
                self.start(s).await;
            }
            Op::Drop(s) => {
                self.count("Drop");
                self.drop_share(s).await;
            }
            Op::CloseAll => {
                self.count("CloseAll");
                self.close_all().await;
            }
            Op::NewLife { port_taken } => self.new_life(port_taken).await,
            Op::PeerDial { peer, share, cap } => self.peer_dial_op(peer, share, cap).await,
            Op::Dial { share, peer } => self.dial_op(share, peer).await,
            Op::CloseWindow { share, at_peer } => {
                let now = chrono::Utc::now().timestamp();
                match at_peer {
                    None => {
                        self.count("CloseWindow/device");
                        self.shares[share].roster.lock().await.close_enrollment(now);
                        self.m.dev_window_closed[share] = true;
                    }
                    Some(p) => {
                        self.count("CloseWindow/peer");
                        self.peers[p].rosters[share]
                            .lock()
                            .await
                            .close_enrollment(now);
                        self.m.peer_window_closed[p][share] = true;
                    }
                }
            }
            Op::Revoke { share, peer } => {
                self.count("Revoke");
                let fp = fingerprint(&self.key);
                let mut r = self.peers[peer].rosters[share].lock().await;
                r.revoke(&fp);
                r.close_enrollment(chrono::Utc::now().timestamp());
                drop(r);
                self.m.revoked[peer][share] = true;
                self.m.peer_window_closed[peer][share] = true;
                self.m.pinned_at_peer[peer][share] = false;
            }
            Op::ForeignAlpn { peer } => self.foreign_alpn(peer).await,
            Op::RawFrame { peer, share } => self.raw_frame(peer, share).await,
            Op::SyncLegFails { peer, share } => self.sync_leg_fails(peer, share).await,
            Op::DropDuring { share, at } => self.drop_during(share, at).await,
            Op::KeepOther { held, other } => self.keep_other(held, other).await,
            Op::PanicInTask {
                share,
                by_close_all,
            } => self.panic_in_task(share, by_close_all).await,
            Op::StartBindFails(s) => self.start_bind_fails(s).await,
            Op::DialNoHandshake { share, by } => self.dial_no_handshake(share, by).await,
            Op::DialTimesOut(s) => self.dial_times_out(s).await,
            Op::AbortedDrop(s) => self.aborted_drop(s).await,
            Op::TwoUnserved(a, b) => self.two_unserved(a, b).await,
            Op::Overlap(pair) => Box::pin(self.overlap(pair)).await,
            Op::BeforeCloseThenBind { by_close_all, dial } => {
                self.before_close_then_bind(by_close_all, dial).await
            }
            Op::GateHeld => self.gate_held().await,
            Op::CloseDuringBind { dial } => self.close_during_bind(dial).await,
        }
        self.check().await;
    }

    async fn new_life(&mut self, port_taken: bool) {
        self.count(format!("NewLife/taken={port_taken}"));
        self.close_all().await;
        self.dev = IrohAdvertiser::new_with_key(self.key.clone());
        self.m.stopped = false;
        self.m.close_panicked = false;
        if port_taken && let Some(port) = self.m.stored_port {
            self.m.taken = Some(
                std::net::UdpSocket::bind(("0.0.0.0", port))
                    .expect("the stored port is free after the stop"),
            );
        }
    }

    /// I2 for an admitted dial, I3 for a refused one.
    async fn peer_dial_op(&mut self, p: usize, s: usize, cap: Cap) {
        if self.m.served.is_empty() {
            return;
        }
        let served = self.m.served.contains(&s);
        let admitted = served && self.dev_admits(s, p, cap);
        let enrolled_at_other = self.m.enrolled[p][(s + 1) % SHARES];
        self.count(format!(
            "PeerDial/{cap:?}/served={served}/admitted={admitted}/enrolled_at_other={enrolled_at_other}"
        ));
        let k_peer = self.fresh_key("peer");
        let k_dev = self.fresh_key("dev");
        edit(&self.peers[p].docs[s], &k_peer);
        edit(&self.shares[s].doc, &k_dev);
        let roster_before = self.dev_roster(s).await;
        let dev_vv = self.shares[s].doc.oplog_vv();
        let peer_vv = self.peers[p].docs[s].oplog_vv();
        let result = bounded("peer dial", self.peer_dial(p, s, cap)).await;
        if !served {
            result.expect_err("a dial for a share the device does not serve connects");
            self.assert_untouched(p, s, &roster_before, &dev_vv, &peer_vv)
                .await;
            return;
        }
        match result.unwrap_or_else(|e| panic!("peer dial {p}->{s} failed: {e:#}")) {
            Verdict::Admitted => {
                assert!(admitted, "{cap:?} of peer {p} admitted to share {s}");
                if cap == Cap::MixedProof {
                    return;
                }
                let dev_doc = self.shares[s].doc.clone();
                eventually("the device imports an admitted peer's edit", || {
                    has(&dev_doc, &k_peer)
                })
                .await;
                let peer_doc = &self.peers[p].docs[s];
                assert!(
                    has(peer_doc, &k_dev),
                    "the admitted peer lacks the device edit"
                );
                assert!(
                    has(peer_doc, &format!("marker-dev-{s}")),
                    "the admitted peer lacks the share marker"
                );
                self.count("I3/positive-control");
                self.m.enrolled[p][s] = true;
            }
            Verdict::Refused { closed, error } => {
                assert!(
                    !admitted,
                    "own capability of peer {p} refused at share {s}: {error} {closed:?}"
                );
                assert!(
                    closed_with(&closed, ENROLLMENT_REFUSED_CODE),
                    "a refusal closes with the refused code: {closed:?} {error}"
                );
                self.assert_untouched(p, s, &roster_before, &dev_vv, &peer_vv)
                    .await;
            }
        }
    }

    async fn assert_untouched(
        &self,
        p: usize,
        s: usize,
        roster_before: &[PeerFingerprint],
        dev_vv: &VersionVector,
        peer_vv: &VersionVector,
    ) {
        assert_eq!(
            self.dev_roster(s).await,
            roster_before,
            "a refused peer changed the roster of share {s}"
        );
        assert_eq!(
            &self.shares[s].doc.oplog_vv(),
            dev_vv,
            "a refused peer changed share {s}"
        );
        assert_eq!(
            &self.peers[p].docs[s].oplog_vv(),
            peer_vv,
            "a refused peer received ops of share {s}"
        );
    }

    async fn dial_op(&mut self, s: usize, p: usize) {
        let served = self.m.served.contains(&s);
        let admitted = self.peer_admits(s, p);
        let stopped = self.m.stopped;
        self.count(format!(
            "Dial/served={served}/stopped={stopped}/admitted={admitted}"
        ));
        let k_dev = self.fresh_key("dev");
        let k_peer = self.fresh_key("peer");
        edit(&self.shares[s].doc, &k_dev);
        edit(&self.peers[p].docs[s], &k_peer);
        let peer_roster = self.peer_roster(p, s).await;
        let peer_vv = self.peers[p].docs[s].oplog_vv();
        let connected = self.peers[p].connected.load(Ordering::SeqCst);
        let result = bounded("dial", self.dev_dial(s, self.peers[p].addr())).await;
        if stopped {
            let e = result.expect_err("a dial after close_all");
            assert!(
                e.downcast_ref::<EndpointStopped>().is_some(),
                "a dial after close_all fails with another error: {e:#}"
            );
            assert_eq!(self.peer_roster(p, s).await, peer_roster);
            assert_eq!(
                self.peers[p].docs[s].oplog_vv(),
                peer_vv,
                "a stopped dial reached the peer"
            );
            assert_eq!(
                self.peers[p].connected.load(Ordering::SeqCst),
                connected,
                "a stopped dial reached the peer"
            );
            return;
        }
        let verdict = result.unwrap_or_else(|e| panic!("dial {s}->{p} failed: {e:#}"));
        let dev_fp = fingerprint(&self.key);
        match verdict {
            Verdict::Admitted => {
                assert!(admitted, "a revoked device was admitted by peer {p}");
                let after = self.peer_roster(p, s).await;
                assert!(
                    after.contains(&dev_fp),
                    "the peer pinned another key than the device key: {after:?}"
                );
                if self.m.pinned_at_peer[p][s] {
                    assert_eq!(
                        after, peer_roster,
                        "a repeated dial changed the peer roster"
                    );
                }
                assert!(
                    has(&self.shares[s].doc, &k_peer),
                    "the dial imported nothing"
                );
                let peer_doc = self.peers[p].docs[s].clone();
                eventually("the peer imports the device edit", || {
                    has(&peer_doc, &k_dev)
                })
                .await;
                self.m.pinned_at_peer[p][s] = true;
            }
            Verdict::Refused { closed, error } => {
                assert!(
                    !admitted,
                    "peer {p} refused the device for share {s}: {error}"
                );
                assert!(
                    closed_with(&closed, ENROLLMENT_REFUSED_CODE),
                    "a refusal closes with the refused code: {closed:?} {error}"
                );
                assert_eq!(
                    self.peers[p].docs[s].oplog_vv(),
                    peer_vv,
                    "a refused dial reached the peer doc"
                );
            }
        }
    }

    async fn foreign_alpn(&mut self, p: usize) {
        if self.m.served.is_empty() {
            return;
        }
        self.count("ForeignAlpn");
        let mut rosters = Vec::new();
        for s in 0..SHARES {
            rosters.push((self.dev_roster(s).await, self.shares[s].doc.oplog_vv()));
        }
        let result = bounded(
            "foreign alpn",
            self.peers[p]
                .adv
                .dial("no-such-share", self.dev_addr(), None, |_| async { Ok(()) }),
        )
        .await;
        result.expect_err("a dial for an unknown ALPN connected");
        for (s, (roster, vv)) in rosters.iter().enumerate() {
            assert_eq!(&self.dev_roster(s).await, roster);
            assert_eq!(&self.shares[s].doc.oplog_vv(), vv);
        }
    }

    async fn raw_frame(&mut self, p: usize, s: usize) {
        if !self.m.served.contains(&s) {
            return;
        }
        self.count("RawFrame");
        let roster_before = self.dev_roster(s).await;
        let dev_vv = self.shares[s].doc.oplog_vv();
        let peer_vv = self.peers[p].docs[s].oplog_vv();
        let frame = self.peers[p].docs[s]
            .export(loro::ExportMode::all_updates())
            .expect("export");
        assert_ne!(frame.len(), 64, "the raw frame must not look like a proof");
        let closed = bounded(
            "raw frame",
            self.peers[p].adv.dial(
                &share_id(s),
                self.dev_addr(),
                None,
                move |conn| async move {
                    let (mut send, mut recv) = conn.accept_bi().await?;
                    read_frame(&mut recv).await?;
                    write_frame(&mut send, &frame).await?;
                    Ok(conn.closed().await)
                },
            ),
        )
        .await
        .unwrap_or_else(|e| panic!("raw frame dial failed: {e:#}"));
        assert!(
            closed_with(&closed, ENROLLMENT_FAILED_CODE),
            "a sync frame in place of the proof closes with the failed code: {closed:?}"
        );
        self.assert_untouched(p, s, &roster_before, &dev_vv, &peer_vv)
            .await;
    }

    /// An admitted peer whose sync leg fails sees its connection close while
    /// the share stays served: no task end may leave a connection open.
    async fn sync_leg_fails(&mut self, p: usize, s: usize) {
        if !self.m.served.contains(&s) || !self.dev_admits(s, p, Cap::Own) {
            return;
        }
        self.count("SyncLegFails");
        let cap = self.shares[s].cap.clone();
        let id = share_id(s);
        let closed = within(
            STOP_BOUND,
            "the connection of a failed sync leg",
            self.peers[p]
                .adv
                .dial(&id.clone(), self.dev_addr(), None, move |conn| async move {
                    mixed_proof(&conn, &cap, &cap, &id).await?;
                    let (mut send, _recv) = conn.open_bi().await?;
                    write_frame(&mut send, b"holon-sync/2\n{").await?;
                    Ok(conn.closed().await)
                }),
        )
        .await
        .unwrap_or_else(|e| panic!("dial with a bad hello failed: {e:#}"));
        self.m.enrolled[p][s] = true;
        assert!(
            !closed_with(&closed, SHARE_STOPPED_CODE),
            "the share stopped although nobody stopped it: {closed:?}"
        );
        self.check().await;
    }

    fn admitted_peer(&self, s: usize) -> Option<usize> {
        (0..PEERS).find(|&p| self.dev_admits(s, p, Cap::Own))
    }

    async fn drop_during(&mut self, s: usize, at: During) {
        if !self.m.served.contains(&s) {
            return;
        }
        let Some(p) = self.admitted_peer(s) else {
            return;
        };
        self.count(format!("DropDuring/{at:?}"));
        match at {
            During::Handshake => {
                let hold = self.dev.holds().arm(Hold::Handshake);
                let held = tokio::spawn(self.peer_dial(p, s, Cap::Own));
                bounded("handshake hold", hold.reached()).await;
                let q = 1 - p;
                if self.dev_admits(s, q, Cap::Own) {
                    self.count("DropDuring/Handshake/second-peer");
                    let second = bounded(
                        "second peer while a handshake is held",
                        self.peer_dial(q, s, Cap::Own),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{e:#}"));
                    assert!(
                        matches!(second, Verdict::Admitted),
                        "a held handshake blocked another peer: {second:?}"
                    );
                    self.m.enrolled[q][s] = true;
                }
                let dev = self.dev.clone();
                let id = self.shares[s].id.clone();
                let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
                hold.release();
                bounded("drop with a held handshake", dropping)
                    .await
                    .expect("drop task")
                    .unwrap_or_else(|e| panic!("{e:#}"));
                self.m.served.remove(&s);
                let vv = self.shares[s].doc.oplog_vv();
                let late = bounded("held peer", held).await.expect("peer task");
                assert!(
                    !matches!(late, Ok(Verdict::Admitted)),
                    "a handshake released after the drop reached the share"
                );
                assert_eq!(self.shares[s].doc.oplog_vv(), vv, "I5");
            }
            During::Import => {
                let import = arm_import(&self.shares[s].doc);
                let k = self.fresh_key("peer");
                edit(&self.peers[p].docs[s], &k);
                let vv_before = self.shares[s].doc.oplog_vv();
                let held = tokio::spawn(self.peer_dial(p, s, Cap::Own));
                bounded("import hold", import.reached()).await;
                self.m.enrolled[p][s] = true;
                let waiting = self.dev.holds().arm(Hold::DropWaiting);
                let dev = self.dev.clone();
                let id = self.shares[s].id.clone();
                let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
                bounded("drop waits", waiting.reached()).await;
                waiting.release();
                settle().await;
                assert!(
                    !dropping.is_finished(),
                    "I5: the drop returned while an import of the share was held"
                );
                import.release();
                bounded("drop during import", dropping)
                    .await
                    .expect("drop task")
                    .unwrap_or_else(|e| panic!("{e:#}"));
                self.m.served.remove(&s);
                self.assert_quiet(s, "drop during import").await;
                let first = self.shares[s].doc.oplog_vv();
                assert_ne!(
                    first, vv_before,
                    "I5 positive control: the held import landed"
                );
                self.count("I5/positive-control");
                bounded("held peer", held).await.expect("peer task").ok();
                assert_eq!(
                    self.shares[s].doc.oplog_vv(),
                    first,
                    "I5: a write after the drop returned"
                );
            }
            During::Sync => {
                let (admitted_tx, admitted_rx) = tokio::sync::oneshot::channel();
                let cap = self.shares[s].cap.clone();
                let id = share_id(s);
                let (adv, to) = (self.peers[p].adv.clone(), self.dev_addr());
                let held = tokio::spawn(async move {
                    adv.dial(&share_id(s), to, None, move |conn| async move {
                        initiator_enroll(&conn, &cap, &id).await?;
                        admitted_tx.send(()).expect("the test waits");
                        Ok(conn.closed().await)
                    })
                    .await
                });
                bounded("enrollment", admitted_rx).await.expect("peer task");
                self.m.enrolled[p][s] = true;
                self.drop_share(s).await;
                self.assert_quiet(s, "drop during sync").await;
                let closed = bounded("silent peer", held)
                    .await
                    .expect("peer task")
                    .unwrap_or_else(|e| panic!("{e:#}"));
                assert!(
                    closed_with(&closed, SHARE_STOPPED_CODE),
                    "the drop closed the connection with another code: {closed:?}"
                );
            }
            During::OutboundDial => {
                let silent = SilentPeer::new(s).await;
                let dial = tokio::spawn(self.dev_dial(s, silent.addr()));
                let conn = bounded("silent accept", silent.accept()).await;
                self.drop_share(s).await;
                let result = within(STOP_BOUND, "the stopped outbound dial", dial)
                    .await
                    .expect("dial task");
                assert!(
                    !matches!(result, Ok(Verdict::Admitted)),
                    "an outbound dial outlived its share's drop"
                );
                let closed = bounded("silent close", conn.closed()).await;
                assert!(closed_with(&closed, SHARE_STOPPED_CODE), "{closed:?}");
            }
        }
    }

    /// No task of `s` holds its doc after its drop returned.
    async fn assert_quiet(&self, s: usize, what: &str) {
        assert_eq!(
            Arc::strong_count(&self.shares[s].doc),
            1,
            "{what}: a task of the share still holds its doc after the drop returned"
        );
    }

    /// I4: a connection of `held` survives a start or drop of `other`.
    async fn keep_other(&mut self, held: usize, other: usize) {
        if held == other || !self.m.served.contains(&held) {
            return;
        }
        let Some(p) = self.admitted_peer(held) else {
            return;
        };
        self.count("KeepOther");
        let import = arm_import(&self.shares[held].doc);
        let k = self.fresh_key("peer");
        edit(&self.peers[p].docs[held], &k);
        let dial = tokio::spawn(self.peer_dial(p, held, Cap::Own));
        bounded("import hold", import.reached()).await;
        self.m.enrolled[p][held] = true;
        if self.m.served.contains(&other) {
            self.drop_share(other).await;
        } else {
            self.start(other).await;
        }
        import.release();
        let verdict = bounded("held dial", dial)
            .await
            .expect("peer task")
            .unwrap_or_else(|e| panic!("I4: {e:#}"));
        assert!(matches!(verdict, Verdict::Admitted), "I4: {verdict:?}");
        assert!(
            has(&self.shares[held].doc, &k),
            "I4: the held import did not land"
        );
    }

    async fn panic_in_task(&mut self, s: usize, by_close_all: bool) {
        let Some(p) = self.admitted_peer(s) else {
            return;
        };
        self.count(format!("PanicInTask/close_all={by_close_all}"));
        if self.m.served.contains(&s) {
            self.drop_share(s).await;
        }
        let fired = Arc::new(tokio::sync::Notify::new());
        let fire = fired.clone();
        let on_connected: OnPeerConnected = Arc::new(move |_, _| {
            fire.notify_one();
            panic!("planted panic in a share task")
        });
        self.start_with(s, Some(on_connected)).await;
        let dial = tokio::spawn(self.peer_dial(p, s, Cap::Own));
        bounded("the planted panic", fired.notified()).await;
        self.m.enrolled[p][s] = true;
        let dialed = within(STOP_BOUND, "the dial into a panicked task", dial)
            .await
            .expect("peer task");
        assert!(
            !matches!(dialed, Ok(Verdict::Admitted)),
            "a peer synced with a task that panicked"
        );
        let result = if by_close_all {
            let r = bounded("close_all", self.dev.close_all()).await;
            self.m.served.clear();
            self.m.stopped = true;
            self.m.close_panicked = true;
            r
        } else {
            let r = bounded("drop", self.dev.drop_share(&self.shares[s].id)).await;
            self.m.served.remove(&s);
            r
        };
        let e = result.expect_err("a panic in a share task is returned");
        assert!(
            format!("{e:#}").contains("planted panic"),
            "the error does not name the panic: {e:#}"
        );
    }

    async fn start_bind_fails(&mut self, s: usize) {
        if !self.m.served.is_empty() {
            return;
        }
        self.count("StartBindFails");
        self.dev
            .holds()
            .fail_next_bind
            .store(true, Ordering::SeqCst);
        let e = bounded("failing start", self.start_raw(s, None))
            .await
            .expect_err("an injected bind failure");
        assert!(format!("{e:#}").contains("injected bind failure"), "{e:#}");
        self.check().await;
        self.start(s).await;
    }

    async fn dial_no_handshake(&mut self, s: usize, by: StopBy) {
        let served = self.m.served.contains(&s);
        let by = if by == StopBy::DropShare && !served {
            StopBy::Caller
        } else {
            by
        };
        if self.m.stopped {
            return;
        }
        self.count(format!("DialNoHandshake/served={served}/{by:?}"));
        let hole = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("bind a socket that never answers");
        let addr = EndpointAddr {
            id: iroh::SecretKey::generate().public(),
            addrs: [TransportAddr::Ip(hole.local_addr().expect("addr"))]
                .into_iter()
                .collect(),
        };
        let dial = tokio::spawn(self.dev_dial(s, addr));
        let mut buf = [0u8; 2048];
        bounded("first packet", hole.recv_from(&mut buf))
            .await
            .expect("recv");
        match by {
            StopBy::Caller => {
                dial.abort();
                bounded("aborted caller", dial).await.expect_err("aborted");
                if self.m.served.is_empty() {
                    let dev = self.dev.clone();
                    within(STOP_BOUND, "the unserved dial ends", async {
                        while dev.endpoint_addr().is_some() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await;
                }
            }
            StopBy::DropShare | StopBy::CloseAll => {
                let started = Instant::now();
                if by == StopBy::DropShare {
                    self.drop_share(s).await;
                } else {
                    self.close_all().await;
                }
                let result = within(STOP_BOUND, "the stopped dial", dial)
                    .await
                    .expect("dial task");
                assert!(
                    started.elapsed() < STOP_BOUND,
                    "the stop took {:?}",
                    started.elapsed()
                );
                let e = result.expect_err("a stopped dial");
                assert!(
                    e.downcast_ref::<DialStopped>().is_some(),
                    "a stopped dial fails with another error: {e:#}"
                );
            }
        }
    }

    async fn dial_times_out(&mut self, s: usize) {
        if self.m.stopped {
            return;
        }
        let served = self.m.served.contains(&s);
        self.count(format!("DialTimesOut/served={served}"));
        let silent = SilentPeer::new(s).await;
        let dial = tokio::spawn(self.dev_dial(s, silent.addr()));
        let conn = bounded("silent accept", silent.accept()).await;
        dial.abort();
        bounded("aborted caller", dial).await.expect_err("aborted");
        let closed = within(STOP_BOUND, "the dropped dial closes", conn.closed()).await;
        assert!(closed_with(&closed, SHARE_STOPPED_CODE), "{closed:?}");
        if served {
            self.drop_share(s).await;
            self.check().await;
            self.start(s).await;
        } else {
            if self.m.served.is_empty() {
                let dev = self.dev.clone();
                eventually("the unserved dial ends", move || {
                    dev.endpoint_addr().is_none()
                })
                .await;
            }
            self.check().await;
            self.start(s).await;
            self.drop_share(s).await;
        }
    }

    async fn aborted_drop(&mut self, s: usize) {
        self.count("AbortedDrop");
        self.only(s).await;
        let hold = self.dev.holds().arm(Hold::BeforeClose);
        let dev = self.dev.clone();
        let id = self.shares[s].id.clone();
        let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
        bounded("before close", hold.reached()).await;
        dropping.abort();
        bounded("aborted drop", dropping)
            .await
            .expect_err("aborted");
        self.m.served.remove(&s);
        hold.release();
        self.start(s).await;
        self.drop_share(s).await;
    }

    async fn two_unserved(&mut self, a: usize, b: usize) {
        if a == b
            || self.m.stopped
            || self.m.served.contains(&a)
            || self.m.served.contains(&b)
            || !self.peer_admits(a, 0)
            || !self.peer_admits(b, 1)
        {
            return;
        }
        self.count("TwoUnserved");
        let import = arm_import(&self.shares[b].doc);
        let k = self.fresh_key("peer");
        edit(&self.peers[1].docs[b], &k);
        let second = tokio::spawn(self.dev_dial(b, self.peers[1].addr()));
        bounded("import hold", import.reached()).await;
        self.dial_op(a, 0).await;
        assert!(
            self.dev.endpoint_addr().is_some(),
            "the end of one unserved dial closed the endpoint while another ran"
        );
        import.release();
        let verdict = bounded("second unserved dial", second)
            .await
            .expect("dial task")
            .unwrap_or_else(|e| panic!("the second unserved dial failed: {e:#}"));
        assert!(matches!(verdict, Verdict::Admitted), "{verdict:?}");
        assert!(has(&self.shares[b].doc, &k));
        self.m.pinned_at_peer[1][b] = true;
    }

    async fn overlap(&mut self, pair: Pair) {
        self.count(format!(
            "Overlap/{}",
            format!("{pair:?}").split('(').next().unwrap()
        ));
        match pair {
            Pair::StartStart(a, b) => {
                if a == b {
                    return;
                }
                self.serve_nothing().await;
                let (ra, rb) = tokio::join!(
                    bounded("start a", self.start_raw(a, None)),
                    bounded("start b", self.start_raw(b, None))
                );
                let (ra, rb) = (ra.expect("start a"), rb.expect("start b"));
                assert_eq!(ra.id, rb.id, "two endpoints");
                assert_eq!(ipv4_ports(&ra), ipv4_ports(&rb), "two endpoints");
                self.bound(&ra, true);
                self.m.served.extend([a, b]);
                self.m.stopped = false;
            }
            Pair::StartFailsStart(a, b) => {
                if a == b {
                    return;
                }
                self.serve_nothing().await;
                self.dev
                    .holds()
                    .fail_next_bind
                    .store(true, Ordering::SeqCst);
                let (ra, rb) = tokio::join!(
                    bounded("start a", self.start_raw(a, None)),
                    bounded("start b", self.start_raw(b, None))
                );
                let (ok, okaddr, failed) = match (ra, rb) {
                    (Ok(addr), Err(e)) => (a, addr, e),
                    (Err(e), Ok(addr)) => (b, addr, e),
                    (ra, rb) => panic!("one injected failure, one start: {ra:?} {rb:?}"),
                };
                assert!(
                    format!("{failed:#}").contains("injected bind failure"),
                    "{failed:#}"
                );
                self.bound(&okaddr, true);
                self.m.served.insert(ok);
                self.m.stopped = false;
            }
            Pair::StartCloseAll(a) => {
                if self.m.served.contains(&a) {
                    self.drop_share(a).await;
                }
                let fresh = self.m.served.is_empty();
                let (rs, rc) = tokio::join!(
                    bounded("start", self.start_raw(a, None)),
                    bounded("close_all", self.dev.close_all())
                );
                rc.unwrap_or_else(|e| panic!("close_all: {e:#}"));
                self.m.served.clear();
                match rs {
                    Ok(addr) => {
                        if self.dev.is_active(&self.shares[a].id).await {
                            self.bound(&addr, true);
                            self.m.served.insert(a);
                            self.m.stopped = false;
                        } else {
                            if fresh {
                                self.bound(&addr, true);
                            }
                            self.m.stopped = true;
                        }
                    }
                    Err(e) => {
                        assert!(format!("{e:#}").contains("stopped during start"), "{e:#}");
                        self.m.stopped = true;
                    }
                }
            }
            Pair::DropLastStart(a, b) => {
                if a == b {
                    return;
                }
                self.only(a).await;
                let (rd, rs) = tokio::join!(
                    bounded("drop", self.dev.drop_share(&self.shares[a].id)),
                    bounded("start", self.start_raw(b, None))
                );
                rd.unwrap_or_else(|e| panic!("drop: {e:#}"));
                let addr = rs.unwrap_or_else(|e| panic!("start: {e:#}"));
                self.m.served.clear();
                self.bound(&addr, true);
                self.m.served.insert(b);
            }
            Pair::DropLastDialUnserved(a, b) => {
                if a == b || !self.peer_admits(b, 0) {
                    return;
                }
                self.only(a).await;
                let (rd, rdial) = tokio::join!(
                    bounded("drop", self.dev.drop_share(&self.shares[a].id)),
                    bounded("dial", self.dev_dial(b, self.peers[0].addr()))
                );
                rd.unwrap_or_else(|e| panic!("drop: {e:#}"));
                self.m.served.clear();
                let verdict = rdial.unwrap_or_else(|e| panic!("dial beside the drop: {e:#}"));
                assert!(
                    matches!(verdict, Verdict::Admitted),
                    "dial beside the drop: {verdict:?}"
                );
                self.m.pinned_at_peer[0][b] = true;
            }
            Pair::DropDrop(a) => {
                if !self.m.served.contains(&a) {
                    self.start(a).await;
                }
                let (r1, r2) = tokio::join!(
                    bounded("drop 1", self.dev.drop_share(&self.shares[a].id)),
                    bounded("drop 2", self.dev.drop_share(&self.shares[a].id))
                );
                let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
                assert_eq!(oks, 1, "two drops of one share: {r1:?} {r2:?}");
                let e = r1.err().or(r2.err()).expect("one drop fails");
                assert!(format!("{e:#}").contains("no active share"), "{e:#}");
                self.m.served.remove(&a);
            }
            Pair::DropImportHeldStart(a, b) => {
                if a == b || !self.m.served.contains(&a) || self.m.served.contains(&b) {
                    return;
                }
                let Some(p) = self.admitted_peer(a) else {
                    return;
                };
                let import = arm_import(&self.shares[a].doc);
                let k = self.fresh_key("peer");
                edit(&self.peers[p].docs[a], &k);
                let held = tokio::spawn(self.peer_dial(p, a, Cap::Own));
                bounded("import hold", import.reached()).await;
                self.m.enrolled[p][a] = true;
                let waiting = self.dev.holds().arm(Hold::DropWaiting);
                let dev = self.dev.clone();
                let id = self.shares[a].id.clone();
                let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
                bounded("drop waits", waiting.reached()).await;
                self.m.served.remove(&a);
                let fresh = self.m.served.is_empty();
                let starting = tokio::spawn(self.start_owned(b));
                let addr =
                    release_drop_with_start(waiting, import, &dropping, starting, !fresh).await;
                self.bound(&addr, fresh);
                self.m.served.insert(b);
                bounded("drop", dropping)
                    .await
                    .expect("drop task")
                    .unwrap_or_else(|e| panic!("{e:#}"));
                self.assert_quiet(a, "drop with a held import").await;
                bounded("held peer", held).await.expect("peer task").ok();
            }
            Pair::CloseAllCloseAll => {
                if self.m.served.is_empty() {
                    self.start(0).await;
                }
                let hold = self.dev.holds().arm(Hold::BeforeClose);
                let dev = self.dev.clone();
                let first = tokio::spawn(async move { dev.close_all().await });
                bounded("before close", hold.reached()).await;
                let dev = self.dev.clone();
                let second = tokio::spawn(async move { dev.close_all().await });
                settle().await;
                assert!(
                    !second.is_finished(),
                    "a second close_all returned while the first one's close was held"
                );
                hold.release();
                let r1 = bounded("close_all 1", first).await.expect("task");
                let r2 = bounded("close_all 2", second).await.expect("task");
                assert_eq!(
                    format!("{r1:?}"),
                    format!("{r2:?}"),
                    "two close_all of one close disagree"
                );
                r1.unwrap_or_else(|e| panic!("{e:#}"));
                self.m.served.clear();
                self.m.stopped = true;
            }
            Pair::DropStartSame(a) => self.drop_start_same(a).await,
            Pair::DialUnservedStart(a, b) => {
                if a == b || self.m.stopped || !self.peer_admits(a, 0) {
                    return;
                }
                self.serve_nothing().await;
                let (rdial, rs) = tokio::join!(
                    bounded("dial", self.dev_dial(a, self.peers[0].addr())),
                    bounded("start", self.start_raw(b, None))
                );
                let addr = rs.unwrap_or_else(|e| panic!("start: {e:#}"));
                let verdict = rdial.unwrap_or_else(|e| panic!("dial: {e:#}"));
                assert!(matches!(verdict, Verdict::Admitted), "{verdict:?}");
                self.m.pinned_at_peer[0][a] = true;
                self.bound(&addr, true);
                self.m.served.insert(b);
                if let Some(q) = self.admitted_peer(b) {
                    self.peer_dial_op(q, b, Cap::Own).await;
                }
            }
        }
    }

    /// A new life of a share starts while the drop of the old one waits for a
    /// held import of peer P1; P1 reaches nothing after the drop returned and
    /// the new life serves P2.
    async fn drop_start_same(&mut self, a: usize) {
        if !self.m.served.contains(&a) {
            self.start(a).await;
        }
        let Some(p1) = self.admitted_peer(a) else {
            return;
        };
        let p2 = 1 - p1;
        let old_roster = self.shares[a].roster.clone();
        let import = arm_import(&self.shares[a].doc);
        let k = self.fresh_key("peer");
        edit(&self.peers[p1].docs[a], &k);
        let held = tokio::spawn(self.peer_dial(p1, a, Cap::Own));
        bounded("import hold", import.reached()).await;
        let waiting = self.dev.holds().arm(Hold::DropWaiting);
        let dev = self.dev.clone();
        let id = self.shares[a].id.clone();
        let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
        bounded("drop waits", waiting.reached()).await;
        self.m.served.remove(&a);
        self.shares[a].roster = roster(&self.shares[a].id, &self.shares[a].cap);
        self.m.dev_window_closed[a] = false;
        for enrolled in &mut self.m.enrolled {
            enrolled[a] = false;
        }
        let fresh = self.m.served.is_empty();
        self.count(format!("DropStartSame/other_served={}", !fresh));
        let starting = tokio::spawn(self.start_owned(a));
        let addr = release_drop_with_start(waiting, import, &dropping, starting, !fresh).await;
        self.bound(&addr, fresh);
        self.m.served.insert(a);
        bounded("drop", dropping)
            .await
            .expect("drop task")
            .unwrap_or_else(|e| panic!("{e:#}"));
        let old = old_roster.lock().await.enrolled_peers().to_vec();
        let vv = self.shares[a].doc.oplog_vv();
        bounded("held peer", held).await.expect("peer task").ok();
        assert_eq!(
            self.shares[a].doc.oplog_vv(),
            vv,
            "an op of P1 after the drop returned"
        );
        self.peer_dial_op(p2, a, Cap::Own).await;
        assert_eq!(
            old_roster.lock().await.enrolled_peers(),
            old,
            "the old life's roster changed after its drop"
        );
    }

    /// The binder waits until the endpoint before has closed (section 7).
    async fn before_close_then_bind(&mut self, by_close_all: bool, dial: bool) {
        self.count(format!(
            "BeforeCloseThenBind/close_all={by_close_all}/dial={dial}"
        ));
        let (a, b) = (0, 1);
        self.only(a).await;
        let hold = self.dev.holds().arm(Hold::BeforeClose);
        let dev = self.dev.clone();
        let id = self.shares[a].id.clone();
        let closing = tokio::spawn(async move {
            if by_close_all {
                dev.close_all().await
            } else {
                dev.drop_share(&id).await
            }
        });
        bounded("before close", hold.reached()).await;
        self.m.served.clear();
        self.m.stopped = by_close_all;
        if dial {
            let peer_admits = self.peer_admits(b, 0);
            let binder = tokio::spawn(self.dev_dial(b, self.peers[0].addr()));
            settle().await;
            hold.release();
            bounded("close", closing)
                .await
                .expect("task")
                .unwrap_or_else(|e| panic!("{e:#}"));
            let result = bounded("dial", binder).await.expect("task");
            if by_close_all {
                let e = result.expect_err("a dial after close_all");
                assert!(e.downcast_ref::<EndpointStopped>().is_some(), "{e:#}");
            } else {
                let verdict = result.unwrap_or_else(|e| panic!("dial: {e:#}"));
                assert_eq!(
                    matches!(verdict, Verdict::Admitted),
                    peer_admits,
                    "{verdict:?}"
                );
                if peer_admits {
                    self.m.pinned_at_peer[0][b] = true;
                }
            }
        } else {
            let fut = self.start_raw(b, None);
            let dev = self.dev.clone();
            let share = &self.shares[b];
            let (id, doc, r, port) = (
                share.id.clone(),
                share.doc.clone(),
                share.roster.clone(),
                self.m.stored_port,
            );
            drop(fut);
            let binder = tokio::spawn(async move {
                dev.start_share_gated(id, doc, r, rw(), None, port, None)
                    .await
            });
            settle().await;
            assert!(
                !binder.is_finished(),
                "a start returned while the old endpoint was closing"
            );
            hold.release();
            bounded("close", closing)
                .await
                .expect("task")
                .unwrap_or_else(|e| panic!("{e:#}"));
            let addr = bounded("start", binder)
                .await
                .expect("task")
                .unwrap_or_else(|e| panic!("start: {e:#}"));
            self.bound(&addr, true);
            self.m.served.insert(b);
            self.m.stopped = false;
        }
    }

    /// Binders queue at the bind gate; a close_all while one holds it stops
    /// nothing that starts after it.
    async fn gate_held(&mut self) {
        self.count("GateHeld");
        self.serve_nothing().await;
        let hold = self.dev.holds().arm(Hold::BinderHasGate);
        let first = tokio::spawn(self.start_owned(0));
        bounded("binder has gate", hold.reached()).await;
        let second = tokio::spawn(self.start_owned(1));
        settle().await;
        assert!(!second.is_finished(), "a second binder passed a held gate");
        bounded("close_all", self.dev.close_all())
            .await
            .unwrap_or_else(|e| panic!("{e:#}"));
        hold.release();
        let a = bounded("start 0", first)
            .await
            .expect("task")
            .unwrap_or_else(|e| panic!("{e:#}"));
        let b = bounded("start 1", second)
            .await
            .expect("task")
            .unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(a, b, "two endpoints");
        self.bound(&a, true);
        self.m.served.extend([0, 1]);
        self.m.stopped = false;
    }

    fn start_owned(&self, s: usize) -> impl Future<Output = Result<EndpointAddr>> + Send + 'static {
        let dev = self.dev.clone();
        let share = &self.shares[s];
        let (id, doc, r, port) = (
            share.id.clone(),
            share.doc.clone(),
            share.roster.clone(),
            self.m.stored_port,
        );
        async move {
            dev.start_share_gated(id, doc, r, rw(), None, port, None)
                .await
        }
    }

    /// A close_all between a bind and its install stops the binder.
    async fn close_during_bind(&mut self, dial: bool) {
        self.count(format!("CloseDuringBind/dial={dial}"));
        self.serve_nothing().await;
        if self.m.stopped {
            self.start(2).await;
            self.drop_share(2).await;
        }
        let hold = self.dev.holds().arm(Hold::BoundNotInstalled);
        let binder = if dial {
            let dial = self.dev_dial(0, self.peers[0].addr());
            tokio::spawn(async move { dial.await.map(drop) })
        } else {
            let start = self.start_owned(0);
            tokio::spawn(async move { start.await.map(drop) })
        };
        bounded("bound, not installed", hold.reached()).await;
        bounded("close_all", self.dev.close_all())
            .await
            .unwrap_or_else(|e| panic!("{e:#}"));
        self.m.stopped = true;
        let held = BlockingHeld::take().await;
        hold.release();
        let e = bounded("binder", binder)
            .await
            .expect("task")
            .expect_err("a binder that close_all overtook");
        self.port_free_when_unbound("an overtaken bind");
        held.release().await;
        let expected = if dial {
            "stopped during dial"
        } else {
            "stopped during start"
        };
        assert!(format!("{e:#}").contains(expected), "{e:#}");
        self.check().await;
        self.start(0).await;
    }
}

/// Holds the only blocking thread of the case runtime: a socket that netwatch
/// closes on a blocking task stays open until `release`.
struct BlockingHeld {
    release: std::sync::mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl BlockingHeld {
    async fn take() -> Self {
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let task = tokio::task::spawn_blocking(move || {
            started.send(()).expect("the rig waits for the hold");
            // ALLOW(ok): a sender dropped by an unwinding case also ends the
            // hold
            wait.recv().ok();
        });
        bounded("the blocking thread", running)
            .await
            .expect("the hold started");
        Self { release, task }
    }

    async fn release(self) {
        self.release.send(()).expect("the hold waits");
        bounded("the blocking hold ends", self.task)
            .await
            .expect("blocking task");
    }
}

/// A rig endpoint that accepts and never answers.
struct SilentPeer {
    endpoint: iroh::Endpoint,
}

impl SilentPeer {
    async fn new(s: usize) -> Self {
        Self {
            endpoint: create_endpoint(vec![make_alpn("loro-sync", &share_id(s))])
                .await
                .expect("bind a silent peer"),
        }
    }

    fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    async fn accept(&self) -> Connection {
        self.endpoint
            .accept()
            .await
            .expect("an incoming connection")
            .await
            .expect("the handshake")
    }
}

/// Sends this share's capability id with a proof made by another secret.
async fn mixed_proof(
    conn: &Connection,
    named: &CapabilitySecret,
    forger: &CapabilitySecret,
    id: &str,
) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let challenge: [u8; 32] = read_frame(&mut recv)
        .await?
        .try_into()
        .map_err(|_| anyhow!("challenge length"))?;
    let msg = EnrollmentProofMsg {
        capability_id: named.capability_id(),
        proof: forger.prove(&Challenge::from_bytes(challenge), id),
    };
    write_frame(&mut send, &msg.to_wire()).await?;
    let ack = read_frame(&mut recv).await?;
    anyhow::ensure!(ack == b"OK", "unexpected ack {ack:?}");
    Ok(())
}

/// The rig nests iroh bind futures several levels deep; a debug build needs
/// more than the 2 MiB test thread stack for two of them in one `join!`.
fn run_case(ops: &[Op], counts: &Counts) -> Result<(), TestCaseError> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(s, || run_case_on_this_thread(ops, counts))
            .expect("spawn the case thread")
            .join()
            .expect("the case thread catches its panics")
    })
}

fn run_case_on_this_thread(ops: &[Op], counts: &Counts) -> Result<(), TestCaseError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        rt.block_on(async {
            let mut rig = Rig::new(counts.clone()).await.expect("rig");
            for op in ops {
                Box::pin(rig.run(op)).await;
            }
            rig.close_all().await;
            rig.check().await;
            for peer in &rig.peers {
                peer.adv.close_all().await.expect("peer close");
            }
        })
    }));
    rt.shutdown_timeout(Duration::from_secs(1));
    outcome.map_err(|panic| {
        let msg = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        TestCaseError::fail(format!("{msg}\nops: {ops:?}"))
    })
}

fn fixed_sequences() -> Vec<Vec<Op>> {
    use Op::*;
    let own = |peer, share| PeerDial {
        peer,
        share,
        cap: Cap::Own,
    };
    let mut seqs = vec![
        vec![Start(0), Start(1), own(0, 0), own(1, 1), Drop(0), own(1, 1)],
        vec![
            Start(0),
            Start(1),
            own(0, 0),
            PeerDial {
                peer: 0,
                share: 1,
                cap: Cap::OtherShare,
            },
            PeerDial {
                peer: 0,
                share: 1,
                cap: Cap::MixedProof,
            },
            PeerDial {
                peer: 0,
                share: 1,
                cap: Cap::WrongTree,
            },
            PeerDial {
                peer: 1,
                share: 0,
                cap: Cap::Random,
            },
            own(1, 2),
        ],
        vec![
            Start(0),
            own(0, 0),
            CloseWindow {
                share: 0,
                at_peer: None,
            },
            own(0, 0),
            own(1, 0),
            PeerDial {
                peer: 0,
                share: 0,
                cap: Cap::MixedProof,
            },
        ],
        vec![
            Start(0),
            Dial { share: 0, peer: 0 },
            CloseWindow {
                share: 0,
                at_peer: Some(0),
            },
            Drop(0),
            Dial { share: 0, peer: 0 },
            Dial { share: 0, peer: 0 },
        ],
        vec![
            Start(1),
            Dial { share: 0, peer: 0 },
            Revoke { share: 0, peer: 0 },
            Dial { share: 0, peer: 0 },
            Drop(1),
            Dial { share: 0, peer: 0 },
        ],
        vec![Dial { share: 2, peer: 1 }, Start(2)],
        vec![
            Start(0),
            Revoke { share: 0, peer: 1 },
            Dial { share: 0, peer: 1 },
        ],
        vec![
            Start(0),
            CloseAll,
            Dial { share: 0, peer: 0 },
            Start(0),
            own(0, 0),
            Drop(0),
        ],
        vec![Start(0), NewLife { port_taken: false }, Start(0), own(0, 0)],
        vec![
            Start(0),
            NewLife { port_taken: true },
            Start(1),
            NewLife { port_taken: false },
            Start(1),
        ],
        vec![
            Start(0),
            ForeignAlpn { peer: 0 },
            RawFrame { peer: 1, share: 0 },
        ],
        vec![StartBindFails(1), own(0, 1)],
        vec![Start(0), AbortedDrop(0)],
        vec![TwoUnserved(0, 1)],
        vec![
            Start(0),
            Start(1),
            own(0, 0),
            KeepOther { held: 0, other: 1 },
        ],
        vec![Start(0), own(0, 0), KeepOther { held: 0, other: 2 }],
    ];
    for at in [
        During::Handshake,
        During::Import,
        During::Sync,
        During::OutboundDial,
    ] {
        seqs.push(vec![
            Start(0),
            Start(1),
            own(0, 0),
            own(1, 0),
            DropDuring { share: 0, at },
        ]);
    }
    seqs.push(vec![
        Start(0),
        own(0, 0),
        DropDuring {
            share: 0,
            at: During::Import,
        },
    ]);
    for by_close_all in [false, true] {
        seqs.push(vec![
            Start(0),
            own(0, 0),
            PanicInTask {
                share: 0,
                by_close_all,
            },
        ]);
    }
    for by in [StopBy::Caller, StopBy::DropShare, StopBy::CloseAll] {
        seqs.push(vec![Start(0), DialNoHandshake { share: 0, by }]);
    }
    for by in [StopBy::Caller, StopBy::CloseAll] {
        seqs.push(vec![DialNoHandshake { share: 1, by }]);
        seqs.push(vec![Start(0), DialNoHandshake { share: 1, by }]);
    }
    seqs.push(vec![Start(0), DialTimesOut(0)]);
    seqs.push(vec![DialTimesOut(1)]);
    for pair in [
        Pair::StartStart(0, 1),
        Pair::StartFailsStart(0, 1),
        Pair::StartCloseAll(0),
        Pair::DropLastStart(0, 1),
        Pair::DropLastDialUnserved(0, 1),
        Pair::DropDrop(0),
        Pair::CloseAllCloseAll,
        Pair::DropStartSame(0),
        Pair::DialUnservedStart(0, 1),
    ] {
        seqs.push(vec![Start(0), own(0, 0), own(1, 0), Overlap(pair)]);
    }
    seqs.push(vec![
        Start(1),
        Start(0),
        own(0, 0),
        Overlap(Pair::DropImportHeldStart(0, 2)),
    ]);
    seqs.push(vec![Start(0), Overlap(Pair::StartCloseAll(1))]);
    for by_close_all in [false, true] {
        for dial in [false, true] {
            seqs.push(vec![BeforeCloseThenBind { by_close_all, dial }]);
        }
    }
    seqs.push(vec![GateHeld]);
    for dial in [false, true] {
        seqs.push(vec![CloseDuringBind { dial }]);
    }
    seqs.push(vec![
        Start(0),
        Start(1),
        own(0, 0),
        SyncLegFails { peer: 0, share: 0 },
        own(0, 0),
    ]);
    seqs.push(vec![
        Start(1),
        Start(0),
        own(0, 0),
        own(1, 0),
        Overlap(Pair::DropStartSame(0)),
    ]);
    for dial in [false, true] {
        seqs.push(vec![Start(0), CloseDuringBind { dial }]);
    }
    seqs.push(vec![Start(0), Start(0), Drop(0)]);
    seqs.push(vec![
        Start(0),
        Start(1),
        PeerDial {
            peer: 0,
            share: 0,
            cap: Cap::ForeignProof,
        },
    ]);
    seqs.push(vec![
        Start(0),
        Start(1),
        own(0, 1),
        PeerDial {
            peer: 0,
            share: 0,
            cap: Cap::ForeignProof,
        },
    ]);
    seqs
}

fn op_strategy() -> impl Strategy<Value = Op> {
    let s = 0..SHARES;
    let p = 0..PEERS;
    let cap = prop_oneof![
        4 => Just(Cap::Own),
        1 => Just(Cap::OtherShare),
        1 => Just(Cap::WrongTree),
        1 => Just(Cap::MixedProof),
        1 => Just(Cap::ForeignProof),
        1 => Just(Cap::Random),
    ];
    let during = prop_oneof![
        Just(During::Handshake),
        Just(During::Import),
        Just(During::Sync),
        Just(During::OutboundDial),
    ];
    let by = prop_oneof![
        Just(StopBy::Caller),
        Just(StopBy::DropShare),
        Just(StopBy::CloseAll)
    ];
    let pair = prop_oneof![
        (s.clone(), s.clone()).prop_map(|(a, b)| Pair::StartStart(a, b)),
        (s.clone(), s.clone()).prop_map(|(a, b)| Pair::StartFailsStart(a, b)),
        s.clone().prop_map(Pair::StartCloseAll),
        (s.clone(), s.clone()).prop_map(|(a, b)| Pair::DropLastStart(a, b)),
        (s.clone(), s.clone()).prop_map(|(a, b)| Pair::DropLastDialUnserved(a, b)),
        s.clone().prop_map(Pair::DropDrop),
        (s.clone(), s.clone()).prop_map(|(a, b)| Pair::DropImportHeldStart(a, b)),
        Just(Pair::CloseAllCloseAll),
        s.clone().prop_map(Pair::DropStartSame),
        (s.clone(), s.clone()).prop_map(|(a, b)| Pair::DialUnservedStart(a, b)),
    ];
    prop_oneof![
        6 => s.clone().prop_map(Op::Start),
        3 => s.clone().prop_map(Op::Drop),
        1 => Just(Op::CloseAll),
        1 => any::<bool>().prop_map(|port_taken| Op::NewLife { port_taken }),
        6 => (p.clone(), s.clone(), cap).prop_map(|(peer, share, cap)| Op::PeerDial { peer, share, cap }),
        4 => (s.clone(), p.clone()).prop_map(|(share, peer)| Op::Dial { share, peer }),
        1 => (s.clone(), proptest::option::of(p.clone())).prop_map(|(share, at_peer)| Op::CloseWindow { share, at_peer }),
        1 => (s.clone(), p.clone()).prop_map(|(share, peer)| Op::Revoke { share, peer }),
        1 => p.clone().prop_map(|peer| Op::ForeignAlpn { peer }),
        1 => (p.clone(), s.clone()).prop_map(|(peer, share)| Op::RawFrame { peer, share }),
        1 => (p.clone(), s.clone()).prop_map(|(peer, share)| Op::SyncLegFails { peer, share }),
        2 => (s.clone(), during).prop_map(|(share, at)| Op::DropDuring { share, at }),
        1 => (s.clone(), s.clone()).prop_map(|(held, other)| Op::KeepOther { held, other }),
        1 => (s.clone(), any::<bool>()).prop_map(|(share, by_close_all)| Op::PanicInTask { share, by_close_all }),
        1 => s.clone().prop_map(Op::StartBindFails),
        1 => (s.clone(), by).prop_map(|(share, by)| Op::DialNoHandshake { share, by }),
        1 => s.clone().prop_map(Op::DialTimesOut),
        1 => s.clone().prop_map(Op::AbortedDrop),
        1 => (s.clone(), s.clone()).prop_map(|(a, b)| Op::TwoUnserved(a, b)),
        2 => pair.prop_map(Op::Overlap),
        1 => (any::<bool>(), any::<bool>()).prop_map(|(by_close_all, dial)| Op::BeforeCloseThenBind { by_close_all, dial }),
        1 => Just(Op::GateHeld),
        1 => any::<bool>().prop_map(|dial| Op::CloseDuringBind { dial }),
    ]
}

fn is_dial_no_handshake(ops: &[Op]) -> bool {
    ops.iter()
        .any(|op| matches!(op, Op::DialNoHandshake { .. }))
}

/// Runs the fixed sequences that `pick` selects; `DEVICE_ENDPOINT_SEQ=<index>`
/// runs only that one. Returns the draw counts of a full run, None for one
/// sequence.
fn run_fixed(pick: fn(&[Op]) -> bool) -> Option<Counts> {
    let counts: Counts = Arc::default();
    let total = Instant::now();
    let fixed = fixed_sequences();
    let only = std::env::var("DEVICE_ENDPOINT_SEQ")
        .ok() // ALLOW(ok): an unset selector runs every sequence
        .map(|i| i.parse::<usize>().expect("DEVICE_ENDPOINT_SEQ is an index"));
    if let Some(i) = only {
        assert!(
            i < fixed.len(),
            "no fixed sequence {i}: {} exist",
            fixed.len()
        );
    }
    let mut ran = 0;
    for (i, ops) in fixed.iter().enumerate() {
        if !pick(ops) || only.is_some_and(|only| only != i) {
            continue;
        }
        let started = Instant::now();
        run_case(ops, &counts).unwrap_or_else(|e| panic!("fixed sequence {i}: {e}"));
        eprintln!("fixed sequence {i}: {:?}", started.elapsed());
        ran += 1;
    }
    eprintln!("fixed: {ran} sequences in {:?}", total.elapsed());
    if only.is_some() {
        return None;
    }
    for (kind, n) in counts.lock().unwrap().iter() {
        eprintln!("draw {kind}: {n}");
    }
    Some(counts)
}

/// A stop ends a dial whose peer never answers within the stop bound: the
/// fixed sequences with `DialNoHandshake`, apart because each waits seconds.
#[test]
#[serial]
fn device_endpoint_dial_no_handshake() {
    run_fixed(is_dial_no_handshake);
}

/// One device endpoint serves every share, admits exactly the peers each
/// share's roster admits, and stops every connection, task and dial of a
/// share before its drop returns: the fixed sequences, one per required draw.
#[test]
#[serial]
fn device_endpoint_fixed_sequences() {
    let Some(counts) = run_fixed(|ops| !is_dial_no_handshake(ops)) else {
        return;
    };
    let counts = counts.lock().unwrap();
    for (kind, n) in counts.iter() {
        eprintln!("draw {kind}: {n}");
    }
    for required in [
        "Start",
        "Drop",
        "CloseAll",
        "NewLife/taken=true",
        "NewLife/taken=false",
        "I3/positive-control",
        "I5/positive-control",
        "Revoke",
        "CloseWindow/device",
        "CloseWindow/peer",
        "ForeignAlpn",
        "RawFrame",
        "SyncLegFails",
        "KeepOther",
        "DropDuring/Handshake/second-peer",
        "StartBindFails",
        "AbortedDrop",
        "TwoUnserved",
        "GateHeld",
        "DropStartSame/other_served=true",
        "DropStartSame/other_served=false",
        "I6/after a drop",
        "I6/after close_all",
        "I6/after an overtaken bind",
        "Start/refused",
    ] {
        assert!(
            counts.get(required).copied().unwrap_or(0) > 0,
            "draw {required} never ran"
        );
    }
    for prefix in [
        "PeerDial/OtherShare/served=true/admitted=false",
        "PeerDial/MixedProof/served=true/admitted=false",
        "PeerDial/WrongTree/served=true/admitted=false",
        "PeerDial/Random/served=true/admitted=false",
        "PeerDial/MixedProof/served=true/admitted=true",
        "PeerDial/ForeignProof/served=true/admitted=false/enrolled_at_other=true",
        "PeerDial/ForeignProof/served=true/admitted=false/enrolled_at_other=false",
        "Dial/served=true/stopped=false/admitted=true",
        "Dial/served=true/stopped=false/admitted=false",
        "Dial/served=false/stopped=false/admitted=true",
        "Dial/served=false/stopped=false/admitted=false",
        "Dial/served=false/stopped=true",
        "DialTimesOut/served=true",
        "DialTimesOut/served=false",
        "CloseDuringBind/dial=true",
        "CloseDuringBind/dial=false",
    ] {
        assert!(
            counts.keys().any(|k| k.starts_with(prefix)),
            "draw {prefix} never ran"
        );
    }
}

/// The same properties as the fixed sequences, on random op sequences.
#[test]
#[serial]
fn device_endpoint_random_cases() {
    let counts: Counts = Arc::default();
    let cases = 12;
    let random = Instant::now();
    let mut runner = TestRunner::new(Config {
        cases,
        max_shrink_time: 60_000,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&proptest::collection::vec(op_strategy(), 1..=8), |ops| {
            run_case(&ops, &counts)
        })
        .unwrap_or_else(|e| panic!("{e}"));
    eprintln!("random: {cases} cases in {:?}", random.elapsed());
    for (kind, n) in counts.lock().unwrap().iter() {
        eprintln!("draw {kind}: {n}");
    }
}

/// Red-first proof of the contract's first sequence; the state-machine
/// property draws it among others. A relay forwards only to the newest
/// connection of a key, so two endpoints of one device leave one share
/// unreachable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn two_shares_of_one_device_are_served_from_one_endpoint() -> Result<()> {
    let advertiser = IrohAdvertiser::new_with_key(iroh::SecretKey::generate());
    let cap = CapabilitySecret::generate();
    let start = |id: &'static str| {
        advertiser.start_share_gated(
            id.to_string(),
            Arc::new(LoroDoc::new()),
            roster(id, &cap),
            rw(),
            None,
            None,
            None,
        )
    };
    let a = start("share-a").await?;
    let b = start("share-b").await?;
    advertiser.close_all().await?;
    assert_eq!(
        a.id, b.id,
        "the two shares answer under different endpoint ids"
    );
    let (ports_a, ports_b) = (ipv4_ports(&a), ipv4_ports(&b));
    assert!(!ports_a.is_empty(), "share-a has no IPv4 address: {a:?}");
    assert_eq!(
        ports_a, ports_b,
        "the two shares are bound on different ports, so they are two endpoints"
    );
    Ok(())
}

proptest! {
    /// Only `loro-sync/<id>` names a share, and it names exactly `<id>`.
    #[test]
    fn an_alpn_names_a_share_only_in_the_sync_form(
        bytes in proptest::collection::vec(any::<u8>(), 0..40),
        id in "[A-Za-z0-9_-]{1,12}",
    ) {
        let named = make_alpn("loro-sync", &id);
        prop_assert_eq!(crate::iroh_advertiser::share_id_of_alpn(&named), Some(id.as_str()));
        let routed = crate::iroh_advertiser::share_id_of_alpn(&bytes);
        let expected = bytes
            .strip_prefix(b"loro-sync/")
            .and_then(|rest| std::str::from_utf8(rest).ok());
        prop_assert_eq!(routed, expected);
    }
}
