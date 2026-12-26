//! The rounds of the paired-sync net over iroh: the main document, the device
//! list and the ledger of one store.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use holon_api::Clock;
use holon_api::sharing::Capabilities;
use holon_conditions::condition_bus::Condition;
use holon_conditions::condition_bus::ConditionBus;
use holon_conditions::condition_bus::ConditionKey;
use holon_conditions::condition_bus::ConditionKind;
use holon_loro::DocScope;
use holon_loro::LoroDocumentStore;
use holon_loro::container_registry::ROOT_CONTAINER_ID;
use holon_loro::fleet_roster::DeviceKey;
use holon_loro::fleet_roster::DeviceList;
use holon_loro::iroh_advertiser::IrohAdvertiser;
use holon_loro::iroh_advertiser::ROUND_NOT_SERVED_CODE;
use holon_loro::iroh_advertiser::SharedRoster;
use holon_loro::iroh_sync_adapter::connection_remote_addr;
use holon_loro::iroh_sync_adapter::disclose_sync_refusal;
use holon_loro::iroh_sync_adapter::sync_doc_handle_connection;
use holon_loro::iroh_sync_adapter::sync_on_connection_enrolled;
use holon_loro::pairing_swap;
use holon_loro::peer_import::PeerReadAccess;
use holon_loro::peer_versions::PeerVersions;
use holon_loro::share_enrollment::CapabilitySecret;
use iroh::EndpointAddr;
use iroh::EndpointId;
use iroh::endpoint::Connection;
use loro::LoroDoc;
use tokio::sync::Mutex;

use crate::paired_sync_net::Boot;
use crate::paired_sync_net::PairedSyncEngine;
use crate::paired_sync_net::PairedSyncNet;
use crate::paired_sync_net::RoundFailure;

pub const ADDRESSES_FILE: &str = "paired-peers.json";

/// Where each paired device was reached last.
struct Addresses {
    path: PathBuf,
    known: std::sync::Mutex<BTreeMap<EndpointId, EndpointAddr>>,
}

impl Addresses {
    fn open(store_dir: &Path) -> Result<Self> {
        let path = store_dir.join(ADDRESSES_FILE);
        let known: Vec<EndpointAddr> = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parse the peer addresses {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("read the peer addresses {}", path.display()));
            }
        };
        Ok(Self {
            path,
            known: std::sync::Mutex::new(known.into_iter().map(|a| (a.id, a)).collect()),
        })
    }

    fn of(&self, peer: EndpointId) -> Option<EndpointAddr> {
        self.known.lock().unwrap().get(&peer).cloned()
    }

    fn remember(&self, addr: EndpointAddr) -> Result<()> {
        let mut known = self.known.lock().unwrap();
        if known.get(&addr.id) == Some(&addr) {
            return Ok(());
        }
        let mut changed = known.clone();
        changed.insert(addr.id, addr);
        let stored: Vec<_> = changed.values().collect();
        holon_filesystem::fs_port::write_durable_blocking(
            &self.path,
            &serde_json::to_vec(&stored)?,
        )
        .with_context(|| format!("write the peer addresses {}", self.path.display()))?;
        *known = changed;
        Ok(())
    }
}

pub struct IrohPairedSync {
    store: LoroDocumentStore,
    doc: Arc<LoroDoc>,
    versions: Arc<PeerVersions>,
    devices: DeviceList,
    roster: SharedRoster,
    addresses: Addresses,
    advertiser: IrohAdvertiser,
    bus: Arc<ConditionBus>,
    clock: Arc<dyn Clock>,
    port: Option<u16>,
}

impl IrohPairedSync {
    /// The engine over `store`, and the marking its net starts with. The
    /// peers know this device by the port of its last session, `port`.
    pub async fn open(
        store: LoroDocumentStore,
        advertiser: IrohAdvertiser,
        bus: Arc<ConditionBus>,
        clock: Arc<dyn Clock>,
        port: Option<u16>,
    ) -> Result<(Self, Boot)> {
        let dir = store.storage_dir();
        let devices = DeviceList::open(dir)?;
        let boot = Boot {
            enrolled: devices.records().iter().map(|r| r.device().0).collect(),
            swapping: pairing_swap::read_marker(dir)?.is_some(),
        };
        let this = Self {
            doc: store.get_doc(DocScope::Global).await?.doc(),
            versions: store.peer_versions()?,
            roster: Arc::new(Mutex::new(devices.roster(ROOT_CONTAINER_ID))),
            addresses: Addresses::open(dir)?,
            devices,
            advertiser,
            bus,
            clock,
            store,
            port,
        };
        Ok((this, boot))
    }

    pub fn doc(&self) -> Arc<LoroDoc> {
        self.doc.clone()
    }

    /// Offers the rounds of `net` to the paired devices. `net` runs over this
    /// engine and decides for each dialled round whether it is served.
    pub async fn advertise(&self, net: &Arc<PairedSyncNet<Self>>) -> Result<EndpointAddr> {
        let net = Arc::downgrade(net);
        self.advertiser
            .start_share_taken(
                ROOT_CONTAINER_ID.to_owned(),
                self.roster.clone(),
                Capabilities::read_write(),
                self.port,
                Arc::new(move |conn, access| {
                    let net = net.clone();
                    Box::pin(async move {
                        if let Some(net) = net.upgrade() {
                            let peer = conn.remote_id();
                            match net.serve(peer, (conn.clone(), access)).await {
                                Ok(()) => return,
                                Err(e) => tracing::warn!("[paired-sync] serving {peer}: {e:?}"),
                            }
                        }
                        conn.close(ROUND_NOT_SERVED_CODE.into(), b"not served now");
                    })
                }),
            )
            .await
    }

    /// Ends the swap of a joining device whose new store is in place. The
    /// marker goes only after the owner is on disk, so a stop in between
    /// leaves a swap to finish and never a store without its peer.
    pub async fn finish_swap(&self, net: &PairedSyncNet<Self>, owner: EndpointAddr) -> Result<()> {
        let peer = owner.id;
        self.addresses.remember(owner)?;
        net.enroll(peer).await?;
        pairing_swap::remove_marker(self.store.storage_dir())?;
        net.swap_ended();
        Ok(())
    }

    /// A round tells the peer what this device has, so that must survive a
    /// restart.
    async fn save(&self) -> Result<(), RoundFailure> {
        match self.store.save_all().await {
            Ok(()) => {
                self.bus.clear(&ConditionKey {
                    subject: ROOT_CONTAINER_ID.to_owned(),
                    kind: ConditionKind::SNAPSHOT_SAVE_FAILED,
                });
                Ok(())
            }
            Err(e) => {
                self.bus.emit(Condition {
                    subject: ROOT_CONTAINER_ID.to_owned(),
                    reason: ConditionKind::SnapshotSaveFailed(format!("{e:#}")),
                });
                Err(RoundFailure::Refused(e.context("save before a round")))
            }
        }
    }

    fn ended(&self, peer: EndpointId, exchange: Result<()>) -> Result<(), RoundFailure> {
        exchange.map_err(|e| {
            if disclose_sync_refusal(&self.bus, ROOT_CONTAINER_ID, &e) {
                RoundFailure::Refused(e)
            } else {
                RoundFailure::Unreachable(e)
            }
        })?;
        self.versions
            .reached(DeviceKey(peer))
            .map_err(RoundFailure::Refused)
    }
}

#[async_trait::async_trait]
impl PairedSyncEngine for IrohPairedSync {
    type Inbound = (Connection, PeerReadAccess);

    /// The ledger goes first: a stop in between only holds back the trim.
    async fn enroll(&self, peer: EndpointId) -> Result<()> {
        let device = DeviceKey(peer);
        self.versions.enroll(device)?;
        self.devices.enroll(device, self.clock.now_millis())?;
        *self.roster.lock().await = self.devices.roster(ROOT_CONTAINER_ID);
        Ok(())
    }

    async fn round(&self, peer: EndpointId) -> Result<(), RoundFailure> {
        self.save().await?;
        let addr = self.addresses.of(peer).ok_or_else(|| {
            RoundFailure::Unreachable(anyhow::anyhow!("no address of this peer is known yet"))
        })?;
        let (doc, versions) = (self.doc.clone(), self.versions.clone());
        let exchange = self
            .advertiser
            // A boot round can bind the endpoint before `advertise` does.
            .dial(ROOT_CONTAINER_ID, addr, self.port, move |conn| async move {
                // The peer admits this device by its key, whatever the secret.
                let secret = CapabilitySecret::generate();
                let grant = Capabilities::read_write();
                sync_on_connection_enrolled(
                    conn,
                    &doc,
                    &secret,
                    ROOT_CONTAINER_ID,
                    grant,
                    Some(&versions),
                )
                .await
                .map(drop)
            })
            .await;
        self.ended(peer, exchange)
    }

    async fn serve(
        &self,
        peer: EndpointId,
        (conn, access): Self::Inbound,
    ) -> Result<(), RoundFailure> {
        self.save().await?;
        // Readable only while the connection is up.
        let addr = connection_remote_addr(&conn);
        let exchange =
            sync_doc_handle_connection(conn, &self.doc, &access, Some(&self.versions)).await;
        self.ended(peer, exchange)?;
        self.addresses.remember(addr).map_err(RoundFailure::Refused)
    }
}
