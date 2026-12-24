//! Persistent Iroh accepter pool for shared Loro subtrees.
//!
//! Each share owns its own `iroh::Endpoint` bound on
//! `loro-sync/{shared_tree_id}` and a background task that loops over incoming
//! connections, running the VV-based sync protocol against the shared doc.
//!
//! Shutdown: `drop_share` calls `endpoint.close()` which causes the pending
//! `endpoint.accept()` to return `None` and the task to exit.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use holon_api::sharing::Capabilities;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKind;
/// The iroh transport handles this module's public API already speaks
/// ([`IrohAdvertiser::endpoint_for`], [`IrohAdvertiser::start_share`]'s return,
/// [`crate::ContainerRegistry::replicate_all`]'s). Re-exported so a caller can
/// name them without taking its own direct `iroh` dependency.
pub use iroh::Endpoint;
pub use iroh::EndpointAddr;
use iroh::SecretKey;
use loro::LoroDoc;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::debug;
use tracing::warn;

use crate::iroh_sync_adapter::connection_remote_addr;
use crate::iroh_sync_adapter::create_endpoint;
use crate::iroh_sync_adapter::create_endpoint_with_key;
use crate::iroh_sync_adapter::disclose_sync_refusal;
use crate::iroh_sync_adapter::make_alpn;
use crate::iroh_sync_adapter::sync_doc_handle_connection;
use crate::loro_document::LoroDocument;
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

struct ShareHandle {
    endpoint: Endpoint,
    task: JoinHandle<()>,
    /// The acceptor roster, if this share enforces enrollment. Kept so the
    /// backend can snapshot the pinned-peer set into the C1 sidecar.
    roster: Option<SharedRoster>,
}

#[derive(Clone)]
pub struct IrohAdvertiser {
    shares: Arc<RwLock<HashMap<String, ShareHandle>>>,
    /// Where a bearer-ticket admission is DISCLOSED. `None` in standalone
    /// transport tests, which have no frontend to disclose to; the `warn!` in
    /// the accept loop fires either way, so the stopgap is never silent.
    degraded_bus: Option<Arc<ConditionBus>>,
    /// Optional stable secret key used to bind every share's
    /// `Endpoint`. When `Some`, iroh endpoint identity is stable
    /// across process restarts — critical for `known_peers` dedup on
    /// the remote side (the id is the dedup key). When `None`, a
    /// fresh key is generated per share — the legacy path used by
    /// standalone tests that don't care about restart identity.
    secret_key: Option<SecretKey>,
}

impl IrohAdvertiser {
    pub fn new() -> Self {
        Self {
            shares: Arc::new(RwLock::new(HashMap::new())),
            degraded_bus: None,
            secret_key: None,
        }
    }

    /// Construct with a fixed device secret key. See field docs for
    /// why identity stability matters.
    pub fn new_with_key(secret_key: SecretKey) -> Self {
        Self {
            shares: Arc::new(RwLock::new(HashMap::new())),
            degraded_bus: None,
            secret_key: Some(secret_key),
        }
    }

    /// Publish this advertiser's admission disclosures on `bus`. The one
    /// disclosure today is `BearerTicketEnrollment`: a peer joined by proving a
    /// secret that travelled, not by being a paired device (ADR 0028 R5).
    pub fn with_degraded_bus(mut self, bus: Arc<ConditionBus>) -> Self {
        self.degraded_bus = Some(bus);
        self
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
        self.shares
            .read()
            .await
            .get(shared_tree_id)
            .and_then(|h| h.roster.clone())
    }

    /// Variant of `start_share` that installs a callback fired for each
    /// inbound dialer the admission accepted, BEFORE its sync round runs (the
    /// dialer's addr is only readable while the connection is up). Used by
    /// `LoroShareBackend` to remember those addresses for later bidirectional
    /// sync.
    ///
    /// `preferred_port` rebinds the same UDP port across restarts (keyed
    /// endpoints only) so peers' persisted addrs for this share stay
    /// dialable — see `create_endpoint_with_key`.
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
        let mut guard = self.shares.write().await;
        if guard.contains_key(&shared_tree_id) {
            return Err(anyhow!(
                "share {shared_tree_id} is already being advertised"
            ));
        }

        let alpn = make_alpn(ALPN_PREFIX, &shared_tree_id);
        let endpoint = match &self.secret_key {
            Some(key) => create_endpoint_with_key(vec![alpn.clone()], key.clone(), preferred_port)
                .await
                .context("create iroh endpoint for advertiser (keyed)")?,
            None => create_endpoint(vec![alpn.clone()])
                .await
                .context("create iroh endpoint for advertiser")?,
        };
        // Iroh endpoints need a beat to publish their discovery info before
        // `addr()` returns something a peer can dial.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let addr = endpoint.addr();

        let roster = match &admission {
            ShareAdmission::Enrolled { roster, .. } => Some(roster.clone()),
            #[cfg(test)]
            ShareAdmission::Ungated { .. } => None,
        };
        let accepter_ep = endpoint.clone();
        let task = tokio::spawn(accept_loop(
            accepter_ep,
            doc,
            shared_tree_id.clone(),
            on_peer_connected,
            admission,
            self.degraded_bus.clone(),
            versions,
        ));

        guard.insert(
            shared_tree_id,
            ShareHandle {
                endpoint,
                task,
                roster,
            },
        );
        tracing::debug!(addr = ?addr, "[advertiser] share endpoint bound");
        Ok(addr)
    }

    /// Stop advertising. Closes the endpoint and awaits the loop task.
    pub async fn drop_share(&self, shared_tree_id: &str) -> Result<()> {
        let handle = {
            let mut guard = self.shares.write().await;
            guard.remove(shared_tree_id)
        };
        let Some(handle) = handle else {
            return Err(anyhow!("no active share {shared_tree_id}"));
        };
        handle.endpoint.close().await;
        match handle.task.await {
            Ok(()) => Ok(()),
            Err(e) if e.is_cancelled() => Ok(()),
            Err(e) => Err(anyhow!("advertiser task panicked: {e}")),
        }
    }

    /// Close all active shares. Used on shutdown.
    pub async fn close_all(&self) {
        let handles: Vec<ShareHandle> = {
            let mut guard = self.shares.write().await;
            guard.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            h.endpoint.close().await;
            let _ = h.task.await;
        }
    }

    pub async fn is_active(&self, shared_tree_id: &str) -> bool {
        self.shares.read().await.contains_key(shared_tree_id)
    }

    /// Clone the accept-loop's endpoint for outbound dials.
    ///
    /// When we dial a peer for this share from a fresh endpoint, the
    /// peer's accept-loop records the *fresh* endpoint's addr — which
    /// dies as soon as the sync completes. Reusing the advertiser's
    /// long-lived endpoint means the addr the peer records is one
    /// that can be dialled later.
    pub async fn endpoint_for(&self, shared_tree_id: &str) -> Option<Endpoint> {
        self.shares
            .read()
            .await
            .get(shared_tree_id)
            .map(|h| h.endpoint.clone())
    }
}

impl Default for IrohAdvertiser {
    fn default() -> Self {
        Self::new()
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

async fn accept_loop(
    endpoint: Endpoint,
    doc: Arc<LoroDoc>,
    shared_tree_id: String,
    on_peer_connected: Option<OnPeerConnected>,
    admission: ShareAdmission,
    degraded_bus: Option<Arc<ConditionBus>>,
    versions: Option<Arc<PeerVersions>>,
) {
    debug!("[advertiser:{shared_tree_id}] accept loop started");
    while let Some(incoming) = endpoint.accept().await {
        let doc = doc.clone();
        let id = shared_tree_id.clone();
        let cb = on_peer_connected.clone();
        let admission = admission.clone();
        let bus = degraded_bus.clone();
        let versions = versions.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    warn!("[advertiser:{id}] handshake failed: {e}");
                    return;
                }
            };
            // Defence-in-depth ALPN re-check. Each share binds its own
            // single-ALPN endpoint, so iroh already refuses a mismatched
            // ALPN at the QUIC layer — but assert the invariant explicitly
            // in the handler so a future multi-ALPN endpoint can't silently
            // route a stranger's connection into this share's doc.
            let expected_alpn = make_alpn(ALPN_PREFIX, &id);
            if conn.alpn() != expected_alpn.as_slice() {
                warn!(
                    "[advertiser:{id}] rejecting connection with unexpected ALPN {:?}",
                    conn.alpn()
                );
                return;
            }
            // ENROLLMENT GATE (ADR 0028 H5). When this share is gated, the
            // dialer must prove the capability (or present an owner-signed
            // device entry) on a dedicated stream BEFORE we run sync. A peer
            // that merely knows the (leaky) `shared_tree_id` — a forged ticket
            // — cannot pass this and never reaches
            // `sync_doc_handle_connection`, so it can neither read nor write
            // the shared doc. `Enrolled` is the only admission a production
            // build can construct.
            //
            // The decision's OUTCOME is what the sync leg then runs on: the
            // `AdmittedPeer` below is the only thing that can carry a peer's
            // delta into the doc (D86.a), so an enrollment that never happened
            // cannot be silently followed by an import.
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
                            disclose_bearer_admission(&id, &authorized, bus.as_ref());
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
            // The read gate runs HERE, not inside the sync leg, because the
            // callback below makes this peer one we dial BACK (with a grant of
            // our own): a refusal has to stop the addr from being remembered,
            // not merely stop this round.
            let access = match authorize_peer_read(&admitted) {
                Ok(access) => access,
                Err(e) => {
                    warn!("[advertiser:{id}] refusing an admitted peer's read: {e:#}");
                    // Same close code the enrollment refusal uses: from the
                    // dialer's side both are "the acceptor decided against
                    // you", and the code is the only signal it can read.
                    conn.close(ENROLLMENT_REFUSED_CODE.into(), b"capability refused");
                    return;
                }
            };
            // Capture dialer addr BEFORE running the sync protocol —
            // sync reads/writes framed bytes and may drop the
            // connection on errors, at which point `paths()` empties
            // out. Grabbing the addr up-front gives the backend
            // something to persist even if the sync itself fails.
            let remote = connection_remote_addr(&conn);
            if let Some(ref cb) = cb {
                cb(&access, remote);
            }
            let synced = async {
                if let Some(bus) = &bus {
                    LoroDocument::from_existing(doc.clone(), id.clone())
                        .tell_waiting_edits(bus, &id)?;
                }
                sync_doc_handle_connection(conn, &doc, &access, versions.as_deref()).await
            }
            .await;
            if let Err(e) = synced {
                match bus.as_deref() {
                    Some(bus) if disclose_sync_refusal(bus, &id, &e) => {}
                    _ => warn!("[advertiser:{id}] sync connection failed: {e:#}"),
                }
            }
        });
    }
    debug!("[advertiser:{shared_tree_id}] accept loop exited");
}

#[cfg(test)]
mod tests {
    use loro::ExportMode;
    use loro::LoroText;

    use super::*;
    use crate::iroh_sync_adapter::sync_doc_initiate;
    use crate::iroh_sync_adapter::sync_doc_initiate_enrolled;
    use crate::loro_backend::TREE_NAME;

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
