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
use std::sync::atomic::AtomicBool;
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

/// Waits until the import of `dial` is held. A dial that ended without it is a
/// fault of the rig, named with its result.
async fn import_reached(hold: &HoldPoint, dial: &mut tokio::task::JoinHandle<Result<Verdict>>) {
    if tokio::time::timeout(BOUND, hold.reached()).await.is_ok() {
        return;
    }
    assert!(
        dial.is_finished(),
        "deadlock in import hold, the dial still runs"
    );
    panic!("RIG: the dial ended before its import: {:?}", dial.await);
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

/// The WARN lines of the current thread while its guard lives; a
/// current-thread runtime polls every spawned task on that thread.
#[derive(Clone, Default)]
pub(crate) struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl CapturedLog {
    pub(crate) fn install() -> (Self, tracing::subscriber::DefaultGuard) {
        let log = Self::default();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(log.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish(),
        );
        (log, guard)
    }

    pub(crate) fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLog {
    type Writer = CapturedLog;
    fn make_writer(&'a self) -> CapturedLog {
        self.clone()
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

/// TLS alert 120 (no_application_protocol): the endpoint does not offer the
/// ALPN.
fn alpn_refused(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ConnectionError>(),
            Some(ConnectionError::ConnectionClosed(close))
                if close.error_code == iroh::endpoint::TransportErrorCode::crypto(120)
        )
    })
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

/// The three ways the device endpoint ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    CloseAll,
    LastDrop,
    LastUnservedDial,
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
    DropStartDropHeld(usize),
    DialStartDrop(usize, bool),
    WaitingDialStop {
        share: usize,
        waits: DialWaits,
        start_first: bool,
        by_close_all: bool,
    },
}

/// What a called dial still waits for: the bind gate behind another binder,
/// or the first step of its own task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialWaits {
    OwnStart,
    OtherStart,
    OtherDial,
    TaskStart,
}

impl DialWaits {
    const ALL: [Self; 4] = [
        Self::OwnStart,
        Self::OtherStart,
        Self::OtherDial,
        Self::TaskStart,
    ];

    /// The orders of "start S" and "dial S" that this wait allows, as
    /// `start_first`: behind the start of S the start is always first.
    fn orders(self) -> &'static [bool] {
        match self {
            Self::OwnStart => &[true],
            Self::OtherStart | Self::OtherDial | Self::TaskStart => &[true, false],
        }
    }
}

/// Each draw of `Pair::WaitingDialStop` for share `s`.
fn waiting_dial_stops(s: usize) -> Vec<Pair> {
    let mut pairs = Vec::new();
    for waits in DialWaits::ALL {
        for &start_first in waits.orders() {
            for by_close_all in [false, true] {
                pairs.push(Pair::WaitingDialStop {
                    share: s,
                    waits,
                    start_first,
                    by_close_all,
                });
            }
        }
    }
    pairs
}

/// How far a dial is when its share ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialStep {
    NoDial,
    TaskStart,
    /// It waits for the bind gate behind another binder.
    Gate,
    /// It binds the endpoint itself.
    Binding,
    Import,
    /// It waits for the close of an endpoint that still runs an import of
    /// another share, whose task then panics or not.
    Close {
        other_panics: bool,
    },
}

/// The endpoint when a share ends. A dial inside its import holds the close,
/// so `Unbound` and `Stopped` are then a close that still runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndpointIs {
    Unbound,
    Bound,
    Stopped,
}

/// Each draw of `Op::EndShare` for share `s`.
fn share_ends(s: usize) -> Vec<Op> {
    use DialStep::*;
    use EndpointIs::*;
    let mut ops = Vec::new();
    for (served, endpoint, dials) in [
        (true, Bound, &[NoDial, TaskStart, Import][..]),
        (false, Unbound, &[NoDial, TaskStart, Gate, Binding, Import]),
        (false, Bound, &[NoDial, TaskStart, Import]),
        (false, Stopped, &[NoDial, TaskStart, Gate, Import]),
        (
            false,
            Unbound,
            &[
                Close {
                    other_panics: false,
                },
                Close { other_panics: true },
            ],
        ),
    ] {
        for &dial in dials {
            for panics in [false, true] {
                if panics && dial == NoDial {
                    continue;
                }
                ops.push(Op::EndShare {
                    share: s,
                    served,
                    endpoint,
                    dial,
                    panics,
                });
            }
        }
    }
    ops
}

const PLANTED_AT_END: &str = "planted panic at the end of a dial";

/// Lives as long as the task of a dial; its drop can panic in that task.
struct DialAlive {
    _alive: Arc<()>,
    panics: Arc<AtomicBool>,
}

impl Drop for DialAlive {
    fn drop(&mut self) {
        if self.panics.load(Ordering::SeqCst) && !std::thread::panicking() {
            panic!("{PLANTED_AT_END}");
        }
    }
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
    EndBesideHeldDrop {
        by: End,
        inbound: bool,
        panic: bool,
        cancel: bool,
    },
    EndBesideHeldHandshake {
        by: End,
    },
    UnservedDialPanics,
    LastDropAfterPanic,
    EndShare {
        share: usize,
        served: bool,
        endpoint: EndpointIs,
        dial: DialStep,
        panics: bool,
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
    /// The caller of a dial left, and nothing awaited the task of the dial.
    caller_left: bool,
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

    /// A start, or a dial with nothing served, bound the endpoint: from here
    /// on `closed()` reports the close of that endpoint.
    fn new_bind(&mut self) {
        self.m.close_panicked = false;
    }

    /// Checks a start or bind result against the stored port and records it.
    fn bound(&mut self, addr: &EndpointAddr, fresh: bool) {
        assert_eq!(
            addr.id,
            self.key.public(),
            "the device endpoint answers under another key"
        );
        let port = ipv4_port(addr);
        if !fresh {
            assert_eq!(
                Some(port),
                self.m.stored_port,
                "a share answers on another port than the bound endpoint"
            );
            return;
        }
        self.new_bind();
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
    async fn check(&mut self) {
        if std::mem::take(&mut self.m.caller_left) {
            eventually("a called dial whose caller left", || {
                self.dev.called_dials() == 0
            })
            .await;
        }
        assert_eq!(
            self.dev.called_dials(),
            0,
            "a dial whose caller has its result stays in the list of called dials"
        );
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

    /// With nothing bound, the stored port is free.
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
        self.dev_dial_with(s, peer, ())
    }

    /// `kept` lives until the task of the dial ends.
    fn dev_dial_with(
        &self,
        s: usize,
        peer: EndpointAddr,
        kept: impl Send + 'static,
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
                    let _kept = kept;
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
            Op::EndBesideHeldDrop {
                by,
                inbound,
                panic,
                cancel,
            } => Box::pin(self.end_beside_held_drop(by, inbound, panic, cancel)).await,
            Op::EndBesideHeldHandshake { by } => Box::pin(self.end_beside_held_handshake(by)).await,
            Op::UnservedDialPanics => self.unserved_dial_panics(false).await,
            Op::LastDropAfterPanic => self.unserved_dial_panics(true).await,
            Op::EndShare {
                share,
                served,
                endpoint,
                dial,
                panics,
            } => Box::pin(self.end_share(share, served, endpoint, dial, panics)).await,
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
            assert!(
                matches!(&result, Err(e) if alpn_refused(e)),
                "a dial for a share that is not served passed the TLS handshake: {result:?}"
            );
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
        self.new_bind();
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
                let mut held = tokio::spawn(self.peer_dial(p, s, Cap::Own));
                import_reached(&import, &mut held).await;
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

    /// A connection of `held` survives a start or drop of `other`.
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
        let mut dial = tokio::spawn(self.peer_dial(p, held, Cap::Own));
        import_reached(&import, &mut dial).await;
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
        self.new_bind();
        match by {
            StopBy::Caller => {
                dial.abort();
                bounded("aborted caller", dial).await.expect_err("aborted");
                self.m.caller_left = true;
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
                    "the stop did not end the dial within {STOP_BOUND:?}: {:?}",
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
        self.new_bind();
        dial.abort();
        bounded("aborted caller", dial).await.expect_err("aborted");
        let closed = within(STOP_BOUND, "the dropped dial closes", conn.closed()).await;
        assert!(closed_with(&closed, SHARE_STOPPED_CODE), "{closed:?}");
        if served {
            self.drop_share(s).await;
            self.check().await;
            self.start(s).await;
        } else {
            self.m.caller_left = true;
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
        let mut second = tokio::spawn(self.dev_dial(b, self.peers[1].addr()));
        import_reached(&import, &mut second).await;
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
                let mut held = tokio::spawn(self.peer_dial(p, a, Cap::Own));
                import_reached(&import, &mut held).await;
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
            Pair::DropStartDropHeld(a) => self.drop_start_drop_held(a).await,
            Pair::DialStartDrop(a, other_served) => self.dial_start_drop(a, other_served).await,
            Pair::WaitingDialStop {
                share,
                waits,
                start_first,
                by_close_all,
            } => {
                self.waiting_dial_stop(share, waits, start_first, by_close_all)
                    .await
            }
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
        let mut held = tokio::spawn(self.peer_dial(p1, a, Cap::Own));
        import_reached(&import, &mut held).await;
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

    /// A share A drops with an import held (inbound or outbound, with or
    /// without a panicked task of A, its caller cancelled or not) while the
    /// endpoint ends by `by`. The end waits for the drop of A; after it the
    /// port is free, A's doc is quiet and the next start binds the stored port.
    async fn end_beside_held_drop(&mut self, by: End, inbound: bool, panic: bool, cancel: bool) {
        let (a, b, p, q) = (0, 1, 0, 1);
        let admits_held = if inbound {
            self.dev_admits(a, p, Cap::Own)
        } else {
            self.peer_admits(a, p)
        };
        if !admits_held
            || (panic && !self.dev_admits(a, q, Cap::Own))
            || (by == End::LastUnservedDial && !self.peer_admits(b, q))
        {
            return;
        }
        self.count(format!(
            "EndBesideHeldDrop/{by:?}/inbound={inbound}/panic={panic}/cancel={cancel}"
        ));
        self.serve_nothing().await;
        let (log, _subscriber) = CapturedLog::install();
        let panicking = self.peers[q].addr().id;
        let on_connected: Option<OnPeerConnected> = panic.then(|| {
            Arc::new(move |_: &_, addr: EndpointAddr| {
                if addr.id == panicking {
                    panic!("planted panic in a task of a dropping share")
                }
            }) as OnPeerConnected
        });
        self.start_with(a, on_connected).await;
        if by != End::LastUnservedDial {
            self.start(b).await;
        }
        let import = arm_import(&self.shares[a].doc);
        let k = self.fresh_key("peer");
        edit(&self.peers[p].docs[a], &k);
        let mut held = if inbound {
            self.m.enrolled[p][a] = true;
            tokio::spawn(self.peer_dial(p, a, Cap::Own))
        } else {
            self.m.pinned_at_peer[p][a] = true;
            tokio::spawn(self.dev_dial(a, self.peers[p].addr()))
        };
        import_reached(&import, &mut held).await;
        let unserved = if by == End::LastUnservedDial {
            let import_b = arm_import(&self.shares[b].doc);
            let k = self.fresh_key("peer");
            edit(&self.peers[q].docs[b], &k);
            let mut dial = tokio::spawn(self.dev_dial(b, self.peers[q].addr()));
            import_reached(&import_b, &mut dial).await;
            Some((import_b, dial))
        } else {
            None
        };
        if panic {
            let dialed = within(
                STOP_BOUND,
                "the dial into a panicking task",
                self.peer_dial(q, a, Cap::Own),
            )
            .await;
            assert!(
                !matches!(dialed, Ok(Verdict::Admitted)),
                "a peer synced with a task that panicked"
            );
            self.m.enrolled[q][a] = true;
        }
        let waiting = self.dev.holds().arm(Hold::DropWaiting);
        let dev = self.dev.clone();
        let id = self.shares[a].id.clone();
        let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
        bounded("the drop waits", waiting.reached()).await;
        if cancel {
            dropping.abort();
        }
        self.m.served.remove(&a);
        let await_drop = self.dev.holds().arm(Hold::AwaitDrop);
        waiting.release();
        let ending: tokio::task::JoinHandle<Result<()>> = match unserved {
            None => {
                let dev = self.dev.clone();
                let id = self.shares[b].id.clone();
                tokio::spawn(async move {
                    if by == End::CloseAll {
                        dev.close_all().await
                    } else {
                        dev.drop_share(&id).await
                    }
                })
            }
            Some((import_b, dial)) => {
                import_b.release();
                let verdict = bounded("the unserved dial", dial)
                    .await
                    .expect("dial task")
                    .unwrap_or_else(|e| panic!("the unserved dial: {e:#}"));
                assert!(matches!(verdict, Verdict::Admitted), "{verdict:?}");
                self.m.pinned_at_peer[q][b] = true;
                let dev = self.dev.clone();
                tokio::spawn(async move { dev.closed().await })
            }
        };
        let mut ending = ending;
        tokio::select! {
            ended = &mut ending => panic!(
                "the end by {by:?} returned while a dropping share held an import: {ended:?}"
            ),
            () = bounded("the end waits for the dropping share", await_drop.reached()) => {}
        }
        await_drop.release();
        settle().await;
        assert!(
            !ending.is_finished(),
            "the end by {by:?} returned after it reached the wait for a dropping share"
        );
        let blocking = BlockingHeld::take().await;
        import.release();
        let dropped = bounded("the drop", dropping).await;
        let ended = bounded("the end", ending).await.expect("end task");
        self.m.served.clear();
        self.m.stopped = by == End::CloseAll;
        self.m.close_panicked = ended.is_err();
        self.port_free_when_unbound(&format!("the end by {by:?} beside a held drop"));
        blocking.release().await;
        self.assert_quiet(a, "a drop beside the end").await;
        if cancel {
            assert!(
                dropped.is_err_and(|e| e.is_cancelled()),
                "the cancelled caller of the drop got a result"
            );
            if panic {
                settle().await;
                let log = log.take();
                let dropped = format!("drop share {} of a cancelled caller", share_id(a));
                assert!(
                    log.lines()
                        .any(|l| l.contains(&dropped) && l.contains("planted panic")),
                    "the panic of a drop whose caller was cancelled was lost: {log}"
                );
            }
        } else if panic {
            let e = dropped
                .expect("drop task")
                .expect_err("the drop reports the panic of its task");
            assert!(
                format!("{e:#}").contains("planted panic"),
                "the drop does not name the panic: {e:#}"
            );
        } else {
            dropped
                .expect("drop task")
                .unwrap_or_else(|e| panic!("the drop: {e:#}"));
        }
        if let Err(e) = &ended {
            assert!(
                panic && format!("{e:#}").contains("planted panic"),
                "the end by {by:?} failed: {e:#}"
            );
        }
        let vv = self.shares[a].doc.oplog_vv();
        bounded("held dial", held).await.expect("held task").ok();
        assert_eq!(
            self.shares[a].doc.oplog_vv(),
            vv,
            "a write into a dropped share after the end by {by:?}"
        );
        self.start(b).await;
    }

    /// Drop A with an import held, start A, drop A again: the second drop
    /// waits for the first one's import.
    async fn drop_start_drop_held(&mut self, a: usize) {
        let b = (a + 1) % SHARES;
        if !self.m.served.contains(&b) {
            self.start(b).await;
        }
        if !self.m.served.contains(&a) {
            self.start(a).await;
        }
        let Some(p) = self.admitted_peer(a) else {
            return;
        };
        self.count("DropStartDropHeld");
        let import = arm_import(&self.shares[a].doc);
        let k = self.fresh_key("peer");
        edit(&self.peers[p].docs[a], &k);
        let mut held = tokio::spawn(self.peer_dial(p, a, Cap::Own));
        import_reached(&import, &mut held).await;
        self.m.enrolled[p][a] = true;
        let waiting = self.dev.holds().arm(Hold::DropWaiting);
        let dev = self.dev.clone();
        let id = self.shares[a].id.clone();
        let first = tokio::spawn(async move { dev.drop_share(&id).await });
        bounded("the first drop waits", waiting.reached()).await;
        self.m.served.remove(&a);
        waiting.release();
        self.start(a).await;
        let await_drop = self.dev.holds().arm(Hold::AwaitDrop);
        let dev = self.dev.clone();
        let id = self.shares[a].id.clone();
        let mut second = tokio::spawn(async move { dev.drop_share(&id).await });
        tokio::select! {
            r = &mut second => panic!(
                "the second drop of a share returned while the first one's import was held: {r:?}"
            ),
            () = bounded("the second drop waits for the first", await_drop.reached()) => {}
        }
        self.m.served.remove(&a);
        await_drop.release();
        settle().await;
        assert!(
            !second.is_finished(),
            "the second drop returned after it reached the wait for the first one"
        );
        import.release();
        for (what, drop) in [("first drop", first), ("second drop", second)] {
            bounded(what, drop)
                .await
                .expect("drop task")
                .unwrap_or_else(|e| panic!("{what}: {e:#}"));
        }
        self.assert_quiet(a, "the second drop").await;
        let vv = self.shares[a].doc.oplog_vv();
        bounded("held peer", held).await.expect("peer task").ok();
        assert_eq!(
            self.shares[a].doc.oplog_vv(),
            vv,
            "a write after the second drop returned"
        );
    }

    /// A dial of A begins while A is not served and holds its import; A
    /// starts and drops. The drop waits for that dial.
    async fn dial_start_drop(&mut self, a: usize, other_served: bool) {
        let (b, scratch) = ((a + 1) % SHARES, (a + 2) % SHARES);
        if !self.peer_admits(a, 0) {
            return;
        }
        self.count(format!("DialStartDrop/other_served={other_served}"));
        self.serve_nothing().await;
        if self.m.stopped {
            self.start(scratch).await;
            self.drop_share(scratch).await;
        }
        if other_served {
            self.start(b).await;
        }
        let import = arm_import(&self.shares[a].doc);
        let k = self.fresh_key("peer");
        edit(&self.peers[0].docs[a], &k);
        let mut dial = tokio::spawn(self.dev_dial(a, self.peers[0].addr()));
        import_reached(&import, &mut dial).await;
        self.m.pinned_at_peer[0][a] = true;
        self.start(a).await;
        let waiting = self.dev.holds().arm(Hold::DropWaiting);
        let dev = self.dev.clone();
        let id = self.shares[a].id.clone();
        let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
        bounded("the drop waits", waiting.reached()).await;
        self.m.served.remove(&a);
        waiting.release();
        settle().await;
        assert!(
            !dropping.is_finished(),
            "the drop returned while a dial begun before the start of its share was in its import"
        );
        let blocking = BlockingHeld::take().await;
        import.release();
        bounded("the drop", dropping)
            .await
            .expect("drop task")
            .unwrap_or_else(|e| panic!("the drop: {e:#}"));
        self.port_free_when_unbound("a drop beside a dial begun before the start");
        blocking.release().await;
        self.assert_quiet(a, "a drop beside a dial begun before the start")
            .await;
        let vv = self.shares[a].doc.oplog_vv();
        bounded("the dial", dial).await.expect("dial task").ok();
        assert_eq!(
            self.shares[a].doc.oplog_vv(),
            vv,
            "a dial begun before the start wrote after the drop returned"
        );
    }

    /// A dial of S was called and still waits when S drops or `close_all`
    /// runs; S starts before or after the call. The dial then ends with the
    /// error of that stop, writes nothing and binds nothing. After a
    /// `close_all` a start binds again before the dial goes on.
    async fn waiting_dial_stop(
        &mut self,
        a: usize,
        waits: DialWaits,
        start_first: bool,
        by_close_all: bool,
    ) {
        let (b, scratch) = ((a + 1) % SHARES, (a + 2) % SHARES);
        if !self.peer_admits(a, 0) || (waits == DialWaits::OtherDial && !self.peer_admits(b, 1)) {
            return;
        }
        self.count(format!(
            "WaitingDialStop/{waits:?}/start_first={start_first}/close_all={by_close_all}"
        ));
        self.serve_nothing().await;
        if self.m.stopped {
            self.start(scratch).await;
            self.drop_share(scratch).await;
        }
        let k = self.fresh_key("peer");
        edit(&self.peers[0].docs[a], &k);
        let import_b = arm_import(&self.shares[b].doc);

        if waits == DialWaits::TaskStart {
            if start_first {
                self.start(a).await;
            }
            let called = self.dev.holds().arm(Hold::DialCalled);
            let dial = tokio::spawn(self.dev_dial(a, self.peers[0].addr()));
            bounded("the dial is called", called.reached()).await;
            if !start_first {
                self.start(a).await;
            }
            self.stop_beside_waiting_dial(a, by_close_all).await;
            let vv = self.shares[a].doc.oplog_vv();
            if by_close_all {
                self.start(b).await;
            }
            self.refused_waiting_dial(a, by_close_all, vv, &called, dial)
                .await;
            import_b.release();
            return;
        }

        // A drop needs a served share, so the first binder has bound; a
        // `close_all` comes while the first binder still has the gate.
        let first_hold = self.dev.holds().arm(if by_close_all {
            Hold::BinderHasGate
        } else {
            Hold::BoundNotInstalled
        });
        let first = match waits {
            DialWaits::OwnStart => {
                let start = self.start_owned(a);
                tokio::spawn(async move { start.await.map(Some) })
            }
            DialWaits::OtherStart => {
                let start = self.start_owned(b);
                tokio::spawn(async move { start.await.map(Some) })
            }
            DialWaits::OtherDial => {
                let k = self.fresh_key("peer");
                edit(&self.peers[1].docs[b], &k);
                let dial = self.dev_dial(b, self.peers[1].addr());
                tokio::spawn(async move { dial.await.map(|_| None) })
            }
            DialWaits::TaskStart => unreachable!("handled above"),
        };
        bounded("the first binder", first_hold.reached()).await;
        let own_start = waits != DialWaits::OwnStart;
        let mut start = (own_start && start_first).then(|| tokio::spawn(self.start_owned(a)));
        settle().await;
        let dial = tokio::spawn(self.dev_dial(a, self.peers[0].addr()));
        settle().await;
        if own_start && !start_first && by_close_all {
            start = Some(tokio::spawn(self.start_owned(a)));
            settle().await;
        }

        if by_close_all {
            self.stop_beside_waiting_dial(a, true).await;
            let vv = self.shares[a].doc.oplog_vv();
            self.refused_waiting_dial(a, true, vv, &first_hold, dial)
                .await;
            let first = bounded("the first binder", first).await.expect("task");
            let mut bound = None;
            if waits == DialWaits::OtherDial {
                let e = first.expect_err("a dial that close_all overtook");
                assert!(e.downcast_ref::<EndpointStopped>().is_some(), "{e:#}");
            } else {
                bound = first.unwrap_or_else(|e| panic!("the first start: {e:#}"));
                self.m
                    .served
                    .insert(if waits == DialWaits::OwnStart { a } else { b });
            }
            if let Some(start) = start {
                let addr = bounded("start", start).await.expect("task");
                bound = Some(addr.unwrap_or_else(|e| panic!("start: {e:#}")));
                self.m.served.insert(a);
            }
            self.bound(&bound.expect("a start bound the endpoint"), true);
            self.m.stopped = false;
            import_b.release();
            return;
        }

        let mut at_gate = self.dev.holds().arm(Hold::BinderHasGate);
        first_hold.release();
        bounded("the next binder has the gate", at_gate.reached()).await;
        if let Some(start) = start {
            let next = self.dev.holds().arm(Hold::BinderHasGate);
            at_gate.release();
            at_gate = next;
            bounded("start", start)
                .await
                .expect("task")
                .unwrap_or_else(|e| panic!("start: {e:#}"));
            bounded("the dial has the gate", at_gate.reached()).await;
        } else if own_start {
            bounded("start", self.start_raw(a, None))
                .await
                .unwrap_or_else(|e| panic!("start: {e:#}"));
        }
        let addr = self.dev_addr();
        self.bound(&addr, true);
        self.m.served.insert(a);
        if waits == DialWaits::OtherStart {
            self.m.served.insert(b);
        }
        self.stop_beside_waiting_dial(a, false).await;
        let vv = self.shares[a].doc.oplog_vv();
        self.refused_waiting_dial(a, false, vv, &at_gate, dial)
            .await;
        import_b.release();
        bounded("the first binder", first)
            .await
            .expect("task")
            .unwrap_or_else(|e| panic!("the first binder: {e:#}"));
        if waits == DialWaits::OtherDial {
            self.m.pinned_at_peer[1][b] = true;
            bounded("the close after the last dial", self.dev.closed())
                .await
                .unwrap_or_else(|e| panic!("{e:#}"));
        }
    }

    /// The stop of `waiting_dial_stop`, with nothing released: it does not
    /// wait for the dial that waits.
    async fn stop_beside_waiting_dial(&mut self, a: usize, by_close_all: bool) {
        if by_close_all {
            bounded("close_all beside a waiting dial", self.dev.close_all())
                .await
                .unwrap_or_else(|e| panic!("{e:#}"));
            self.m.served.clear();
            self.m.stopped = true;
        } else {
            bounded(
                "the drop beside a waiting dial",
                self.dev.drop_share(&self.shares[a].id),
            )
            .await
            .unwrap_or_else(|e| panic!("{e:#}"));
            self.m.served.remove(&a);
        }
    }

    /// Lets the dial of `a` go on after the stop returned with the doc at
    /// `vv`: the dial ends with the error of the stop.
    async fn refused_waiting_dial(
        &self,
        a: usize,
        by_close_all: bool,
        vv: VersionVector,
        held: &HoldPoint,
        dial: tokio::task::JoinHandle<Result<Verdict>>,
    ) {
        if !by_close_all {
            settle().await;
            assert!(
                dial.is_finished(),
                "a dial of the share still ran when the drop returned"
            );
        }
        // After a drop no start runs here, so only the dial could bind.
        let binds = (!by_close_all).then(|| self.dev.holds().arm(Hold::BoundNotInstalled));
        held.release();
        let ended = async {
            match &binds {
                None => dial.await,
                Some(binds) => tokio::select! {
                    ended = dial => ended,
                    () = binds.reached() => {
                        panic!("a dial called before the drop of its share bound the endpoint")
                    }
                },
            }
        };
        let result = bounded("the waiting dial", ended).await.expect("dial task");
        assert_eq!(
            self.shares[a].doc.oplog_vv(),
            vv,
            "a dial called before the stop of its share wrote after the stop returned"
        );
        let e = result.expect_err("a dial called before the stop of its share ran after it");
        assert!(
            if by_close_all {
                e.downcast_ref::<EndpointStopped>().is_some()
            } else {
                e.downcast_ref::<DialStopped>().is_some()
            },
            "a dial called before a stop got another error than the stop gives: {e:#}"
        );
        if let Some(binds) = binds {
            binds.release();
        }
    }

    /// A handshake is held before its route while the endpoint ends by `by`:
    /// the end waits for it; after it the port is free and A is untouched.
    async fn end_beside_held_handshake(&mut self, by: End) {
        let (a, b, p, q) = (0, 1, 0, 1);
        if !self.dev_admits(a, p, Cap::Own)
            || (by == End::LastUnservedDial && !self.peer_admits(b, q))
        {
            return;
        }
        self.count(format!("EndBesideHeldHandshake/{by:?}"));
        self.serve_nothing().await;
        let unserved = if by == End::LastUnservedDial {
            if self.m.stopped {
                self.start(a).await;
                self.drop_share(a).await;
            }
            let import_b = arm_import(&self.shares[b].doc);
            let k = self.fresh_key("peer");
            edit(&self.peers[q].docs[b], &k);
            let mut dial = tokio::spawn(self.dev_dial(b, self.peers[q].addr()));
            import_reached(&import_b, &mut dial).await;
            self.new_bind();
            Some((import_b, dial))
        } else {
            self.start(a).await;
            None
        };
        let hold = self.dev.holds().arm(Hold::Handshake);
        let held = tokio::spawn(self.peer_dial(p, a, Cap::Own));
        bounded("handshake hold", hold.reached()).await;
        let roster = self.dev_roster(a).await;
        let dev_vv = self.shares[a].doc.oplog_vv();
        let peer_vv = self.peers[p].docs[a].oplog_vv();
        let ending: tokio::task::JoinHandle<Result<()>> = match unserved {
            None => {
                let dev = self.dev.clone();
                let id = self.shares[a].id.clone();
                tokio::spawn(async move {
                    if by == End::CloseAll {
                        dev.close_all().await
                    } else {
                        dev.drop_share(&id).await
                    }
                })
            }
            Some((import_b, dial)) => {
                import_b.release();
                let verdict = bounded("the unserved dial", dial)
                    .await
                    .expect("dial task")
                    .unwrap_or_else(|e| panic!("the unserved dial: {e:#}"));
                assert!(matches!(verdict, Verdict::Admitted), "{verdict:?}");
                self.m.pinned_at_peer[q][b] = true;
                let dev = self.dev.clone();
                tokio::spawn(async move { dev.closed().await })
            }
        };
        settle().await;
        assert!(
            !ending.is_finished(),
            "the end by {by:?} returned while a handshake was held"
        );
        hold.release();
        bounded("the end", ending)
            .await
            .expect("end task")
            .unwrap_or_else(|e| panic!("the end by {by:?}: {e:#}"));
        self.m.served.clear();
        self.m.stopped = by == End::CloseAll;
        self.port_free_when_unbound(&format!("the end by {by:?} beside a held handshake"));
        settle().await;
        if held.is_finished() {
            let verdict = held.await.expect("held peer");
            assert!(
                !matches!(verdict, Ok(Verdict::Admitted)),
                "the held peer was admitted beside the end by {by:?}"
            );
        } else {
            // The closed endpoint never answers this handshake.
            held.abort();
        }
        self.assert_untouched(p, a, &roster, &dev_vv, &peer_vv)
            .await;
        self.check().await;
        self.start(a).await;
    }

    /// S ends, served or not, while a dial of it is at `step`: when the end
    /// returns, the task of the dial has ended and its panic is in the error.
    /// Without a dial the end is Ok. A dial of another share goes on, and its
    /// panic is no error of S or of the last drop that closes the endpoint.
    async fn end_share(
        &mut self,
        a: usize,
        served: bool,
        endpoint: EndpointIs,
        step: DialStep,
        panics: bool,
    ) {
        const RAN: &str = "a dial of the share still ran when the teardown returned";
        let b = (a + 1) % SHARES;
        if !self.peer_admits(a, 0) || !self.peer_admits(b, 1) {
            return;
        }
        self.count(format!(
            "EndShare/served={served}/{endpoint:?}/{step:?}/panics={panics}"
        ));
        let (log, _subscriber) = CapturedLog::install();
        self.serve_nothing().await;
        if self.m.stopped {
            self.start(b).await;
            self.drop_share(b).await;
        }
        let mut other = None;
        if endpoint == EndpointIs::Bound {
            self.start(b).await;
            let k = self.fresh_key("peer");
            edit(&self.peers[1].docs[b], &k);
            let import = arm_import(&self.shares[b].doc);
            let mut dial = tokio::spawn(self.dev_dial(b, self.peers[1].addr()));
            import_reached(&import, &mut dial).await;
            other = Some((import, dial));
        }
        if served {
            self.start(a).await;
        }

        let k = self.fresh_key("peer");
        edit(&self.peers[0].docs[a], &k);
        let alive = Arc::new(());
        let running = Arc::downgrade(&alive);
        // Before its import a panic would hide why the dial ended.
        let panics_at_end = Arc::new(AtomicBool::new(panics && step != DialStep::Import));
        let dialling = self.dev_dial_with(
            a,
            self.peers[0].addr(),
            DialAlive {
                _alive: alive,
                panics: panics_at_end.clone(),
            },
        );
        let mut first = None;
        let mut closing = None;
        // The share whose import runs while the endpoint closes.
        let mut held_in_close = None;
        let (hold, mut dial) = match step {
            DialStep::NoDial => {
                drop(dialling);
                (None, None)
            }
            DialStep::TaskStart => {
                let hold = self.dev.holds().arm(Hold::DialCalled);
                let dial = tokio::spawn(dialling);
                bounded("the dial is called", hold.reached()).await;
                (Some(hold), Some(dial))
            }
            DialStep::Gate => {
                let hold = self.dev.holds().arm(Hold::BinderHasGate);
                first = Some(tokio::spawn(self.start_owned(b)));
                bounded("the first binder", hold.reached()).await;
                let dial = tokio::spawn(dialling);
                settle().await;
                (Some(hold), Some(dial))
            }
            DialStep::Binding => {
                let hold = self.dev.holds().arm(Hold::BoundNotInstalled);
                let dial = tokio::spawn(dialling);
                bounded("the dial binds", hold.reached()).await;
                (Some(hold), Some(dial))
            }
            DialStep::Import => {
                if endpoint == EndpointIs::Unbound {
                    self.start(b).await;
                }
                let hold = arm_import(&self.shares[a].doc);
                let mut dial = tokio::spawn(dialling);
                import_reached(&hold, &mut dial).await;
                panics_at_end.store(panics, Ordering::SeqCst);
                self.new_bind();
                self.m.pinned_at_peer[0][a] = true;
                (Some(hold), Some(dial))
            }
            DialStep::Close { other_panics } => {
                let last = (a + 2) % SHARES;
                self.start(last).await;
                let k = self.fresh_key("peer");
                edit(&self.peers[1].docs[b], &k);
                let import = arm_import(&self.shares[b].doc);
                let other_panics_at_end = Arc::new(AtomicBool::new(false));
                let mut other = tokio::spawn(self.dev_dial_with(
                    b,
                    self.peers[1].addr(),
                    DialAlive {
                        _alive: Arc::new(()),
                        panics: other_panics_at_end.clone(),
                    },
                ));
                import_reached(&import, &mut other).await;
                other_panics_at_end.store(other_panics, Ordering::SeqCst);
                self.m.pinned_at_peer[1][b] = true;
                other.abort();
                settle().await;
                closing = Some(self.close_by_last_drop(last).await);
                held_in_close = Some((b, other_panics, Some(import)));
                let dial = tokio::spawn(dialling);
                settle().await;
                (None, Some(dial))
            }
        };

        match (endpoint, step) {
            (EndpointIs::Stopped, DialStep::Import) => {
                let dev = self.dev.clone();
                closing = Some(tokio::spawn(async move { dev.close_all().await }));
                self.m.stopped = true;
                held_in_close = Some((a, panics, None));
                eventually("the close begins", || self.dev.endpoint_addr().is_none()).await;
            }
            (EndpointIs::Stopped, _) => self.close_all().await,
            (EndpointIs::Unbound, DialStep::Import) => {
                // Its caller leaves, so the drop of the last served share
                // closes the endpoint although the import still runs.
                dial.take().expect("a dial runs").abort();
                settle().await;
                closing = Some(self.close_by_last_drop(b).await);
                held_in_close = Some((a, panics, None));
            }
            _ => {}
        }

        let (dev, id) = (self.dev.clone(), self.shares[a].id.clone());
        let mut ending = tokio::spawn(async move { dev.end_share(&id).await });
        if matches!(step, DialStep::Binding | DialStep::Import) {
            assert!(!returned_early(&mut ending).await, "{RAN}");
            hold.as_ref().expect("the dial is held").release();
        }
        let ended = if matches!(step, DialStep::Close { .. }) {
            let what = "the end of a share beside the held import of another share";
            within(STOP_BOUND, what, ending).await
        } else {
            bounded("the teardown", ending).await
        }
        .expect("task");
        assert_eq!(running.strong_count(), 0, "{RAN}");
        self.m.served.remove(&a);
        if panics {
            let e = ended.expect_err("the teardown lost the panic of a dial");
            assert!(format!("{e:#}").contains(PLANTED_AT_END), "{e:#}");
        } else {
            ended.unwrap_or_else(|e| panic!("the teardown failed: {e:#}"));
        }

        if let Some(closing) = closing {
            let (held, panicked, import) = held_in_close.expect("the close waits for an import");
            if let Some(import) = import {
                import.release();
            }
            let closed = bounded("the close beside the teardown", closing)
                .await
                .expect("task");
            if endpoint == EndpointIs::Stopped {
                assert_eq!(closed.is_err(), panicked, "{closed:?}");
            } else {
                closed.unwrap_or_else(|e| {
                    panic!("the last drop failed for the work of another share: {e:#}")
                });
                self.assert_logged(&log, held, PLANTED_AT_END, panicked);
            }
            self.m.close_panicked = panicked;
        }
        if let Some(dial) = dial {
            let result = bounded("the ended dial", dial).await.expect("dial task");
            if step != DialStep::Import && !panics {
                let e = result.expect_err("a dial called before the end of its share ran");
                assert!(e.downcast_ref::<DialStopped>().is_some(), "{e:#}");
            }
        }
        if let Some(first) = first {
            hold.expect("the first binder is held").release();
            let addr = bounded("the first binder", first)
                .await
                .expect("task")
                .unwrap_or_else(|e| panic!("the first start: {e:#}"));
            self.bound(&addr, true);
            self.m.served.insert(b);
            self.m.stopped = false;
        }
        if let Some((import, dial)) = other {
            import.release();
            let result = bounded("the dial of the other share", dial)
                .await
                .expect("dial task");
            assert!(
                matches!(result, Ok(Verdict::Admitted)),
                "the teardown ended a dial of another share: {result:?}"
            );
            self.m.pinned_at_peer[1][b] = true;
        }
    }

    /// The drop of `last`, the only served share, on its way to the close of
    /// the endpoint, which an import still holds.
    async fn close_by_last_drop(&mut self, last: usize) -> tokio::task::JoinHandle<Result<()>> {
        let (dev, id) = (self.dev.clone(), self.shares[last].id.clone());
        let closing = tokio::spawn(async move { dev.drop_share(&id).await });
        self.m.served.remove(&last);
        eventually("the close begins", || self.dev.endpoint_addr().is_none()).await;
        closing
    }

    /// The log has an error with the panic and the share it came from, or
    /// no line with the panic.
    fn assert_logged(&self, log: &CapturedLog, s: usize, panic: &str, panicked: bool) {
        let log = log.take();
        let errors = log
            .lines()
            .filter(|l| l.contains("ERROR") && l.contains(panic))
            .collect::<Vec<_>>();
        assert_eq!(
            !errors.is_empty(),
            panicked,
            "the log has a panic of a share as an error exactly when one happened: {log}"
        );
        assert!(
            errors.iter().all(|l| l.contains(&self.shares[s].id)),
            "the logged panic does not name its share {}: {errors:?}",
            self.shares[s].id
        );
    }

    /// The task of a dial for a share that is not served panics. The endpoint
    /// closes at the end of that dial, or later at the drop of the last served
    /// share, which does not fail for it. The panic reaches the log.
    async fn unserved_dial_panics(&mut self, beside_served: bool) {
        let (b, q) = (1, 1);
        if !self.peer_admits(b, q) {
            return;
        }
        self.count(if beside_served {
            "LastDropAfterPanic"
        } else {
            "UnservedDialPanics"
        });
        self.serve_nothing().await;
        if self.m.stopped || beside_served {
            self.start(0).await;
        }
        if !beside_served {
            self.serve_nothing().await;
        }
        let (log, _subscriber) = CapturedLog::install();
        let planted = "planted panic in an unserved dial";
        let dialed = bounded(
            "a panicking unserved dial",
            self.dev.dial(
                &self.shares[b].id,
                self.peers[q].addr(),
                self.m.stored_port,
                move |_conn: Connection| async move {
                    if !planted.is_empty() {
                        panic!("{planted}");
                    }
                    Ok(())
                },
            ),
        )
        .await;
        dialed.expect_err("a dial whose task panicked is Ok");
        if beside_served {
            bounded("the last drop", self.dev.drop_share(&self.shares[0].id))
                .await
                .unwrap_or_else(|e| {
                    panic!("the last drop failed for the work of another share: {e:#}")
                });
            self.m.served.remove(&0);
        }
        self.m.close_panicked = true;
        bounded("the close after the panicked dial", self.dev.closed())
            .await
            .expect_err("the close keeps the panic of the dial");
        settle().await;
        self.assert_logged(&log, b, planted, true);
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
    for by in [End::CloseAll, End::LastDrop, End::LastUnservedDial] {
        for inbound in [true, false] {
            for panic in [false, true] {
                seqs.push(vec![EndBesideHeldDrop {
                    by,
                    inbound,
                    panic,
                    cancel: false,
                }]);
            }
        }
    }
    seqs.push(vec![Overlap(Pair::DropStartDropHeld(0))]);
    for other_served in [false, true] {
        seqs.push(vec![Overlap(Pair::DialStartDrop(0, other_served))]);
    }
    seqs.push(vec![Start(0), Start(1), own(0, 0), Drop(0), own(0, 0)]);
    for by in [End::CloseAll, End::LastDrop, End::LastUnservedDial] {
        seqs.push(vec![EndBesideHeldDrop {
            by,
            inbound: true,
            panic: true,
            cancel: true,
        }]);
    }
    seqs.push(vec![UnservedDialPanics]);
    for by in [End::CloseAll, End::LastDrop, End::LastUnservedDial] {
        seqs.push(vec![EndBesideHeldHandshake { by }]);
    }
    seqs.push(vec![
        UnservedDialPanics,
        Dial { share: 0, peer: 0 },
        UnservedDialPanics,
        DialTimesOut(0),
        UnservedDialPanics,
        EndBesideHeldHandshake {
            by: End::LastUnservedDial,
        },
    ]);
    seqs.push(vec![
        UnservedDialPanics,
        DialNoHandshake {
            share: 0,
            by: StopBy::Caller,
        },
    ]);
    for pair in waiting_dial_stops(0) {
        seqs.push(vec![Overlap(pair)]);
    }
    seqs.extend(share_ends(0).into_iter().map(|op| vec![op]));
    seqs.push(vec![LastDropAfterPanic, Dial { share: 0, peer: 0 }]);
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
        s.clone().prop_map(Pair::DropStartDropHeld),
        (s.clone(), any::<bool>()).prop_map(|(a, other)| Pair::DialStartDrop(a, other)),
        s.clone()
            .prop_flat_map(|s| proptest::sample::select(waiting_dial_stops(s))),
    ];
    let end = prop_oneof![
        Just(End::CloseAll),
        Just(End::LastDrop),
        Just(End::LastUnservedDial)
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
        1 => (end.clone(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(by, inbound, panic, cancel)| Op::EndBesideHeldDrop { by, inbound, panic, cancel }),
        1 => end.prop_map(|by| Op::EndBesideHeldHandshake { by }),
        1 => Just(Op::UnservedDialPanics),
        1 => Just(Op::LastDropAfterPanic),
        2 => (0..SHARES).prop_flat_map(|s| proptest::sample::select(share_ends(s))),
    ]
}

fn is_dial_no_handshake(ops: &[Op]) -> bool {
    ops.iter()
        .any(|op| matches!(op, Op::DialNoHandshake { .. }))
}

fn is_stop_wait(ops: &[Op]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            Op::EndBesideHeldDrop { .. }
                | Op::EndBesideHeldHandshake { .. }
                | Op::UnservedDialPanics
                | Op::LastDropAfterPanic
                | Op::Overlap(Pair::DropStartDropHeld(_) | Pair::DialStartDrop(..))
        )
    })
}

fn is_called_dial_stop(ops: &[Op]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            Op::EndShare { .. } | Op::Overlap(Pair::WaitingDialStop { .. })
        )
    })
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

/// A stop of the endpoint or a drop of a share returns only after every
/// earlier work of that share or endpoint ended: the fixed sequences of the
/// three ends beside a held drop, the second drop of a share and the dial
/// from before the start.
#[test]
#[serial]
fn device_endpoint_stop_waits_for_earlier_work() {
    let Some(counts) = run_fixed(is_stop_wait) else {
        return;
    };
    let counts = counts.lock().unwrap();
    let mut required = vec![
        "DropStartDropHeld".to_owned(),
        "DialStartDrop/other_served=false".to_owned(),
        "DialStartDrop/other_served=true".to_owned(),
    ];
    required.push("UnservedDialPanics".to_owned());
    required.push("LastDropAfterPanic".to_owned());
    for by in ["CloseAll", "LastDrop", "LastUnservedDial"] {
        for inbound in [true, false] {
            for panic in [false, true] {
                required.push(format!(
                    "EndBesideHeldDrop/{by}/inbound={inbound}/panic={panic}/cancel=false"
                ));
            }
        }
        required.push(format!(
            "EndBesideHeldDrop/{by}/inbound=true/panic=true/cancel=true"
        ));
        required.push(format!("EndBesideHeldHandshake/{by}"));
    }
    assert_drawn(&counts, &required);
}

fn assert_drawn(counts: &BTreeMap<String, usize>, required: &[String]) {
    for required in required {
        assert!(
            counts.get(required).copied().unwrap_or(0) > 0,
            "draw {required} never ran"
        );
    }
}

/// A stop of the endpoint or the end of a share ends every dial called
/// before it, at each step of the dial: the fixed sequences with
/// `WaitingDialStop` and `EndShare`.
#[test]
#[serial]
fn device_endpoint_stop_ends_called_dials() {
    let Some(counts) = run_fixed(is_called_dial_stop) else {
        return;
    };
    let counts = counts.lock().unwrap();
    let mut required = Vec::new();
    for waits in DialWaits::ALL {
        for start_first in waits.orders() {
            for by_close_all in [false, true] {
                required.push(format!(
                    "WaitingDialStop/{waits:?}/start_first={start_first}/close_all={by_close_all}"
                ));
            }
        }
    }
    for op in share_ends(0) {
        let Op::EndShare {
            served,
            endpoint,
            dial,
            panics,
            ..
        } = op
        else {
            unreachable!("share_ends draws only EndShare")
        };
        required.push(format!(
            "EndShare/served={served}/{endpoint:?}/{dial:?}/panics={panics}"
        ));
    }
    assert_drawn(&counts, &required);
}

/// A dial task that the runtime refuses at its shutdown is dropped where it
/// spawns, under the device lock; that drop must not take the lock again.
#[test]
#[serial]
fn a_dial_task_refused_at_shutdown_leaves_the_device_lock_free() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let dev = IrohAdvertiser::new();
    let registered = dev.holds().arm(Hold::DialRegistered);
    let dialing = dev.clone();
    let peer = EndpointAddr::new(iroh::SecretKey::generate().public());
    let _dial = rt.spawn(async move {
        dialing
            .dial("share-c2", peer, None, |_conn| async { Ok(()) })
            .await
    });
    rt.block_on(bounded("the dial registers", registered.reached()));
    let handle = rt.handle().clone();
    rt.shutdown_background();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while !handle.spawn(std::future::pending::<()>()).is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        tx.send(()).expect("the test waits");
    });
    rx.recv_timeout(BOUND)
        .unwrap_or_else(|e| panic!("the runtime never refused a task: {e}"));
    registered.release();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        tx.send(futures::executor::block_on(dev.is_active("share-c2")))
            .expect("the test waits");
    });
    let active = rx
        .recv_timeout(BOUND)
        .unwrap_or_else(|e| panic!("the device lock stays taken after a refused dial task: {e}"));
    assert!(!active, "a share that never started is served");
}

/// One device endpoint serves every share, admits exactly the peers each
/// share's roster admits, and stops every connection, task and dial of a
/// share before its drop returns: the fixed sequences, one per required draw.
#[test]
#[serial]
fn device_endpoint_fixed_sequences() {
    let Some(counts) = run_fixed(|ops| {
        !is_dial_no_handshake(ops) && !is_stop_wait(ops) && !is_called_dial_stop(ops)
    }) else {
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

/// Runs `work` on a fresh rig, on a stack that holds two binds.
fn on_a_rig<Fut: Future<Output = ()>>(work: impl FnOnce(Rig) -> Fut + Send) {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(s, || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async { work(Rig::new(Arc::default()).await.expect("rig")).await });
                rt.shutdown_timeout(Duration::from_secs(1));
            })
            .expect("spawn the case thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    });
}

/// True when `stop` ended although an import that it must wait for is held.
async fn returned_early(stop: &mut tokio::task::JoinHandle<Result<()>>) -> bool {
    tokio::time::timeout(Duration::from_secs(2), stop)
        .await
        .is_ok()
}

/// Every import of a dial that began before its share was served, with and
/// without another served share: the drop of the share waits for it.
#[test]
#[serial]
fn a_drop_waits_for_a_dial_begun_before_the_start() {
    let early: Vec<bool> = [true, false]
        .into_iter()
        .filter(|&other_served| {
            let mut early = false;
            on_a_rig(|mut rig| {
                let early = &mut early;
                async move {
                    if other_served {
                        rig.start(1).await;
                    }
                    let import = arm_import(&rig.shares[0].doc);
                    let k = rig.fresh_key("peer");
                    edit(&rig.peers[0].docs[0], &k);
                    let dial = tokio::spawn(rig.dev_dial(0, rig.peers[0].addr()));
                    bounded("import hold", import.reached()).await;
                    bounded("start", rig.start_raw(0, None))
                        .await
                        .expect("start");
                    let (dev, id) = (rig.dev.clone(), rig.shares[0].id.clone());
                    let mut dropping = tokio::spawn(async move { dev.drop_share(&id).await });
                    *early = returned_early(&mut dropping).await;
                    import.release();
                    bounded("dial", dial).await.expect("dial task").ok();
                }
            });
            early
        })
        .collect();
    assert!(
        early.is_empty(),
        "the drop returned while a dial of the share was in its import, other share served: {early:?}"
    );
}

/// A panic in a task of a share stays reported by the stop of the share when
/// later work of the share runs between the panic and the stop.
#[test]
#[serial]
fn a_stop_reports_a_panic_that_later_work_of_the_share_followed() {
    let lost: Vec<bool> = [true, false]
        .into_iter()
        .filter(|&by_close_all| {
            let mut lost = false;
            on_a_rig(|mut rig| {
                let lost = &mut lost;
                async move {
                    let panicking = rig.peers[1].addr().id;
                    let on_connected: OnPeerConnected = Arc::new(move |_, addr| {
                        if addr.id == panicking {
                            panic!("planted panic before later work")
                        }
                    });
                    rig.start_with(0, Some(on_connected)).await;
                    let dialed = bounded("panicking task", rig.peer_dial(1, 0, Cap::Own)).await;
                    assert!(!matches!(dialed, Ok(Verdict::Admitted)), "{dialed:?}");
                    let later = bounded("later work", rig.peer_dial(0, 0, Cap::Own)).await;
                    assert!(matches!(later, Ok(Verdict::Admitted)), "{later:?}");
                    let stopped = if by_close_all {
                        bounded("close_all", rig.dev.close_all()).await
                    } else {
                        bounded("drop", rig.dev.drop_share(&rig.shares[0].id)).await
                    };
                    *lost = !stopped.is_err_and(|e| {
                        format!("{e:#}").contains("planted panic before later work")
                    });
                }
            });
            lost
        })
        .collect();
    assert!(
        lost.is_empty(),
        "the stop lost the panic of an earlier task, by close_all: {lost:?}"
    );
}

/// Every stop (`close_all`, the last drop) beside another share that still
/// drops, its import inbound or outbound: the stop waits for that import.
#[test]
#[serial]
fn a_stop_waits_for_a_share_that_still_drops() {
    let early: Vec<(bool, bool)> = [(true, true), (true, false), (false, true), (false, false)]
        .into_iter()
        .filter(|&(by_close_all, inbound)| {
            let mut early = false;
            on_a_rig(|mut rig| {
                let early = &mut early;
                async move {
                    rig.start(0).await;
                    rig.start(1).await;
                    let import = arm_import(&rig.shares[0].doc);
                    let k = rig.fresh_key("peer");
                    edit(&rig.peers[0].docs[0], &k);
                    let held = if inbound {
                        tokio::spawn(rig.peer_dial(0, 0, Cap::Own))
                    } else {
                        tokio::spawn(rig.dev_dial(0, rig.peers[0].addr()))
                    };
                    bounded("import hold", import.reached()).await;
                    let waiting = rig.dev.holds().arm(Hold::DropWaiting);
                    let (dev, id) = (rig.dev.clone(), rig.shares[0].id.clone());
                    let dropping = tokio::spawn(async move { dev.drop_share(&id).await });
                    bounded("the first drop waits", waiting.reached()).await;
                    waiting.release();
                    let (dev, id) = (rig.dev.clone(), rig.shares[1].id.clone());
                    let mut stopping = tokio::spawn(async move {
                        if by_close_all {
                            dev.close_all().await
                        } else {
                            dev.drop_share(&id).await
                        }
                    });
                    *early = returned_early(&mut stopping).await;
                    import.release();
                    bounded("first drop", dropping)
                        .await
                        .expect("drop task")
                        .expect("first drop");
                    held.abort();
                }
            });
            early
        })
        .collect();
    assert!(
        early.is_empty(),
        "the stop returned while a dropping share was in its import, (by close_all, inbound): {early:?}"
    );
}

/// Every dial of a share that waits for the bind gate while the share starts
/// and drops: it writes nothing after the drop returned. The gate is held
/// before it by the start of the share itself, by another start, or by a dial
/// for another share.
#[test]
#[serial]
fn a_drop_ends_a_dial_that_waits_for_the_bind_gate() {
    let late: Vec<&str> = ["own start", "other start", "other dial"]
        .into_iter()
        .filter(|&binder| {
            let mut wrote = false;
            on_a_rig(|mut rig| {
                let wrote = &mut wrote;
                async move {
                    let import_b = arm_import(&rig.shares[1].doc);
                    let installing = rig.dev.holds().arm(Hold::BoundNotInstalled);
                    let first = match binder {
                        "own start" => {
                            let start = rig.start_owned(0);
                            tokio::spawn(async move { start.await.map(drop) })
                        }
                        "other start" => {
                            let start = rig.start_owned(1);
                            tokio::spawn(async move { start.await.map(drop) })
                        }
                        _ => {
                            let k = rig.fresh_key("peer");
                            edit(&rig.peers[1].docs[1], &k);
                            let dial = rig.dev_dial(1, rig.peers[1].addr());
                            tokio::spawn(async move { dial.await.map(drop) })
                        }
                    };
                    bounded("bound, not installed", installing.reached()).await;
                    let at_gate = rig.dev.holds().arm(Hold::BinderHasGate);
                    let k = rig.fresh_key("peer");
                    edit(&rig.peers[0].docs[0], &k);
                    let dial = tokio::spawn(rig.dev_dial(0, rig.peers[0].addr()));
                    settle().await;
                    installing.release();
                    bounded("the dial has the gate", at_gate.reached()).await;
                    if binder != "own start" {
                        bounded("start", rig.start_raw(0, None))
                            .await
                            .expect("start");
                    }
                    let (dev, id) = (rig.dev.clone(), rig.shares[0].id.clone());
                    let doc = rig.shares[0].doc.clone();
                    let dropping = tokio::spawn(async move {
                        let dropped = dev.drop_share(&id).await;
                        (dropped, doc.oplog_vv())
                    });
                    settle().await;
                    at_gate.release();
                    let (dropped, vv) = bounded("drop", dropping).await.expect("drop task");
                    dropped.expect("drop");
                    bounded("dial", dial).await.expect("dial task").ok();
                    *wrote = rig.shares[0].doc.oplog_vv() != vv;
                    import_b.release();
                    bounded("first binder", first)
                        .await
                        .expect("binder task")
                        .expect("first binder");
                }
            });
            wrote
        })
        .collect();
    assert!(
        late.is_empty(),
        "a dial that began before the drop wrote into the share after the drop returned, gate held before it by: {late:?}"
    );
}

#[test]
#[serial]
fn a_teardown_reports_no_panic_of_another_share() {
    let mut out = Vec::new();
    for dial_waits in [false, true] {
        let out = &mut out;
        on_a_rig(|mut rig| async move {
            rig.start_owned(2).await.expect("start");
            let k = rig.fresh_key("peer");
            edit(&rig.peers[1].docs[1], &k);
            let import = arm_import(&rig.shares[1].doc);
            let panics = Arc::new(AtomicBool::new(false));
            let mut other = tokio::spawn(rig.dev_dial_with(
                1,
                rig.peers[1].addr(),
                DialAlive {
                    _alive: Arc::new(()),
                    panics: panics.clone(),
                },
            ));
            import_reached(&import, &mut other).await;
            panics.store(true, Ordering::SeqCst);
            other.abort();
            settle().await;
            let (dev, id) = (rig.dev.clone(), rig.shares[2].id.clone());
            let closing = tokio::spawn(async move { dev.drop_share(&id).await });
            eventually("closing", || rig.dev.endpoint_addr().is_none()).await;
            let dial = dial_waits.then(|| tokio::spawn(rig.dev_dial(0, rig.peers[0].addr())));
            settle().await;
            let (dev, id) = (rig.dev.clone(), rig.shares[0].id.clone());
            let mut ending = tokio::spawn(async move { dev.end_share(&id).await });
            let early = tokio::time::timeout(Duration::from_secs(2), &mut ending).await;
            import.release();
            let (early, ended) = match early {
                Ok(r) => (true, r),
                Err(_) => (false, bounded("end", ending).await),
            };
            out.push(format!(
                "dial of S waits={dial_waits}: end of S before the other import ended={early}, result {:?}",
                ended.unwrap().map_err(|e| format!("{e:#}"))
            ));
            let _ = closing.await;
            if let Some(dial) = dial {
                let _ = dial.await;
            }
        });
    }
    eprintln!("the ends of S: {out:#?}");
    assert!(out.iter().all(|o| o.contains("result Ok")), "{out:#?}");
}

/// What closes the endpoint after the first drop of a share, which still
/// waits for an import.
#[derive(Clone, Copy, Debug)]
enum ClosedBy {
    FirstDrop,
    LastDrop,
    Stop,
}

/// A share whose first drop still waits for an inbound or outbound import
/// while the endpoint closes: every closer and direction.
fn second_ends() -> impl Iterator<Item = (ClosedBy, bool)> {
    [ClosedBy::FirstDrop, ClosedBy::LastDrop, ClosedBy::Stop]
        .into_iter()
        .flat_map(|by| [false, true].map(|inbound| (by, inbound)))
}

/// The second end of a share waits for the tasks of the first one, also when
/// the endpoint closes between the two.
#[test]
#[serial]
fn a_second_end_in_a_close_waits_for_the_first_drop() {
    let mut out = Vec::new();
    for (by, inbound) in second_ends() {
        let out = &mut out;
        on_a_rig(|mut rig| async move {
            rig.start_owned(0).await.expect("start");
            if !matches!(by, ClosedBy::FirstDrop) {
                rig.start_owned(1).await.expect("start");
            }
            let k = rig.fresh_key("peer");
            edit(&rig.peers[0].docs[0], &k);
            let import = arm_import(&rig.shares[0].doc);
            let mut held = if inbound {
                tokio::spawn(rig.peer_dial(0, 0, Cap::Own))
            } else {
                tokio::spawn(rig.dev_dial(0, rig.peers[0].addr()))
            };
            import_reached(&import, &mut held).await;
            let end = |s: usize| {
                let (dev, id) = (rig.dev.clone(), rig.shares[s].id.clone());
                tokio::spawn(async move { dev.end_share(&id).await })
            };
            let first = end(0);
            settle().await;
            let closing = match by {
                ClosedBy::FirstDrop => None,
                ClosedBy::LastDrop => Some(end(1)),
                ClosedBy::Stop => {
                    let dev = rig.dev.clone();
                    Some(tokio::spawn(async move { dev.close_all().await }))
                }
            };
            eventually("the close begins", || rig.dev.endpoint_addr().is_none()).await;
            let mut second = end(0);
            let early = returned_early(&mut second).await;
            import.release();
            for task in [Some(first), closing].into_iter().flatten() {
                bounded("the ends", task)
                    .await
                    .expect("task")
                    .expect("no task failed");
            }
            if !early {
                bounded("the second end", second)
                    .await
                    .expect("task")
                    .expect("no task failed");
            }
            let _ = held.await;
            if early {
                out.push((by, inbound));
            }
        });
    }
    assert!(
        out.is_empty(),
        "the second end of a share returned while the import of the first drop was held (closed by, inbound): {out:?}"
    );
}

/// Two shares with an import in the same close, in both orders. The order of
/// the close is random, so each order comes several times.
fn imports_in_a_close() -> impl Iterator<Item = (usize, usize)> {
    [(0, 1), (1, 0)].into_iter().cycle().take(6)
}

/// Shares S and T both have an import in the close of the endpoint: the end of
/// S waits for its own import, not for the one of T.
#[test]
#[serial]
fn the_end_of_a_share_waits_only_for_its_own_import_in_a_close() {
    let mut late = Vec::new();
    for (s, t) in imports_in_a_close() {
        let late = &mut late;
        on_a_rig(|mut rig| async move {
            rig.start_owned(2).await.expect("start");
            let mut holds = Vec::new();
            for i in [s, t] {
                let k = rig.fresh_key("peer");
                edit(&rig.peers[i].docs[i], &k);
                let import = arm_import(&rig.shares[i].doc);
                let mut dial = tokio::spawn(rig.dev_dial(i, rig.peers[i].addr()));
                import_reached(&import, &mut dial).await;
                dial.abort();
                holds.push(import);
            }
            settle().await;
            let end = |i: usize| {
                let (dev, id) = (rig.dev.clone(), rig.shares[i].id.clone());
                tokio::spawn(async move { dev.end_share(&id).await })
            };
            let last = end(2);
            eventually("the close begins", || rig.dev.endpoint_addr().is_none()).await;
            let mut ending = end(s);
            assert!(
                !returned_early(&mut ending).await,
                "its own import still runs"
            );
            holds[0].release();
            if !returned_early(&mut ending).await {
                late.push((s, t));
            }
            holds[1].release();
            bounded("the last drop", last)
                .await
                .expect("task")
                .expect("no task failed");
        });
    }
    assert!(
        late.is_empty(),
        "the end of a share waited for the import of another share (share, other): {late:?}"
    );
}

/// A close that met a panic: the last drop beside it, or the end of its dial.
fn closes_after_a_panic() -> impl Iterator<Item = bool> {
    [false, true].into_iter()
}

/// A task of S panicked and the endpoint has closed, at the end of that dial
/// or at the last drop. The failure is in the log, so a later end of S is Ok.
#[test]
#[serial]
fn an_end_after_the_close_repeats_no_panic() {
    let mut out = Vec::new();
    for beside_served in closes_after_a_panic() {
        let out = &mut out;
        on_a_rig(|mut rig| async move {
            if beside_served {
                rig.start_owned(2).await.expect("start");
            }
            let k = rig.fresh_key("peer");
            edit(&rig.peers[0].docs[0], &k);
            let import = arm_import(&rig.shares[0].doc);
            let panics = Arc::new(AtomicBool::new(false));
            let mut dial = tokio::spawn(rig.dev_dial_with(
                0,
                rig.peers[0].addr(),
                DialAlive {
                    _alive: Arc::new(()),
                    panics: panics.clone(),
                },
            ));
            import_reached(&import, &mut dial).await;
            panics.store(true, Ordering::SeqCst);
            import.release();
            bounded("the dial", dial)
                .await
                .expect("dial task")
                .expect_err("its task panicked");
            if beside_served {
                bounded("the last drop", rig.dev.drop_share(&rig.shares[2].id))
                    .await
                    .expect("the last drop fails only for its own share");
            }
            bounded("the close", rig.dev.closed())
                .await
                .expect_err("the close keeps the panic");
            if let Err(e) = bounded("the end", rig.dev.end_share(&rig.shares[0].id)).await {
                out.push(format!("beside a served share={beside_served}: {e:#}"));
            }
        });
    }
    assert!(
        out.is_empty(),
        "the end of a share after the close reports an old panic: {out:#?}"
    );
}
