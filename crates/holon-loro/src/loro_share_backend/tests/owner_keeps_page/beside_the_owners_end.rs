//! What stands beside the end of an owner's share: a guest who leaves, and the
//! pairing of a vault that shared a page before.

use super::*;
use crate::device_pairing_op::DevicePairing;
use crate::device_pairing_op::DevicePairingOperations;
use crate::device_pairing_op::unreached_pairing_parts::UnreachedParts;
use crate::join_at_start::AtStart;
use crate::join_at_start::finish_ready_join;

/// Pages drawn for each kind of share.
const CASES: u32 = 4;

fn on_drawn_pages<Case: Future<Output = CaseResult>>(case: impl Fn(DrawnPage) -> Case) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()
        .unwrap();
    for kind in [SharedKind::Page, SharedKind::Block] {
        proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            cases: CASES,
            failure_persistence: None,
            ..Default::default()
        })
        .run(
            &drawn_page().prop_filter("the other kind", move |page| {
                std::mem::discriminant(&page.kind) == std::mem::discriminant(&kind)
            }),
            |page| rt.block_on(case(page)).map_err(TestCaseError::fail),
        )
        .unwrap_or_else(|e| panic!("{kind:?} share: {e}"));
    }
}

async fn main_forest(backend: &LoroShareBackend) -> Vec<RawLine> {
    raw_forest(&backend.global_doc().await.unwrap())
}

async fn a_guest_leaves(page: DrawnPage) -> CaseResult {
    let share = OwnedShare::start(&page, true).await?;
    share.sync().await?;
    let guest = share.guest.as_ref().expect("the share has a guest");
    let mount = mount_id_on(guest, &share.id).await;
    let handle = match page.kind {
        SharedKind::Page => share.handle.clone(),
        SharedKind::Block => mount.to_string(),
    };
    let held = raw_forest(&share.shared_doc(&share.owner));
    let owner_main = main_forest(&share.owner).await;
    let guest_main = with_page_at(main_forest(guest).await, mount.id(), None);

    let answer = guest
        .unshare(&handle)
        .await
        .map_err(|e| format!("the guest's unshare: {e:#}"))?;

    if response_json(answer) != serde_json::json!({ "unshared": handle }) {
        return Err("the guest reads that lines stay".into());
    }
    if let Some(difference) = first_difference(&guest_main, &main_forest(guest).await) {
        return Err(format!("the guest's own document: {difference}"));
    }
    if guest.manager.get_doc(&share.id).is_some() || guest.snapshot_store.exists(&share.id) {
        return Err("the guest still holds the share".into());
    }
    let told = guest.degraded_bus().current().iter().any(|c| {
        c.subject == handle && c.reason.condition_kind() == ConditionKind::LEFT_SHARED_PAGE
    });
    if told != matches!(page.kind, SharedKind::Page) {
        return Err(format!("the guest reads that a page left: {told}"));
    }

    let theirs = raw_forest(&share.shared_doc(&share.owner));
    if let Some(difference) = first_difference(&held, &theirs).or(first_difference(
        &owner_main,
        &main_forest(&share.owner).await,
    )) {
        return Err(format!("the owner's documents: {difference}"));
    }
    if !share.owner.advertiser_for_test().is_active(&share.id).await {
        return Err("the owner's share ended with the guest".into());
    }
    share.close().await;
    Ok(())
}

/// A guest's `unshare` takes the page off the guest's device, with a notice for
/// a page, and changes nothing for the owner, who goes on sharing.
#[test]
#[serial_test::serial]
fn a_guest_who_unshares_loses_the_page_and_the_owner_keeps_sharing_it() {
    on_drawn_pages(a_guest_leaves);
}

/// The pairing operations of `device`, over its own store, identity and rows.
async fn pairing_of(device: &Arc<LoroShareBackend>) -> DevicePairing {
    DevicePairing::new(
        device.store.read().await.clone(),
        device.identity.clone(),
        Arc::new(UnreachedParts),
        device
            .downstream_projection
            .clone()
            .expect("the rig made the device with a projection"),
        None,
        device.degraded_bus().clone(),
    )
}

async fn pairs_after_the_end(page: DrawnPage) -> CaseResult {
    let share = OwnedShare::start(&page, false).await?;
    let projection = Arc::new(MainRows::default());
    let (first, sql, dir) = make_backend_with_sql_and_projection(Some(projection.clone()));
    projection.attach(&first, &sql, &dir).await;
    seed_page(&first, "first-page", None, "A page of the first device").await;
    let offer = pairing_of(&first)
        .await
        .pair_offer("write".to_string())
        .await
        .map_err(|e| format!("pair_offer: {e:#}"))?;
    let invite = response_json(offer)["invite"].as_str().unwrap().to_string();
    let joiner = pairing_of(&share.owner).await;
    let copy = || joiner.copy_from_owner(holon_api::Secret::new(invite.clone()));

    let Err(refused) = copy().await else {
        return Err("a vault that shares a page was paired".into());
    };
    if !refused.to_string().contains(&share.handle) {
        return Err(format!("the refusal does not name the share: {refused:#}"));
    }

    let lines: Vec<String> = lines_of(&raw_forest(&share.shared_doc(&share.owner)))
        .iter()
        .map(|line| format!("block:{}", line.id))
        .collect();
    share
        .owner
        .unshare(&share.handle)
        .await
        .map_err(|e| format!("unshare: {e:#}"))?;
    let before = authority_of(&share.owner).await.snapshot_blocks().await;

    let copy = copy()
        .await
        .map_err(|e| format!("the copy after the end of the share: {e:#}"))?;
    joiner
        .make_ready(copy)
        .await
        .map_err(|e| format!("the copy does not get ready: {e:#}"))?;
    let store_dir = share.owner.store.read().await.storage_dir().to_path_buf();
    let clock = Arc::new(holon_api::SystemClock);
    let start = finish_ready_join(&store_dir, clock, &mut |_| Ok(()))
        .map_err(|e| format!("the start that joins the stores: {e:#}"))?;
    if !matches!(start, AtStart::Joined { .. }) {
        return Err(format!("the start did not join the stores: {start:?}"));
    }

    let after = LoroDocumentStore::new(store_dir)
        .get_doc(DocScope::Global)
        .await
        .unwrap()
        .with_read(|doc| Ok(crate::loro_backend::snapshot_blocks_from_doc(doc)))
        .unwrap();
    if !after.contains_key("block:first-page") {
        return Err("the paired vault has no page of the first device".into());
    }
    for id in &lines {
        let words = |rows: &HashMap<String, holon_api::block::SnapshotBlock>| {
            rows.get(id.as_str())
                .map(|row| (row.block.parent_id.clone(), row.block.content.clone()))
        };
        if words(&before).is_none() || words(&before) != words(&after) {
            return Err(format!(
                "line {id}: {:?} before the pairing, {:?} after it",
                words(&before),
                words(&after)
            ));
        }
    }
    first.advertiser_for_test().close_all().await.unwrap();
    share.close().await;
    Ok(())
}

/// A vault that shares a page is not paired. After its owner stopped the share
/// the pairing is accepted, and the page is in the paired vault.
#[test]
#[serial_test::serial]
fn a_vault_is_paired_after_its_owner_unshared_the_page() {
    on_drawn_pages(pairs_after_the_end);
}
