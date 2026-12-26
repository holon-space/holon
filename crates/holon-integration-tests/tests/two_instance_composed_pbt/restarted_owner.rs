//! Whether a new device can pair with an owner that was stopped cleanly and
//! started again. Fixed cases: the number of restarts and the pair before them
//! are the whole input, and each case boots two or three apps.

use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_seeded_with_peer_id;
use holon_integration_tests::pbt::composed::wide_e2e::WideHandle;
use holon_integration_tests::pbt::composed::wide_e2e::converge_handle;
use holon_integration_tests::pbt::composed::wide_e2e::set_for_wiring;
use holon_integration_tests::pbt::frontend_slice::components::HeadlessFrontendComponent;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::capabilities::SutAppLifecycle;
use holon_pbt_core::capabilities::SutBackend;

use super::PAIR_ACCEPT_OP;
use super::PAIR_OFFER_OP;
use super::PAIR_SETTLE;
use super::dispatch_pairing_op;
use super::invite_from_response;
use super::rt;

async fn boot(peer: u64) -> ComposedSut {
    let set = set_for_wiring(&ComponentSet::full_headless().wiring);
    compose_sut_seeded_with_peer_id(&set, &IdResolver::default(), &[], &[], peer).await
}

type Device = Arc<HeadlessFrontendComponent>;

fn frontend(bundle: &ComposedSut) -> &Device {
    bundle.frontend.as_ref().expect("a device boots a frontend")
}

/// The device's current session; a restart replaces the engine.
fn session(device: &Device) -> WideHandle {
    WideHandle::of_frontend(device.clone())
}

async fn write_page(device: &Device, id: &str, title: &str) {
    let side = session(device);
    let top = EntityUri::no_parent().to_string();
    let frontend = side.frontend().expect("a device boots a frontend");
    frontend.create_page_block(id, &top, title).await;
    let entry = format!("{id}-entry");
    frontend
        .create_block(&entry, id, &format!("an entry of {title}"))
        .await;
    converge_handle(&side, PAIR_SETTLE).await;
}

/// Pair `new` with `owner`; `Err` is the text of the refusal.
async fn pair(owner: &Device, new: &Device) -> Result<(), String> {
    let [owner, new] = [session(owner), session(new)];
    let text = |key: &str, value: String| {
        [(key.into(), holon_api::Value::String(value))]
            .into_iter()
            .collect::<holon_api::StorageEntity>()
    };
    let offer = dispatch_pairing_op(
        &owner,
        "owner",
        PAIR_OFFER_OP,
        text("capability", "write".into()),
    )
    .await
    .unwrap_or_else(|e| panic!("the owner offers no pairing: {e:#}"));
    let invite = invite_from_response(&offer.response.expect("the offer answers"))
        .unwrap_or_else(|e| panic!("{e}"));
    let paired = dispatch_pairing_op(&new, "new device", PAIR_ACCEPT_OP, text("invite", invite))
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:#}"));
    for side in [&owner, &new] {
        converge_handle(side, PAIR_SETTLE).await;
    }
    paired
}

async fn ids(device: &Device) -> BTreeSet<String> {
    let side = session(device);
    let rows = side
        .frontend()
        .expect("a frontend")
        .block_raw_snapshot()
        .await;
    rows.into_iter().map(|block| block.id.to_string()).collect()
}

/// Restart the owner `restarts` times, with a new page in each session when
/// `writes`, then pair a new device. `Err` says what the new device was refused
/// for or lacks.
async fn answer(owner: &Device, writes: bool, restarts: usize) -> Result<(), String> {
    for start in 1..=restarts {
        SutAppLifecycle::reboot(&**owner).await;
        if writes {
            let id = format!("block:1709-session-{start}");
            write_page(owner, &id, &format!("Session {start}")).await;
        }
    }
    let new = boot(3).await;
    let new = frontend(&new);
    write_page(new, "block:1709-phone", "Phone").await;
    pair(owner, new).await?;
    let (owner, new) = (ids(owner).await, ids(new).await);
    let missing: Vec<_> = owner.difference(&new).collect();
    if missing.is_empty() && new.contains("block:1709-phone") {
        Ok(())
    } else {
        Err(format!("paired, but the new device lacks {missing:?}"))
    }
}

/// No device paired before, so nothing may be trimmed however often it starts.
#[test]
fn a_new_device_pairs_with_an_owner_that_was_restarted() {
    let rt = rt();
    let mut refused = Vec::new();
    for (writes, restarts) in [
        (false, 0),
        (false, 1),
        (false, 2),
        (false, 5),
        (true, 1),
        (true, 5),
    ] {
        let answer = rt.block_on(async {
            let owner = boot(1).await;
            let owner = frontend(&owner);
            write_page(owner, "block:1709-trips", "Trips").await;
            write_page(owner, "block:1709-recipes", "Recipes").await;
            answer(owner, writes, restarts).await
        });
        refused.extend(answer.err().map(|e| (writes, restarts, e)));
    }
    assert!(refused.is_empty(), "{refused:#?}");
}
