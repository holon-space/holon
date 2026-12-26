//! A device refuses an invite that it made itself.

use std::sync::Arc;

use anyhow::Result;
use holon_conditions::ConditionBus;
use holon_loro::DocScope;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::device_pairing_op::DevicePairing;
use holon_loro::device_pairing_op::DevicePairingOperations;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::share_identity::ShareIdentity;
use tempfile::TempDir;

use crate::unreached_pairing_parts::UnreachedParts;

const EDITS: &str = "edits";
const JOINER_EDIT: &str = "joiner-before-pairing";

/// A pairing whose adoption steps must never run: each part panics, so a
/// pair that gets past the refusal fails the test loudly.
fn pairing(store: LoroDocumentStore, bus: Arc<ConditionBus>) -> DevicePairing {
    DevicePairing::new(
        store,
        IdentitySlot::with_identity(ShareIdentity::new(iroh::SecretKey::generate(), bus.clone())),
        Arc::new(UnreachedParts),
        Arc::new(UnreachedParts),
        None,
        bus,
    )
}

async fn join(joiner: &DevicePairing, invite: String) -> Result<()> {
    let copy = joiner
        .copy_from_owner(holon_api::Secret::new(invite))
        .await?;
    joiner.make_ready(copy).await
}

/// A device that joins with an invite it minted itself would adopt its own
/// store: refused by name before any dial, and nothing moves. Fixed cases, not
/// drawn: the domain is closed, the own offer is live or withdrawn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joining_with_this_devices_own_invite_is_refused_by_name() -> Result<()> {
    for withdrawn in [false, true] {
        let dir = TempDir::new()?;
        let bus = Arc::new(ConditionBus::new());
        let store = LoroDocumentStore::new(dir.path().to_path_buf())
            .with_peer_id(Some(2))
            .with_condition_bus(bus.clone());
        let doc = store.get_doc(DocScope::Global).await?;
        doc.with_write(WriteOrigin::BlockOps, |txn| {
            txn.get_map(EDITS).insert(JOINER_EDIT, true)?;
            Ok(())
        })?;
        let before = doc.with_read(|d| Ok(d.oplog_vv()))?;
        let device = pairing(store.clone(), bus);

        let offer = device
            .pair_offer("write".to_string())
            .await
            .map_err(|e| anyhow::anyhow!("pair_offer: {e}"))?;
        let response = offer
            .response
            .and_then(|v| v.as_string().map(str::to_string))
            .ok_or_else(|| anyhow::anyhow!("pair_offer returned no response"))?;
        let invite = serde_json::from_str::<serde_json::Value>(&response)?["invite"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("pair_offer response holds no invite"))?
            .to_string();
        if withdrawn {
            device
                .pair_cancel()
                .await
                .map_err(|e| anyhow::anyhow!("pair_cancel: {e}"))?;
        }

        let joined =
            tokio::time::timeout(std::time::Duration::from_secs(60), join(&device, invite)).await?;
        let error = match joined {
            Ok(_) => anyhow::bail!("withdrawn={withdrawn}: the device paired with itself"),
            Err(e) => e.to_string(),
        };
        assert!(
            error.contains("made by this device"),
            "withdrawn={withdrawn}: the self-pair must be refused by name, got: {error}"
        );
        assert!(
            holon_loro::pairing_swap::read_marker(dir.path())?.is_none()
                && holon_loro::pairing_swap::read_record(dir.path())?.is_none(),
            "withdrawn={withdrawn}: the refused self-pair left a pairing marker or record"
        );
        let after = store
            .get_doc(DocScope::Global)
            .await?
            .with_read(|d| Ok(d.oplog_vv()))?;
        assert_eq!(
            after, before,
            "withdrawn={withdrawn}: the refused self-pair changed the document"
        );
    }
    Ok(())
}
