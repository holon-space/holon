//! The device endpoint: one `iroh::Endpoint` with the device key serves every
//! shared Loro subtree of this process, each on its ALPN
//! `loro-sync/{shared_tree_id}`, and every sync dial of a share leaves from it.
//!
//! The endpoint binds on the first start of a share or on a dial for a share
//! that is not served. It closes when no share is served and no such dial
//! runs. `close_all` stops it: dials then fail until a share starts again.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::Weak;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::future::join_all;
use holon_api::sharing::Capabilities;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
/// The iroh transport handles this module's public API speaks. Re-exported so
/// a caller can name them without its own direct `iroh` dependency.
pub use iroh::Endpoint;
pub use iroh::EndpointAddr;
use iroh::SecretKey;
use iroh::endpoint::Connection;
use iroh::endpoint::WeakConnectionHandle;
use loro::LoroDoc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::task::JoinHandle;
use tokio::task::JoinSet;
use tracing::debug;
use tracing::error;
use tracing::warn;

use crate::iroh_sync_adapter::connection_remote_addr;
use crate::iroh_sync_adapter::create_endpoint_with_key;
use crate::iroh_sync_adapter::disclose_sync_refusal;
use crate::iroh_sync_adapter::make_alpn;
use crate::iroh_sync_adapter::sync_doc_handle_connection;
use crate::peer_import::AdmittedPeer;
use crate::peer_import::PeerReadAccess;
use crate::peer_import::authorize_peer_read;
use crate::peer_versions::PeerVersions;
use crate::share_enrollment::AcceptorRefused;
use crate::share_enrollment::AdmissionBasis;
use crate::share_enrollment::AuthorizedPeer;
use crate::share_enrollment::ENROLLMENT_REFUSED_CODE;
use crate::share_enrollment::ShareRoster;
use crate::share_enrollment::acceptor_enroll;

pub const ALPN_PREFIX: &str = "loro-sync";

/// Close code of a connection whose share stopped (drop, `close_all`, or the
/// caller of its dial went away).
pub const SHARE_STOPPED_CODE: u32 = 4;

/// Close code of an admitted connection that this device takes no round of now.
pub const ROUND_NOT_SERVED_CODE: u32 = 5;

/// The acceptor-side roster for one share, shared with its accept loop. When a
/// share is advertised WITH a roster, every inbound connection must pass
/// [`acceptor_enroll`] (capability proof or B1 owner-signed admission) BEFORE
/// the sync protocol runs — closing the bearer-`shared_tree_id` forgery hole.
pub type SharedRoster = Arc<tokio::sync::Mutex<ShareRoster>>;

/// How one advertised share decides who may sync it, and what a peer that
/// passes may then do. Every share states one — there is no `None` that means
/// "whatever happens", because that is what let the H5 gate stay un-wired on
/// the path that ships.
#[derive(Clone)]
pub enum ShareAdmission {
    /// Every inbound peer proves the share capability (or presents an
    /// owner-signed device entry) against `roster` BEFORE any sync, and is
    /// admitted with `capabilities`.
    ///
    /// The split is deliberate and mirrors `holon_sharing::policy::Policy`: the
    /// roster answers *is this peer a member*, the share declares *what
    /// membership confers here*.
    Enrolled {
        roster: SharedRoster,
        capabilities: Capabilities,
    },
    /// No enrollment runs, so every peer that reaches the endpoint is admitted
    /// with `capabilities`. The `shared_tree_id` sits in the ALPN and in
    /// projected rows, so "reaches the endpoint" is everyone who can route to
    /// us — which is the hole bugfunnel
    /// `2026-09-08-the-subtree-share-hot-path-advertises-un-gated` records.
    ///
    /// **Compiled out of a production build.** It survives only so the gated
    /// advertiser's own tests can dial an un-gated acceptor and show what the
    /// gate is worth. A production caller cannot name this variant, so "the
    /// hot path advertises un-gated" is now a compile error rather than a
    /// review finding — the check is `cargo check -p holon-loro`, not a grep.
    #[cfg(test)]
    Ungated { capabilities: Capabilities },
}

/// Callback fired for an inbound dialer the admission ACCEPTED, so
/// `LoroShareBackend` can remember its `EndpointAddr` for later
/// `sync_with_peers` rounds — including after a restart, when the ticket
/// author's addr is stale.
///
/// It takes the read witness rather than a container name plus an addr,
/// because remembering a peer is what makes this device dial it back with a
/// grant of its own: a peer the admission refuses must never become a peer we
/// dial. The witness is the only source of the container name here, so an
/// unauthorized dialer cannot be handed to the callback at all.
pub type OnPeerConnected = Arc<dyn Fn(&PeerReadAccess, EndpointAddr) + Send + Sync>;

/// Takes over an admitted connection before its first sync frame is read. It
/// closes a connection it does not serve with [`ROUND_NOT_SERVED_CODE`].
pub type TakeRound =
    Arc<dyn Fn(Connection, PeerReadAccess) -> BoxFuture<'static, ()> + Send + Sync>;

/// A dial while the device endpoint is stopped by `close_all`. It never binds.
#[derive(Debug, thiserror::Error)]
#[error("the device endpoint is stopped: no dial until a share starts again")]
pub struct EndpointStopped;

/// A dial that its caller, the drop of its share or `close_all` stopped.
#[derive(Debug, thiserror::Error)]
#[error("dial stopped")]
pub struct DialStopped;

#[derive(Clone)]
pub struct IrohAdvertiser {
    inner: Arc<Inner>,
}

struct Inner {
    key: SecretKey,
    /// Where a bearer-ticket admission is DISCLOSED. `None` in standalone
    /// transport tests, which have no frontend to disclose to; the `warn!` in
    /// the accept loop fires either way, so the stopgap is never silent.
    degraded_bus: Option<Arc<ConditionBus>>,
    /// Only binders take it, so one endpoint binds at a time. A stop never
    /// takes it.
    bind_gate: tokio::sync::Mutex<()>,
    /// Never held across an await.
    device: Mutex<Device>,
    #[cfg(test)]
    holds: holds::Holds,
}

struct Device {
    phase: Phase,
    /// Raised by every `close_all`; a binder installs only if it is unchanged.
    epoch: u64,
    next_life: u64,
    /// Every dial from its call to the end of its task: a stop sees also one
    /// that still waits to register.
    called: Vec<CalledDial>,
}

struct CalledDial {
    id: String,
    ctl: Arc<DialCtl>,
    /// Set when the task has ended; an error is its panic.
    ended: Closed,
}

/// A binder waits for the close of the endpoint before, so two endpoints with
/// the device key never exist at once.
enum Phase {
    Unbound(Closing),
    Bound(Box<Bound>),
    Stopped(Closing),
}

type CloseResult = Option<std::result::Result<(), String>>;
type Closed = watch::Receiver<CloseResult>;

/// The close of an endpoint, from its begin on.
#[derive(Clone)]
struct Closing {
    /// Set when the endpoint has closed and all its work has ended.
    closed: Closed,
    /// The end of the work of each share, so the end of one share does not
    /// wait for the others.
    shares: HashMap<String, Closed>,
    draining: Vec<Drain>,
}

impl Closing {
    fn ended() -> Self {
        Self {
            closed: watch::channel(Some(Ok(()))).1,
            shares: HashMap::new(),
            draining: Vec::new(),
        }
    }

    /// The end of the work of `id`, while the close runs. After it the
    /// failures are with whoever closed.
    fn work_of(&self, id: &str) -> Option<Closed> {
        let runs = self.closed.borrow().is_none();
        self.shares.get(id).filter(|_| runs).cloned()
    }
}

/// Sets what a `Closing` shows.
struct CloseSignals {
    closed: CloseSignal,
    shares: HashMap<String, CloseSignal>,
}

struct Bound {
    life: u64,
    endpoint: Endpoint,
    accept: JoinHandle<()>,
    handshakes: JoinSet<()>,
    /// The ALPN of a connection picks one of these.
    shares: HashMap<String, Serve>,
    /// The running work of each share id, served or not.
    work: HashMap<String, Work>,
    /// Drops that still wait for the work they took out of `work`.
    draining: Vec<Drain>,
    failures: Vec<String>,
}

impl Bound {
    fn offer_alpns(&self) {
        self.endpoint.set_alpns(
            self.shares
                .keys()
                .map(|id| make_alpn(ALPN_PREFIX, id))
                .collect(),
        );
    }

    /// No share is served and no dial runs.
    fn idle(&self) -> bool {
        self.shares.is_empty()
            && self
                .work
                .values()
                .all(|w| w.dials.iter().all(|d| d.ended()))
    }

    fn begin_close(&self) -> (CloseSignals, Closing) {
        let (signal, closed) = CloseSignal::new();
        let mut signals = CloseSignals {
            closed: signal,
            shares: HashMap::new(),
        };
        let mut closing = Closing {
            closed,
            shares: HashMap::new(),
            draining: self.draining.clone(),
        };
        for id in self.work.keys() {
            let (signal, ended) = CloseSignal::new();
            signals.shares.insert(id.clone(), signal);
            closing.shares.insert(id.clone(), ended);
        }
        (signals, closing)
    }

    fn work(&mut self, id: &str) -> &mut Work {
        let work = self.work.entry(id.to_owned()).or_default();
        work.reap();
        work
    }
}

/// Who runs the sync round of an admitted connection.
#[derive(Clone)]
enum Rounds {
    Sync {
        doc: Arc<LoroDoc>,
        versions: Option<Arc<PeerVersions>>,
    },
    Taken(TakeRound),
}

#[derive(Clone)]
struct Serve {
    id: String,
    rounds: Rounds,
    admission: ShareAdmission,
    on_peer_connected: Option<OnPeerConnected>,
    degraded_bus: Option<Arc<ConditionBus>>,
}

#[derive(Default)]
struct Work {
    /// Weak, so that a connection closes when its task ends.
    conns: Vec<WeakConnectionHandle>,
    dials: Vec<Arc<DialCtl>>,
    tasks: JoinSet<()>,
    failures: Vec<String>,
}

/// A drop of share `id` that still waits for its work; `done` turns true at
/// its end.
#[derive(Clone)]
struct Drain {
    id: String,
    done: watch::Receiver<bool>,
}

impl Work {
    fn reap(&mut self) {
        reap(&mut self.tasks, &mut self.failures);
        self.conns
            .retain(|w| w.upgrade().is_some_and(|c| c.close_reason().is_none()));
        self.dials.retain(|d| !d.ended());
    }

    fn stop(&self) {
        for dial in &self.dials {
            dial.stop();
        }
        for conn in self.conns.iter().filter_map(WeakConnectionHandle::upgrade) {
            conn.close(SHARE_STOPPED_CODE.into(), b"share stopped");
        }
    }

    async fn join(mut self) -> Vec<String> {
        while let Some(r) = self.tasks.join_next().await {
            record(r, &mut self.failures);
        }
        self.failures
    }
}

fn drains_of(drains: &[Drain], id: &str) -> Vec<Drain> {
    drains.iter().filter(|d| d.id == id).cloned().collect()
}

fn reap(tasks: &mut JoinSet<()>, failures: &mut Vec<String>) {
    while let Some(r) = tasks.try_join_next() {
        record(r, failures);
    }
}

fn record(r: std::result::Result<(), JoinError>, failures: &mut Vec<String>) {
    if let Err(e) = r {
        failures.push(e.to_string());
    }
}

fn failures_result(failures: Vec<String>) -> std::result::Result<(), String> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// Drops a closed endpoint so that its port is free on return: with no runtime
/// on the thread, netwatch closes the UDP socket at once, not on a blocking
/// task.
fn release(endpoint: Endpoint) {
    std::thread::scope(|s| {
        s.spawn(move || drop(endpoint));
    });
}

/// Sets `Closed`, also when its task ends before it set a result.
struct CloseSignal(watch::Sender<CloseResult>);

impl CloseSignal {
    fn new() -> (Self, Closed) {
        let (tx, rx) = watch::channel(None);
        (Self(tx), rx)
    }

    fn set(self, result: std::result::Result<(), String>) {
        self.0.send_replace(Some(result));
    }
}

impl Drop for CloseSignal {
    fn drop(&mut self) {
        self.0.send_if_modified(|v| match v {
            Some(_) => false,
            None => {
                *v = Some(Err("the task ended before it set its result".into()));
                true
            }
        });
    }
}

async fn wait_closed(mut closed: Closed) -> Result<()> {
    let value = closed
        .wait_for(Option::is_some)
        .await
        .map_err(|_| anyhow!("the endpoint close signal ended unset"))?
        .clone();
    value
        .expect("wait_for returns a set value")
        .map_err(|e| anyhow!("closing the device endpoint failed: {e}"))
}

enum DialPhase {
    Connecting,
    Connected(Connection),
    Ended,
}

/// The stop signal of one dial. A stop before the connection is registered
/// makes the dial fail; a stop after it closes the connection.
struct DialCtl(watch::Sender<DialPhase>);

impl DialCtl {
    fn new() -> Arc<Self> {
        Arc::new(Self(watch::channel(DialPhase::Connecting).0))
    }

    fn stop(&self) {
        self.0.send_modify(|phase| {
            if let DialPhase::Connected(conn) = phase {
                conn.close(SHARE_STOPPED_CODE.into(), b"dial stopped");
            }
            *phase = DialPhase::Ended;
        });
    }

    fn connected(&self, conn: &Connection) -> bool {
        self.0.send_if_modified(|phase| match phase {
            DialPhase::Connecting => {
                *phase = DialPhase::Connected(conn.clone());
                true
            }
            _ => false,
        })
    }

    fn finish(&self) {
        self.0.send_replace(DialPhase::Ended);
    }

    fn ended(&self) -> bool {
        matches!(*self.0.borrow(), DialPhase::Ended)
    }

    async fn until_ended(&self) {
        self.0
            .subscribe()
            .wait_for(|p| matches!(p, DialPhase::Ended))
            .await
            .expect("the dial owns its stop signal");
    }
}

/// Held by the caller of a dial: its drop, also after the result, stops the
/// dial.
struct StopOnDrop(Arc<DialCtl>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Takes a dial out of `Device::called`.
struct Called {
    inner: Arc<Inner>,
    ctl: Arc<DialCtl>,
}

impl Drop for Called {
    fn drop(&mut self) {
        self.inner
            .device()
            .called
            .retain(|dial| !Arc::ptr_eq(&dial.ctl, &self.ctl));
    }
}

/// Ends one dial, also when its task unwinds. The end of the last dial
/// closes an endpoint that serves nothing.
struct DialEnd {
    inner: Weak<Inner>,
    life: u64,
    ctl: Arc<DialCtl>,
}

impl Drop for DialEnd {
    fn drop(&mut self) {
        self.ctl.finish();
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut device = inner.device();
        let Phase::Bound(bound) = &mut device.phase else {
            return;
        };
        if bound.life != self.life || !bound.idle() {
            return;
        }
        let (signals, closing) = bound.begin_close();
        let Phase::Bound(bound) = std::mem::replace(&mut device.phase, Phase::Unbound(closing))
        else {
            unreachable!("matched Bound above")
        };
        drop(device);
        let closer = inner.clone();
        tokio::spawn(async move { closer.close_and_log(*bound, signals).await });
    }
}

enum Binder {
    Start,
    Dial {
        ctl: Arc<DialCtl>,
        /// `Device::epoch` at the call of the dial.
        epoch: u64,
    },
}

impl Binder {
    /// Refuses a dial that a stop ended since its call. A start counts from
    /// the bind gate, so no stop before that refuses it.
    fn check(&self, device: &Device) -> Result<()> {
        let Binder::Dial { ctl, epoch } = self else {
            return Ok(());
        };
        if *epoch != device.epoch || matches!(device.phase, Phase::Stopped(_)) {
            return Err(EndpointStopped.into());
        }
        if ctl.ended() {
            return Err(DialStopped.into());
        }
        Ok(())
    }

    /// A wait before the bind. A stop of the dial cuts it, so a drop does not
    /// wait for another binder.
    async fn wait<T>(&self, work: impl Future<Output = T>) -> Result<T> {
        match self {
            Binder::Start => Ok(work.await),
            Binder::Dial { ctl, .. } => tokio::select! {
                biased;
                () = ctl.until_ended() => Err(DialStopped.into()),
                value = work => Ok(value),
            },
        }
    }
}

impl std::fmt::Display for Binder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Binder::Start => "start",
            Binder::Dial { .. } => "dial",
        })
    }
}

/// The result of `owned` work on its way to the caller; an error that no
/// caller takes goes to the log, but not the stop that a cancel asks for.
struct Unread<T> {
    what: String,
    result: Option<Result<T>>,
}

impl<T> Drop for Unread<T> {
    fn drop(&mut self) {
        if let Some(Err(e)) = &self.result
            && e.downcast_ref::<DialStopped>().is_none()
        {
            warn!(
                "[advertiser] {} of a cancelled caller failed: {e:#}",
                self.what
            );
        }
    }
}

/// The work runs in a task the runtime owns, so a cancelled caller leaves
/// it to end on its own. `what` names the work and its share in each error.
async fn owned<T: Send + 'static>(
    what: String,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let task = tokio::spawn(work);
    let (tx, rx) = oneshot::channel();
    let name = what.clone();
    tokio::spawn(async move {
        let result = task
            .await
            .map_err(|e| anyhow!("{what} task failed: {e}"))
            .and_then(|r| r);
        drop(tx.send(Unread {
            what,
            result: Some(result),
        }));
    });
    rx.await
        .map_err(|_| anyhow!("the {name} task ended without a result"))?
        .result
        .take()
        .expect("only the caller takes the result")
}

impl IrohAdvertiser {
    /// An advertiser with a random key, for tests that need no stable
    /// identity.
    pub fn new() -> Self {
        Self::new_with_key(SecretKey::generate())
    }

    /// The device advertiser: peers pin `secret_key`'s public key.
    pub fn new_with_key(secret_key: SecretKey) -> Self {
        Self {
            inner: Arc::new(Inner {
                key: secret_key,
                degraded_bus: None,
                bind_gate: tokio::sync::Mutex::new(()),
                device: Mutex::new(Device {
                    phase: Phase::Unbound(Closing::ended()),
                    epoch: 0,
                    next_life: 0,
                    called: Vec::new(),
                }),
                #[cfg(test)]
                holds: holds::Holds::default(),
            }),
        }
    }

    /// Publish this advertiser's admission disclosures on `bus`. The one
    /// disclosure today is `BearerTicketEnrollment`: a peer joined by proving a
    /// secret that travelled, not by being a paired device (ADR 0028 R5).
    pub fn with_degraded_bus(mut self, bus: Arc<ConditionBus>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("with_degraded_bus runs before the advertiser is cloned")
            .degraded_bus = Some(bus);
        self
    }

    #[cfg(test)]
    pub(crate) fn holds(&self) -> &holds::Holds {
        &self.inner.holds
    }

    /// Start advertising `doc` on `loro-sync/{shared_tree_id}` with NO
    /// enrollment: every peer that reaches the endpoint is admitted with
    /// `capabilities`. Test-only, like the variant it names — see
    /// [`ShareAdmission::Ungated`].
    #[cfg(test)]
    pub(crate) async fn start_share_ungated(
        &self,
        shared_tree_id: String,
        doc: Arc<LoroDoc>,
        capabilities: Capabilities,
    ) -> Result<EndpointAddr> {
        self.start_share_with_callback(
            shared_tree_id,
            doc,
            None,
            None,
            ShareAdmission::Ungated { capabilities },
            None,
        )
        .await
    }

    /// Start advertising WITH an enrollment roster: every inbound peer must
    /// prove the share capability (or present an owner-signed device entry)
    /// before any sync, and is then admitted with `capabilities`. This is the
    /// enforced (H5) boundary. `versions` is the ledger of what each paired
    /// device holds of `doc`, which every sync round updates.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_share_gated(
        &self,
        shared_tree_id: String,
        doc: Arc<LoroDoc>,
        roster: SharedRoster,
        capabilities: Capabilities,
        on_peer_connected: Option<OnPeerConnected>,
        preferred_port: Option<u16>,
        versions: Option<Arc<PeerVersions>>,
    ) -> Result<EndpointAddr> {
        self.start_share_with_callback(
            shared_tree_id,
            doc,
            on_peer_connected,
            preferred_port,
            ShareAdmission::Enrolled {
                roster,
                capabilities,
            },
            versions,
        )
        .await
    }

    /// The enrollment roster for a live share, if it is gated. Lets the backend
    /// snapshot the pinned-peer set into the signed sidecar.
    pub async fn roster_for(&self, shared_tree_id: &str) -> Option<SharedRoster> {
        match &self.inner.device().phase {
            Phase::Bound(bound) => match &bound.shares.get(shared_tree_id)?.admission {
                ShareAdmission::Enrolled { roster, .. } => Some(roster.clone()),
                #[cfg(test)]
                ShareAdmission::Ungated { .. } => None,
            },
            Phase::Unbound(_) | Phase::Stopped(_) => None,
        }
    }

    /// Serve `doc` on its ALPN from the device endpoint, binding it first if
    /// nothing is served. `on_peer_connected` fires for each inbound dialer
    /// the admission accepted, BEFORE its sync round runs (the dialer's addr
    /// is only readable while the connection is up).
    ///
    /// `preferred_port` is used only when this start binds the endpoint; see
    /// `create_endpoint_with_key`. The returned address is the one of the
    /// device endpoint.
    pub async fn start_share_with_callback(
        &self,
        shared_tree_id: String,
        doc: Arc<LoroDoc>,
        on_peer_connected: Option<OnPeerConnected>,
        preferred_port: Option<u16>,
        admission: ShareAdmission,
        versions: Option<Arc<PeerVersions>>,
    ) -> Result<EndpointAddr> {
        // Gated with the variant it reports: a production build cannot
        // construct an un-gated share, so this disclosure only has a subject
        // under `test`.
        #[cfg(test)]
        if let ShareAdmission::Ungated { capabilities } = &admission {
            warn!(
                shared_tree_id = %shared_tree_id,
                granted = %capabilities,
                "[advertiser] share advertised UN-GATED: no enrollment runs, so any peer that \
                 reaches this endpoint is admitted with these capabilities"
            );
        }
        self.start(
            Serve {
                id: shared_tree_id,
                rounds: Rounds::Sync { doc, versions },
                admission,
                on_peer_connected,
                degraded_bus: self.inner.degraded_bus.clone(),
            },
            preferred_port,
        )
        .await
    }

    /// Like [`Self::start_share_gated`], but `take` gets each admitted
    /// connection and decides whether its round runs.
    pub async fn start_share_taken(
        &self,
        shared_tree_id: String,
        roster: SharedRoster,
        capabilities: Capabilities,
        preferred_port: Option<u16>,
        take: TakeRound,
    ) -> Result<EndpointAddr> {
        self.start(
            Serve {
                id: shared_tree_id,
                rounds: Rounds::Taken(take),
                admission: ShareAdmission::Enrolled {
                    roster,
                    capabilities,
                },
                on_peer_connected: None,
                degraded_bus: self.inner.degraded_bus.clone(),
            },
            preferred_port,
        )
        .await
    }

    async fn start(&self, serve: Serve, preferred_port: Option<u16>) -> Result<EndpointAddr> {
        let inner = self.inner.clone();
        owned(format!("start share {}", serve.id), async move {
            inner
                .with_bound(Binder::Start, preferred_port, move |bound| {
                    let id = serve.id.clone();
                    if bound.shares.contains_key(&id) {
                        return Err(anyhow!("share {id} is already being advertised"));
                    }
                    bound.shares.insert(id, serve);
                    bound.offer_alpns();
                    Ok(bound.endpoint.addr())
                })
                .await
        })
        .await
    }

    /// Stop serving one share. When it returns, no work of the share that
    /// began before runs: no connection, no dial called before (also before
    /// the start, or one that still waits) and no task of an earlier drop. The
    /// endpoint closes if it then serves nothing and no dial runs. A panic of a
    /// task of the share is returned as an error, one of another share that
    /// this close meets goes to the log. For a share that nobody serves its
    /// dials end too, and the result is an error.
    pub async fn drop_share(&self, shared_tree_id: &str) -> Result<()> {
        anyhow::ensure!(
            self.end_work_of(shared_tree_id).await?,
            "no active share {shared_tree_id}"
        );
        Ok(())
    }

    /// `drop_share` that is also Ok for a share that nobody serves.
    pub async fn end_share(&self, shared_tree_id: &str) -> Result<()> {
        self.end_work_of(shared_tree_id).await.map(|_served| ())
    }

    /// True if the share was served.
    async fn end_work_of(&self, shared_tree_id: &str) -> Result<bool> {
        let inner = self.inner.clone();
        let id = shared_tree_id.to_owned();
        owned(format!("drop share {id}"), async move {
            inner.drop_share(&id).await
        })
        .await
    }

    /// Stop the device endpoint: every share, connection and dial ends, and
    /// dials fail until a share starts again. Used on shutdown.
    pub async fn close_all(&self) -> Result<()> {
        let inner = self.inner.clone();
        owned(
            "close all".to_owned(),
            async move { inner.close_all().await },
        )
        .await
    }

    pub async fn is_active(&self, shared_tree_id: &str) -> bool {
        match &self.inner.device().phase {
            Phase::Bound(bound) => bound.shares.contains_key(shared_tree_id),
            Phase::Unbound(_) | Phase::Stopped(_) => false,
        }
    }

    /// The dials whose task has not ended.
    #[cfg(test)]
    pub(crate) fn called_dials(&self) -> usize {
        self.inner.device().called.len()
    }

    /// The address of the device endpoint, while it is bound.
    #[cfg(test)]
    pub(crate) fn endpoint_addr(&self) -> Option<EndpointAddr> {
        match &self.inner.device().phase {
            Phase::Bound(bound) => Some(bound.endpoint.addr()),
            Phase::Unbound(_) | Phase::Stopped(_) => None,
        }
    }

    /// A stop of the endpoint took effect; it can still wait for the close.
    #[cfg(test)]
    pub(crate) fn is_stopped(&self) -> bool {
        matches!(self.inner.device().phase, Phase::Stopped(_))
    }

    /// Wait until the endpoint closed when nothing is bound; Err while bound.
    #[cfg(test)]
    pub(crate) async fn closed(&self) -> Result<()> {
        let closed = match &self.inner.device().phase {
            Phase::Bound(_) => anyhow::bail!("the device endpoint is bound"),
            Phase::Unbound(c) | Phase::Stopped(c) => c.closed.clone(),
        };
        wait_closed(closed).await
    }

    /// Dial `peer` for `shared_tree_id` from the device endpoint and run `run`
    /// on the connection. The dial belongs to the share if it is served, so
    /// its drop ends the dial; else it binds the endpoint if needed and keeps
    /// it open until it ends. Dropping the returned future stops the dial.
    pub async fn dial<T, F, Fut>(
        &self,
        shared_tree_id: &str,
        peer: EndpointAddr,
        preferred_port: Option<u16>,
        run: F,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Connection) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let ctl = DialCtl::new();
        let inner = self.inner.clone();
        let id = shared_tree_id.to_owned();
        let (binder, called, ended) = inner.called(&id, &ctl);
        let _stop = StopOnDrop(ctl.clone());
        let what = format!("dial share {id}");
        let work = async move {
            #[cfg(test)]
            binder.wait(inner.holds.at(holds::Hold::DialCalled)).await?;
            let weak = Arc::downgrade(&inner);
            let result = inner
                .with_bound(binder, preferred_port, move |bound| {
                    let (tx, rx) = oneshot::channel();
                    let alpn = make_alpn(ALPN_PREFIX, &id);
                    let dial = run_dial(bound.endpoint.clone(), peer, alpn, ctl.clone(), run);
                    let life = bound.life;
                    let work = bound.work(&id);
                    work.dials.push(ctl.clone());
                    #[cfg(test)]
                    if let Some(inner) = weak.upgrade() {
                        inner.holds.at_blocking(holds::Hold::DialRegistered);
                    }
                    work.tasks.spawn(async move {
                        // Made in the task: a task that the runtime refuses at
                        // its shutdown drops under the device lock.
                        let end = DialEnd {
                            inner: weak,
                            life,
                            ctl,
                        };
                        let result = dial.await;
                        // Ended before the caller sees the result.
                        drop(end);
                        if let Err(Err(e)) = tx.send(result) {
                            warn!("[advertiser] dial of a cancelled caller failed: {e:#}");
                        }
                    });
                    Ok(rx)
                })
                .await?;
            result
                .await
                .map_err(|_| anyhow!("the dial task ended without a result"))?
        };
        let name = what.clone();
        owned(what, async move {
            let result = tokio::spawn(work).await;
            ended.set(result.as_ref().map(|_| ()).map_err(|e| e.to_string()));
            drop(called);
            result.map_err(|e| anyhow!("{name} task failed: {e}"))?
        })
        .await
    }
}

impl Default for IrohAdvertiser {
    fn default() -> Self {
        Self::new()
    }
}

async fn run_dial<T, F, Fut>(
    endpoint: Endpoint,
    peer: EndpointAddr,
    alpn: Vec<u8>,
    ctl: Arc<DialCtl>,
    run: F,
) -> Result<T>
where
    F: FnOnce(Connection) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let conn = tokio::select! {
        biased;
        () = ctl.until_ended() => return Err(DialStopped.into()),
        conn = endpoint.connect(peer, &alpn) => conn.context("connect to peer")?,
    };
    if !ctl.connected(&conn) {
        conn.close(SHARE_STOPPED_CODE.into(), b"dial stopped");
        return Err(DialStopped.into());
    }
    run(conn).await
}

impl Inner {
    fn device(&self) -> MutexGuard<'_, Device> {
        self.device.lock().expect("device state lock poisoned")
    }

    /// Makes a dial visible to every stop from here on.
    fn called(self: &Arc<Self>, id: &str, ctl: &Arc<DialCtl>) -> (Binder, Called, CloseSignal) {
        let (signal, ended) = CloseSignal::new();
        let mut device = self.device();
        device.called.push(CalledDial {
            id: id.to_owned(),
            ctl: ctl.clone(),
            ended,
        });
        let binder = Binder::Dial {
            ctl: ctl.clone(),
            epoch: device.epoch,
        };
        let called = Called {
            inner: self.clone(),
            ctl: ctl.clone(),
        };
        (binder, called, signal)
    }

    /// Run `register` on the bound endpoint, binding it first if needed.
    async fn with_bound<R>(
        self: &Arc<Self>,
        binder: Binder,
        preferred_port: Option<u16>,
        register: impl FnOnce(&mut Bound) -> Result<R>,
    ) -> Result<R> {
        {
            let mut device = self.device();
            binder.check(&device)?;
            match &mut device.phase {
                Phase::Bound(bound) => return register(bound),
                Phase::Unbound(_) | Phase::Stopped(_) => {}
            }
        }
        let _gate = binder.wait(self.bind_gate.lock()).await?;
        #[cfg(test)]
        binder
            .wait(self.holds.at(holds::Hold::BinderHasGate))
            .await?;
        let epoch = loop {
            let closing = {
                let mut device = self.device();
                binder.check(&device)?;
                let epoch = device.epoch;
                match &mut device.phase {
                    Phase::Bound(bound) => return register(bound),
                    Phase::Unbound(closing) | Phase::Stopped(closing) => {
                        if closing.closed.borrow().is_some() {
                            break epoch;
                        }
                        closing.closed.clone()
                    }
                }
            };
            // Its result belongs to whoever closed it; here only the end
            // counts.
            binder
                .wait(closing.clone().wait_for(Option::is_some))
                .await?
                .map_err(|_| anyhow!("the endpoint close signal ended unset"))?;
        };
        #[cfg(test)]
        if self
            .holds
            .fail_next_bind
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected bind failure");
        }
        let endpoint = create_endpoint_with_key(Vec::new(), self.key.clone(), preferred_port)
            .await
            .context("bind the device endpoint")?;
        // Iroh endpoints need a beat to publish their discovery info before
        // `addr()` returns something a peer can dial.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        #[cfg(test)]
        self.holds.at(holds::Hold::BoundNotInstalled).await;
        let refused = {
            let mut device = self.device();
            if device.epoch != epoch {
                anyhow!("stopped during {binder}: close_all ran while the endpoint was bound")
            } else if let Err(stopped) = binder.check(&device) {
                stopped
            } else {
                assert!(
                    !matches!(device.phase, Phase::Bound(_)),
                    "only the holder of the bind gate binds"
                );
                let life = device.next_life;
                device.next_life += 1;
                let accept =
                    tokio::spawn(accept_loop(Arc::downgrade(self), endpoint.clone(), life));
                let mut bound = Box::new(Bound {
                    life,
                    endpoint,
                    accept,
                    handshakes: JoinSet::new(),
                    shares: HashMap::new(),
                    work: HashMap::new(),
                    draining: Vec::new(),
                    failures: Vec::new(),
                });
                let registered = register(&mut bound)
                    .expect("registering on an endpoint that serves nothing cannot fail");
                debug!(addr = ?bound.endpoint.addr(), "[advertiser] device endpoint bound");
                device.phase = Phase::Bound(bound);
                return Ok(registered);
            }
        };
        endpoint.close().await;
        release(endpoint);
        Err(refused)
    }

    /// Ends the serve, if there is one, and all work of the share. True if the
    /// share was served.
    async fn drop_share(self: &Arc<Self>, shared_tree_id: &str) -> Result<bool> {
        let mut ends = Vec::new();
        let (served, work, earlier, close, done) = {
            let mut guard = self.device();
            let device = &mut *guard;
            for dial in device.called.iter().filter(|d| d.id == shared_tree_id) {
                dial.ctl.stop();
                ends.push(dial.ended.clone());
            }
            match &mut device.phase {
                Phase::Unbound(closing) | Phase::Stopped(closing) => {
                    // A dial that this endpoint had is in the work that the
                    // close took. One that waits for the close is only in
                    // `called`.
                    ends.extend(closing.work_of(shared_tree_id));
                    let earlier = drains_of(&closing.draining, shared_tree_id);
                    (false, Work::default(), earlier, None, None)
                }
                Phase::Bound(bound) => {
                    let served = bound.shares.remove(shared_tree_id).is_some();
                    if served {
                        bound.offer_alpns();
                    }
                    let work = bound.work.remove(shared_tree_id).unwrap_or_default();
                    work.stop();
                    bound.draining.retain(|d| !*d.done.borrow());
                    let earlier = drains_of(&bound.draining, shared_tree_id);
                    let (done, rx) = watch::channel(false);
                    bound.draining.push(Drain {
                        id: shared_tree_id.to_owned(),
                        done: rx,
                    });
                    let close = if bound.idle() {
                        let (signals, closing) = bound.begin_close();
                        let Phase::Bound(bound) =
                            std::mem::replace(&mut device.phase, Phase::Unbound(closing))
                        else {
                            unreachable!("matched Bound above")
                        };
                        Some((bound, signals))
                    } else {
                        None
                    };
                    (served, work, earlier, close, Some(done))
                }
            }
        };
        #[cfg(test)]
        self.holds.at(holds::Hold::DropWaiting).await;
        let mut failures = work.join().await;
        failures.extend(self.drained(earlier).await);
        if let Some(done) = done {
            done.send_replace(true);
        }
        if let Some((bound, signals)) = close {
            self.close_and_log(*bound, signals).await;
        }
        for mut ended in ends {
            let ended = ended
                .wait_for(Option::is_some)
                .await
                .map_err(|_| anyhow!("the end signal of the share's work ended unset"))?;
            if let Some(Err(e)) = &*ended {
                failures.push(e.clone());
            }
        }
        failures_result(failures)
            .map_err(|e| anyhow!("a task of share {shared_tree_id} failed: {e}"))?;
        Ok(served)
    }

    async fn close_all(self: &Arc<Self>) -> Result<()> {
        let (close, closed) = {
            let mut device = self.device();
            device.epoch += 1;
            match &device.phase {
                Phase::Bound(bound) => {
                    let (signals, closing) = bound.begin_close();
                    let closed = closing.closed.clone();
                    let Phase::Bound(bound) =
                        std::mem::replace(&mut device.phase, Phase::Stopped(closing))
                    else {
                        unreachable!("matched Bound above")
                    };
                    (Some((bound, signals)), closed)
                }
                Phase::Unbound(closing) | Phase::Stopped(closing) => {
                    let closing = closing.clone();
                    let closed = closing.closed.clone();
                    device.phase = Phase::Stopped(closing);
                    if closed.borrow().is_some() {
                        return Ok(());
                    }
                    (None, closed)
                }
            }
        };
        if let Some((bound, signals)) = close {
            self.close_bound(*bound, signals).await;
        }
        wait_closed(closed).await
    }

    /// Waits for each drop in `drains`; the drop itself returns the panics of
    /// its tasks.
    async fn drained(&self, drains: Vec<Drain>) -> Vec<String> {
        let mut failures = Vec::new();
        for mut drain in drains {
            #[cfg(test)]
            self.holds.at(holds::Hold::AwaitDrop).await;
            if drain.done.wait_for(|done| *done).await.is_err() {
                failures.push(format!(
                    "the drop of share {} ended before its tasks ended",
                    drain.id
                ));
            }
        }
        failures
    }

    /// A close that no caller asked for: its failures belong to no result.
    async fn close_and_log(&self, bound: Bound, signals: CloseSignals) {
        let closed = signals.closed.0.subscribe();
        self.close_bound(bound, signals).await;
        if let Err(e) = wait_closed(closed).await {
            error!("[advertiser] {e:#}");
        }
    }

    async fn close_bound(&self, mut bound: Bound, mut signals: CloseSignals) {
        for work in bound.work.values() {
            work.stop();
        }
        #[cfg(test)]
        self.holds.at(holds::Hold::BeforeClose).await;
        bound.endpoint.close().await;
        let mut failures = std::mem::take(&mut bound.failures);
        record(bound.accept.await, &mut failures);
        while let Some(r) = bound.handshakes.join_next().await {
            record(r, &mut failures);
        }
        let works = bound.work.drain().map(|(id, work)| {
            let signal = signals
                .shares
                .remove(&id)
                .expect("the close has a signal for the work of each share");
            async move {
                let result = failures_result(work.join().await);
                signal.set(result.clone());
                result.err().map(|e| format!("share {id}: {e}"))
            }
        });
        failures.extend(join_all(works).await.into_iter().flatten());
        failures.extend(self.drained(std::mem::take(&mut bound.draining)).await);
        release(bound.endpoint);
        signals.closed.set(failures_result(failures));
    }
}

/// Disclose that a peer joined by BEARER capability rather than as a paired
/// device — the ADR 0028 R5 stopgap. A `warn!` always, so every session log
/// carries the line, plus a sticky degraded condition when a bus exists, so the
/// user sees it and not only the log.
///
/// Only a FRESH bearer admission is disclosed. A reconnect of an already-pinned
/// peer would re-raise the same sticky condition on every round, which says
/// nothing new; the pin it re-uses was disclosed when it was made.
fn disclose_bearer_admission(
    shared_tree_id: &str,
    authorized: &AuthorizedPeer,
    bus: Option<&Arc<ConditionBus>>,
) {
    if authorized.basis() != AdmissionBasis::BearerCapability {
        return;
    }
    let peer = format!("{:?}", authorized.peer());
    warn!(
        shared_tree_id = %shared_tree_id,
        peer = %peer,
        "[advertiser] peer admitted on a BEARER ticket: possession of the ticket secret is the \
         whole credential, so whoever it was forwarded to could have joined instead. Stopgap \
         until enrollment binds a device key (ADR 0028 R5)"
    );
    if let Some(bus) = bus {
        bus.emit(Condition {
            subject: shared_tree_id.to_string(),
            reason: ConditionKind::BearerTicketEnrollment { peer },
        });
    }
}

/// The share id an ALPN names, if it has the form `loro-sync/<id>`.
pub(crate) fn share_id_of_alpn(alpn: &[u8]) -> Option<&str> {
    // ALLOW(ok): an ALPN that is not UTF-8 names no share.
    std::str::from_utf8(
        alpn.strip_prefix(ALPN_PREFIX.as_bytes())?
            .strip_prefix(b"/")?,
    )
    .ok()
}

async fn accept_loop(inner: Weak<Inner>, endpoint: Endpoint, life: u64) {
    debug!("[advertiser] accept loop of life {life} started");
    while let Some(incoming) = endpoint.accept().await {
        let Some(strong) = inner.upgrade() else {
            break;
        };
        let mut device = strong.device();
        let Phase::Bound(bound) = &mut device.phase else {
            break;
        };
        if bound.life != life {
            break;
        }
        reap(&mut bound.handshakes, &mut bound.failures);
        bound
            .handshakes
            .spawn(handshake(inner.clone(), incoming, life));
    }
    debug!("[advertiser] accept loop of life {life} exited");
}

/// The handshake runs in its own task, so a slow peer never holds the loop.
/// The negotiated ALPN picks the share; the connection is registered with it
/// before any byte of the share moves.
async fn handshake(inner: Weak<Inner>, incoming: iroh::endpoint::Incoming, life: u64) {
    #[cfg(test)]
    if let Some(strong) = inner.upgrade() {
        strong.holds.at(holds::Hold::Handshake).await;
    }
    let conn = match incoming.await {
        Ok(c) => c,
        Err(e) => {
            warn!("[advertiser] handshake failed: {e}");
            return;
        }
    };
    let Some(inner) = inner.upgrade() else {
        return;
    };
    let mut device = inner.device();
    let bound = match &mut device.phase {
        Phase::Bound(bound) if bound.life == life => Some(bound),
        _ => None,
    };
    let served = bound.and_then(|bound| {
        let id = share_id_of_alpn(conn.alpn())?;
        let share = bound.shares.get(id)?.clone();
        Some((bound.work(id), share))
    });
    match served {
        Some((work, share)) => {
            work.conns.push(conn.weak_handle());
            work.tasks.spawn(serve(conn, share));
        }
        None => {
            warn!(
                "[advertiser] closing a connection for an ALPN no share serves: {:?}",
                String::from_utf8_lossy(conn.alpn())
            );
            conn.close(ENROLLMENT_REFUSED_CODE.into(), b"no such share");
        }
    }
}

async fn serve(conn: Connection, serve: Serve) {
    let Serve {
        id,
        rounds,
        admission,
        on_peer_connected,
        degraded_bus,
    } = serve;
    // ENROLLMENT GATE. When this share is gated, the dialer
    // must prove the capability (or present an owner-signed device entry) on
    // a dedicated stream BEFORE we run sync. A peer that merely knows the
    // (leaky) `shared_tree_id` — a forged ticket — cannot pass this and never
    // reaches `sync_doc_handle_connection`, so it can neither read nor write
    // the shared doc. `Enrolled` is the only admission a production build can
    // construct.
    //
    // The decision's OUTCOME is what the sync leg then runs on: the
    // `AdmittedPeer` below is the only thing that can carry a peer's delta
    // into the doc, so an enrollment that never happened cannot be
    // silently followed by an import.
    let admitted = match &admission {
        ShareAdmission::Enrolled {
            roster,
            capabilities,
        } => {
            let now = chrono::Utc::now().timestamp();
            let mut guard = roster.lock().await;
            match acceptor_enroll(&conn, &mut guard, now).await {
                Ok(authorized) => {
                    debug!(
                        "[advertiser:{id}] peer enrolled (newly={}, granted={})",
                        authorized.newly_enrolled(),
                        capabilities
                    );
                    disclose_bearer_admission(&id, &authorized, degraded_bus.as_ref());
                    AdmittedPeer::enrolled(&id, &authorized, capabilities.clone())
                }
                Err(e) => {
                    let refused = e.downcast_ref::<AcceptorRefused>().is_some();
                    warn!(
                        "[advertiser:{id}] enrollment gate closed the connection \
                         (refused={refused}): {e:#}"
                    );
                    return;
                }
            }
        }
        #[cfg(test)]
        ShareAdmission::Ungated { capabilities } => AdmittedPeer::ungated(
            &id,
            crate::share_enrollment::peer_fingerprint(&conn),
            capabilities.clone(),
        ),
    };
    // The read gate runs HERE, not inside the sync leg, because the callback
    // below makes this peer one we dial BACK (with a grant of our own): a
    // refusal has to stop the addr from being remembered, not merely stop
    // this round.
    let access = match authorize_peer_read(&admitted) {
        Ok(access) => access,
        Err(e) => {
            warn!("[advertiser:{id}] refusing an admitted peer's read: {e:#}");
            // Same close code the enrollment refusal uses: from the dialer's
            // side both are "the acceptor decided against you", and the code
            // is the only signal it can read.
            conn.close(ENROLLMENT_REFUSED_CODE.into(), b"capability refused");
            return;
        }
    };
    // Capture dialer addr BEFORE running the sync protocol — sync
    // reads/writes framed bytes and may drop the connection on errors, at
    // which point `paths()` empties out. Grabbing the addr up-front gives the
    // backend something to persist even if the sync itself fails.
    let remote = connection_remote_addr(&conn);
    if let Some(ref cb) = on_peer_connected {
        cb(&access, remote);
    }
    let (doc, versions) = match rounds {
        Rounds::Sync { doc, versions } => (doc, versions),
        Rounds::Taken(take) => return take(conn, access).await,
    };
    if let Err(e) = sync_doc_handle_connection(conn, &doc, &access, versions.as_deref()).await {
        match degraded_bus.as_deref() {
            Some(bus) if disclose_sync_refusal(bus, &id, &e) => {}
            _ => warn!("[advertiser:{id}] sync connection failed: {e:#}"),
        }
    }
}

/// Test-only points where a task of the device waits until the test releases
/// it, so a PBT can force one order of two operations.
#[cfg(test)]
pub(crate) mod holds {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::Weak;
    use std::sync::atomic::AtomicBool;

    use loro::LoroDoc;
    use tokio::sync::watch;

    #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
    pub(crate) enum Hold {
        Handshake,
        /// The task of a dial, before it looks at the device.
        DialCalled,
        BinderHasGate,
        BoundNotInstalled,
        BeforeClose,
        DropWaiting,
        AwaitDrop,
        /// Blocks the thread under the device lock, before a dial task spawns.
        DialRegistered,
    }

    pub(crate) struct HoldPoint {
        reached: watch::Sender<bool>,
        released: watch::Sender<bool>,
    }

    impl HoldPoint {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                reached: watch::channel(false).0,
                released: watch::channel(false).0,
            })
        }

        pub(crate) async fn reached(&self) {
            self.reached
                .subscribe()
                .wait_for(|r| *r)
                .await
                .expect("the hold point owns its sender");
        }

        pub(crate) fn release(&self) {
            self.released.send_replace(true);
        }

        async fn pass(&self) {
            self.reached.send_replace(true);
            self.released
                .subscribe()
                .wait_for(|r| *r)
                .await
                .expect("the hold point owns its sender");
        }
    }

    /// Each armed hold stops the first task that reaches it, once.
    #[derive(Default)]
    pub(crate) struct Holds {
        armed: Mutex<HashMap<Hold, Arc<HoldPoint>>>,
        pub(crate) fail_next_bind: AtomicBool,
    }

    impl Holds {
        pub(crate) fn arm(&self, hold: Hold) -> Arc<HoldPoint> {
            let point = HoldPoint::new();
            self.armed.lock().unwrap().insert(hold, point.clone());
            point
        }

        pub(crate) async fn at(&self, hold: Hold) {
            let point = self.armed.lock().unwrap().remove(&hold);
            if let Some(point) = point {
                point.pass().await;
            }
        }

        pub(crate) fn at_blocking(&self, hold: Hold) {
            let point = self.armed.lock().unwrap().remove(&hold);
            if let Some(point) = point {
                futures::executor::block_on(point.pass());
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum RoundHold {
        /// The stream is open, no frame is sent.
        Start,
        /// Before the import into the doc.
        Import,
        /// Between the delta and the hello that the acceptor answers with.
        Answer,
        /// Everything is exchanged and recorded, the stream is not finished.
        End,
    }

    /// A round over an armed doc stops at the hold, once.
    /// The `Weak` keeps the address of a dropped doc from a new doc.
    #[allow(clippy::type_complexity)]
    static ROUNDS: Mutex<Vec<(RoundHold, Weak<LoroDoc>, Arc<HoldPoint>)>> = Mutex::new(Vec::new());

    fn is_doc(armed: &Weak<LoroDoc>, doc: &Arc<LoroDoc>) -> bool {
        std::ptr::eq(armed.as_ptr(), Arc::as_ptr(doc))
    }

    pub(crate) fn arm_import(doc: &Arc<LoroDoc>) -> Arc<HoldPoint> {
        arm_round(RoundHold::Import, doc)
    }

    pub(crate) fn arm_round(hold: RoundHold, doc: &Arc<LoroDoc>) -> Arc<HoldPoint> {
        let point = HoldPoint::new();
        let armed_twice = {
            let mut armed = ROUNDS.lock().unwrap();
            let same = |h: &RoundHold, d: &Weak<LoroDoc>| *h == hold && is_doc(d, doc);
            armed.retain(|(h, d, p)| d.strong_count() > 0 && !(same(h, d) && *p.released.borrow()));
            let armed_twice = armed.iter().any(|(h, d, _)| same(h, d));
            armed.push((hold, Arc::downgrade(doc), point.clone()));
            armed_twice
        };
        assert!(
            !armed_twice,
            "the {hold:?} hold of this doc is armed a second time before its release"
        );
        point
    }

    pub(crate) async fn at_round(hold: RoundHold, doc: &Arc<LoroDoc>) {
        let point = {
            let mut armed = ROUNDS.lock().unwrap();
            armed
                .iter()
                .position(|(h, d, _)| *h == hold && is_doc(d, doc))
                .map(|i| armed.remove(i).2)
        };
        if let Some(point) = point {
            point.pass().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use loro::ExportMode;
    use loro::LoroText;

    use super::*;
    use crate::iroh_sync_adapter::create_endpoint;
    use crate::iroh_sync_adapter::sync_doc_initiate;
    use crate::iroh_sync_adapter::sync_doc_initiate_enrolled;
    use crate::loro_backend::TREE_NAME;

    #[derive(Clone, Copy, Debug)]
    enum Outcome {
        Succeeds,
        Fails,
        Stopped,
        Panics,
    }

    #[derive(Clone, Copy, Debug)]
    enum CallerLeaves {
        BeforeTheResult,
        WithTheResultUnread,
        Never,
    }

    #[derive(Default)]
    struct Woken(std::sync::atomic::AtomicBool);

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// An error of [`owned`] work is seen exactly once: by its caller, or in
    /// one log line that names the work when the caller goes away first. Only
    /// `DialStopped`, which such a caller asked for, is never logged. The loop
    /// covers the whole input space, so nothing is drawn at random.
    #[tokio::test]
    async fn an_error_of_owned_work_is_seen_exactly_once() {
        use CallerLeaves::*;
        use Outcome::*;
        for outcome in [Succeeds, Fails, Stopped, Panics] {
            for leaves in [BeforeTheResult, WithTheResultUnread, Never] {
                let (log, _subscriber) = crate::device_endpoint_pbt::CapturedLog::install();
                let (go, gate) = oneshot::channel::<()>();
                let mut call = Box::pin(owned("drop share s-7".to_owned(), async move {
                    gate.await.expect("the test opens the gate");
                    match outcome {
                        Succeeds => Ok(()),
                        Fails => Err(anyhow!("planted")),
                        Stopped => Err(DialStopped.into()),
                        Panics => panic!("planted"),
                    }
                }));
                let woken = Arc::new(Woken::default());
                let waker = std::task::Waker::from(woken.clone());
                let mut cx = std::task::Context::from_waker(&waker);
                assert!(call.as_mut().poll(&mut cx).is_pending());
                let mut call = Some(call);
                if let BeforeTheResult = leaves {
                    call = None;
                }
                go.send(()).expect("the work waits at the gate");
                for _ in 0..32 {
                    tokio::task::yield_now().await;
                }
                if call.is_some() {
                    assert!(
                        woken.0.load(std::sync::atomic::Ordering::SeqCst),
                        "the result is not in the channel: {outcome:?}, caller leaves {leaves:?}"
                    );
                }
                let returned = match leaves {
                    Never => call.take().expect("the caller stays").await.err(),
                    BeforeTheResult | WithTheResultUnread => None,
                };
                drop(call);
                let log = log.take();
                let logged = log
                    .lines()
                    .filter(|l| l.contains("drop share s-7") && l.contains("planted"))
                    .count();
                let returned = usize::from(returned.is_some_and(|e| match outcome {
                    Stopped => e.downcast_ref::<DialStopped>().is_some(),
                    _ => format!("{e:#}").contains("planted"),
                }));
                let failed = usize::from(!matches!(outcome, Succeeds));
                let to_log = usize::from(matches!(outcome, Fails | Panics));
                assert_eq!(
                    (returned, logged, log.lines().count()),
                    match leaves {
                        Never => (failed, 0, 0),
                        _ => (0, to_log, to_log),
                    },
                    "an error of owned work is not seen exactly once (returned, logged, lines): \
                     {outcome:?}, caller leaves {leaves:?}: {log}"
                );
            }
        }
    }

    /// Enrolled dial granting the peer a full writer — what every enrollment
    /// test here is about, so the capability argument stays out of the way of
    /// the property under test.
    async fn sync_doc_initiate_enrolled_rw(
        endpoint: &Endpoint,
        doc: &Arc<LoroDoc>,
        alpn: &[u8],
        peer_addr: EndpointAddr,
        capability: &crate::share_enrollment::CapabilitySecret,
        shared_tree_id: &str,
    ) -> Result<iroh::endpoint::Connection> {
        sync_doc_initiate_enrolled(
            endpoint,
            doc,
            alpn,
            peer_addr,
            capability,
            shared_tree_id,
            Capabilities::read_write(),
            None,
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn advertiser_start_stop() -> Result<()> {
        let adv = IrohAdvertiser::new();
        let doc = Arc::new(LoroDoc::new());
        doc.set_peer_id(1)?;

        let _addr = adv
            .start_share_ungated("t1".into(), doc.clone(), Capabilities::read_write())
            .await?;
        assert!(adv.is_active("t1").await);
        adv.drop_share("t1").await?;
        assert!(!adv.is_active("t1").await);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn advertiser_serves_initiator() -> Result<()> {
        let adv = IrohAdvertiser::new();

        // Set up shared doc with one node on the advertiser side.
        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(11)?;
        {
            let tree = server_doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);
            let root = tree.create(None)?;
            let meta = tree.get_meta(root)?;
            let text: LoroText = meta.ensure_mergeable_text("content_raw")?;
            text.insert(0, "hello")?;
        }
        server_doc.commit();

        let addr = adv
            .start_share_ungated(
                "sharedA".into(),
                server_doc.clone(),
                Capabilities::read_write(),
            )
            .await?;

        // Client pulls.
        let client_doc = Arc::new(LoroDoc::new());
        client_doc.set_peer_id(22)?;
        let alpn = make_alpn(ALPN_PREFIX, "sharedA");
        let client_ep = create_endpoint(vec![alpn.clone()]).await?;
        // Iroh needs a beat for endpoints to be discoverable over the local
        // discovery services.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let _conn = sync_doc_initiate(
            &client_ep,
            &client_doc,
            &alpn,
            addr,
            "sharedA",
            Capabilities::read_write(),
        )
        .await?;

        let snap = server_doc.export(ExportMode::Snapshot)?;
        let expected = {
            let d = LoroDoc::new();
            d.import(&snap)?;
            d.get_deep_value()
        };
        assert_eq!(client_doc.get_deep_value(), expected);

        adv.drop_share("sharedA").await?;
        Ok(())
    }

    /// A peer the admission REFUSES must not be promoted to a peer this device
    /// remembers — and therefore later DIALS.
    ///
    /// `LoroShareBackend` persists whatever the on-peer-connected callback
    /// hands it into the known-peers sidecar, and `sync_with_peers` dials every
    /// addr in that sidecar granting `Capabilities::read_write()`. So firing
    /// the callback before the capability check makes the refusal one-round
    /// only: refusing a peer's read still hands it a full-writer round next
    /// time. The control case in the same test proves the callback is alive,
    /// so an empty recording is the refusal and not a broken dial.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial_test::serial]
    async fn a_peer_refused_for_read_is_never_remembered_as_a_known_peer() -> Result<()> {
        async fn remembered_after_a_dial(id: &str, granted: Capabilities) -> Result<Vec<String>> {
            let adv = IrohAdvertiser::new();
            let server_doc = Arc::new(LoroDoc::new());
            server_doc.set_peer_id(11)?;
            server_doc.commit();

            let recorded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let sink = recorded.clone();
            let cb: OnPeerConnected = Arc::new(move |access: &PeerReadAccess, _addr| {
                sink.lock()
                    .expect("remembered-peer sink")
                    .push(access.container().to_string());
            });

            let addr = adv
                .start_share_with_callback(
                    id.to_string(),
                    server_doc.clone(),
                    Some(cb),
                    None,
                    ShareAdmission::Ungated {
                        capabilities: granted,
                    },
                    None,
                )
                .await?;

            let alpn = make_alpn(ALPN_PREFIX, id);
            let client_doc = Arc::new(LoroDoc::new());
            client_doc.set_peer_id(22)?;
            let client_ep = create_endpoint(vec![alpn.clone()]).await?;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            // The refused round fails on the dialer's side too (the acceptor
            // closes on it); the assertion is about what the ACCEPTOR
            // remembered, so the dial's own outcome is not the observable.
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                sync_doc_initiate(
                    &client_ep,
                    &client_doc,
                    &alpn,
                    addr,
                    id,
                    Capabilities::read_write(),
                ),
            )
            .await;
            // The callback is fired from the accept task, which outlives the
            // dial by a beat.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            adv.drop_share(id).await?;
            let out = recorded.lock().expect("remembered-peer sink").clone();
            Ok(out)
        }

        let refused = remembered_after_a_dial("refused-read", Capabilities::of([])).await?;
        assert!(
            refused.is_empty(),
            "a peer admitted with NO capabilities was remembered for container(s) {refused:?} — \
             `sync_with_peers` will dial it back granting read+write, so the refusal held for one \
             round only"
        );

        let admitted = remembered_after_a_dial("admitted-read", Capabilities::read_write()).await?;
        assert_eq!(
            admitted,
            vec!["admitted-read".to_string()],
            "control: a peer the admission accepts must still be remembered"
        );
        Ok(())
    }
    /// The bearer-ticket path is a STOPGAP (ADR 0028 R5), so it must be
    /// disclosed rather than merely working: a peer that joins by proving a
    /// secret that travelled raises a sticky
    /// `ConditionKind::BearerTicketEnrollment` naming the share.
    ///
    /// The negative half is the point of the test: a RECONNECT of the same
    /// peer, admitted off the pin rather than off a fresh proof, must not
    /// re-raise — the disclosure describes how the peer joined, and the pin it
    /// re-uses was disclosed when it was made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_bearer_ticket_admission_is_disclosed_once_on_the_degraded_bus() -> Result<()> {
        use holon_conditions::condition_bus::ConditionBus;
        use holon_conditions::condition_bus::ConditionKind;

        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::ShareRoster;

        let tree_id = "bearerDisclosure";
        let bus = Arc::new(ConditionBus::new());
        let mut changes = bus.subscribe().changes;

        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(11)?;
        server_doc.commit();

        let capability = CapabilitySecret::generate();
        let roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            tree_id,
            capability.clone(),
            ExpiryTime(chrono::Utc::now().timestamp() + 3600),
            4,
        )));

        let adv = IrohAdvertiser::new().with_degraded_bus(bus.clone());
        let addr = adv
            .start_share_gated(
                tree_id.into(),
                server_doc.clone(),
                roster.clone(),
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let alpn = make_alpn(ALPN_PREFIX, tree_id);

        // One peer, dialing twice on the SAME endpoint key: the first dial
        // enrolls off the capability, the second is admitted off the pin.
        let client_doc = Arc::new(LoroDoc::new());
        client_doc.set_peer_id(22)?;
        let client_ep = create_endpoint(vec![alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        for _ in 0..2 {
            let _ = sync_doc_initiate_enrolled_rw(
                &client_ep,
                &client_doc,
                &alpn,
                addr.clone(),
                &capability,
                tree_id,
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        adv.drop_share(tree_id).await?;

        let mut disclosures = 0usize;
        while let Ok(change) = changes.try_recv() {
            if let Some(event) = change.raised()
                && matches!(event.reason, ConditionKind::BearerTicketEnrollment { .. })
            {
                assert_eq!(event.subject, tree_id);
                disclosures += 1;
            }
        }
        assert_eq!(
            roster.lock().await.enrolled_count(),
            1,
            "both dials must be the SAME peer, or the reconnect half proves nothing"
        );
        assert_eq!(
            disclosures, 1,
            "a bearer-ticket admission must be disclosed exactly once: raised on the enrolling \
             dial, not re-raised on the reconnect that rides the pin"
        );
        Ok(())
    }

    /// A dialer on the protocol before the sync hello sends its bare version
    /// vector. The acceptor refuses it at the handshake, raises the mismatch on
    /// its bus and closes with the mismatch code, so the dialer ends instead of
    /// waiting for a delta.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn an_old_protocol_peer_is_refused_at_the_handshake_with_a_condition() -> Result<()> {
        use holon_conditions::condition_bus::ConditionBus;
        use holon_conditions::condition_bus::ConditionKind;

        use crate::iroh_sync_adapter::PROTOCOL_MISMATCH_CODE;
        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::ShareRoster;
        use crate::share_enrollment::initiator_enroll;

        let tree_id = "oldProtocol";
        let bus = Arc::new(ConditionBus::new());
        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(11)?;
        let capability = CapabilitySecret::generate();
        let roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            tree_id,
            capability.clone(),
            ExpiryTime(chrono::Utc::now().timestamp() + 3600),
            4,
        )));
        let adv = IrohAdvertiser::new().with_degraded_bus(bus.clone());
        let addr = adv
            .start_share_gated(
                tree_id.into(),
                server_doc,
                roster,
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let alpn = make_alpn(ALPN_PREFIX, tree_id);
        let client_ep = create_endpoint(vec![alpn.clone()]).await?;
        let client_doc = LoroDoc::new();
        client_doc.set_peer_id(22)?;

        let (answered, closed) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            let conn = client_ep.connect(addr, &alpn).await?;
            initiator_enroll(&conn, &capability, tree_id).await?;
            let (mut send, mut recv) = conn.open_bi().await?;
            let old_hello = client_doc.oplog_vv().encode();
            send.write_all(&(old_hello.len() as u32).to_be_bytes())
                .await?;
            send.write_all(&old_hello).await?;
            let mut len = [0u8; 4];
            let answered = recv.read_exact(&mut len).await.is_ok();
            anyhow::Ok((answered, conn.closed().await))
        })
        .await
        .context("an old-protocol dialer was left waiting")??;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        adv.drop_share(tree_id).await?;

        assert!(!answered, "the acceptor answered an old-protocol hello");
        assert!(
            matches!(
                closed,
                iroh::endpoint::ConnectionError::ApplicationClosed(ref frame)
                    if frame.error_code == PROTOCOL_MISMATCH_CODE.into()
            ),
            "the acceptor closed without the mismatch code: {closed:?}"
        );
        let mismatches: Vec<_> = bus
            .current()
            .into_iter()
            .filter(|c| matches!(c.reason, ConditionKind::SyncProtocolMismatch { .. }))
            .collect();
        assert_eq!(
            mismatches.len(),
            1,
            "the refused handshake raises one protocol-mismatch condition, got {:?}",
            bus.current()
        );
        assert_eq!(mismatches[0].subject, tree_id);
        Ok(())
    }

    /// FLAGSHIP (ADR 0028 H5): the enrollment gate closes the bearer-
    /// `shared_tree_id` forgery hole over the LIVE iroh transport.
    ///
    /// Three peers dial a GATED share, all knowing the leaky `shared_tree_id`
    /// (the ALPN) and the dialable `addr` — everything a forged ticket carries:
    ///
    /// 1. an attacker that does NOT enroll (plain `sync_doc_initiate`, the
    ///    `advertiser_serves_initiator` path that used to just work) — the
    ///    gated acceptor waits for the enrollment stream, reads the sync bytes
    ///    as a malformed proof, and rejects. The attacker pulls NOTHING.
    /// 2. an attacker with a FORGED capability (its own freshly-minted
    ///    `CapabilitySecret`) — enrollment proof fails, rejected, pulls
    ///    NOTHING.
    /// 3. the honest recipient holding the REAL capability (as delivered in the
    ///    ticket) — enrolls and syncs the content.
    ///
    /// Red-first: on an UN-gated share (case 1's `sync_doc_initiate` against a
    /// plain `start_share`) the same attacker succeeds — that is exactly the
    /// hole `advertiser_serves_initiator` demonstrates and this gate closes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn gated_share_rejects_forged_ticket_serves_enrolled_peer() -> Result<()> {
        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::ShareRoster;

        let tree_id = "gatedShare";
        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(11)?;
        {
            let tree = server_doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);
            let root = tree.create(None)?;
            let meta = tree.get_meta(root)?;
            let text: LoroText = meta.ensure_mergeable_text("content_raw")?;
            text.insert(0, "secret-shared-content")?;
        }
        server_doc.commit();

        let expected = {
            let snap = server_doc.export(ExportMode::Snapshot)?;
            let d = LoroDoc::new();
            d.import(&snap)?;
            d.get_deep_value()
        };

        // The REAL capability the honest recipient's ticket carries. A generous
        // expiry so the window is never the reason for a rejection here.
        let real_cap = CapabilitySecret::generate();
        let roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            tree_id,
            real_cap.clone(),
            ExpiryTime(chrono::Utc::now().timestamp() + 3600),
            4,
        )));

        let adv = IrohAdvertiser::new();
        let addr = adv
            .start_share_gated(
                tree_id.into(),
                server_doc.clone(),
                roster.clone(),
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let alpn = make_alpn(ALPN_PREFIX, tree_id);

        // --- Case 1: attacker knows the ALPN but does NOT enroll ---
        let no_enroll_doc = Arc::new(LoroDoc::new());
        no_enroll_doc.set_peer_id(97)?;
        let ep1 = create_endpoint(vec![alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let res1 = sync_doc_initiate(
            &ep1,
            &no_enroll_doc,
            &alpn,
            addr.clone(),
            tree_id,
            Capabilities::read_write(),
        )
        .await;
        // Whether the dial errors or completes, the attacker must not have
        // pulled the content.
        assert_ne!(
            no_enroll_doc.get_deep_value(),
            expected,
            "un-enrolled peer must not receive the shared content"
        );
        let _ = res1;

        // --- Case 2: attacker with a FORGED capability ---
        let forged_cap = CapabilitySecret::generate();
        let forged_doc = Arc::new(LoroDoc::new());
        forged_doc.set_peer_id(98)?;
        let ep2 = create_endpoint(vec![alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let res2 = sync_doc_initiate_enrolled(
            &ep2,
            &forged_doc,
            &alpn,
            addr.clone(),
            &forged_cap,
            tree_id,
            Capabilities::read_write(),
            None,
        )
        .await;
        assert!(
            res2.is_err(),
            "forged capability must be rejected at the enrollment gate, got Ok"
        );
        assert_ne!(
            forged_doc.get_deep_value(),
            expected,
            "peer with a forged capability must not receive the shared content"
        );

        // --- Case 3: honest recipient with the REAL capability ---
        let honest_doc = Arc::new(LoroDoc::new());
        honest_doc.set_peer_id(22)?;
        let ep3 = create_endpoint(vec![alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        sync_doc_initiate_enrolled(
            &ep3,
            &honest_doc,
            &alpn,
            addr,
            &real_cap,
            tree_id,
            Capabilities::read_write(),
            None,
        )
        .await
        .context("honest recipient with the real capability must enroll and sync")?;
        assert_eq!(
            honest_doc.get_deep_value(),
            expected,
            "enrolled honest recipient must receive the shared content"
        );

        // The roster pinned exactly the one honest peer.
        assert_eq!(roster.lock().await.enrolled_count(), 1);

        adv.drop_share(tree_id).await?;
        Ok(())
    }

    /// Enrollment answers *who*, capabilities answer *what*. A peer that
    /// proved the real capability into a READ-ONLY share reads it and cannot
    /// write it: its delta is refused at `import_peer_delta` with the typed
    /// `PeerAccessRefused` naming the missing `Write`, never dropped quietly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn a_read_only_gated_share_serves_an_enrolled_peer_but_refuses_its_delta() -> Result<()> {
        use crate::peer_import::AdmittedPeer;
        use crate::peer_import::PeerAccessRefused;
        use crate::peer_import::import_peer_delta;
        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::Challenge;
        use crate::share_enrollment::EnrollmentProofMsg;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::PeerFingerprint;
        use crate::share_enrollment::ShareRoster;

        let tree_id = "readOnlyShare";
        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(11)?;
        {
            let tree = server_doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);
            let root = tree.create(None)?;
            let meta = tree.get_meta(root)?;
            let text: LoroText = meta.ensure_mergeable_text("content_raw")?;
            text.insert(0, "published-content")?;
        }
        server_doc.commit();

        let capability = CapabilitySecret::generate();
        let roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            tree_id,
            capability.clone(),
            ExpiryTime(chrono::Utc::now().timestamp() + 3600),
            4,
        )));

        let adv = IrohAdvertiser::new();
        let addr = adv
            .start_share_gated(
                tree_id.into(),
                server_doc.clone(),
                roster.clone(),
                Capabilities::read_only(),
                None,
                None,
                None,
            )
            .await?;
        let alpn = make_alpn(ALPN_PREFIX, tree_id);

        // The enrolled reader carries an edit of its own, so the acceptor is
        // actually offered a delta to refuse.
        let reader_doc = Arc::new(LoroDoc::new());
        reader_doc.set_peer_id(22)?;
        {
            let tree = reader_doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);
            let root = tree.create(None)?;
            let meta = tree.get_meta(root)?;
            let text: LoroText = meta.ensure_mergeable_text("content_raw")?;
            text.insert(0, "reader-graffiti")?;
        }
        reader_doc.commit();

        let ep = create_endpoint(vec![alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let dialed =
            sync_doc_initiate_enrolled_rw(&ep, &reader_doc, &alpn, addr, &capability, tree_id)
                .await;
        // The dial's own outcome is not the property — what moved is.
        let _ = dialed;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert!(
            format!("{:?}", reader_doc.get_deep_value()).contains("published-content"),
            "a READ capability must still serve the share to an enrolled peer"
        );
        assert!(
            !format!("{:?}", server_doc.get_deep_value()).contains("reader-graffiti"),
            "a read-only peer's ops must not enter the shared replica"
        );
        assert_eq!(roster.lock().await.enrolled_count(), 1);

        // The refusal the acceptor produced, by type: a read-only admission is
        // built exactly as the accept loop builds it, and its import errs with
        // `PeerAccessRefused` naming the missing `Write`.
        let challenge = Challenge::generate();
        let proof = EnrollmentProofMsg::build(&capability, &challenge, tree_id);
        let authorized = roster
            .lock()
            .await
            .authorize(
                chrono::Utc::now().timestamp(),
                &challenge,
                &proof.capability_id,
                &proof.proof,
                PeerFingerprint::from_bytes([5u8; 32]),
            )
            .expect("a peer holding the real capability enrolls");
        let admitted = AdmittedPeer::enrolled(tree_id, &authorized, Capabilities::read_only());
        let delta = reader_doc.export(ExportMode::Snapshot)?;
        let refusal = import_peer_delta(&server_doc, &admitted, &delta)
            .expect_err("a read-only admission must refuse a delta");
        let typed = refusal
            .downcast_ref::<PeerAccessRefused>()
            .expect("the refusal must be the typed PeerAccessRefused, not a formatted string");
        assert_eq!(typed.missing, holon_api::sharing::Capability::Write);
        assert_eq!(typed.container, tree_id);

        adv.drop_share(tree_id).await?;
        Ok(())
    }

    /// A refusal must be distinguishable from an I/O failure, by TYPE.
    ///
    /// Every enrollment failure past `connect()` travels under the same
    /// "enrollment" context, so classifying on message text calls a timeout,
    /// a stream that never opens and a dropped connection all "refused" — and
    /// an unshared-vault negative then passes on a network fault instead of on
    /// a security decision. Three live dials, one per shape:
    ///
    /// 1. a GATED share turning down a forged capability — the only refusal;
    /// 2. an acceptor that closes with
    ///    [`crate::share_enrollment::ENROLLMENT_FAILED_CODE`] — the shape the
    ///    real acceptor uses when enrollment fails for any non-roster reason;
    /// 3. an acceptor that drops the connection with no application close at
    ///    all — the unclassifiable case, which must stay loud.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn only_a_roster_refusal_is_typed_as_an_enrollment_refusal() -> Result<()> {
        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::EnrollmentRefused;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::ShareRoster;

        fn is_refusal(e: &anyhow::Error) -> bool {
            e.downcast_ref::<EnrollmentRefused>().is_some()
        }

        // --- 1. a real roster refusal ---
        let tree_id = "classifyRefusal";
        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(31)?;
        let roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            tree_id,
            CapabilitySecret::generate(),
            ExpiryTime(chrono::Utc::now().timestamp() + 3600),
            4,
        )));
        let adv = IrohAdvertiser::new();
        let addr = adv
            .start_share_gated(
                tree_id.into(),
                server_doc,
                roster,
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let alpn = make_alpn(ALPN_PREFIX, tree_id);
        let forged = CapabilitySecret::generate();
        let doc1 = Arc::new(LoroDoc::new());
        doc1.set_peer_id(32)?;
        let ep1 = create_endpoint(vec![alpn.clone()]).await?;
        let refusal = sync_doc_initiate_enrolled(
            &ep1,
            &doc1,
            &alpn,
            addr,
            &forged,
            tree_id,
            Capabilities::read_write(),
            None,
        )
        .await
        .expect_err("a forged capability must be refused");
        assert!(
            is_refusal(&refusal),
            "the roster's refusal was not typed as one: {refusal:#}"
        );
        adv.drop_share(tree_id).await?;

        // --- 2. an acceptor that FAILED rather than refused ---
        let fail_id = "classifyFailed";
        let fail_alpn = make_alpn(ALPN_PREFIX, fail_id);
        let fail_ep = create_endpoint(vec![fail_alpn.clone()]).await?;
        let fail_addr = fail_ep.addr();
        let fail_task = tokio::spawn(async move {
            if let Some(incoming) = fail_ep.accept().await
                && let Ok(conn) = incoming.await
            {
                conn.close(
                    crate::share_enrollment::ENROLLMENT_FAILED_CODE.into(),
                    b"enrollment failed",
                );
                conn.closed().await;
            }
        });
        let doc2 = Arc::new(LoroDoc::new());
        doc2.set_peer_id(33)?;
        let ep2 = create_endpoint(vec![fail_alpn.clone()]).await?;
        let failure =
            sync_doc_initiate_enrolled_rw(&ep2, &doc2, &fail_alpn, fail_addr, &forged, fail_id)
                .await
                .expect_err("an acceptor that closes mid-enrollment must fail the dial");
        assert!(
            !is_refusal(&failure),
            "an I/O failure was typed as a REFUSAL, so an unshared-vault negative would pass on a \
             network fault instead of on a security decision: {failure:#}"
        );
        fail_task.abort();

        // --- 3. no application close at all ---
        let drop_id = "classifyDropped";
        let drop_alpn = make_alpn(ALPN_PREFIX, drop_id);
        let drop_ep = create_endpoint(vec![drop_alpn.clone()]).await?;
        let drop_addr = drop_ep.addr();
        let drop_task = tokio::spawn(async move {
            if let Some(incoming) = drop_ep.accept().await {
                drop(incoming.await);
            }
        });
        let doc3 = Arc::new(LoroDoc::new());
        doc3.set_peer_id(34)?;
        let ep3 = create_endpoint(vec![drop_alpn.clone()]).await?;
        let dropped =
            sync_doc_initiate_enrolled_rw(&ep3, &doc3, &drop_alpn, drop_addr, &forged, drop_id)
                .await
                .expect_err("a dropped connection must fail the dial");
        assert!(
            !is_refusal(&dropped),
            "a connection that carried NO application close was typed as a refusal; an \
             unclassifiable failure must stay loud: {dropped:#}"
        );
        drop_task.abort();

        Ok(())
    }

    /// How a dial into a gated share goes wrong, as the real acceptor sees it.
    #[derive(Debug, Clone, Copy)]
    enum EnrollmentVerdict {
        ForgedCapability,
        ExpiredWindow,
        MalformedProof,
        NoProof,
    }

    impl EnrollmentVerdict {
        fn is_roster_refusal(self) -> bool {
            matches!(self, Self::ForgedCapability | Self::ExpiredWindow)
        }
    }

    /// Dial a gated share so that the real acceptor reaches `verdict`, and
    /// return the dial's error as the production dialer classifies it.
    async fn dial_into_verdict(verdict: EnrollmentVerdict, tree_id: &str) -> Result<anyhow::Error> {
        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::ShareRoster;

        let capability = CapabilitySecret::generate();
        let now = chrono::Utc::now().timestamp();
        let expiry = match verdict {
            EnrollmentVerdict::ExpiredWindow => now - 3600,
            _ => now + 3600,
        };
        let roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            tree_id,
            capability.clone(),
            ExpiryTime(expiry),
            4,
        )));
        let server_doc = Arc::new(LoroDoc::new());
        server_doc.set_peer_id(41)?;
        let adv = IrohAdvertiser::new();
        let addr = adv
            .start_share_gated(
                tree_id.into(),
                server_doc,
                roster,
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let alpn = make_alpn(ALPN_PREFIX, tree_id);
        let ep = create_endpoint(vec![alpn.clone()]).await?;
        let err = match verdict {
            EnrollmentVerdict::ForgedCapability | EnrollmentVerdict::ExpiredWindow => {
                let dial_capability = match verdict {
                    EnrollmentVerdict::ForgedCapability => CapabilitySecret::generate(),
                    _ => capability,
                };
                let doc = Arc::new(LoroDoc::new());
                doc.set_peer_id(42)?;
                sync_doc_initiate_enrolled_rw(&ep, &doc, &alpn, addr, &dial_capability, tree_id)
                    .await
                    .expect_err("the acceptor's verdict must fail the dial")
            }
            EnrollmentVerdict::MalformedProof | EnrollmentVerdict::NoProof => {
                let conn = ep.connect(addr, &alpn).await?;
                let attempt: Result<()> = async {
                    let (mut send, mut recv) = conn.accept_bi().await?;
                    let mut challenge_frame = [0u8; 4 + 32];
                    recv.read_exact(&mut challenge_frame).await?;
                    if matches!(verdict, EnrollmentVerdict::MalformedProof) {
                        send.write_all(&3u32.to_be_bytes()).await?;
                        send.write_all(b"bad").await?;
                    }
                    send.finish()?;
                    let mut ack_len = [0u8; 4];
                    recv.read_exact(&mut ack_len).await?;
                    Ok(())
                }
                .await;
                let err = attempt.expect_err("the acceptor must not acknowledge a bad proof");
                crate::share_enrollment::classify_enrollment_failure(&conn, err)
            }
        };
        adv.drop_share(tree_id).await?;
        Ok(err)
    }

    /// Whatever the time between the acceptor's verdict and its close, the
    /// dialer types the dial as `EnrollmentRefused` exactly when the roster
    /// refused it: the stream end must never overtake the close that carries
    /// the verdict.
    #[test]
    #[serial_test::serial]
    fn a_verdict_reaches_the_dialer_whatever_the_close_delay() {
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use proptest::test_runner::TestCaseError;
        use proptest::test_runner::TestRunner;

        use crate::share_enrollment::EnrollmentRefused;
        use crate::share_enrollment::verdict_close_delay;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("test runtime");
        let case = std::cell::Cell::new(0usize);
        let check = |verdict: EnrollmentVerdict, delay_ms: u64| -> Result<(), TestCaseError> {
            case.set(case.get() + 1);
            let tree_id = format!("verdictDelay{}", case.get());
            let reached_before = verdict_close_delay::reached();
            let _held = verdict_close_delay::hold(std::time::Duration::from_millis(delay_ms));
            let err = rt
                .block_on(dial_into_verdict(verdict, &tree_id))
                .map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
            prop_assert_eq!(
                err.downcast_ref::<EnrollmentRefused>().is_some(),
                verdict.is_roster_refusal(),
                "{:?} with a {} ms close delay was classified wrongly: {:#}",
                verdict,
                delay_ms,
                err
            );
            prop_assert_eq!(
                verdict_close_delay::reached(),
                reached_before + 1,
                "the acceptor never reached the point between verdict and close"
            );
            Ok(())
        };

        for (verdict, delay_ms) in [
            (EnrollmentVerdict::ForgedCapability, 300),
            (EnrollmentVerdict::MalformedProof, 300),
        ] {
            check(verdict, delay_ms).unwrap_or_else(|e| panic!("{e}"));
        }
        let verdicts = prop_oneof![
            Just(EnrollmentVerdict::ForgedCapability),
            Just(EnrollmentVerdict::ExpiredWindow),
            Just(EnrollmentVerdict::MalformedProof),
            Just(EnrollmentVerdict::NoProof),
        ];
        let mut runner = TestRunner::new(Config {
            cases: 16,
            failure_persistence: None,
            ..Config::default()
        });
        runner
            .run(&(verdicts, 0u64..=400), |(verdict, delay_ms)| {
                check(verdict, delay_ms)
            })
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// Live-gate rejections beyond forgery: an EXPIRED enrollment window and a
    /// peer that exceeds the roster cap (the bound on a leaked capability's
    /// blast radius) are both refused at the live transport, holding the real
    /// capability. (Replay is structurally prevented — the acceptor mints a
    /// fresh per-connection `Challenge`, so a captured proof never re-verifies;
    /// that binding is locked by the `share_enrollment` state-machine tests.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[serial_test::serial]
    async fn gated_gate_rejects_expired_and_over_cap() -> Result<()> {
        use crate::share_enrollment::CapabilitySecret;
        use crate::share_enrollment::ExpiryTime;
        use crate::share_enrollment::ShareRoster;

        // --- EXPIRED window: honest capability, but enrollment past expiry ---
        let exp_id = "expiredShare";
        let exp_doc = Arc::new(LoroDoc::new());
        exp_doc.set_peer_id(31)?;
        {
            let tree = exp_doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);
            let root = tree.create(None)?;
            let meta = tree.get_meta(root)?;
            let text: LoroText = meta.ensure_mergeable_text("content_raw")?;
            text.insert(0, "expired-content")?;
        }
        exp_doc.commit();
        let exp_cap = CapabilitySecret::generate();
        let exp_roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            exp_id,
            exp_cap.clone(),
            ExpiryTime(chrono::Utc::now().timestamp() - 100), // already expired
            4,
        )));
        let adv = IrohAdvertiser::new();
        let exp_addr = adv
            .start_share_gated(
                exp_id.into(),
                exp_doc.clone(),
                exp_roster,
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let exp_alpn = make_alpn(ALPN_PREFIX, exp_id);
        let late_doc = Arc::new(LoroDoc::new());
        late_doc.set_peer_id(32)?;
        let ep = create_endpoint(vec![exp_alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let res =
            sync_doc_initiate_enrolled_rw(&ep, &late_doc, &exp_alpn, exp_addr, &exp_cap, exp_id)
                .await;
        assert!(res.is_err(), "expired enrollment window must be rejected");
        adv.drop_share(exp_id).await?;

        // --- OVER-CAP: max_peers=1, a second distinct device is refused even
        // with the real capability (bounds a leaked capability). ---
        let cap_id = "cappedShare";
        let cap_doc = Arc::new(LoroDoc::new());
        cap_doc.set_peer_id(41)?;
        {
            let tree = cap_doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);
            let root = tree.create(None)?;
            let meta = tree.get_meta(root)?;
            let text: LoroText = meta.ensure_mergeable_text("content_raw")?;
            text.insert(0, "capped-content")?;
        }
        cap_doc.commit();
        let cap = CapabilitySecret::generate();
        let capped_roster = Arc::new(tokio::sync::Mutex::new(ShareRoster::new(
            cap_id,
            cap.clone(),
            ExpiryTime(chrono::Utc::now().timestamp() + 3600),
            1, // room for exactly one device
        )));
        let adv2 = IrohAdvertiser::new();
        let cap_addr = adv2
            .start_share_gated(
                cap_id.into(),
                cap_doc.clone(),
                capped_roster.clone(),
                Capabilities::read_write(),
                None,
                None,
                None,
            )
            .await?;
        let cap_alpn = make_alpn(ALPN_PREFIX, cap_id);

        let first = Arc::new(LoroDoc::new());
        first.set_peer_id(42)?;
        let ep_first = create_endpoint(vec![cap_alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        sync_doc_initiate_enrolled_rw(&ep_first, &first, &cap_alpn, cap_addr.clone(), &cap, cap_id)
            .await
            .context("first device fills the single roster slot")?;

        let second = Arc::new(LoroDoc::new());
        second.set_peer_id(43)?;
        let ep_second = create_endpoint(vec![cap_alpn.clone()]).await?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let over =
            sync_doc_initiate_enrolled_rw(&ep_second, &second, &cap_alpn, cap_addr, &cap, cap_id)
                .await;
        assert!(
            over.is_err(),
            "a second device beyond the roster cap must be rejected"
        );
        assert_eq!(capped_roster.lock().await.enrolled_count(), 1);
        adv2.drop_share(cap_id).await?;
        Ok(())
    }
}
