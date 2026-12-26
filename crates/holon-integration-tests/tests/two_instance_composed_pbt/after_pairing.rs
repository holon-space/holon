//! What two devices of one person hold after the PRODUCTION pairing and
//! hand-driven exchange rounds on the iroh wire: the day page both made apart,
//! the page `journals`, edits of the receiver, and pages with two levels of
//! sub-pages.
//!
//! Every script goes through one runner and one judge, which reports every
//! broken law and does not stop at the first. Fixed scripts only: they measure
//! named scenarios, and the edits of the two devices never touch one block, so
//! the expected content is the union of both.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_integration_tests::pbt::composed::builder::ComposedSut;
use holon_integration_tests::pbt::composed::builder::compose_sut_seeded_with_peer_id;
use holon_integration_tests::pbt::composed::two_instance::OWNER_PEER_ID;
use holon_integration_tests::pbt::composed::two_instance::RECEIVER_PEER_ID;
use holon_integration_tests::pbt::composed::two_instance::SutPairSides;
use holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle;
use holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_peers_on;
use holon_integration_tests::pbt::composed::two_instance_transport::TransportChoice;
use holon_integration_tests::pbt::composed::wide_e2e::WideHandle;
use holon_integration_tests::pbt::composed::wide_e2e::converge_handle;
use holon_integration_tests::pbt::composed::wide_e2e::set_for_wiring;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::frontend_slice::components::HeadlessFrontendComponent;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_loro::DocScope;
use holon_pbt_core::capabilities::SutAppLifecycle;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutClockAdvance;
use holon_pbt_core::capabilities::SutFsWrites;
use holon_pbt_core::capabilities::SutOrderKeys;

use super::PAIR_ACCEPT_OP;
use super::PAIR_SETTLE;
use super::caps_two;
use super::dispatch_pairing_op;
use super::drive_to_sync_fixpoint;
use super::duplicate_ids;
use super::layout_subtree;
use super::mint_pairing_invite_of;
use super::rt;
use super::run_production_pairing;

/// Stands for the page of the day the acting device is in.
const TODAY: &str = "@today";
/// Stands for the page of the day before that.
const YESTERDAY: &str = "@yesterday";
const TOP: &str = "@top";

#[derive(Clone, Copy, Debug)]
enum Edit {
    Page(&'static str, &'static str, &'static str),
    Entry(&'static str, &'static str, &'static str),
    Text(&'static str, &'static str),
    Move(&'static str, &'static str),
    Delete(&'static str),
    NextDay,
}
use Edit::*;

#[derive(Clone, Copy, Debug)]
enum Step {
    Owner(Edit),
    Receiver(Edit),
    /// Rounds both ways until neither side learns anything.
    Settle,
    /// One round; the receiver dials the owner when `true`, else the owner the
    /// receiver.
    OneRound(bool),
    /// One more device, which made the day of its first start itself, pairs
    /// with the owner.
    NewDevice,
}
use Step::*;

/// The content both devices must hold: id to parent and text.
#[derive(Default)]
struct Expected {
    pages: BTreeSet<String>,
    blocks: BTreeMap<String, (String, String)>,
    gone_ids: BTreeSet<String>,
    gone_texts: BTreeSet<String>,
    /// Day pages made since the last round.
    new_days: BTreeSet<String>,
    /// Day pages that both devices made before a round: these have two nodes.
    doubled_days: BTreeSet<String>,
}

impl Expected {
    fn delete(&mut self, id: &str) {
        if self.gone_ids.contains(id) {
            return;
        }
        let children: Vec<String> = self
            .blocks
            .iter()
            .filter(|(_, (parent, _))| parent == id)
            .map(|(child, _)| child.clone())
            .collect();
        for child in children {
            self.delete(&child);
        }
        let (_, text) = self
            .blocks
            .remove(id)
            .expect("a script deletes what it made");
        self.pages.remove(id);
        self.gone_ids.insert(id.to_string());
        self.gone_texts.insert(text);
    }
}

fn device(handle: &TwoInstanceHandle, owner: bool) -> &Arc<HeadlessFrontendComponent> {
    let side = if owner {
        handle.owner()
    } else {
        handle.receiver()
    };
    side.frontend()
        .expect("both instances boot the full_headless frontend")
}

fn day_page(date: &str) -> String {
    holon_api::link_parser::PageId::for_path(&format!("Journals/{date}"))
        .expect("a day page path is well-formed")
        .into_entity_uri()
        .to_string()
}

async fn write(
    handle: &Arc<TwoInstanceHandle>,
    owner: bool,
    edit: Edit,
    days: &mut [Vec<String>; 2],
    expected: &mut Expected,
) {
    let side = if owner {
        handle.owner()
    } else {
        handle.receiver()
    };
    let device = device(handle, owner);
    let parent_id = |parent: &str| match parent {
        TODAY | YESTERDAY => {
            let days = &days[usize::from(owner)];
            day_page(&days[days.len() - if parent == TODAY { 1 } else { 2 }])
        }
        TOP => EntityUri::no_parent().to_string(),
        id => id.to_string(),
    };
    let block_id = parent_id;
    match edit {
        Page(id, parent, title) => {
            let parent = parent_id(parent);
            device.create_page_block(id, &parent, title).await;
            expected.pages.insert(id.to_string());
            expected
                .blocks
                .insert(id.to_string(), (parent, title.to_string()));
        }
        Entry(id, parent, text) => {
            let parent = parent_id(parent);
            device.create_block(id, &parent, text).await;
            expected
                .blocks
                .insert(id.to_string(), (parent, text.to_string()));
        }
        Text(id, text) => {
            let id = block_id(id);
            let id = id.as_str();
            let mut params = holon_api::StorageEntity::new();
            for (key, value) in [("id", id), ("field", "content"), ("value", text)] {
                params.insert(key.into(), holon_api::Value::String(value.to_string()));
            }
            side.engine()
                .expect("both instances boot a backend engine")
                .execute_operation(
                    &holon_api::EntityName::new("block"),
                    "set_field",
                    params,
                    holon_api::OpOrigin::User,
                )
                .await
                .unwrap_or_else(|e| panic!("editing the text of {id}: {e:#}"));
            let block = expected
                .blocks
                .get_mut(id)
                .expect("a script edits what it made");
            let old = std::mem::replace(&mut block.1, text.to_string());
            expected.gone_texts.insert(old);
        }
        Move(id, parent) => {
            let id = block_id(id);
            let id = id.as_str();
            let parent = parent_id(parent);
            device.move_block(id, &parent).await;
            expected
                .blocks
                .get_mut(id)
                .expect("a script moves what it made")
                .0 = parent;
        }
        Delete(id) => {
            let id = block_id(id);
            let id = id.as_str();
            let page = EntityUri::parse(id).expect("a script id is a URI");
            handle.delete_subtree_on(owner, &page).await;
            expected.delete(id);
        }
        NextDay => {
            let date = device.advance_clock_days(1).await;
            let page = day_page(&date);
            expected.pages.insert(page.clone());
            if !expected.new_days.insert(page.clone()) {
                expected.doubled_days.insert(page.clone());
            }
            expected
                .blocks
                .insert(page, ("block:journals".to_string(), date.clone()));
            days[usize::from(owner)].push(date);
        }
    }
    converge_handle(side, PAIR_SETTLE).await;
}

/// The org files of one device: path below its vault to text.
async fn files(handle: &TwoInstanceHandle, owner: bool) -> BTreeMap<String, String> {
    let device = device(handle, owner);
    let (root, _) = device.vault_write_targets().await;
    device
        .disk_org_contents()
        .await
        .into_iter()
        .map(|(path, text)| {
            let below = path
                .strip_prefix(&root)
                .unwrap_or_else(|e| panic!("{} is not below {root}: {e}", path.display()));
            (below.display().to_string(), text)
        })
        .collect()
}

async fn judge(handle: &Arc<TwoInstanceHandle>, expected: &Expected) -> Vec<String> {
    let none = BTreeSet::new();
    let layout = layout_subtree(&handle.loro_tree_state(true, &none).await);
    let device_local: BTreeSet<EntityUri> = layout
        .iter()
        .map(|id| EntityUri::parse(id).expect("a layout id is a URI"))
        .collect();
    let mut broken = Vec::new();
    let mut trees = Vec::new();
    let mut homes: Vec<BTreeMap<&str, Vec<String>>> = Vec::new();

    for owner in [true, false] {
        let side = if owner { "owner" } else { "receiver" };
        let tree = handle.loro_tree_state(owner, &device_local).await;
        for (id, (parent, text)) in &expected.blocks {
            match tree.get(id) {
                None => broken.push(format!("TREE {side}: `{id}` {text:?} is absent")),
                Some(b) => {
                    if b.block.content.trim_end() != text {
                        broken.push(format!(
                            "TREE {side}: `{id}` reads {:?}, not {text:?}",
                            b.block.content
                        ));
                    }
                    if b.block.parent_id.as_str() != parent {
                        broken.push(format!(
                            "TREE {side}: `{id}` is under {}, not {parent}",
                            b.block.parent_id
                        ));
                    }
                }
            }
        }
        for id in expected.gone_ids.iter().filter(|id| tree.contains_key(*id)) {
            broken.push(format!("TREE {side}: the deleted `{id}` is live"));
        }
        trees.push(tree);

        for twin in duplicate_ids(&handle.live_node_counts(owner).await, None) {
            let id = twin.split(" ×").next().expect("an `id ×n` line");
            let two_makers = expected.doubled_days.contains(id) && twin == format!("{id} ×2");
            if !layout.contains(id) && !two_makers {
                broken.push(format!("TWIN {side}: {twin}"));
            }
        }
        for lag in handle.sql_projection_lag(owner, &device_local).await {
            broken.push(format!("SQL {lag}"));
        }

        let files = files(handle, owner).await;
        let mut home = BTreeMap::new();
        for (id, (_, text)) in &expected.blocks {
            let is_page = expected.pages.contains(id);
            let header = format!("#+ID: {}", EntityUri::parse(id).expect("a URI").id());
            let holding: Vec<String> = files
                .iter()
                .filter(|(_, body)| {
                    body.lines().any(|line| {
                        if is_page {
                            line.trim() == header
                        } else {
                            line.contains(text.as_str())
                        }
                    })
                })
                .map(|(path, _)| path.clone())
                .collect();
            if holding.len() != 1 {
                broken.push(format!(
                    "FILE {side}: `{id}` {text:?} stands in {} files: {holding:?}",
                    holding.len()
                ));
            }
            home.insert(id.as_str(), holding);
        }
        for text in &expected.gone_texts {
            for (path, _) in files
                .iter()
                .filter(|(_, body)| body.contains(text.as_str()))
            {
                broken.push(format!("FILE {side}: {path} still holds {text:?}"));
            }
        }
        for path in files.keys() {
            if holon_core::conflict_copy::is_conflict_copy(std::path::Path::new(path)) {
                broken.push(format!("FILE {side}: conflict copy {path}"));
            }
        }
        eprintln!(
            "MEASURE {side} files: {:?}",
            files.keys().collect::<Vec<_>>()
        );
        for page in &expected.pages {
            eprintln!("MEASURE {side} page {page}: {:?}", home.get(page.as_str()));
        }
        homes.push(home);
    }

    for id in expected.blocks.keys() {
        if homes[0][id.as_str()] != homes[1][id.as_str()] {
            broken.push(format!(
                "FILE pair: `{id}` is in {:?} on the owner and in {:?} on the receiver",
                homes[0][id.as_str()],
                homes[1][id.as_str()]
            ));
        }
    }
    let ids: BTreeSet<&String> = trees[0].keys().chain(trees[1].keys()).collect();
    for id in ids {
        if trees[0].get(id) != trees[1].get(id) {
            broken.push(format!(
                "PAIR `{id}` differs:\n    owner:    {:?}\n    receiver: {:?}",
                trees[0].get(id),
                trees[1].get(id)
            ));
        }
    }
    broken
}

/// The live nodes of the replicated tree that carry one of `ids`: node, id,
/// parent and children.
async fn nodes(device: &HeadlessFrontendComponent, ids: &BTreeSet<String>) -> Vec<String> {
    let doc = device
        .loro_doc_store()
        .expect("both instances boot with Loro")
        .get_doc(DocScope::Global)
        .await
        .unwrap_or_else(|e| panic!("the replicated document: {e:#}"));
    doc.with_read(|d| {
        let tree = d.get_tree(holon_loro::loro_backend::TREE_NAME);
        let index = holon_loro::loro_backend::build_tid_index(d);
        let mut lines: Vec<String> = index
            .iter()
            .filter(|(_, id)| ids.contains(*id))
            .map(|(node, id)| {
                let parent = match tree.parent(*node) {
                    Some(loro::TreeParentId::Node(p)) => format!("{p} {:?}", index.get(&p)),
                    other => format!("{other:?}"),
                };
                let children: Vec<_> = tree
                    .children(*node)
                    .unwrap_or_default()
                    .iter()
                    .map(|child| index.get(child).cloned())
                    .collect();
                format!("{id} node {node} parent {parent} children {children:?}")
            })
            .collect();
        lines.sort();
        Ok(lines)
    })
    .unwrap_or_else(|e| panic!("reading the replicated document: {e:#}"))
}

/// Everything a restart must keep on one device: nodes, SQL rows and files.
async fn kept(
    device: &HeadlessFrontendComponent,
    ids: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let (root, _) = device.vault_write_targets().await;
    let mut kept = BTreeMap::new();
    for line in nodes(device, ids).await {
        kept.insert(format!("node {line}"), String::new());
    }
    for block in device.block_raw_snapshot().await {
        kept.insert(
            format!("row {}", block.id),
            format!("under {}: {:?}", block.parent_id, block.content),
        );
    }
    for (path, text) in device.disk_org_contents().await {
        let below = path.strip_prefix(&root).expect("a vault file");
        kept.insert(format!("file {}", below.display()), text);
    }
    kept
}

fn watched(expected: &Expected) -> BTreeSet<String> {
    expected
        .blocks
        .keys()
        .chain(&expected.gone_ids)
        .cloned()
        .chain(["block:journals".to_string()])
        .collect()
}

/// The nodes of `journals` and of each block the script knows, on both devices.
async fn trace(name: &str, after: &str, handle: &TwoInstanceHandle, expected: &Expected) {
    let ids = watched(expected);
    for owner in [true, false] {
        let side = if owner { "owner" } else { "receiver" };
        for line in nodes(device(handle, owner), &ids).await {
            eprintln!("MEASURE {name} TRACE {side} after {after}: {line}");
        }
    }
}

/// Boot one more device, pair it with the owner and report what it does not
/// hold as the owner does. The caller keeps the device running.
async fn pair_new_device(
    owner: &WideHandle,
    ref_state: &ReferenceState,
    blocks: &BTreeSet<String>,
) -> (ComposedSut, Vec<String>) {
    let bundle = compose_sut_seeded_with_peer_id(
        &set_for_wiring(&ref_state.harness.wiring),
        &IdResolver::default(),
        &[],
        &[],
        NEW_DEVICE_PEER_ID,
    )
    .await;
    let side = WideHandle::from_bundle(&bundle);
    let invite = mint_pairing_invite_of(owner, "write")
        .await
        .unwrap_or_else(|e| panic!("the owner offers no second pairing: {e}"));
    let params = [("invite".into(), holon_api::Value::String(invite))]
        .into_iter()
        .collect();
    let mut broken = Vec::new();
    if let Err(e) = dispatch_pairing_op(&side, "new device", PAIR_ACCEPT_OP, params).await {
        broken.push(format!("NEW DEVICE: the pairing failed: {e:#}"));
    }
    for side in [owner, &side] {
        converge_handle(side, PAIR_SETTLE).await;
    }
    let new_device = side.frontend().expect("the new device boots a frontend");
    let owner = owner.frontend().expect("the owner boots a frontend");
    let [owner, new] = [owner, new_device].map(|device| kept(device, blocks));
    let (owner, new) = (owner.await, new.await);
    for what in owner.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        let (owner, new) = (owner.get(what), new.get(what));
        if owner != new
            && [owner, new]
                .iter()
                .flatten()
                .any(|text| names_one(what, text, blocks))
        {
            broken.push(format!(
                "NEW DEVICE: {what} is {owner:?} on the owner and {new:?} there"
            ));
        }
    }
    (bundle, broken)
}

/// Whether one entry of [`kept`] is about a block of `ids`.
fn names_one(what: &str, text: &str, ids: &BTreeSet<String>) -> bool {
    what.starts_with("node")
        || ids.iter().any(|id| {
            *what == format!("row {id}")
                || what.starts_with("file")
                    && text.contains(EntityUri::parse(id).expect("a URI").id())
        })
}

/// Restart both devices over their stores and report what is not as before.
async fn restart_both(
    name: &str,
    handle: Arc<TwoInstanceHandle>,
    ids: &BTreeSet<String>,
) -> Vec<String> {
    let devices = [true, false].map(|owner| device(&handle, owner).clone());
    let mut before = Vec::new();
    for device in &devices {
        before.push(kept(device, ids).await);
    }
    drop(handle);
    let mut broken = Vec::new();
    for ((side, device), before) in ["owner", "receiver"].iter().zip(&devices).zip(&before) {
        for (what, text) in before {
            if names_one(what, text, ids) && what != "row block:journals" {
                eprintln!("MEASURE {name} STATE {side}: {what} {text:?}");
            }
        }
        SutAppLifecycle::reboot(&**device).await;
        converge_handle(&WideHandle::of_frontend(device.clone()), PAIR_SETTLE).await;
        let after = kept(device, ids).await;
        for what in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            if before.get(what) != after.get(what) {
                broken.push(format!(
                    "RESTART {side}: {what} was {:?}, is {:?}",
                    before.get(what),
                    after.get(what)
                ));
            }
        }
    }
    broken
}

/// Boot, `before` on two strangers, pair through the product, then `after`.
fn run(name: &str, before: &[Step], after: &[Step]) {
    let broken = measure(
        name,
        before,
        after,
        false,
        (OWNER_PEER_ID, RECEIVER_PEER_ID),
    );
    assert!(
        broken.is_empty(),
        "{name}: {} law(s) broken after the pairing:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

/// The laws that broke in one script; with `restart`, both devices restart at
/// its end and must hold what they held.
fn measure(
    name: &str,
    before: &[Step],
    after: &[Step],
    restart: bool,
    peers: (u64, u64),
) -> Vec<String> {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let broken = rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, _, handle, _) = boot_two_instances_with_peers_on(
            &resolver,
            &ref_state,
            TransportChoice::Iroh,
            &[],
            peers,
        )
        .await;
        let two = caps_two(&caps);
        let boot_day =
            holon_integration_tests::pbt::frontend_slice::components::keystone_boot_journal_date();
        let mut days = [vec![boot_day.clone()], vec![boot_day]];
        let mut expected = Expected::default();

        let mut paired = false;
        let mut new_devices = Vec::new();
        let mut broken = Vec::new();
        trace(name, "the boot", &handle, &expected).await;
        for step in before
            .iter()
            .map(Some)
            .chain([None])
            .chain(after.iter().map(Some))
        {
            let Some(step) = step else {
                let (_, accepted) = run_production_pairing(&handle).await;
                accepted.unwrap_or_else(|e| panic!("{name}: the pairing failed: {e}"));
                two.share_container("holon_tree", "receiver").await;
                paired = true;
                trace(name, "the pairing", &handle, &expected).await;
                continue;
            };
            match *step {
                Owner(edit) => write(&handle, true, edit, &mut days, &mut expected).await,
                Receiver(edit) => write(&handle, false, edit, &mut days, &mut expected).await,
                Settle | OneRound(_) | NewDevice if !paired => {
                    panic!("{name}: a round before the pair")
                }
                Settle => {
                    drive_to_sync_fixpoint(&two, &handle).await;
                    expected.new_days.clear();
                }
                NewDevice => {
                    dispatch_pairing_op(
                        handle.owner(),
                        "owner",
                        "pair_cancel",
                        holon_api::StorageEntity::new(),
                    )
                    .await
                    .unwrap_or_else(|e| {
                        panic!("withdrawing the offer of the first pairing: {e:#}")
                    });
                    let blocks = expected.blocks.keys().cloned().collect();
                    let (new_device, lost) =
                        pair_new_device(handle.owner(), &ref_state, &blocks).await;
                    new_devices.push(new_device);
                    broken.extend(lost);
                }
                OneRound(receiver_dials) => {
                    let w = two.sync_now(receiver_dials).await;
                    eprintln!(
                        "MEASURE {name}: one round, receiver dials: {receiver_dials}, the \
                         harness counts pushed {} imported {}",
                        w.pushed, w.imported
                    );
                    for side in [handle.owner(), handle.receiver()] {
                        converge_handle(side, PAIR_SETTLE).await;
                    }
                }
            }
            trace(name, &format!("{step:?}"), &handle, &expected).await;
        }
        broken.extend(judge(&handle, &expected).await);
        if restart {
            drop((two, caps));
            broken.extend(restart_both(name, handle, &watched(&expected)).await);
        }
        broken
    });
    for line in &broken {
        eprintln!("MEASURE {name} BROKEN {line}");
    }
    broken
}

const NEW_DEVICE_PEER_ID: u64 = 3;
const OWNER_LINE: &str = "block:1709-owner-line";
const RECEIVER_LINE: &str = "block:1709-receiver-line";

/// The morning after: each device makes the page of the new day alone.
#[test]
fn a_day_page_made_on_both_devices_apart_holds_both_entries() {
    run(
        "day-apart",
        &[],
        &[
            Settle,
            Owner(NextDay),
            Receiver(NextDay),
            Owner(Entry(OWNER_LINE, TODAY, "coffee with Ada")),
            Receiver(Entry(RECEIVER_LINE, TODAY, "train at nine")),
            Settle,
        ],
    );
}

/// The receiver's clock turns after the owner's day page has already arrived.
#[test]
fn a_day_page_that_arrived_before_the_own_day_change_is_not_made_twice() {
    run(
        "day-connected",
        &[],
        &[
            Settle,
            Owner(NextDay),
            Settle,
            Receiver(NextDay),
            Owner(Entry(OWNER_LINE, TODAY, "coffee with Ada")),
            Receiver(Entry(RECEIVER_LINE, TODAY, "train at nine")),
            Settle,
        ],
    );
}

/// Entries that follow the join of a day page stay with it, and the next day
/// joins too.
#[test]
fn two_days_apart_in_a_row_hold_every_entry() {
    run(
        "two-days-apart",
        &[],
        &[
            Settle,
            Owner(NextDay),
            Receiver(NextDay),
            Owner(Entry(OWNER_LINE, TODAY, "coffee with Ada")),
            Receiver(Entry(RECEIVER_LINE, TODAY, "train at nine")),
            Settle,
            Owner(Entry("block:1709-owner-late", TODAY, "evening walk")),
            Receiver(Entry("block:1709-receiver-late", TODAY, "bought stamps")),
            Settle,
            Owner(NextDay),
            Receiver(NextDay),
            Owner(Entry("block:1709-owner-second", TODAY, "call the bank")),
            Receiver(Entry(
                "block:1709-receiver-second",
                TODAY,
                "water the plants",
            )),
            Settle,
        ],
    );
}

/// A pair alone, with no write: `journals` and the day of the pair have one
/// node each.
#[test]
fn the_page_journals_has_one_node_after_the_pair() {
    run("journals-unused", &[], &[Settle]);
}

/// The receiver was in use, so `journals` and its day held content before the
/// pair.
#[test]
fn the_page_journals_has_one_node_after_a_used_receiver_paired() {
    run(
        "journals-used",
        &[
            Owner(Entry(OWNER_LINE, TODAY, "coffee with Ada")),
            Receiver(Entry(RECEIVER_LINE, TODAY, "train at nine")),
        ],
        &[Settle],
    );
}

const OWNED_PAGE: [Step; 2] = [
    Owner(Page("block:1709-list", TOP, "Shopping 1709")),
    Owner(Entry(
        "block:1709-milk",
        "block:1709-list",
        "two litres of milk",
    )),
];

fn receiver_edits_reach_the_owner(name: &str, receiver_dials: bool) {
    run(
        name,
        &OWNED_PAGE,
        &[
            Settle,
            Receiver(Text("block:1709-milk", "three cartons of oat drink")),
            Receiver(Entry(
                "block:1709-bread",
                "block:1709-list",
                "one loaf of bread",
            )),
            OneRound(receiver_dials),
        ],
    );
}

#[test]
fn an_edit_of_the_receiver_reaches_the_owner_when_the_receiver_dials() {
    receiver_edits_reach_the_owner("receiver-dials", true);
}

#[test]
fn an_edit_of_the_receiver_reaches_the_owner_when_the_owner_dials() {
    receiver_edits_reach_the_owner("owner-dials", false);
}

const HOUSE: &str = "block:1709-house";
const GARDEN: &str = "block:1709-garden";
const BEDS: &str = "block:1709-beds";
const CELLAR: &str = "block:1709-cellar";

const NESTED: [Step; 8] = [
    Owner(Page(HOUSE, TOP, "House 1709")),
    Owner(Page(GARDEN, HOUSE, "Garden 1709")),
    Owner(Page(BEDS, GARDEN, "Beds 1709")),
    Owner(Page(CELLAR, HOUSE, "Cellar 1709")),
    Owner(Entry("block:1709-l0", HOUSE, "paint the door")),
    Owner(Entry("block:1709-l1", GARDEN, "cut the hedge")),
    Owner(Entry("block:1709-l2", BEDS, "sow the carrots")),
    Owner(Entry("block:1709-lc", CELLAR, "sort the boxes")),
];

const EDITS: [Edit; 7] = [
    Text("block:1709-l0", "paint the gate"),
    Text("block:1709-l1", "trim the lawn"),
    Text("block:1709-l2", "pick the beans"),
    Page("block:1709-pond", GARDEN, "Pond 1709"),
    Entry("block:1709-lp", "block:1709-pond", "clean the pump"),
    Move(BEDS, HOUSE),
    Delete(CELLAR),
];

#[test]
fn edits_of_the_owner_in_nested_pages_reach_the_receiver() {
    let mut after = vec![Settle];
    after.extend(EDITS.map(Owner));
    after.push(Settle);
    run("nested-owner", &NESTED, &after);
}

#[test]
fn edits_of_the_receiver_in_nested_pages_reach_the_owner() {
    let mut after = vec![Settle];
    after.extend(EDITS.map(Receiver));
    after.push(Settle);
    run("nested-receiver", &NESTED, &after);
}

/// Each device does a half of the edits before any round.
#[test]
fn edits_of_both_devices_in_nested_pages_reach_each_other() {
    run(
        "nested-both",
        &NESTED,
        &[
            Settle,
            Owner(Text("block:1709-l0", "paint the gate")),
            Receiver(Text("block:1709-l1", "trim the lawn")),
            Receiver(Text("block:1709-l2", "pick the beans")),
            Owner(Page("block:1709-pond", GARDEN, "Pond 1709")),
            Owner(Entry("block:1709-lp", "block:1709-pond", "clean the pump")),
            Owner(Move(BEDS, HOUSE)),
            Receiver(Delete(CELLAR)),
            Settle,
        ],
    );
}

const TRIPS: &str = "block:1709-trips";

/// Which device made the day page before the first round, and whose node of it
/// is the row: the one of the smaller peer id.
#[derive(Clone, Copy, Debug)]
enum DayPage {
    /// Only the owner's: the control. A law that breaks there too is not caused
    /// by a second node.
    Single,
    OwnersRow,
    ReceiversRow,
}

/// The laws that broke when `steps` follow on a day page with an entry of each
/// device, then a round and, with `restart`, a restart of both.
fn day_page_script(name: &str, day: DayPage, steps: &[Step], restart: bool) -> Vec<String> {
    let mut after = vec![
        Owner(Page(TRIPS, TOP, "Trips 1709")),
        Settle,
        Owner(NextDay),
    ];
    if matches!(day, DayPage::Single) {
        after.push(Settle);
    }
    after.extend([
        Receiver(NextDay),
        Owner(Entry(OWNER_LINE, TODAY, "coffee with Ada")),
        Receiver(Entry(RECEIVER_LINE, TODAY, "train at nine")),
        Settle,
    ]);
    after.extend(steps);
    after.push(Settle);
    let peers = match day {
        DayPage::ReceiversRow => (RECEIVER_PEER_ID, OWNER_PEER_ID),
        DayPage::Single | DayPage::OwnersRow => (OWNER_PEER_ID, RECEIVER_PEER_ID),
    };
    measure(name, &[], &after, restart, peers)
}

/// `steps(me, other)` for each device as the acting one, on each kind of page.
fn on_each_day_page(
    name: &str,
    steps: impl Fn(fn(Edit) -> Step, fn(Edit) -> Step) -> Vec<Step>,
    by_owner: bool,
    restart: bool,
) {
    let (side, steps) = if by_owner {
        ("owner", steps(Owner, Receiver))
    } else {
        ("receiver", steps(Receiver, Owner))
    };
    let mut broken = Vec::new();
    for day in [DayPage::Single, DayPage::OwnersRow, DayPage::ReceiversRow] {
        let name = format!("{name}/{side}/{day:?}");
        broken.extend(
            day_page_script(&name, day, &steps, restart)
                .into_iter()
                .map(|line| format!("{name}: {line}")),
        );
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// The new day of both devices, so that the page under test is no longer the
/// one that a start makes when it is absent.
fn day_after(steps: impl IntoIterator<Item = Step>) -> Vec<Step> {
    let mut all = vec![Owner(NextDay), Settle, Receiver(NextDay), Settle];
    all.extend(steps);
    all
}

macro_rules! doubled_day {
    ($($name:ident, restart: $restart:expr, $steps:expr;)*) => {$(
        mod $name {
            use super::*;

            #[test]
            fn by_the_owner() {
                on_each_day_page(stringify!($name), $steps, true, $restart);
            }

            #[test]
            fn by_the_receiver() {
                on_each_day_page(stringify!($name), $steps, false, $restart);
            }
        }
    )*};
}

doubled_day! {
    // No restart: a start makes the page of the current day again, empty.
    doubled_today_deleted, restart: false, |me, _| vec![me(Delete(TODAY))];
    doubled_day_page_deleted, restart: true, |me, _| day_after([me(Delete(YESTERDAY))]);
    doubled_day_page_deleted_on_both, restart: true, |me, other| {
        day_after([me(Delete(YESTERDAY)), other(Delete(YESTERDAY))])
    };
    doubled_day_page_renamed_then_deleted, restart: true, |me, other| {
        day_after([
            me(Text(YESTERDAY, "Day at the lake")),
            Settle,
            other(Delete(YESTERDAY)),
        ])
    };
    doubled_day_page_moved_then_deleted, restart: true, |me, _| {
        day_after([me(Move(YESTERDAY, TRIPS)), me(Delete(YESTERDAY))])
    };
    doubled_day_page_renamed, restart: true, |me, _| vec![me(Text(TODAY, "Day at the lake"))];
    doubled_day_page_moved, restart: true, |me, _| vec![me(Move(TODAY, TRIPS))];
    doubled_day_owner_entry_deleted, restart: true, |me, _| vec![me(Delete(OWNER_LINE))];
    doubled_day_receiver_entry_deleted, restart: true, |me, _| vec![me(Delete(RECEIVER_LINE))];
    doubled_day_owner_entry_edited, restart: true, |me, _| {
        vec![me(Text(OWNER_LINE, "tea with Grace"))]
    };
    doubled_day_receiver_entry_edited, restart: true, |me, _| {
        vec![me(Text(RECEIVER_LINE, "bus at ten"))]
    };
    doubled_day_owner_entry_moved, restart: true, |me, _| vec![me(Move(OWNER_LINE, TRIPS))];
    doubled_day_receiver_entry_moved, restart: true, |me, _| {
        vec![me(Move(RECEIVER_LINE, TRIPS))]
    };
}

/// One device deletes the page while the other writes an entry into it. What
/// happens to that entry must not depend on the second node.
#[test]
fn a_delete_beside_an_unseen_entry_breaks_the_same_with_one_node_or_two() {
    for (side, me, other) in [
        (
            "owner",
            Owner as fn(Edit) -> Step,
            Receiver as fn(Edit) -> Step,
        ),
        ("receiver", Receiver, Owner),
    ] {
        let steps = day_after([
            me(Delete(YESTERDAY)),
            other(Entry("block:1709-unseen", YESTERDAY, "lunch with Kay")),
        ]);
        let [single, owners, receivers] =
            [DayPage::Single, DayPage::OwnersRow, DayPage::ReceiversRow].map(|day| {
                let name = format!("unseen-entry/{side}/{day:?}");
                day_page_script(&name, day, &steps, true)
            });
        assert_eq!(
            owners, single,
            "{side} deletes, the row is the owner's node"
        );
        assert_eq!(
            receivers, single,
            "{side} deletes, the row is the receiver's node"
        );
    }
}

/// The owner of a doubled day pairs a third device, which then holds what the
/// owner holds. The page with one node is the control.
#[test]
fn a_new_device_pairs_with_an_owner_that_holds_a_doubled_day() {
    let mut broken = Vec::new();
    for day in [DayPage::Single, DayPage::OwnersRow, DayPage::ReceiversRow] {
        let name = format!("new-device/{day:?}");
        broken.extend(
            day_page_script(&name, day, &[NewDevice], false)
                .into_iter()
                .map(|line| format!("{name}: {line}")),
        );
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// Ten days that begin on each device before a round. Each `Settle` ends in a
/// round that moves neither store, so a quiet round writes nothing.
#[test]
fn ten_days_apart_in_a_row_hold_every_entry() {
    let mut after = vec![Settle];
    for day in 1..=10 {
        let line = |side: &str| -> &'static str { format!("block:1709-{side}-{day}").leak() };
        let text = |side: &str| -> &'static str { format!("{side} wrote on day {day}.").leak() };
        after.extend([
            Owner(NextDay),
            Receiver(NextDay),
            Owner(Entry(line("owner"), TODAY, text("Ada"))),
            Receiver(Entry(line("receiver"), TODAY, text("Kay"))),
            Settle,
        ]);
    }
    run("ten-days-apart", &[], &after);
}

/// Two vaults that an older build stopped in order after some restarts, one per
/// row of the doubled day. Its tied sort keys had put `tea with Grace` before
/// the entry of the other device's node.
const OLDER_STORES: &[u8] = include_bytes!("../fixtures/stores_with_a_doubled_day.tar.xz");

/// What each device of the older pair wrote on the doubled day.
const OLDER_ENTRIES: [(&str, &str); 4] = [
    (OWNER_LINE, "tea with Grace"),
    ("block:1709-owner-late", "evening walk"),
    (RECEIVER_LINE, "train at nine"),
    ("block:1709-receiver-late", "bought stamps"),
];

/// Unpack [`OLDER_STORES`] below `to`.
fn unpack_older_stores(to: &std::path::Path) {
    let packed = to.join("stores.tar.xz");
    std::fs::write(&packed, OLDER_STORES).expect("write the packed stores");
    let tar = std::process::Command::new("tar")
        .arg("-xJf")
        .arg(&packed)
        .arg("-C")
        .arg(to)
        .output()
        .expect("run tar");
    assert!(tar.status.success(), "tar: {tar:?}");
}

/// The entries of the day in the order of their first place in `file`.
fn order_in(file: &str) -> Vec<&'static str> {
    let mut found: Vec<_> = OLDER_ENTRIES
        .iter()
        .filter_map(|(id, text)| Some((file.find(text)?, *id)))
        .collect();
    found.sort();
    found.into_iter().map(|(_, id)| id).collect()
}

/// The ids below `day` in the order of `block.sort_key`, then of the id.
async fn listed(device: &HeadlessFrontendComponent, day: &str) -> Vec<(String, String)> {
    let keys: BTreeMap<_, _> = device.live_block_order_keys().await.into_iter().collect();
    let mut rows: Vec<(String, String)> = device
        .block_raw_snapshot()
        .await
        .into_iter()
        .filter(|block| block.parent_id.as_str() == day)
        .map(|block| (keys[&block.id].clone(), block.id.to_string()))
        .collect();
    rows.sort();
    rows
}

/// A vault that an older build left with a doubled day opens, and opens again.
/// Fixed cases: only the older build can write such a store.
#[test]
fn a_store_of_an_older_build_keeps_its_doubled_day() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let stores = tempfile::tempdir().expect("a folder for the stores");
    unpack_older_stores(stores.path());
    let mut broken = Vec::new();
    for (row, peer, expected) in [
        (
            "owners_row",
            OWNER_PEER_ID,
            [
                OWNER_LINE,
                "block:1709-owner-late",
                "block:1709-receiver-late",
                RECEIVER_LINE,
            ],
        ),
        (
            "receivers_row",
            RECEIVER_PEER_ID,
            [
                RECEIVER_LINE,
                "block:1709-receiver-late",
                "block:1709-owner-late",
                OWNER_LINE,
            ],
        ),
    ] {
        let lost = rt.block_on(open_older_store(
            row,
            &stores.path().join(row),
            peer,
            &expected,
            &ref_state,
        ));
        broken.extend(lost.into_iter().map(|line| format!("{row}: {line}")));
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// Start twice over the store `saved` and report the laws that broke. The first
/// start may change the order of the day once, to `expected`.
async fn open_older_store(
    name: &str,
    saved: &std::path::Path,
    peer: u64,
    expected: &[&str],
    ref_state: &ReferenceState,
) -> Vec<String> {
    let bundle = compose_sut_seeded_with_peer_id(
        &set_for_wiring(&ref_state.harness.wiring),
        &IdResolver::default(),
        &[],
        &[],
        peer,
    )
    .await;
    let device = bundle
        .frontend
        .clone()
        .expect("the device boots a frontend");
    drop(bundle);
    let date = device.advance_clock_days(1).await;
    let day = day_page(&date);
    let day_file = format!("Journals/{date}.org");
    let mut ids: BTreeSet<String> = OLDER_ENTRIES.map(|(id, _)| id.to_string()).into();
    ids.extend([TRIPS.to_string(), day.clone()]);
    let older = std::fs::read_to_string(saved.join("vault").join(&day_file))
        .expect("the older store has the day file");
    assert_ne!(
        order_in(&older),
        expected,
        "{name}: the store must hold the older order"
    );

    let mut broken = Vec::new();
    let mut starts = Vec::new();
    for start in ["the first start", "the second start"] {
        let writes = |(root, targets): (String, Vec<String>)| {
            let file = format!("{root}/{day_file}");
            targets.into_iter().filter(|path| *path == file).count()
        };
        let before = writes(device.vault_write_targets().await);
        // One write of the first start is the harness's, which lays the file.
        let allowed = if starts.is_empty() {
            device.reboot_over(saved).await;
            2
        } else {
            SutAppLifecycle::reboot(&*device).await;
            0
        };
        converge_handle(&WideHandle::of_frontend(device.clone()), PAIR_SETTLE).await;
        let written = writes(device.vault_write_targets().await) - before;
        if written > allowed {
            broken.push(format!(
                "{start} wrote the day file {written} times, not {allowed}"
            ));
        }

        let state = kept(&device, &ids).await;
        let rows = listed(&device, &day).await;
        eprintln!("MEASURE {name} {start}: {written} writes of the day file, rows {rows:?}");
        for (what, text) in &state {
            if names_one(what, text, &ids) && what != "row block:journals" {
                eprintln!("MEASURE {name} {start}: {what} {text:?}");
            }
        }
        let keys: BTreeSet<&String> = rows.iter().map(|(key, _)| key).collect();
        if keys.len() != rows.len() {
            broken.push(format!("{start}: two entries share a sort key: {rows:?}"));
        }
        let order: Vec<&str> = rows.iter().map(|(_, id)| id.as_str()).collect();
        if order != expected {
            broken.push(format!("{start}: the rows are {order:?}"));
        }
        let file = state
            .get(&format!("file {day_file}"))
            .cloned()
            .unwrap_or_default();
        for (id, text) in OLDER_ENTRIES {
            let row = state.get(&format!("row {id}"));
            if row != Some(&format!("under {day}: {text:?}")) {
                broken.push(format!("{start}: the row of `{id}` is {row:?}"));
            }
            let holding = state
                .iter()
                .filter(|(what, body)| what.starts_with("file") && body.contains(text))
                .count();
            if holding != 1 || file.matches(text).count() != 1 {
                broken.push(format!(
                    "{start}: {text:?} stands in {holding} files, day file {file:?}"
                ));
            }
        }
        let in_file = order_in(&file);
        if in_file != expected {
            broken.push(format!("{start}: the file has {in_file:?}"));
        }
        starts.push((state, rows));
    }
    if starts[0] != starts[1] {
        broken.push(format!(
            "the second start changed {:?} to {:?}",
            starts[0], starts[1]
        ));
    }
    broken
}
