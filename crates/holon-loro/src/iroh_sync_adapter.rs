//! Iroh P2P sync for shared LoroTree collaboration.
//!
//! Protocol (incremental, version-vector-based) and explicit close handshake:
//! 1. Initiator sends its hello: `holon-sync/3`, its VersionVector (VV) and its
//!    map of what each paired device holds ([`crate::peer_versions`])
//! 2. Acceptor receives the hello, computes delta, sends delta + its own hello.
//!    A first frame that is no hello is an older protocol: the acceptor closes
//!    the connection with [`PROTOCOL_MISMATCH_CODE`]
//! 3. Initiator applies delta, computes its delta using peer's VV, sends it.
//!    Each side records the peer's hello once it imported the peer's delta
//! 4. Both sides call `send.finish()` after their last framed write and drain
//!    the receive stream until `Ok(None)` — observing the peer's EOF proves the
//!    peer consumed everything we wrote (in this protocol, both sides call
//!    `send.finish()` only AFTER processing the peer's last framed message, so
//!    an EOF from them implies they already have our payload).
//! 5. The initiator then calls `conn.close(0, "sync complete")` — a graceful
//!    QUIC CONNECTION_CLOSE frame. The acceptor is awaiting
//!    `conn.closed().await` and returns the moment it arrives. No timing sleep,
//!    no dangling connection, no race between two peers dropping `Connection`
//!    at different moments.
//!
//! An update goes as its length (`u64`, at most [`MAX_UPDATE`]) and then in
//! parts of [`PART`] bytes, the last one shorter. The parts carry no length of
//! their own, so a peer cannot hold a connection with tiny ones. The receiver
//! takes memory only for the parts that came, and imports only the whole
//! update. A side that finds an update too long closes the connection with
//! [`UPDATE_TOO_LARGE_CODE`] and the length as the reason.
//!
//! Each shared tree is synced on its own ALPN channel:
//! `{prefix}/{shared_tree_id}`.
//!
//! ## Iroh gotchas
//!
//! - **Both endpoints must register ALPNs** via
//!   `Endpoint::builder(preset).alpns(...)`. Without this, the QUIC handshake
//!   fails ("peer doesn't support any known protocol").
//! - **Close is initiator-driven.** `sync_doc_initiate` returns the still-open
//!   `Connection` after issuing `conn.close(...)`. The caller can drop the
//!   returned handle immediately — the QUIC CONNECTION_CLOSE frame has already
//!   been dispatched, and the acceptor's `conn.closed().await` will resolve
//!   with `ApplicationClosed` rather than "connection lost".
//! - **RelayMode::Disabled** for local/test use to avoid relay interference.

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
mod adapter {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::RwLock;
    use std::time::Duration;

    use anyhow::Context;
    use anyhow::Result;
    use holon_api::sharing::Capabilities;
    use holon_conditions::condition_bus::Condition;
    use holon_conditions::condition_bus::ConditionBus;
    use holon_conditions::condition_bus::ConditionKind;
    use holon_conditions::condition_bus::SyncStop;
    use iroh::Endpoint;
    use iroh::EndpointAddr;
    use loro::ExportMode;
    use loro::LoroDoc;
    use tokio::io::AsyncRead;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWrite;
    use tokio::io::AsyncWriteExt;
    #[cfg(any(test, feature = "test-helpers"))]
    use tokio::time::sleep;
    use tokio::time::timeout;
    use tracing::debug;
    use tracing::info;
    use tracing::warn;

    use crate::peer_import::AdmittedPeer;
    use crate::peer_import::PeerReadAccess;
    use crate::peer_import::PeerUpdateRefused;
    use crate::peer_import::authorize_peer_read;
    use crate::peer_import::import_peer_delta;
    use crate::peer_versions::Hello;
    use crate::peer_versions::PeerVersions;
    use crate::share_enrollment::PeerFingerprint;
    use crate::share_enrollment::peer_fingerprint;
    use crate::shared_tree::SharedTreeStore;

    const MAX_HELLO: usize = 1024 * 1024;

    /// The bytes of an update that travel under one time limit.
    const PART: usize = 256 * 1024;

    /// The longest update that one sync carries.
    pub const MAX_UPDATE: u64 = 1024 * 1024 * 1024;

    /// How long a side waits for the next part, or for the peer to take one.
    const PART_TIMEOUT: Duration = Duration::from_secs(30);

    /// How long a side waits while the peer imports one update and exports the
    /// next. No byte can arrive in that time.
    const ANSWER_TIMEOUT: Duration = Duration::from_secs(5 * 60);

    /// How long a dial waits for its connection. The exchange on it has limits
    /// of its own. Only an accept of a share puts one limit around both.
    pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

    const HELLO_MAGIC: &[u8] = b"holon-sync/3\n";

    /// The QUIC close code of an acceptor that refused a peer's protocol.
    pub const PROTOCOL_MISMATCH_CODE: u32 = 3;

    /// The QUIC close code of a side that found an update longer than
    /// [`MAX_UPDATE`]. The close reason is the length in decimal digits.
    pub const UPDATE_TOO_LARGE_CODE: u32 = 4;

    /// One of the two sides does not speak `holon-sync/3`.
    #[derive(Debug, thiserror::Error)]
    #[error("peer {peer:?} speaks another sync protocol than `holon-sync/3`")]
    pub struct SyncProtocolMismatch {
        pub peer: PeerFingerprint,
    }

    /// An update to or from `peer` is longer than one sync carries.
    #[derive(Debug, thiserror::Error)]
    #[error(
        "the update is too large to sync: {bytes} bytes, and at most {MAX_UPDATE} can be sent (peer \
         {peer:?})"
    )]
    pub struct UpdateTooLarge {
        pub peer: PeerFingerprint,
        pub bytes: u64,
    }

    /// `peer` sent or took nothing for the whole of a time limit.
    #[derive(Debug, thiserror::Error)]
    #[error("the other device did not answer in time ({waited:?}, peer {peer:?})")]
    pub struct PeerSilent {
        pub peer: PeerFingerprint,
        pub waited: Duration,
    }

    async fn in_time<T, E: Into<anyhow::Error>>(
        peer: PeerFingerprint,
        limit: Duration,
        step: impl Future<Output = std::result::Result<T, E>>,
    ) -> Result<T> {
        match timeout(limit, step).await {
            Ok(done) => done.map_err(Into::into),
            Err(_) => Err(PeerSilent {
                peer,
                waited: limit,
            }
            .into()),
        }
    }

    /// Tell the peer about a refusal of ours, or read the peer's refusal out
    /// of the close that ended our exchange with `err`.
    fn disclose_refusal_to_peer(
        conn: &iroh::endpoint::Connection,
        peer: PeerFingerprint,
        err: anyhow::Error,
    ) -> anyhow::Error {
        if err.downcast_ref::<SyncProtocolMismatch>().is_some() {
            conn.close(PROTOCOL_MISMATCH_CODE.into(), b"sync protocol mismatch");
            return err;
        }
        if let Some(refused) = err.downcast_ref::<UpdateTooLarge>() {
            conn.close(
                UPDATE_TOO_LARGE_CODE.into(),
                refused.bytes.to_string().as_bytes(),
            );
            return err;
        }
        let Some(iroh::endpoint::ConnectionError::ApplicationClosed(close)) = conn.close_reason()
        else {
            return err;
        };
        if close.error_code == PROTOCOL_MISMATCH_CODE.into() {
            return anyhow::Error::new(SyncProtocolMismatch { peer }).context(format!("{err:#}"));
        }
        if close.error_code == UPDATE_TOO_LARGE_CODE.into() {
            return match std::str::from_utf8(&close.reason).map(str::parse) {
                Ok(Ok(bytes)) => {
                    anyhow::Error::new(UpdateTooLarge { peer, bytes }).context(format!("{err:#}"))
                }
                _ => err.context("peer refused an update as too large but named no length"),
            };
        }
        err
    }

    fn encode_hello(versions: Option<&PeerVersions>, doc: &LoroDoc) -> Result<Vec<u8>> {
        let vv = doc.oplog_vv();
        let hello = match versions {
            Some(versions) => versions.hello(&vv),
            None => Hello::untracked(&vv),
        };
        let mut frame = HELLO_MAGIC.to_vec();
        serde_json::to_writer(&mut frame, &hello)?;
        Ok(frame)
    }

    fn decode_hello(frame: &[u8], peer: PeerFingerprint) -> Result<Hello> {
        let Some(body) = frame.strip_prefix(HELLO_MAGIC) else {
            return Err(SyncProtocolMismatch { peer }.into());
        };
        serde_json::from_slice(body).with_context(|| format!("decode the sync hello of {peer:?}"))
    }

    /// Raise on `bus` the condition a failed sync stands for, when it is a
    /// refused peer update, a protocol mismatch, an update that is too large
    /// or a silent peer. Returns whether it was one.
    pub fn disclose_sync_refusal(bus: &ConditionBus, subject: &str, err: &anyhow::Error) -> bool {
        let reason = if let Some(refused) = err.downcast_ref::<PeerUpdateRefused>() {
            ConditionKind::PeerUpdateRefused {
                peer: format!("{:?}", refused.peer),
                error: refused.error.clone(),
            }
        } else if let Some(mismatch) = err.downcast_ref::<SyncProtocolMismatch>() {
            ConditionKind::SyncProtocolMismatch {
                peer: format!("{:?}", mismatch.peer),
            }
        } else if let Some(refused) = err.downcast_ref::<UpdateTooLarge>() {
            ConditionKind::SyncStopped {
                peer: format!("{:?}", refused.peer),
                reason: SyncStop::UpdateTooLarge {
                    bytes: refused.bytes,
                    limit: MAX_UPDATE,
                },
            }
        } else if let Some(silent) = err.downcast_ref::<PeerSilent>() {
            ConditionKind::SyncStopped {
                peer: format!("{:?}", silent.peer),
                reason: SyncStop::NoAnswer {
                    waited: silent.waited,
                },
            }
        } else {
            return false;
        };
        warn!("[sync] {subject}: {err:#}");
        bus.emit(Condition {
            subject: subject.to_string(),
            reason,
        });
        true
    }

    /// Export the updates the peer is missing (relative to `peer_vv`).
    ///
    /// A **shallow** doc (a state-only share exported via `shallow_snapshot`,
    /// or any doc whose history has been compacted) cannot hand a peer
    /// incremental updates that predate its shallow start: those ops are
    /// gone. If we send `ExportMode::updates` anyway, the peer buffers our
    /// delta as un-appliable "pending" ops (their dependencies are missing)
    /// and its tree stays empty — a fresh accepter of a state-only share
    /// would end up with zero roots. So when the peer does not already
    /// include our shallow base, send a self-contained snapshot instead.
    /// This is the path a fresh accepter (empty VV) always takes for a
    /// `retention="none"` share; once bootstrapped, the peer includes the
    /// base and subsequent syncs use incremental updates.
    ///
    /// The pre-existing `Err` recovery path (below) still covers any other case
    /// where `updates` refuses. `label` tags the log line.
    fn export_delta_or_full_snapshot(
        doc: &Arc<LoroDoc>,
        peer_vv: &loro::VersionVector,
        label: &str,
    ) -> Result<Vec<u8>> {
        // The bytes are taken under the lock and sent after it.
        planted_faults::fault!(
            "holon-loro::sync-export-without-lock",
            crate::LoroDocument::from_existing(doc.clone(), label)
                .with_read(|d| export_for_peer(d, peer_vv, label)),
            export_for_peer(doc, peer_vv, label)
        )
    }

    fn export_for_peer(
        doc: &LoroDoc,
        peer_vv: &loro::VersionVector,
        label: &str,
    ) -> Result<Vec<u8>> {
        if doc.is_shallow() {
            let shallow_base = doc.shallow_since_vv().to_vv();
            if !peer_vv.includes_vv(&shallow_base) {
                // ALLOW(fallback): peer is missing our shallow base; a snapshot
                // is the only self-contained payload that converges them.
                return doc.export(ExportMode::Snapshot).with_context(|| {
                    format!("[{label}] snapshot export for peer below shallow base")
                });
            }
        }
        match doc.export(ExportMode::updates(peer_vv)) {
            Ok(delta) => Ok(delta),
            Err(e) => {
                warn!(
                    "[{label}] delta export failed ({e}) — peer is behind compacted history; \
                     sending full snapshot instead"
                );
                // ALLOW(fallback): disclosed via the warn! above — convergence
                // for peers behind compacted history is the designed behavior.
                doc.export(ExportMode::Snapshot)
                    .with_context(|| format!("[{label}] full-snapshot export for stale peer"))
            }
        }
    }

    async fn write_hello(stream: &mut (impl AsyncWrite + Unpin), hello: &[u8]) -> Result<()> {
        anyhow::ensure!(
            hello.len() <= MAX_HELLO,
            "refusing to send oversize hello: {} bytes (max {MAX_HELLO})",
            hello.len()
        );
        stream
            .write_all(&(hello.len() as u32).to_be_bytes())
            .await?;
        stream.write_all(hello).await?;
        Ok(())
    }

    async fn read_hello(stream: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
        let len = stream.read_u32().await.context("read hello length")? as usize;
        anyhow::ensure!(
            len <= MAX_HELLO,
            "peer sent oversize hello: {len} bytes (max {MAX_HELLO})"
        );
        let mut hello = vec![0u8; len];
        stream
            .read_exact(&mut hello)
            .await
            .context("read hello body")?;
        Ok(hello)
    }

    async fn write_update(
        stream: &mut (impl AsyncWrite + Unpin),
        update: &[u8],
        peer: PeerFingerprint,
    ) -> Result<()> {
        let bytes = update.len() as u64;
        if bytes > MAX_UPDATE {
            return Err(UpdateTooLarge { peer, bytes }.into());
        }
        in_time(peer, PART_TIMEOUT, stream.write_u64(bytes))
            .await
            .context("write update length")?;
        for part in update.chunks(PART) {
            in_time(peer, PART_TIMEOUT, stream.write_all(part))
                .await
                .context("write update part")?;
        }
        Ok(())
    }

    /// Append the peer's next update to `update`, which stays incomplete on an
    /// error.
    async fn read_update(
        stream: &mut (impl AsyncRead + Unpin),
        update: &mut Vec<u8>,
        peer: PeerFingerprint,
    ) -> Result<()> {
        let bytes = in_time(peer, ANSWER_TIMEOUT, stream.read_u64())
            .await
            .context("read update length")?;
        if bytes > MAX_UPDATE {
            return Err(UpdateTooLarge { peer, bytes }.into());
        }
        let mut rest = bytes as usize;
        while rest > 0 {
            let part = rest.min(PART);
            let start = update.len();
            update.resize(start + part, 0);
            in_time(peer, PART_TIMEOUT, stream.read_exact(&mut update[start..]))
                .await
                .with_context(|| format!("read update: {rest} of {bytes} bytes are missing"))?;
            rest -= part;
        }
        Ok(())
    }

    /// Drain the receive stream until the peer's EOF, which proves the peer
    /// finished its stream and every byte it wrote has landed here.
    ///
    /// Errors out if the peer sends unexpected trailing bytes (indicates
    /// a protocol bug on the other side).
    async fn drain_until_eof(stream: &mut (impl AsyncRead + Unpin)) -> Result<()> {
        let mut buf = [0u8; 64];
        match stream.read(&mut buf).await {
            Ok(0) => Ok(()),
            Ok(n) => {
                anyhow::bail!("unexpected {n} trailing byte(s) after protocol completed")
            }
            Err(e) => Err(anyhow::anyhow!("drain read failed: {e}")),
        }
    }

    /// Make an ALPN identifier from a prefix and doc/tree ID.
    pub fn make_alpn(prefix: &str, id: &str) -> Vec<u8> {
        format!("{}/{}", prefix, id).into_bytes()
    }

    /// Create an Iroh endpoint that can accept connections for the given ALPNs.
    /// Uses a fresh ephemeral secret key — the endpoint identity is
    /// NOT stable across calls.
    pub async fn create_endpoint(alpns: Vec<Vec<u8>>) -> Result<Endpoint> {
        let builder =
            Endpoint::builder(iroh::endpoint::presets::N0).relay_mode(iroh::RelayMode::Disabled);
        let ep = if alpns.is_empty() {
            builder.bind().await?
        } else {
            builder.alpns(alpns).bind().await?
        };
        Ok(ep)
    }

    /// Create an Iroh endpoint bound to a caller-provided secret key.
    /// Reusing the same key across restarts keeps the iroh endpoint
    /// identity stable — peers can dedupe by id and update the cached
    /// socket addrs without treating the restarted peer as a stranger.
    ///
    /// `preferred_port` requests the same UDP port across restarts.
    /// With relay and discovery disabled, peers can only reconnect via
    /// the socket addrs they persisted — a stable port keeps those
    /// addrs valid after a restart (a stable key alone is not enough).
    /// If the port is taken, falls back to an ephemeral port with a
    /// warning: peers then can't reach us until we dial them first.
    pub async fn create_endpoint_with_key(
        alpns: Vec<Vec<u8>>,
        secret_key: iroh::SecretKey,
        preferred_port: Option<u16>,
    ) -> Result<Endpoint> {
        let build = |port: Option<u16>| -> Result<iroh::endpoint::Builder> {
            let mut builder = Endpoint::builder(iroh::endpoint::presets::N0)
                .relay_mode(iroh::RelayMode::Disabled)
                .secret_key(secret_key.clone());
            if !alpns.is_empty() {
                builder = builder.alpns(alpns.clone());
            }
            if let Some(p) = port {
                builder = builder
                    .bind_addr(std::net::SocketAddr::from((
                        std::net::Ipv4Addr::UNSPECIFIED,
                        p,
                    )))
                    .context("bind_addr for preferred port")?;
            }
            Ok(builder)
        };
        match preferred_port {
            Some(p) => match build(Some(p))?.bind().await {
                Ok(ep) => Ok(ep),
                Err(e) => {
                    tracing::warn!(
                        port = p,
                        error = %e,
                        "preferred port bind failed; using ephemeral port — \
                         peers' persisted addrs for this endpoint are stale \
                         until we dial them"
                    );
                    Ok(build(None)?.bind().await?)
                }
            },
            None => Ok(build(None)?.bind().await?),
        }
    }

    // -- Incremental sync protocol --

    /// Initiator side: connect to a peer and sync a LoroDoc.
    /// Returns the Connection so the caller can keep it alive until both sides
    /// are done.
    ///
    /// `grant` is what THIS device allows the peer it dials to do here — there
    /// is no roster on the initiating side, so the caller states it and must be
    /// able to say why. It gates both directions of the round
    /// ([`crate::peer_import`]).
    ///
    /// Dials WITHOUT enrolling, so it can only ever complete a round against an
    /// un-gated acceptor. Production dials go through
    /// [`sync_doc_initiate_enrolled`]; this one is compiled out of a production
    /// build and kept for the transport harness and for the tests that dial a
    /// gated share AS a stranger.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) async fn sync_doc_initiate(
        endpoint: &Endpoint,
        doc: &Arc<LoroDoc>,
        alpn: &[u8],
        peer_addr: EndpointAddr,
        container: &str,
        grant: Capabilities,
    ) -> Result<iroh::endpoint::Connection> {
        debug!("[init] connecting...");
        let conn = endpoint
            .connect(peer_addr, alpn)
            .await
            .context("Failed to connect to peer")?;
        // The peer identity comes off the QUIC-authenticated connection, never
        // off the addr we aimed at, so the witness names who actually answered.
        let admitted = AdmittedPeer::dialed(container, peer_fingerprint(&conn), grant);
        sync_on_connection_initiator(conn, doc, &admitted, None).await
    }

    /// Initiator side WITH enrollment (ADR 0028 H5 acceptor gate): connect,
    /// prove capability possession on a dedicated enrollment stream FIRST, then
    /// run the VV sync. The acceptor's gated `accept_loop` reads the enrollment
    /// stream before the sync stream, so a peer that cannot prove the
    /// capability never reaches the sync primitive — closing the
    /// bearer-`shared_tree_id` forgery hole.
    #[allow(clippy::too_many_arguments)]
    pub async fn sync_doc_initiate_enrolled(
        endpoint: &Endpoint,
        doc: &Arc<LoroDoc>,
        alpn: &[u8],
        peer_addr: EndpointAddr,
        capability: &crate::share_enrollment::CapabilitySecret,
        shared_tree_id: &str,
        grant: Capabilities,
        versions: Option<&PeerVersions>,
    ) -> Result<iroh::endpoint::Connection> {
        debug!("[init] connecting (enrolled)...");
        let conn = timeout(CONNECT_TIMEOUT, endpoint.connect(peer_addr, alpn))
            .await
            .with_context(|| format!("no connection to the peer within {CONNECT_TIMEOUT:?}"))?
            .context("Failed to connect to peer")?;
        sync_on_connection_enrolled(conn, doc, capability, shared_tree_id, grant, versions).await
    }

    /// The part of [`sync_doc_initiate_enrolled`] after the connect: prove the
    /// capability, then run the VV sync. The device endpoint dials through
    /// this, so it can register the connection with its share first.
    pub async fn sync_on_connection_enrolled(
        conn: iroh::endpoint::Connection,
        doc: &Arc<LoroDoc>,
        capability: &crate::share_enrollment::CapabilitySecret,
        shared_tree_id: &str,
        grant: Capabilities,
        versions: Option<&PeerVersions>,
    ) -> Result<iroh::endpoint::Connection> {
        // Classify BEFORE adding context: every failure past `connect()` would
        // otherwise share one message, and a timeout would be indistinguishable
        // from the acceptor's decision to refuse. `classify_enrollment_failure`
        // reads the QUIC close code and tags a genuine refusal with the typed
        // `EnrollmentRefused`, which the caller recovers by downcast.
        if let Err(e) =
            crate::share_enrollment::initiator_enroll(&conn, capability, shared_tree_id).await
        {
            return Err(
                crate::share_enrollment::classify_enrollment_failure(&conn, e)
                    .context("[init] enrollment did not complete"),
            );
        }
        let admitted = AdmittedPeer::dialed(shared_tree_id, peer_fingerprint(&conn), grant);
        sync_on_connection_initiator(conn, doc, &admitted, versions).await
    }

    /// Run the initiator side of the VV sync protocol on an already-connected
    /// (and, on the gated path, already-enrolled) connection.
    async fn sync_on_connection_initiator(
        conn: iroh::endpoint::Connection,
        doc: &Arc<LoroDoc>,
        admitted: &AdmittedPeer,
        versions: Option<&PeerVersions>,
    ) -> Result<iroh::endpoint::Connection> {
        // Our VV and delta go out on this stream, so the peer reads us here.
        authorize_peer_read(admitted).context("[init] peer may not read this container")?;
        debug!("[init] connected, opening bi...");
        let (mut send, mut recv) = in_time(admitted.peer(), PART_TIMEOUT, conn.open_bi())
            .await
            .context("[init] Failed to open bi stream")?;
        exchange_as_initiator(&mut send, &mut recv, doc, admitted, versions)
            .await
            .map_err(|e| disclose_refusal_to_peer(&conn, admitted.peer(), e))?;
        // Close the connection explicitly with a graceful code so the
        // acceptor's `conn.closed().await` returns promptly with
        // `ApplicationClosed` instead of having to observe a dropped
        // connection as an error. This is the handshake that makes
        // the acceptor side of the protocol sleep-free.
        conn.close(0u32.into(), b"sync complete");
        debug!("[init] done");

        Ok(conn)
    }

    /// The initiator's messages on one open stream pair.
    async fn exchange_as_initiator(
        send: &mut (impl AsyncWrite + Unpin),
        recv: &mut (impl AsyncRead + Unpin),
        doc: &Arc<LoroDoc>,
        admitted: &AdmittedPeer,
        versions: Option<&PeerVersions>,
    ) -> Result<()> {
        let peer = admitted.peer();
        let hello = encode_hello(versions, doc)?;
        in_time(peer, PART_TIMEOUT, write_hello(send, &hello))
            .await
            .context("[init] Failed to send hello")?;
        debug!("[init] hello sent, reading peer delta...");

        let mut peer_delta = Vec::new();
        read_update(recv, &mut peer_delta, peer)
            .await
            .context("[init] Failed to read peer delta")?;
        debug!(
            "[init] got delta ({} bytes), reading peer hello...",
            peer_delta.len()
        );
        let peer_hello_frame = in_time(peer, PART_TIMEOUT, read_hello(recv))
            .await
            .context("[init] Failed to read peer hello")?;
        let peer_hello = decode_hello(&peer_hello_frame, peer)?;
        debug!("[init] got hello, importing delta...");

        #[cfg(test)]
        crate::iroh_advertiser::holds::at_import(doc).await;
        if !peer_delta.is_empty() {
            import_peer_delta(doc, admitted, &peer_delta)
                .context("[init] Failed to import peer delta")?;
        }
        if let Some(versions) = versions {
            versions.record(&peer_hello)?;
        }

        let peer_vv = peer_hello.version()?;
        let our_delta = export_delta_or_full_snapshot(doc, &peer_vv, "init")?;
        debug!("[init] sending our delta ({} bytes)...", our_delta.len());
        write_update(send, &our_delta, peer)
            .await
            .context("[init] Failed to send our delta")?;
        send.shutdown().await?;
        debug!("[init] send finished, draining recv until peer EOF...");
        // The acceptor finishes its stream only AFTER it has imported our
        // delta, so its EOF proves it consumed everything we wrote.
        in_time(peer, ANSWER_TIMEOUT, drain_until_eof(recv))
            .await
            .context("[init] drain recv stream")
    }

    /// Acceptor side: handle ONE incoming sync connection for a LoroDoc, with
    /// no enrollment — whoever reaches the endpoint is admitted with `grant`.
    ///
    /// The gated production accept loop is
    /// [`crate::iroh_advertiser::IrohAdvertiser::start_share_gated`]. This
    /// entry point is the ONE un-gated acceptor left in the crate, so it is
    /// compiled out of a production build and is `pub(crate)`: transport
    /// tests and the [`IrohSync`] PBT harness reach it, nothing that ships
    /// does, and no other crate can.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) async fn sync_doc_accept(
        endpoint: &Endpoint,
        doc: &Arc<LoroDoc>,
        container: &str,
        grant: Capabilities,
    ) -> Result<()> {
        debug!("[accept] waiting for incoming...");
        let incoming = endpoint
            .accept()
            .await
            .ok_or_else(|| anyhow::anyhow!("No incoming connection"))?;

        debug!("[accept] got incoming, accepting...");
        let conn = incoming
            .await
            .map_err(|e| anyhow::anyhow!("Failed to accept connection: {e}"))?;

        let admitted = AdmittedPeer::ungated(container, peer_fingerprint(&conn), grant);
        let access =
            authorize_peer_read(&admitted).context("[accept] peer may not read this container")?;
        sync_doc_handle_connection(conn, doc, &access, None).await
    }

    /// Extract an addressable `EndpointAddr` for the peer of an active
    /// `Connection`. Combines the peer's cryptographic identity
    /// (`remote_id`) with the currently open network paths (`paths()`).
    /// The resulting addr is dialable from this process — callers
    /// persist it so that a second launch can reconnect without needing
    /// a fresh ticket.
    pub fn connection_remote_addr(conn: &iroh::endpoint::Connection) -> EndpointAddr {
        let id = conn.remote_id();
        let paths = conn.paths();
        let transport_addrs = paths.iter().map(|p| p.remote_addr().clone());
        EndpointAddr::from_parts(id, transport_addrs)
    }

    /// Run the VV-based sync handshake against an already-accepted connection.
    /// Factored out of `sync_doc_accept` so the persistent advertiser loop can
    /// reuse it.
    ///
    /// Takes the read witness, not the raw admission: exporting our delta is
    /// this peer reading here, so the caller has to have passed
    /// [`authorize_peer_read`] to reach this function at all.
    pub async fn sync_doc_handle_connection(
        conn: iroh::endpoint::Connection,
        doc: &Arc<LoroDoc>,
        access: &PeerReadAccess,
        versions: Option<&PeerVersions>,
    ) -> Result<()> {
        let admitted = access.admitted();
        debug!("[accept] connected, accepting bi...");
        let peer = admitted.peer();
        let (mut send, mut recv) = in_time(peer, PART_TIMEOUT, conn.accept_bi())
            .await
            .context("[accept] Failed to accept bi stream")?;
        debug!("[accept] bi stream open");

        exchange_as_acceptor(&mut send, &mut recv, doc, admitted, versions)
            .await
            .map_err(|e| disclose_refusal_to_peer(&conn, peer, e))?;
        // Wait for the initiator to explicitly close the connection
        // (see `sync_doc_initiate`). `conn.closed()` resolves the
        // moment the peer's close packet lands — with no timing guess.
        // We drop conn immediately after, so there's no lingering
        // reference to trip up the accept loop. A peer that never closes
        // is misbehaving, so a timeout here is an error, not a clean exit.
        let close_reason = in_time(peer, PART_TIMEOUT, async {
            anyhow::Ok(conn.closed().await)
        })
        .await
        .context("[accept] peer never closed connection")?;
        debug!("[accept] connection closed: {close_reason}");
        Ok(())
    }

    /// The acceptor's messages on one open stream pair.
    async fn exchange_as_acceptor(
        send: &mut (impl AsyncWrite + Unpin),
        recv: &mut (impl AsyncRead + Unpin),
        doc: &Arc<LoroDoc>,
        admitted: &AdmittedPeer,
        versions: Option<&PeerVersions>,
    ) -> Result<()> {
        debug!("[accept] reading peer hello...");
        let peer = admitted.peer();
        let peer_hello_frame = in_time(peer, PART_TIMEOUT, read_hello(recv))
            .await
            .context("[accept] Failed to read peer hello")?;
        let peer_hello = decode_hello(&peer_hello_frame, peer)?;
        let peer_vv = peer_hello.version()?;

        let our_delta = export_delta_or_full_snapshot(doc, &peer_vv, "accept")?;
        let our_hello = encode_hello(versions, doc)?;
        debug!("[accept] sending delta ({} bytes) + hello", our_delta.len());
        write_update(send, &our_delta, peer)
            .await
            .context("[accept] Failed to send our delta")?;
        in_time(peer, PART_TIMEOUT, write_hello(send, &our_hello))
            .await
            .context("[accept] Failed to send hello")?;

        // Receive peer's delta
        debug!("[accept] reading peer delta...");
        let mut peer_delta = Vec::new();
        read_update(recv, &mut peer_delta, peer)
            .await
            .context("[accept] Failed to read peer delta")?;
        debug!("[accept] got peer delta ({} bytes)", peer_delta.len());
        #[cfg(test)]
        crate::iroh_advertiser::holds::at_import(doc).await;
        if !peer_delta.is_empty() {
            import_peer_delta(doc, admitted, &peer_delta)
                .context("[accept] Failed to import peer delta")?;
            debug!("Applied {} bytes from peer", peer_delta.len());
        }
        if let Some(versions) = versions {
            versions.record(&peer_hello)?;
        }

        send.shutdown().await?;
        debug!("[accept] send finished, draining recv until peer EOF...");
        // The initiator finishes its stream only AFTER writing its delta, so
        // its EOF proves nothing follows the delta we read.
        in_time(peer, PART_TIMEOUT, drain_until_eof(recv))
            .await
            .context("[accept] drain recv stream")?;

        info!(
            "Sync accepted: sent {} bytes, received {} bytes",
            our_delta.len(),
            peer_delta.len()
        );
        Ok(())
    }

    // -- SyncBackend trait --

    /// Abstraction over how two LoroDoc instances sync.
    /// Allows the same PBT to run against direct Loro sync or real Iroh
    /// transport.
    pub trait SyncBackend: Send + Sync {
        /// Bidirectional sync between two LoroDoc instances.
        fn sync_pair(&self, doc_a: &LoroDoc, doc_b: &LoroDoc) -> Result<()>;
    }

    /// Direct Loro sync using export/import — no network, deterministic, fast.
    pub struct DirectSync;

    impl SyncBackend for DirectSync {
        fn sync_pair(&self, a: &LoroDoc, b: &LoroDoc) -> Result<()> {
            let b_vv = b.oplog_vv();
            let a_delta = a.export(ExportMode::updates(&b_vv))?;
            if !a_delta.is_empty() {
                b.import(&a_delta)?;
            }
            let a_vv = a.oplog_vv();
            let b_delta = b.export(ExportMode::updates(&a_vv))?;
            if !b_delta.is_empty() {
                a.import(&b_delta)?;
            }
            Ok(())
        }
    }

    /// Iroh-backed sync — creates ephemeral endpoints per sync_pair call.
    /// Uses the real QUIC transport with VV-based incremental protocol.
    ///
    /// Accepts un-gated (see [`sync_doc_accept`]) on an endpoint it binds
    /// itself under a random per-call label, so it is compiled out of a
    /// production build: a PBT harness is the only thing that may accept a
    /// connection with no admission behind it.
    #[cfg(any(test, feature = "test-helpers"))]
    pub struct IrohSync {
        rt: tokio::runtime::Runtime,
    }

    #[cfg(any(test, feature = "test-helpers"))]
    impl IrohSync {
        pub fn new() -> Result<Self> {
            let rt = tokio::runtime::Runtime::new()?;
            Ok(Self { rt })
        }
    }

    #[cfg(any(test, feature = "test-helpers"))]
    impl SyncBackend for IrohSync {
        fn sync_pair(&self, doc_a: &LoroDoc, doc_b: &LoroDoc) -> Result<()> {
            self.rt.block_on(async {
                let label = format!("pbt-{}", rand::random::<u32>());
                let alpn = make_alpn("loro-sync", &label);
                let ep_a = create_endpoint(vec![alpn.clone()]).await?;
                let ep_b = create_endpoint(vec![alpn.clone()]).await?;
                sleep(Duration::from_millis(200)).await;
                let addr_b = ep_b.addr();

                // A PBT pair is two halves of one convergence property, so each
                // side grants the other a full writer.
                let doc_a = Arc::new(doc_a.clone());
                let doc_b_clone = Arc::new(doc_b.clone());
                let accept_label = label.clone();
                let handle = tokio::spawn(async move {
                    sync_doc_accept(
                        &ep_b,
                        &doc_b_clone,
                        &accept_label,
                        Capabilities::read_write(),
                    )
                    .await
                });

                sleep(Duration::from_millis(300)).await;
                let _conn = sync_doc_initiate(
                    &ep_a,
                    &doc_a,
                    &alpn,
                    addr_b,
                    &label,
                    Capabilities::read_write(),
                )
                .await?;
                // _conn + ep_a kept alive until acceptor finishes
                handle.await??;
                Ok(())
            })
        }
    }

    // -- SharedTreeSyncManager --

    /// Manages multiple shared tree LoroDocs and their sync state.
    /// Implements SharedTreeStore so LoroBackend can traverse mount nodes.
    pub struct SharedTreeSyncManager {
        trees: Arc<RwLock<HashMap<String, Arc<LoroDoc>>>>,
        load_failed: RwLock<std::collections::HashSet<String>>,
        /// The share backend that owns the shares registered here. Weak: the
        /// backend owns this manager.
        exit: RwLock<Option<std::sync::Weak<dyn crate::shared_tree::ShareExit>>>,
    }

    impl Default for SharedTreeSyncManager {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SharedTreeSyncManager {
        pub fn new() -> Self {
            Self {
                trees: Arc::new(RwLock::new(HashMap::new())),
                load_failed: RwLock::new(std::collections::HashSet::new()),
                exit: RwLock::new(None),
            }
        }

        /// Attach the share backend that takes this manager's shares off the
        /// device.
        pub fn set_exit(&self, exit: std::sync::Weak<dyn crate::shared_tree::ShareExit>) {
            *self.exit.write().unwrap() = Some(exit);
        }

        pub fn register(&self, shared_tree_id: String, doc: LoroDoc) {
            self.trees
                .write()
                .unwrap()
                .insert(shared_tree_id, Arc::new(doc));
        }

        pub fn register_arc(&self, shared_tree_id: String, doc: Arc<LoroDoc>) {
            self.load_failed.write().unwrap().remove(&shared_tree_id);
            self.trees.write().unwrap().insert(shared_tree_id, doc);
        }

        /// Record that this share's document failed to load at boot.
        pub fn mark_load_failed(&self, shared_tree_id: &str) {
            self.load_failed
                .write()
                .unwrap()
                .insert(shared_tree_id.to_string());
        }

        pub fn get_doc(&self, shared_tree_id: &str) -> Option<Arc<LoroDoc>> {
            self.trees.read().unwrap().get(shared_tree_id).cloned()
        }

        pub fn remove(&self, shared_tree_id: &str) -> Option<Arc<LoroDoc>> {
            self.trees.write().unwrap().remove(shared_tree_id)
        }
    }

    impl SharedTreeStore for SharedTreeSyncManager {
        fn get_shared_doc(&self, shared_tree_id: &str) -> Option<Arc<LoroDoc>> {
            self.get_doc(shared_tree_id)
        }

        fn shared_tree_ids(&self) -> Vec<String> {
            self.trees.read().unwrap().keys().cloned().collect()
        }

        fn load_failed(&self, shared_tree_id: &str) -> bool {
            self.load_failed.read().unwrap().contains(shared_tree_id)
        }

        fn exit(&self) -> Option<Arc<dyn crate::shared_tree::ShareExit>> {
            self.exit.read().unwrap().as_ref().and_then(|w| w.upgrade())
        }
    }

    #[cfg(test)]
    mod exchange_pbt;

    /// A peer that names an update of `bytes` and then sends nothing of it.
    #[cfg(test)]
    pub(crate) struct NamingPeer {
        pub(crate) bytes: u64,
        pub(crate) id: String,
        pub(crate) capability: crate::share_enrollment::CapabilitySecret,
    }

    #[cfg(test)]
    impl NamingPeer {
        fn hello() -> Result<Vec<u8>> {
            encode_hello(None, &LoroDoc::new())
        }

        /// Serve every dialer. Returns the address and the count of dials.
        pub(crate) async fn serve(
            self,
        ) -> Result<(EndpointAddr, Arc<std::sync::atomic::AtomicUsize>)> {
            use crate::share_enrollment::ExpiryTime;
            use crate::share_enrollment::ShareRoster;

            let endpoint = create_endpoint(vec![make_alpn(
                crate::iroh_advertiser::ALPN_PREFIX,
                &self.id,
            )])
            .await?;
            let addr = endpoint.addr();
            let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = dials.clone();
            let now = chrono::Utc::now().timestamp();
            let mut roster = ShareRoster::new(self.id, self.capability, ExpiryTime(now + 3600), 4);
            tokio::spawn(async move {
                while let Some(incoming) = endpoint.accept().await {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let conn = incoming.await?;
                    crate::share_enrollment::acceptor_enroll(&conn, &mut roster, now).await?;
                    let (mut send, mut recv) = conn.accept_bi().await?;
                    read_hello(&mut recv).await?;
                    send.write_u64(self.bytes).await?;
                    conn.closed().await;
                }
                anyhow::Ok(())
            });
            Ok((addr, dials))
        }

        /// Dial `addr` and stay until the other side ends the connection.
        pub(crate) async fn dial(self, addr: EndpointAddr) -> Result<()> {
            let alpn = make_alpn(crate::iroh_advertiser::ALPN_PREFIX, &self.id);
            let endpoint = create_endpoint(vec![alpn.clone()]).await?;
            let conn = endpoint.connect(addr, &alpn).await?;
            crate::share_enrollment::initiator_enroll(&conn, &self.capability, &self.id).await?;
            let (mut send, mut recv) = conn.open_bi().await?;
            write_hello(&mut send, &Self::hello()?).await?;
            read_update(&mut recv, &mut Vec::new(), peer_fingerprint(&conn)).await?;
            read_hello(&mut recv).await?;
            send.write_u64(self.bytes).await?;
            conn.closed().await;
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use loro::LoroText;

        use super::*;
        use crate::loro_backend::TREE_NAME;
        use crate::shared_tree::HistoryRetention;
        use crate::shared_tree::extract_subtree;

        fn set_text(tree: &loro::LoroTree, node: loro::TreeID, content: &str) {
            let meta = tree.get_meta(node).unwrap();
            let text: LoroText = meta.ensure_mergeable_text("content_raw").unwrap();
            text.insert(0, content).unwrap();
        }

        fn read_text(tree: &loro::LoroTree, node: loro::TreeID) -> String {
            let meta = tree.get_meta(node).unwrap();
            match meta.get("content_raw") {
                Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => t.to_string(),
                _ => String::new(),
            }
        }

        fn edit_text(tree: &loro::LoroTree, node: loro::TreeID, append: &str) {
            let meta = tree.get_meta(node).unwrap();
            match meta.get("content_raw") {
                Some(loro::ValueOrContainer::Container(loro::Container::Text(t))) => {
                    let len = t.len_unicode();
                    t.insert(len, append).unwrap();
                }
                _ => panic!("no content_raw on node"),
            }
        }

        /// A fresh peer replica, already an `Arc` because that is what the
        /// sync entry points take: the doc-boundary lock is keyed by the `Arc`
        /// identity, so a peer must be ONE `Arc` for the seal to mean anything.
        fn fresh_peer(peer_id: u64) -> Arc<LoroDoc> {
            let doc = LoroDoc::new();
            doc.set_peer_id(peer_id).unwrap();
            Arc::new(doc)
        }

        fn build_and_extract() -> (LoroDoc, Arc<LoroDoc>, loro::TreeID, loro::TreeID) {
            let doc = LoroDoc::new();
            doc.set_peer_id(1).unwrap();
            let tree = doc.get_tree(TREE_NAME);
            tree.enable_fractional_index(0);

            let root = tree.create(None).unwrap();
            let meta = tree.get_meta(root).unwrap();
            meta.insert("name", "test_doc").unwrap();

            let kept = tree.create(root).unwrap();
            set_text(&tree, kept, "Kept heading");

            let shared_root = tree.create(root).unwrap();
            set_text(&tree, shared_root, "Shared heading");

            let block_b = tree.create(shared_root).unwrap();
            set_text(&tree, block_b, "Block B");

            let block_c = tree.create(shared_root).unwrap();
            set_text(&tree, block_c, "Block C");

            doc.commit();
            let extracted = extract_subtree(&doc, shared_root, HistoryRetention::Full).unwrap();
            (doc, Arc::new(extracted.shared_doc), shared_root, block_b)
        }

        /// Helper: sync two LoroDoc instances via Iroh with the incremental
        /// protocol.
        async fn sync_pair(doc1: &Arc<LoroDoc>, doc2: &Arc<LoroDoc>, tree_id: &str) -> Result<()> {
            let alpn = make_alpn("loro-sync", tree_id);
            let ep1 = create_endpoint(vec![alpn.clone()]).await?;
            let ep2 = create_endpoint(vec![alpn.clone()]).await?;
            // Wait for endpoints to be ready (Iroh needs time for discovery)
            sleep(Duration::from_millis(500)).await;
            let addr2 = ep2.addr();

            let d2 = doc2.clone();
            let accept_id = tree_id.to_string();
            let handle = tokio::spawn(async move {
                sync_doc_accept(&ep2, &d2, &accept_id, Capabilities::read_write()).await
            });

            // Wait for acceptor to be ready
            sleep(Duration::from_millis(500)).await;
            let _conn = sync_doc_initiate(
                &ep1,
                doc1,
                &alpn,
                addr2,
                tree_id,
                Capabilities::read_write(),
            )
            .await
            .context("sync_doc_initiate failed")?;
            // _conn + ep1 kept alive while acceptor finishes reading
            handle.await?.context("sync_doc_accept failed")?;
            Ok(())
        }

        /// Both directions of the production iroh round must land the peer's
        /// delta through the document's own write guard, tagged
        /// `sync_import` — the origin the relay leg
        /// (`holon_sharing::sync::pull_once`) already uses. Without it a
        /// subscriber cannot tell a peer's write from a local one, and the
        /// import races the interior of a concurrent local batch.
        #[tokio::test]
        #[serial_test::serial]
        async fn both_iroh_legs_tag_a_peer_delta_sync_import() -> Result<()> {
            let (_source, shared_doc, _shared_root, block_b) = build_and_extract();

            let peer2_doc = fresh_peer(2);
            peer2_doc.import(&shared_doc.export(ExportMode::Snapshot)?)?;

            // One edit per side, so each side has a delta the other must
            // import.
            edit_text(&shared_doc.get_tree(TREE_NAME), block_b, " - by P1");
            shared_doc.commit();
            edit_text(&peer2_doc.get_tree(TREE_NAME), block_b, " - by P2");
            peer2_doc.commit();

            let origins = |doc: &LoroDoc| {
                let seen = Arc::new(RwLock::new(Vec::<String>::new()));
                let sink = seen.clone();
                let sub = doc.subscribe_root(Arc::new(move |event| {
                    sink.write()
                        .expect("origin sink")
                        .push(event.origin.to_string());
                }));
                (seen, sub)
            };
            let (init_origins, _init_sub) = origins(&shared_doc);
            let (acc_origins, _acc_sub) = origins(&peer2_doc);

            sync_pair(&shared_doc, &peer2_doc, "origin-tag-1").await?;

            for (leg, seen) in [("initiator", &init_origins), ("acceptor", &acc_origins)] {
                let seen = seen.read().expect("origin sink").clone();
                assert!(
                    seen.iter()
                        .any(|o| *o == crate::write_origin::WriteOrigin::SyncImport.as_origin()),
                    "the {leg} leg imported a peer delta under origin(s) {seen:?}, none of them \
                     `{}` — the import bypassed `LoroDocument`'s write guard",
                    crate::write_origin::WriteOrigin::SyncImport.as_origin()
                );
            }
            Ok(())
        }

        /// A Read-only peer's WRITE is refused over the LIVE iroh transport,
        /// with the typed `PeerAccessRefused` naming `Write` as missing.
        ///
        /// The unit tests in `peer_import` pin the same rule over a bare
        /// `Arc<LoroDoc>`; this one pins that a transport leg cannot hand the
        /// import a stronger admission than the share granted. The read
        /// direction is the control: the same round still delivers OUR delta to
        /// the peer, so an unchanged acceptor replica is the capability
        /// refusing the write and not a connection that never ran.
        #[tokio::test]
        #[serial_test::serial]
        async fn a_read_only_peers_write_over_iroh_is_refused_as_peer_access_refused() -> Result<()>
        {
            let (_source, initiator_doc, _shared_root, block_b) = build_and_extract();
            let acceptor_doc = fresh_peer(2);
            acceptor_doc.import(&initiator_doc.export(ExportMode::Snapshot)?)?;

            edit_text(&acceptor_doc.get_tree(TREE_NAME), block_b, " - by ACC");
            acceptor_doc.commit();
            edit_text(&initiator_doc.get_tree(TREE_NAME), block_b, " - by INIT");
            initiator_doc.commit();

            let tree_id = "read-only-write-refused";
            let alpn = make_alpn("loro-sync", tree_id);
            let ep1 = create_endpoint(vec![alpn.clone()]).await?;
            let ep2 = create_endpoint(vec![alpn.clone()]).await?;
            sleep(Duration::from_millis(500)).await;
            let addr2 = ep2.addr();

            let acc = acceptor_doc.clone();
            let accept_id = tree_id.to_string();
            let handle = tokio::spawn(async move {
                sync_doc_accept(&ep2, &acc, &accept_id, Capabilities::read_only()).await
            });
            sleep(Duration::from_millis(500)).await;
            // The initiator's own leg fails once the acceptor refuses and stops
            // writing; the observables are the acceptor's error and the two
            // replicas, so the dial's outcome is deliberately not asserted.
            let _ = sync_doc_initiate(
                &ep1,
                &initiator_doc,
                &alpn,
                addr2,
                tree_id,
                Capabilities::read_write(),
            )
            .await;

            let refusal = handle.await?.expect_err(
                "a read-only peer's delta must not be imported over the live transport",
            );
            let typed = refusal
                .chain()
                .find_map(|e| e.downcast_ref::<crate::peer_import::PeerAccessRefused>())
                .unwrap_or_else(|| {
                    panic!(
                        "the acceptor failed, but not with the typed `PeerAccessRefused` a \
                         capability refusal must be distinguishable by: {refusal:#}"
                    )
                });
            assert_eq!(
                typed.missing,
                holon_api::sharing::Capability::Write,
                "the refusal names the wrong missing capability: {typed}"
            );

            let acceptor_text = read_text(&acceptor_doc.get_tree(TREE_NAME), block_b);
            assert!(
                !acceptor_text.contains("by INIT"),
                "a read-only peer's edit landed in the acceptor's replica: {acceptor_text:?}"
            );
            let initiator_text = read_text(&initiator_doc.get_tree(TREE_NAME), block_b);
            assert!(
                initiator_text.contains("by ACC"),
                "control: the READ direction must still have run, so that the untouched acceptor \
                 replica is the write refusal and not a dead connection; initiator sees \
                 {initiator_text:?}"
            );
            Ok(())
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn incremental_sync_shared_tree() -> Result<()> {
            let (_source, shared_doc, _shared_root, block_b) = build_and_extract();

            let peer2_doc = fresh_peer(2);
            peer2_doc.import(&shared_doc.export(ExportMode::Snapshot)?)?;

            // P1 makes an edit
            edit_text(&shared_doc.get_tree(TREE_NAME), block_b, " - edited by P1");
            shared_doc.commit();

            sync_pair(&shared_doc, &peer2_doc, "collab-1").await?;

            assert_eq!(
                read_text(&peer2_doc.get_tree(TREE_NAME), block_b),
                "Block B - edited by P1"
            );
            Ok(())
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn bidirectional_incremental_sync() -> Result<()> {
            let (_source, shared_doc, _shared_root, block_b) = build_and_extract();

            let peer2_doc = fresh_peer(2);
            peer2_doc.import(&shared_doc.export(ExportMode::Snapshot)?)?;

            // Both peers edit concurrently
            edit_text(&shared_doc.get_tree(TREE_NAME), block_b, " [P1]");
            shared_doc.commit();
            edit_text(&peer2_doc.get_tree(TREE_NAME), block_b, " [P2]");
            peer2_doc.commit();

            sync_pair(&shared_doc, &peer2_doc, "collab-bi").await?;

            let text1 = read_text(&shared_doc.get_tree(TREE_NAME), block_b);
            let text2 = read_text(&peer2_doc.get_tree(TREE_NAME), block_b);

            assert_eq!(text1, text2, "Both peers should converge");
            assert!(text1.contains("[P1]"), "Should contain P1's edit: {text1}");
            assert!(text1.contains("[P2]"), "Should contain P2's edit: {text1}");
            Ok(())
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn sync_structural_move() -> Result<()> {
            let (_source, shared_doc, shared_root, block_b) = build_and_extract();

            let peer2_doc = fresh_peer(2);
            peer2_doc.import(&shared_doc.export(ExportMode::Snapshot)?)?;

            // P1 creates a new parent and moves block_b there
            let tree1 = shared_doc.get_tree(TREE_NAME);
            let new_parent = tree1.create(shared_root).unwrap();
            set_text(&tree1, new_parent, "New parent");
            tree1.mov(block_b, new_parent).unwrap();
            shared_doc.commit();

            sync_pair(&shared_doc, &peer2_doc, "collab-move").await?;

            let tree2 = peer2_doc.get_tree(TREE_NAME);
            assert_eq!(
                tree2.parent(block_b),
                Some(loro::TreeParentId::Node(new_parent)),
                "Block B should have been moved to new_parent on peer 2"
            );
            Ok(())
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn shared_tree_sync_manager_integration() -> Result<()> {
            let (_source, shared_doc, _shared_root, block_b) = build_and_extract();

            let manager = SharedTreeSyncManager::new();
            let stid = "collab-mgr-test".to_string();

            let peer2_doc = fresh_peer(2);
            peer2_doc.import(&shared_doc.export(ExportMode::Snapshot)?)?;

            manager.register_arc(stid.clone(), shared_doc);

            let doc_ref = manager.get_doc(&stid).unwrap();
            edit_text(&doc_ref.get_tree(TREE_NAME), block_b, " - via manager");
            doc_ref.commit();

            sync_pair(&doc_ref, &peer2_doc, &stid).await?;

            assert_eq!(
                read_text(&peer2_doc.get_tree(TREE_NAME), block_b),
                "Block B - via manager"
            );
            assert!(manager.get_shared_doc(&stid).is_some());
            assert_eq!(manager.shared_tree_ids().len(), 1);
            Ok(())
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn multiple_shared_trees_independent() -> Result<()> {
            let (_, shared1, _, block_b1) = build_and_extract();
            let (_, shared2, _, block_b2) = build_and_extract();

            let p2_doc1 = fresh_peer(2);
            p2_doc1.import(&shared1.export(ExportMode::Snapshot)?)?;

            let p2_doc2 = fresh_peer(3);
            p2_doc2.import(&shared2.export(ExportMode::Snapshot)?)?;

            // Edit only shared1
            edit_text(&shared1.get_tree(TREE_NAME), block_b1, " - only in tree1");
            shared1.commit();

            // Sync shared1 only
            sync_pair(&shared1, &p2_doc1, "tree1").await?;

            assert_eq!(
                read_text(&p2_doc1.get_tree(TREE_NAME), block_b1),
                "Block B - only in tree1"
            );
            assert_eq!(
                read_text(&p2_doc2.get_tree(TREE_NAME), block_b2),
                "Block B",
                "Shared tree 2 should be unaffected"
            );
            Ok(())
        }

        /// Both sides end with the same typed refusal, whichever side found
        /// it: the finder closes with its code, the other side reads it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn the_dialer_names_a_refusal_of_either_side() -> Result<()> {
            #[derive(Clone, Copy, Debug)]
            enum Acceptor {
                ClosesWith(u32, &'static [u8]),
                NamesAnUpdateOf(u64),
            }
            let too_large = |e: &anyhow::Error| e.downcast_ref::<UpdateTooLarge>().map(|u| u.bytes);
            for (n, acceptor) in [
                Acceptor::ClosesWith(PROTOCOL_MISMATCH_CODE, b"sync protocol mismatch"),
                Acceptor::ClosesWith(UPDATE_TOO_LARGE_CODE, b"1073741825"),
                Acceptor::ClosesWith(UPDATE_TOO_LARGE_CODE, b"\xff no number"),
                Acceptor::ClosesWith(0, b"1073741825"),
                Acceptor::NamesAnUpdateOf(4 << 30),
            ]
            .into_iter()
            .enumerate()
            {
                let alpn = make_alpn("loro-sync", &format!("refusal-{n}"));
                let ep1 = create_endpoint(vec![alpn.clone()]).await?;
                let ep2 = create_endpoint(vec![alpn.clone()]).await?;
                let addr2 = ep2.addr();
                let accepted = tokio::spawn(async move {
                    let conn = ep2.accept().await.context("no connection")?.await?;
                    let (mut send, mut recv) = conn.accept_bi().await?;
                    read_hello(&mut recv).await?;
                    match acceptor {
                        Acceptor::ClosesWith(code, reason) => conn.close(code.into(), reason),
                        Acceptor::NamesAnUpdateOf(bytes) => send.write_u64(bytes).await?,
                    }
                    let closed = conn.closed().await;
                    ep2.close().await;
                    anyhow::Ok(closed)
                });
                let err = timeout(
                    Duration::from_secs(20),
                    sync_doc_initiate(
                        &ep1,
                        &fresh_peer(1),
                        &alpn,
                        addr2,
                        "refusal",
                        Capabilities::read_write(),
                    ),
                )
                .await
                .with_context(|| format!("{acceptor:?}: the dialer waits"))?
                .expect_err("a refused exchange is an error");
                let closed = accepted.await??;
                let mismatch = err.downcast_ref::<SyncProtocolMismatch>().is_some();
                let expected = match acceptor {
                    Acceptor::ClosesWith(PROTOCOL_MISMATCH_CODE, _) => (true, None),
                    Acceptor::ClosesWith(UPDATE_TOO_LARGE_CODE, b"1073741825") => {
                        (false, Some(MAX_UPDATE + 1))
                    }
                    Acceptor::ClosesWith(..) => (false, None),
                    Acceptor::NamesAnUpdateOf(bytes) => {
                        assert!(
                            matches!(
                                &closed,
                                iroh::endpoint::ConnectionError::ApplicationClosed(close)
                                    if close.error_code == UPDATE_TOO_LARGE_CODE.into()
                                        && close.reason == bytes.to_string()
                            ),
                            "the dialer closed without the length: {closed:?}"
                        );
                        (false, Some(bytes))
                    }
                };
                assert_eq!(
                    (mismatch, too_large(&err)),
                    expected,
                    "{acceptor:?}: {err:#}"
                );
            }
            Ok(())
        }

        /// A dial to an address where nobody answers ends by the limit of the
        /// connect. One fixed case: the address is the only input.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_dial_that_reaches_nobody_ends_by_the_connect_limit() -> Result<()> {
            let mute = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let nobody = EndpointAddr::from_parts(
                iroh::SecretKey::generate().public(),
                [iroh::TransportAddr::Ip(mute.local_addr()?)],
            );
            let alpn = make_alpn("loro-sync", "nobody");
            let endpoint = create_endpoint(vec![alpn.clone()]).await?;
            let capability = crate::share_enrollment::CapabilitySecret::generate();
            let started = std::time::Instant::now();
            let err = sync_doc_initiate_enrolled(
                &endpoint,
                &fresh_peer(1),
                &alpn,
                nobody,
                &capability,
                "nobody",
                Capabilities::read_write(),
                None,
            )
            .await
            .expect_err("nobody answered");
            let after = started.elapsed();
            eprintln!("[mute address] the dial ended after {after:?}: {err:#}");
            assert!(
                after < CONNECT_TIMEOUT + Duration::from_secs(5),
                "{after:?}"
            );
            Ok(())
        }

        /// A peer whose process stops answers nothing and closes nothing. The
        /// connection's own idle limit ends the wait, long before the
        /// `ANSWER_TIMEOUT` of a peer that is alive. Fixed cases: either side
        /// can be the one that is left.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_dead_link_ends_by_the_idle_limit_of_the_connection() -> Result<()> {
            async fn left_alone(dials: bool) -> Result<(anyhow::Error, Duration)> {
                let alpn = make_alpn("loro-sync", &format!("dead-link-{dials}"));
                let ours = create_endpoint(vec![alpn.clone()]).await?;
                let our_addr = ours.addr();
                let (tell_addr, their_addr) = tokio::sync::oneshot::channel();
                let (tell_dead, dead) = tokio::sync::oneshot::channel();
                let (_alive, frozen_until) = std::sync::mpsc::channel::<()>();
                let their_alpn = alpn.clone();
                std::thread::spawn(move || {
                    // ALLOW(block_on): a thread of its own, which the peer
                    // freezes.
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(async move {
                            let theirs = create_endpoint(vec![their_alpn.clone()]).await.unwrap();
                            tell_addr.send(theirs.addr()).unwrap();
                            let conn = if dials {
                                theirs.accept().await.unwrap().await.unwrap()
                            } else {
                                theirs.connect(our_addr, &their_alpn).await.unwrap()
                            };
                            let _streams = if dials {
                                let (send, mut recv) = conn.accept_bi().await.unwrap();
                                read_hello(&mut recv).await.unwrap();
                                (send, recv)
                            } else {
                                let (mut send, mut recv) = conn.open_bi().await.unwrap();
                                let hello = encode_hello(None, &LoroDoc::new()).unwrap();
                                write_hello(&mut send, &hello).await.unwrap();
                                let peer = peer_fingerprint(&conn);
                                read_update(&mut recv, &mut Vec::new(), peer).await.unwrap();
                                read_hello(&mut recv).await.unwrap();
                                (send, recv)
                            };
                            tell_dead.send(std::time::Instant::now()).unwrap();
                            // Blocks the only thread of this peer.
                            let _ = frozen_until.recv();
                        });
                });
                let their_addr = their_addr.await?;
                let doc = fresh_peer(1);
                let rw = Capabilities::read_write();
                let exchange = async {
                    if dials {
                        sync_doc_initiate(&ours, &doc, &alpn, their_addr, "dead", rw)
                            .await
                            .map(drop)
                    } else {
                        sync_doc_accept(&ours, &doc, "dead", rw).await
                    }
                };
                let err = timeout(Duration::from_secs(90), exchange)
                    .await
                    .context("the dead link did not end")?
                    .expect_err("the peer is dead");
                Ok((err, dead.await?.elapsed()))
            }
            let (dialer, acceptor) = tokio::join!(left_alone(true), left_alone(false));
            for (side, ended) in [("dialer", dialer), ("acceptor", acceptor)] {
                let (err, after) = ended.with_context(|| side)?;
                eprintln!("[dead link] the {side} ended after {after:?}: {err:#}");
                assert!(
                    err.downcast_ref::<PeerSilent>().is_none() && after < Duration::from_secs(60),
                    "the {side} ended after {after:?}: {err:#}"
                );
            }
            Ok(())
        }

        /// A peer that sends a length header exceeding `MAX_HELLO` must
        /// produce a loud `Err` (not a panic, not a giant allocation).
        #[tokio::test]
        #[serial_test::serial]
        async fn read_hello_rejects_oversize_length_without_panic() -> Result<()> {
            let alpn = make_alpn("loro-sync", "oversize-test");
            let ep1 = create_endpoint(vec![alpn.clone()]).await?;
            let ep2 = create_endpoint(vec![alpn.clone()]).await?;
            sleep(Duration::from_millis(500)).await;
            let addr2 = ep2.addr();

            let handle = tokio::spawn(async move {
                let incoming = ep2
                    .accept()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("no incoming connection"))?;
                let conn = incoming
                    .await
                    .map_err(|e| anyhow::anyhow!("accept failed: {e}"))?;
                let (mut _send, mut recv) = conn
                    .accept_bi()
                    .await
                    .map_err(|e| anyhow::anyhow!("accept_bi failed: {e}"))?;
                read_hello(&mut recv).await
            });

            sleep(Duration::from_millis(500)).await;

            let conn = ep1.connect(addr2, &alpn).await.context("connect failed")?;
            let (mut send, mut _recv) = conn
                .open_bi()
                .await
                .map_err(|e| anyhow::anyhow!("open_bi failed: {e}"))?;
            // Only a raw oversize length header, no body — the reader must
            // reject on the length alone before allocating.
            let oversize_len = ((MAX_HELLO + 1) as u32).to_be_bytes();
            send.write_all(&oversize_len).await?;
            send.finish()?;

            let result = handle.await?;
            let err = result.expect_err("read_hello should reject an oversize length");
            assert!(
                err.to_string().contains("oversize"),
                "expected an oversize error, got: {err}"
            );
            // Keep the initiator side alive until the acceptor has read.
            drop(conn);
            Ok(())
        }

        /// A peer that opens a stream, sends a length header, then stalls
        /// without sending the body must NOT pin the accept task forever:
        /// `sync_doc_accept` returns a timeout `Err` after `PART_TIMEOUT`.
        /// Ignored by default because it waits the full 30s timeout; the fast
        /// oversize test above covers the framing bound in the default suite.
        #[tokio::test(flavor = "multi_thread")]
        #[serial_test::serial]
        #[ignore = "waits PART_TIMEOUT (~30s); run with --ignored"]
        async fn acceptor_times_out_on_stalled_peer() -> Result<()> {
            let alpn = make_alpn("loro-sync", "slowloris-test");
            let ep1 = create_endpoint(vec![alpn.clone()]).await?;
            let ep2 = create_endpoint(vec![alpn.clone()]).await?;
            sleep(Duration::from_millis(500)).await;
            let addr2 = ep2.addr();

            let doc = fresh_peer(9);
            let handle = tokio::spawn(async move {
                sync_doc_accept(&ep2, &doc, "stall-test", Capabilities::read_write()).await
            });

            sleep(Duration::from_millis(500)).await;

            let conn = ep1.connect(addr2, &alpn).await.context("connect failed")?;
            let (mut send, mut _recv) = conn
                .open_bi()
                .await
                .map_err(|e| anyhow::anyhow!("open_bi failed: {e}"))?;
            // Announce a 16-byte body then stall: never write the body, never
            // finish. This is the slowloris the acceptor timeout defends
            // against.
            send.write_all(&16u32.to_be_bytes()).await?;

            let outcome = tokio::time::timeout(PART_TIMEOUT + Duration::from_secs(5), handle)
                .await
                .context("acceptor did not return within PART_TIMEOUT bound")?;
            let result = outcome.context("acceptor task panicked")?;
            let err = result.expect_err("acceptor should error on a stalled peer");
            assert!(
                err.downcast_ref::<PeerSilent>().is_some(),
                "expected a timeout error, got: {err:#}"
            );
            // Hold the stalling initiator open until the assertion completes.
            drop(send);
            drop(conn);
            Ok(())
        }
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) use adapter::CONNECT_TIMEOUT;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::DirectSync;
#[cfg(all(
    not(all(target_arch = "wasm32", target_os = "unknown")),
    any(test, feature = "test-helpers")
))]
pub use adapter::IrohSync;
// `sync_doc_accept` — the one un-gated acceptor left — is deliberately NOT
// re-exported: it is reachable only from inside the private `adapter` module,
// and only in a build where `test` or `test-helpers` is on.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::MAX_UPDATE;
#[cfg(test)]
pub(crate) use adapter::NamingPeer;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::PROTOCOL_MISMATCH_CODE;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::PeerSilent;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::SharedTreeSyncManager;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::SyncBackend;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::SyncProtocolMismatch;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::UPDATE_TOO_LARGE_CODE;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::UpdateTooLarge;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::connection_remote_addr;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::create_endpoint;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::create_endpoint_with_key;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::disclose_sync_refusal;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::make_alpn;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::sync_doc_handle_connection;
// The un-enrolled dialer is reachable only under `cfg(test)`, and only from
// inside this crate: the tests that dial a gated share AS a stranger name it
// here, and nothing else can.
#[cfg(all(not(all(target_arch = "wasm32", target_os = "unknown")), test))]
pub(crate) use adapter::sync_doc_initiate;
pub use adapter::sync_doc_initiate_enrolled;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub use adapter::sync_on_connection_enrolled;
