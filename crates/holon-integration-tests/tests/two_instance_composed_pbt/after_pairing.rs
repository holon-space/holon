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
use holon_integration_tests::pbt::composed::two_instance::SutPairSides;
use holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle;
use holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on;
use holon_integration_tests::pbt::composed::two_instance_transport::TransportChoice;
use holon_integration_tests::pbt::composed::wide_e2e::WideHandle;
use holon_integration_tests::pbt::composed::wide_e2e::converge_handle;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::frontend_slice::components::HeadlessFrontendComponent;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_loro::DocScope;
use holon_pbt_core::capabilities::SutAppLifecycle;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutClockAdvance;
use holon_pbt_core::capabilities::SutFsWrites;

use super::PAIR_SETTLE;
use super::caps_two;
use super::drive_to_sync_fixpoint;
use super::duplicate_ids;
use super::layout_subtree;
use super::rt;
use super::run_production_pairing;

/// Stands for the page of the day the acting device is in.
const TODAY: &str = "@today";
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
}
use Step::*;

/// The content both devices must hold: id to parent and text.
#[derive(Default)]
struct Expected {
    pages: BTreeSet<String>,
    blocks: BTreeMap<String, (String, String)>,
    gone_ids: BTreeSet<String>,
    gone_texts: BTreeSet<String>,
}

impl Expected {
    fn delete(&mut self, id: &str) {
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
    today: &mut [String; 2],
    expected: &mut Expected,
) {
    let side = if owner {
        handle.owner()
    } else {
        handle.receiver()
    };
    let device = device(handle, owner);
    let parent_id = |parent: &str| match parent {
        TODAY => day_page(&today[usize::from(owner)]),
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
            expected
                .blocks
                .insert(page, ("block:journals".to_string(), date.clone()));
            today[usize::from(owner)] = date;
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
            if !layout.contains(id) {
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
            let shown = what.starts_with("node")
                || ids.iter().any(|id| {
                    *what == format!("row {id}")
                        || what.starts_with("file")
                            && text.contains(EntityUri::parse(id).expect("a URI").id())
                });
            if shown && what != "row block:journals" {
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
    let broken = measure(name, before, after, false);
    assert!(
        broken.is_empty(),
        "{name}: {} law(s) broken after the pairing:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

/// The laws that broke in one script; with `restart`, both devices restart at
/// its end and must hold what they held.
fn measure(name: &str, before: &[Step], after: &[Step], restart: bool) -> Vec<String> {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let broken = rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = boot_two_instances_with_an_empty_receiver_on(
            &resolver,
            &ref_state,
            TransportChoice::Iroh,
        )
        .await;
        let two = caps_two(&caps);
        let boot_day =
            holon_integration_tests::pbt::frontend_slice::components::keystone_boot_journal_date();
        let mut today = [boot_day.clone(), boot_day];
        let mut expected = Expected::default();

        let mut paired = false;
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
                Owner(edit) => write(&handle, true, edit, &mut today, &mut expected).await,
                Receiver(edit) => write(&handle, false, edit, &mut today, &mut expected).await,
                Settle | OneRound(_) if !paired => panic!("{name}: a round before the pair"),
                Settle => drive_to_sync_fixpoint(&two, &handle).await,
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
        let mut broken = judge(&handle, &expected).await;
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

/// One `edit` of a day page that both devices hold with an entry of each, then
/// a round and a restart of both. The control is the same script on a day page
/// that only the owner made, so a law that breaks there too is not caused by
/// the second node.
fn edit_of_a_doubled_day_page(name: &str, by_owner: bool, edit: Edit) {
    let mut broken = Vec::new();
    for doubled in [true, false] {
        let mut after = vec![
            Owner(Page(TRIPS, TOP, "Trips 1709")),
            Settle,
            Owner(NextDay),
        ];
        if !doubled {
            after.push(Settle);
        }
        after.extend([
            Receiver(NextDay),
            Owner(Entry(OWNER_LINE, TODAY, "coffee with Ada")),
            Receiver(Entry(RECEIVER_LINE, TODAY, "train at nine")),
            Settle,
            if by_owner {
                Owner(edit)
            } else {
                Receiver(edit)
            },
            Settle,
        ]);
        let side = if by_owner { "owner" } else { "receiver" };
        let nodes = if doubled { "doubled" } else { "single" };
        let name = format!("{name}/{side}/{nodes}");
        broken.extend(
            measure(&name, &[], &after, true)
                .into_iter()
                .map(|line| format!("{name}: {line}")),
        );
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

macro_rules! doubled_day {
    ($($name:ident: $edit:expr;)*) => {$(
        mod $name {
            use super::*;

            #[test]
            fn by_the_owner() {
                edit_of_a_doubled_day_page(stringify!($name), true, $edit);
            }

            #[test]
            fn by_the_receiver() {
                edit_of_a_doubled_day_page(stringify!($name), false, $edit);
            }
        }
    )*};
}

doubled_day! {
    doubled_day_page_deleted: Delete(TODAY);
    doubled_day_page_renamed: Text(TODAY, "Day at the lake");
    doubled_day_page_moved: Move(TODAY, TRIPS);
    doubled_day_owner_entry_deleted: Delete(OWNER_LINE);
    doubled_day_receiver_entry_deleted: Delete(RECEIVER_LINE);
    doubled_day_owner_entry_edited: Text(OWNER_LINE, "tea with Grace");
    doubled_day_receiver_entry_edited: Text(RECEIVER_LINE, "bus at ten");
}
