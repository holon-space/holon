//! One contract, three stores: the store on which the core is tested, the SQL
//! store and the Loro store get the same history and the same questions, and
//! answer alike. [`KNOWN`] lists the differences that may stay.
//!
//! Open, not decided: a page that another device puts below a deleted one.
//! [`Trouble::DeletedWithPages`] gives the test store the answer of Loro.
//!
//! Not drawn:
//! - tags of a block above that nobody can read: only a damaged row has them;
//! - the pages that Holon ships: the test store has no document for them;
//! - [`StorePort::old_lines`]: the core does not call it.

#[allow(dead_code, reason = "the tests of the core use the rest")]
mod core_world;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use core_world::calls::Call;
use core_world::calls::Reply;
use core_world::disk::Fault;
use core_world::store::Damage;
use core_world::store::SimStore;
use core_world::store::StoreState;
use core_world::store::page_tag;
use core_world::store::share_doc;
use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::SystemClock;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_file_sync_ports::sql_store::SqlStore;
use holon_loro::CONTENT_RAW;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::mergeable_child::ensure_text;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

use crate::loro_store::a_line_moves_between_two_documents::plant;
use crate::loro_store::setup::Device;
use crate::loro_store::setup::RecordingSql;
use crate::loro_store::setup::Seen;
use crate::loro_store::setup::open;
use crate::loro_store::setup::runtime;
use crate::sql_store::Db;
use crate::sql_store::open_file;
use crate::sql_store::setup;
use crate::sql_store::write_column;

// ---- the case ----

const POOL: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

/// The numbers pick from what the test store holds at that moment. No change
/// deletes a block and creates it again: the core expects [`Expect::Absent`]
/// for each block that it creates, before the first write.
///
/// [`Expect::Absent`]: holon_file_sync::store_port::Expect::Absent
#[derive(Debug, Clone)]
enum Op {
    Create {
        page: bool,
        parent: u8,
        after: u8,
    },
    CreateHeld {
        at: u8,
        parent: u8,
    },
    Text(u8, u8),
    Property(u8, u8),
    Mark(u8, bool),
    /// Writes the text that is there.
    Same(u8),
    Move {
        at: u8,
        parent: u8,
        after: u8,
    },
    Delete(u8),
}

/// What comes after the last change; then only questions follow.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Trouble {
    /// Nobody can read a property of a block.
    Damage(u8),
    /// The shared page is not loaded after a start.
    ShareNotLoaded,
    /// A second node with the id of a block.
    TwoNodes(u8),
    /// A node that has no id yet.
    NodeWithoutId,
    /// Another device deleted this block with all that is below it.
    DeletedWithPages(u8),
}

#[derive(Debug, Clone)]
struct Case {
    ops: Vec<Op>,
    /// After so many of `ops`, this page gets a document of its own.
    share: Option<(u8, u8)>,
    trouble: Option<Trouble>,
}

fn op() -> impl Strategy<Value = Op> {
    let n = any::<u8>;
    prop_oneof![
        6 => (any::<bool>(), n(), n()).prop_map(|(page, parent, after)| Op::Create { page, parent, after }),
        1 => (n(), n()).prop_map(|(at, parent)| Op::CreateHeld { at, parent }),
        2 => (n(), n()).prop_map(|(at, text)| Op::Text(at, text)),
        1 => (n(), n()).prop_map(|(at, text)| Op::Property(at, text)),
        3 => (n(), any::<bool>()).prop_map(|(at, on)| Op::Mark(at, on)),
        1 => n().prop_map(Op::Same),
        3 => (n(), n(), n()).prop_map(|(at, parent, after)| Op::Move { at, parent, after }),
        2 => n().prop_map(Op::Delete),
    ]
}

/// One test for each scene, so that no test needs a long time.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Scene {
    NoTrouble,
    AShare,
    ADamagedBlock,
    ABrokenTree,
}

fn scene_of(case: &Case) -> Scene {
    match (case.share, case.trouble) {
        (Some(_), _) => Scene::AShare,
        (None, None) => Scene::NoTrouble,
        (None, Some(Trouble::Damage(_))) => Scene::ADamagedBlock,
        (None, Some(_)) => Scene::ABrokenTree,
    }
}

fn trouble(scene: Scene) -> BoxedStrategy<Option<Trouble>> {
    let n = any::<u8>;
    match scene {
        Scene::NoTrouble => Just(None).boxed(),
        Scene::AShare => prop_oneof![
            3 => Just(None),
            3 => Just(Some(Trouble::ShareNotLoaded)),
            1 => n().prop_map(|at| Some(Trouble::Damage(at))),
            1 => n().prop_map(|at| Some(Trouble::TwoNodes(at))),
            1 => Just(Some(Trouble::NodeWithoutId)),
        ]
        .boxed(),
        Scene::ADamagedBlock => n().prop_map(|at| Some(Trouble::Damage(at))).boxed(),
        Scene::ABrokenTree => prop_oneof![
            2 => n().prop_map(|at| Some(Trouble::TwoNodes(at))),
            1 => Just(Some(Trouble::NodeWithoutId)),
            2 => n().prop_map(|at| Some(Trouble::DeletedWithPages(at))),
        ]
        .boxed(),
    }
}

fn case(scene: Scene) -> impl Strategy<Value = Case> {
    let share = match scene {
        // A larger number stands for the end, which would leave no change after
        // it.
        Scene::AShare => (0..9u8, any::<u8>()).prop_map(Some).boxed(),
        _ => Just(None).boxed(),
    };
    let ops = prop::collection::vec(op(), 1..8);
    (any::<bool>(), ops, share, trouble(scene)).prop_map(|(page_first, mut ops, share, trouble)| {
        if page_first {
            ops.insert(0, create(true, 0, 0));
        }
        Case {
            ops,
            share,
            trouble,
        }
    })
}

fn create(page: bool, parent: u8, after: u8) -> Op {
    Op::Create {
        page,
        parent,
        after,
    }
}

/// One case for each row of the table that a store can reach. The blocks are
/// `a`, `b`, ... in the order of the creates; parent 0 is the root, 1 is `a`.
fn fixed_cases() -> Vec<Case> {
    let page = |parent| create(true, parent, 0);
    let line = |parent| create(false, parent, 0);
    let plain = |ops| Case {
        ops,
        share: None,
        trouble: None,
    };
    let with = |ops, trouble| Case {
        ops,
        share: None,
        trouble: Some(trouble),
    };
    // The share comes after every change.
    let shared = |ops, at, trouble| Case {
        ops,
        share: Some((u8::MAX, at)),
        trouble,
    };
    let shared_early = |ops, after| Case {
        ops,
        share: Some((after, 0)),
        trouble: None,
    };
    let to = |at, parent| Op::Move {
        at,
        parent,
        after: 0,
    };
    vec![
        plain(vec![page(0), line(1), line(2), page(3), page(1), page(0)]),
        plain(vec![page(0), line(1), Op::Mark(0, false)]),
        plain(vec![page(0), line(1), Op::Delete(1)]),
        plain(vec![page(0), line(1), Op::Same(1)]),
        with(vec![page(0), page(1), line(2)], Trouble::Damage(0)),
        with(vec![page(0), line(1), line(1)], Trouble::Damage(1)),
        plain(vec![line(0), line(1)]),
        with(vec![line(0), line(1)], Trouble::Damage(0)),
        with(vec![line(0), line(1)], Trouble::Damage(1)),
        with(
            vec![page(0), Op::Property(0, 1), page(1)],
            Trouble::Damage(0),
        ),
        with(
            vec![page(0), page(1), line(2)],
            Trouble::DeletedWithPages(0),
        ),
        with(vec![page(0), line(1), line(2)], Trouble::TwoNodes(1)),
        with(vec![page(0), line(1)], Trouble::TwoNodes(0)),
        with(
            vec![page(0), line(1), Op::Delete(1)],
            Trouble::NodeWithoutId,
        ),
        shared(vec![page(0), page(1), page(2), line(3)], 1, None),
        plain(vec![page(0), line(1), Op::CreateHeld { at: 1, parent: 1 }]),
        shared(
            vec![page(0), page(1), line(2)],
            1,
            Some(Trouble::ShareNotLoaded),
        ),
        shared(
            vec![page(0), line(1), line(1), Op::Delete(1)],
            0,
            Some(Trouble::ShareNotLoaded),
        ),
        shared(vec![page(0), line(1)], 0, Some(Trouble::NodeWithoutId)),
        // After nine questions `ask_all` asks for the page `b` alone, a line.
        shared([vec![page(0)], vec![line(1); 7]].concat(), 0, None),
        // Over the border of a share: each is a known difference.
        shared_early(vec![page(0), create(true, 0, 1), line(2), to(1, 1)], 1),
        shared_early(vec![page(0), line(0), to(1, 1)], 1),
        shared_early(vec![page(0), page(1), page(0), to(2, 2)], 2),
        shared_early(vec![page(0), line(1), page(0), to(1, 3)], 2),
        shared_early(vec![page(0), page(1), to(1, 0)], 2),
    ]
}

// ---- one change of the history ----

fn pick<T: Clone>(from: &[T], n: u8) -> Option<T> {
    (!from.is_empty()).then(|| from[usize::from(n) % from.len()].clone())
}

/// The change with the name of its kind; `None`: nothing to do it to.
fn change_of(op: &Op, held: &StoreState) -> Option<(&'static str, StoreChange)> {
    let live: Vec<EntityUri> = held.blocks.keys().cloned().collect();
    let place = |parent: u8, after: u8, but: Option<&EntityUri>| {
        let mut parents = vec![EntityUri::no_parent()];
        parents.extend(live.iter().cloned());
        let parent = pick(&parents, parent).expect("the root is there");
        let mut afters = vec![None];
        let siblings = held.children.get(&parent).into_iter().flatten();
        afters.extend(siblings.filter(|id| Some(*id) != but).cloned().map(Some));
        Place {
            after: pick(&afters, after).expect("the first place is there"),
            parent,
        }
    };
    let text = |id: &EntityUri, place: Place, page: bool| {
        let mut block = Block::new_text(id.clone(), place.parent.clone(), format!("w{}", id.id()));
        if page {
            block.tags = holon_api::Tags::from_tag_iter([holon_api::block::PAGE_TAG.to_string()]);
        }
        BlockWrite::Create {
            block: Box::new(StoredBlock { block, place }),
            moved_from: None,
        }
    };
    let field = |id: &EntityUri, field: &str, value| BlockWrite::SetField {
        block: id.clone(),
        field: BlockWriteField::parse(field).expect("a field of the store"),
        value,
    };
    // Leaving a share is no question of this test.
    let is_shared_page =
        |id: &EntityUri| held.doc_of(id) == share_doc() && held.blocks[id].is_page();
    let of = |id: &EntityUri| held.doc_of(id);
    let (kind, doc, writes) = match op {
        Op::Create {
            page,
            parent,
            after,
        } => {
            let id = POOL
                .iter()
                .map(|id| EntityUri::block(id))
                .find(|id| !held.blocks.contains_key(id) && !held.deleted.contains_key(id))?;
            let place = place(*parent, *after, None);
            let doc = of(&place.parent);
            ("create", doc, vec![text(&id, place, *page)])
        }
        Op::CreateHeld { at, parent } => {
            let id = pick(&live, *at)?;
            let place = place(*parent, 0, Some(&id));
            // The port forbids a create of an id that another document has.
            let doc = Some(of(&place.parent)).filter(|doc| *doc == of(&id))?;
            let write = text(&id, place, false);
            ("create an id that the document has", doc, vec![write])
        }
        Op::Text(at, n) => {
            let id = pick(&live, *at)?;
            let new = Some(Value::String(format!("t{n}")));
            ("text", of(&id), vec![field(&id, "content", new)])
        }
        Op::Property(at, n) => {
            let id = pick(&live, *at)?;
            let new = Some(Value::String(format!("v{n}")));
            ("property", of(&id), vec![field(&id, "colour", new)])
        }
        Op::Mark(at, on) => {
            let id = pick(&live, *at).filter(|id| !is_shared_page(id))?;
            if held.blocks[&id].is_page() == *on {
                return None;
            }
            let new = on.then(page_tag);
            let kind = if *on { "line to page" } else { "page to line" };
            (kind, of(&id), vec![field(&id, "tags", new)])
        }
        Op::Same(at) => {
            let id = pick(&live, *at)?;
            let now = Some(Value::String(held.blocks[&id].content.clone()));
            ("the same text", of(&id), vec![field(&id, "content", now)])
        }
        Op::Move { at, parent, after } => {
            let id = pick(&live, *at).filter(|id| held.share.as_ref() != Some(id))?;
            let place = place(*parent, *after, Some(&id));
            let doc = of(&id);
            ("move", doc, vec![BlockWrite::Move { block: id, place }])
        }
        Op::Delete(at) => {
            let id = pick(&live, *at).filter(|id| !is_shared_page(id))?;
            ("delete", of(&id), vec![BlockWrite::Delete(id)])
        }
    };
    let change = StoreChange {
        doc,
        expects: Vec::new(),
        writes,
    };
    Some((kind, change))
}

// ---- the three stores ----

struct Stores {
    dir: TempDir,
    core: SimStore,
    /// It has no shares, and no second writer.
    sql: Option<(Db, Arc<SqlStore>)>,
    loro: Option<Device<Arc<LoroStore>>>,
    /// The name of the share in the Loro store.
    share: Option<String>,
    trouble: Option<Trouble>,
    /// The block of `trouble`.
    hit: Option<EntityUri>,
    /// The versions of the stores after each step.
    versions: Vec<[Option<StoreVersion>; 3]>,
    /// The number of versions from before the share.
    before_share: usize,
    /// The last number of each document.
    numbers: [BTreeMap<StoreDoc, u64>; 3],
}

const NAMES: [&str; 3] = ["test store", "SQL", "Loro"];

fn open_loro(dir: &Path) -> Device<Arc<LoroStore>> {
    std::fs::create_dir_all(dir).expect("a folder in the temp dir");
    open(
        dir,
        &Arc::new(RecordingSql::default()),
        &mut Seen::default(),
        |documents, backend, rows| {
            Arc::new(LoroStore::new(
                documents.clone(),
                backend.clone(),
                rows,
                Arc::new(SystemClock),
            ))
        },
    )
}

fn renamed(doc: &StoreDoc, share: Option<&String>) -> StoreDoc {
    match (doc, share) {
        (StoreDoc::Share(_), Some(share)) => StoreDoc::Share(share.clone()),
        _ => doc.clone(),
    }
}

/// The end of a change, without its number.
fn end_of(
    applied: Result<Result<Applied, EndNotKnown>, String>,
    doc: &StoreDoc,
    numbers: &mut BTreeMap<StoreDoc, u64>,
) -> String {
    match applied {
        Err(_) => "a panic".into(),
        Ok(Err(_)) => "EndNotKnown".into(),
        Ok(Ok(Applied::Done(ChangeNo(no)))) => {
            let last = numbers.insert(doc.clone(), no);
            let moved = last.is_none_or(|last| no > last);
            format!("Done, the number {}", if moved { "rises" } else { "stays" })
        }
        Ok(Ok(Applied::Stale(_))) => "Stale".into(),
        Ok(Ok(Applied::Never(refusal))) => {
            let refusal = format!("{refusal:?}");
            let name = refusal.split([' ', '(', '{']).next().expect("a name");
            format!("Never {name}")
        }
    }
}

async fn port_applies(
    store: Arc<dyn StorePort>,
    change: StoreChange,
) -> Result<Result<Applied, EndNotKnown>, String> {
    tokio::spawn(async move { store.apply(change).await })
        .await
        .map_err(|e| e.to_string())
}

impl Stores {
    async fn open() -> Self {
        let dir = TempDir::new().expect("a temp dir");
        let db = open_file(&dir.path().join("store.db")).await;
        setup(&db.handle).await;
        let sql = SqlStore::open(db.handle.clone(), Arc::new(SystemClock))
            .await
            .expect("the SQL store opens");
        let mut core = SimStore {
            peer: 1,
            ..SimStore::default()
        };
        core.mem.version.insert(1, 1);
        Stores {
            core,
            sql: Some((db, Arc::new(sql))),
            loro: Some(open_loro(&dir.path().join("loro"))),
            dir,
            share: None,
            trouble: None,
            hit: None,
            versions: Vec::new(),
            before_share: 0,
            numbers: Default::default(),
        }
    }

    fn loro(&self) -> &Device<Arc<LoroStore>> {
        self.loro.as_ref().expect("the Loro store is open")
    }

    /// The ends of the change.
    async fn apply(&mut self, change: &StoreChange) -> [Option<String>; 3] {
        let core = std::panic::catch_unwind(AssertUnwindSafe(|| {
            match self.core.answer(Call::Apply(change.clone()), Fault::None) {
                Reply::Apply(end) => end,
                _ => unreachable!("the answer of a change"),
            }
        }))
        .map_err(|_| "a panic".to_string());
        let core = end_of(core, &change.doc, &mut self.numbers[0]);
        let sql = match &self.sql {
            Some((_, store)) => Some(end_of(
                port_applies(store.clone(), change.clone()).await,
                &change.doc,
                &mut self.numbers[1],
            )),
            None => None,
        };
        let named = StoreChange {
            doc: renamed(&change.doc, self.share.as_ref()),
            ..change.clone()
        };
        let store = self.loro().store.clone();
        let loro = port_applies(store, named).await;
        let loro = end_of(loro, &change.doc, &mut self.numbers[2]);
        [Some(core), sql, Some(loro)]
    }

    async fn share(&mut self, page: &EntityUri) {
        self.before_share = self.versions.len();
        self.core.shares(page);
        // A share mounts the page last below the nearest page above it, or at
        // the root.
        let held = &mut self.core.mem;
        let was = held.blocks[page].parent_id.clone();
        let parent = held.page_of(&was).unwrap_or_else(EntityUri::no_parent);
        let siblings = held.children.get_mut(&was);
        let siblings = siblings.expect("the page is one of them");
        siblings.retain(|id| id != page);
        let block = held.blocks.get_mut(page).expect("a live page");
        block.parent_id = parent.clone();
        held.children.entry(parent).or_default().push(page.clone());
        self.sql = None;
        let (share, _) = self.loro().share_page(page.id()).await;
        self.share = Some(share);
    }

    /// `false`: the case has nothing that can get this trouble.
    async fn make(&mut self, trouble: Trouble) -> bool {
        let held = &self.core.mem;
        let of_global: Vec<EntityUri> = (held.blocks.keys())
            .filter(|id| held.doc_of(id) == StoreDoc::Global)
            .cloned()
            .collect();
        let hit = match trouble {
            Trouble::ShareNotLoaded | Trouble::NodeWithoutId => None,
            Trouble::Damage(at) | Trouble::TwoNodes(at) => match pick(&of_global, at) {
                Some(id) => Some(id),
                None => return false,
            },
            Trouble::DeletedWithPages(at) => {
                match pick(&of_global, at).filter(|_| self.share.is_none()) {
                    Some(id) => Some(id),
                    None => return false,
                }
            }
        };
        let id = hit.clone();
        let id = id.as_ref();
        let global = self.loro().global().await;
        let raw = |f: &dyn Fn(&loro::LoroTree, &loro::LoroDoc) -> anyhow::Result<()>| {
            global
                .with_write(WriteOrigin::BlockOps, |txn| {
                    f(&txn.doc().get_tree(TREE_NAME), txn.doc())
                })
                .expect("a raw write");
        };
        let node = |id: &EntityUri| {
            let found = global.find_by_stable_id(id.id()).expect("a look");
            found.expect("the block lives")
        };
        match trouble {
            Trouble::Damage(_) => {
                let id = id.expect("a block");
                plant(
                    &global,
                    id.id(),
                    "properties_map/colour",
                    Some("no json".into()),
                );
                self.core.damage = Some(Damage {
                    block: id.clone(),
                    lines_gone: false,
                });
                if let Some((db, _)) = &self.sql {
                    let bad = turso::Value::Text("{ no".into());
                    write_column(&db.handle, "properties", bad, id.as_str()).await;
                }
            }
            Trouble::ShareNotLoaded => {
                let Some(share) = self.share.clone() else {
                    return false;
                };
                let store = self.loro().store.clone();
                for doc in [StoreDoc::Share(share), StoreDoc::Global] {
                    store.save(&doc).await.expect("a save");
                }
                drop((global, store));
                let device = self.loro.take().expect("the Loro store is open");
                device.close_shares().await;
                device
                    .backend
                    .kill_workers()
                    .await
                    .expect("the workers end");
                drop(device);
                self.loro = Some(open_loro(&self.dir.path().join("loro")));
                let held = &mut self.core.mem;
                held.not_loaded = (held.blocks.keys())
                    .filter(|id| held.doc_of(id) == share_doc())
                    .cloned()
                    .collect();
            }
            Trouble::TwoNodes(_) => {
                let id = id.expect("a block");
                let block = &self.core.mem.blocks[id];
                let (page, first) = (block.is_page(), node(id));
                raw(&|tree, doc| {
                    let parent = tree.parent(first).expect("a live node has a parent");
                    let twin = tree.create_at(parent, 0)?;
                    holon_loro::write_stable_id(doc, twin, id.id())?;
                    let meta = tree.get_meta(twin)?;
                    ensure_text(&meta, CONTENT_RAW)?.insert(0, "wtwin")?;
                    if page {
                        meta.insert("tags", "[\"Page\"]")?;
                    }
                    Ok(())
                });
                self.core.twice = page.then(|| id.clone());
                self.sql = None;
            }
            Trouble::NodeWithoutId => {
                raw(&|tree, _| {
                    tree.create(None)?;
                    Ok(())
                });
                self.sql = None;
            }
            Trouble::DeletedWithPages(_) => {
                let id = id.expect("a block");
                let gone = node(id);
                raw(&|tree, _| Ok(tree.delete(gone)?));
                let held = &mut self.core.mem;
                let below: Vec<EntityUri> = (held.blocks.keys())
                    .filter(|b| *b == id || held.above(b).iter().any(|up| up.id == *id))
                    .cloned()
                    .collect();
                for siblings in held.children.values_mut() {
                    siblings.retain(|b| !below.contains(b));
                }
                for id in below {
                    held.children.remove(&id);
                    let block = held.blocks.remove(&id).expect("it was live");
                    let place = Place {
                        parent: block.parent_id.clone(),
                        after: None,
                    };
                    held.deleted.insert(id, StoredBlock { block, place });
                }
                self.sql = None;
            }
        }
        self.hit = hit;
        self.trouble = Some(trouble);
        true
    }

    /// `wants` with the version that each store gave itself at `known`.
    async fn ask(&mut self, wants: &Wants, known: &KnownAs) -> [Option<StoreView>; 3] {
        let of = |store: usize| Wants {
            known: match known {
                KnownAs::None => None,
                KnownAs::At(step) => self.versions[*step][store].clone(),
                KnownAs::OfAnotherStore => Some(foreign()[store].clone()),
            },
            ..wants.clone()
        };
        let mine = [of(0), of(1), of(2)];
        let made_after = matches!(known, KnownAs::At(step) if *step < self.before_share);
        self.core.new_share_away = self.trouble == Some(Trouble::ShareNotLoaded) && made_after;
        let [first, second, third] = mine;
        let core = match self.core.answer(Call::View(first), Fault::None) {
            Reply::View(seen) => seen.expect("the test store answers"),
            _ => unreachable!("the answer of a view"),
        };
        let sql = match &self.sql {
            Some((_, store)) => Some(store.view(&second).await.expect("the SQL store answers")),
            None => None,
        };
        let loro = self.loro().store.view(&third).await;
        let loro = loro.expect("the Loro store answers");
        [Some(core), sql, Some(loro)].map(|seen| seen.map(in_one_form))
    }

    async fn close(self) {
        if let Some(device) = &self.loro {
            device.close_shares().await;
            device
                .backend
                .kill_workers()
                .await
                .expect("the workers end");
        }
        if let Some((db, _)) = &self.sql {
            db.handle.shutdown().await.expect("shutdown");
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum KnownAs {
    None,
    /// The version after this step.
    At(usize),
    OfAnotherStore,
}

static FOREIGN: std::sync::OnceLock<[StoreVersion; 3]> = std::sync::OnceLock::new();

/// Called first outside of a runtime.
fn foreign() -> &'static [StoreVersion; 3] {
    FOREIGN.get_or_init(|| runtime().block_on(foreign_versions()))
}

/// Versions of a second store of each kind.
async fn foreign_versions() -> [StoreVersion; 3] {
    let mut stores = Stores::open().await;
    let (_, change) = change_of(&create(true, 0, 0), &stores.core.mem).expect("a create");
    stores.apply(&change).await;
    let wants = Wants {
        pages: vec![EntityUri::block("a")],
        ..Wants::default()
    };
    let (_, sql) = stores.sql.as_ref().expect("the SQL store is open");
    let sql = sql.view(&wants).await.expect("an answer").version;
    let loro = stores.loro().store.view(&wants).await;
    let loro = loro.expect("an answer").version;
    stores.close().await;
    [StoreVersion("77=1".into()), sql, loro]
}

// ---- the answers in one form ----

fn plain(block: &mut Block) {
    (block.created_at, block.updated_at) = (0, 0);
}

fn in_one_form(mut seen: StoreView) -> StoreView {
    let doc = |doc: &mut StoreDoc| {
        if let StoreDoc::Share(_) = doc {
            *doc = share_doc();
        }
    };
    for page in &mut seen.pages {
        match page {
            PageView::Loaded {
                doc: of,
                above,
                blocks,
                ..
            } => {
                doc(of);
                above.iter_mut().for_each(plain);
                blocks.iter_mut().for_each(|b| plain(&mut b.block));
            }
            PageView::Damaged { why, .. } => why.clear(),
            _ => {}
        }
    }
    for line in seen.lines.values_mut() {
        if let LineNow::Here(b) | LineNow::Elsewhere { block: b, .. } | LineNow::NotReachable(b) =
            line
        {
            plain(&mut b.block);
        }
    }
    seen.holds.iter_mut().for_each(|(of, _)| doc(of));
    seen
}

fn block_fields(a: &Block, b: &Block) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut other = a.clone();
    let mut look = |name, same: bool| {
        if !same {
            out.push(name);
        }
    };
    look("id", a.id == b.id);
    look("parent", a.parent_id == b.parent_id);
    look("text", a.content == b.content);
    look("tags", a.tags == b.tags);
    look("properties", a.properties == b.properties);
    (other.id, other.parent_id) = (b.id.clone(), b.parent_id.clone());
    (other.content, other.tags) = (b.content.clone(), b.tags.clone());
    other.properties = b.properties.clone();
    look("another field", other == *b);
    out
}

fn stored_fields(a: &StoredBlock, b: &StoredBlock) -> Vec<&'static str> {
    let mut out = block_fields(&a.block, &b.block);
    if a.place != b.place {
        out.push("place");
    }
    out
}

/// What differs in two lists of blocks: the blocks, or the fields of one.
fn list_fields<T>(
    a: &[T],
    b: &[T],
    fields: impl Fn(&T, &T) -> Vec<&'static str>,
) -> BTreeSet<&'static str> {
    if a.len() != b.len() {
        return BTreeSet::from(["the number of blocks"]);
    }
    a.iter().zip(b).flat_map(|(a, b)| fields(a, b)).collect()
}

fn arm_of_page(page: &PageView) -> &'static str {
    match page {
        PageView::Loaded { .. } => "Loaded",
        PageView::NotLoaded => "NotLoaded",
        PageView::OrderNotKnown => "OrderNotKnown",
        PageView::Damaged { .. } => "Damaged",
        PageView::Absent => "Absent",
    }
}

fn arm_of_line(line: &LineNow) -> &'static str {
    match line {
        LineNow::Here(_) => "Here",
        LineNow::Elsewhere { .. } => "Elsewhere",
        LineNow::Deleted => "Deleted",
        LineNow::NotHeld => "NotHeld",
        LineNow::NotReachable(_) => "NotReachable",
        LineNow::NotLoaded => "NotLoaded",
    }
}

/// The fields in which two answers with one arm differ.
fn page_fields(a: &PageView, b: &PageView) -> Vec<String> {
    let mut out = Vec::new();
    match (a, b) {
        (
            PageView::Loaded {
                doc,
                mount,
                above,
                blocks,
                below,
            },
            PageView::Loaded {
                doc: doc_b,
                mount: mount_b,
                above: above_b,
                blocks: blocks_b,
                below: below_b,
            },
        ) => {
            if doc != doc_b {
                out.push("doc".into());
            }
            if mount != mount_b {
                out.push("mount".into());
            }
            for name in list_fields(above, above_b, block_fields) {
                out.push(format!("above: {name}"));
            }
            for name in list_fields(blocks, blocks_b, stored_fields) {
                out.push(format!("blocks: {name}"));
            }
            if below != below_b {
                out.push("below".into());
            }
        }
        (PageView::Damaged { .. }, PageView::Damaged { .. }) if a != b => {
            out.push("the block with the damage".into());
        }
        _ => {}
    }
    out
}

fn line_fields(a: &LineNow, b: &LineNow) -> Vec<String> {
    let (page, a, b) = match (a, b) {
        (LineNow::Here(a), LineNow::Here(b))
        | (LineNow::NotReachable(a), LineNow::NotReachable(b)) => (None, a, b),
        (
            LineNow::Elsewhere { page, block },
            LineNow::Elsewhere {
                page: page_b,
                block: block_b,
            },
        ) => ((page != page_b).then_some("page"), block, block_b),
        _ => return Vec::new(),
    };
    let names = page.into_iter().chain(stored_fields(a, b));
    names.map(str::to_string).collect()
}

// ---- the differences ----

/// One kind of difference: the question, what it is about, and the answers in
/// the order of [`NAMES`]; `-`: this store cannot be in this state.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Kind {
    ask: &'static str,
    of: String,
    answers: [String; 3],
}

/// A difference that may stay. Each of `answers` comes in a fixed case of
/// `scene`, and each other difference is red.
struct Known {
    name: &'static str,
    reason: &'static str,
    scene: Scene,
    /// Looks at [`Kind::of`].
    about: fn(&str) -> bool,
    /// [`Kind::ask`] and [`Kind::answers`]; SQL can also be `-`.
    answers: &'static [(&'static str, [&'static str; 3])],
}

fn is_in_no_document(of: &str) -> bool {
    of.starts_with("deleted block") || of.starts_with("id that was never there")
}

const GLOBAL: &str = r#"{"Global"}"#;
const WITH_THE_SHARE: &str = r#"{"Global", "Share(\"s1\")"}"#;

const KNOWN: &[Known] = &[
    Known {
        name: "a change that changes nothing",
        reason: "the contract lets a store keep the number",
        scene: Scene::NoTrouble,
        about: |of| of.contains("nothing changes"),
        answers: &[(
            "change",
            [
                "Done, the number rises",
                "Done, the number stays",
                "Done, the number rises",
            ],
        )],
    },
    Known {
        name: "a damaged block above a page",
        reason: "the ports show it without its tags and properties, the test store shows all",
        scene: Scene::ADamagedBlock,
        about: |of| of.contains("above it: damage"),
        answers: &[
            (
                "page",
                [
                    "Loaded",
                    "Loaded, another above: tags",
                    "Loaded, another above: tags",
                ],
            ),
            (
                "page",
                [
                    "Loaded",
                    "Loaded, another above: properties",
                    "Loaded, another above: properties",
                ],
            ),
        ],
    },
    Known {
        name: "a damaged line",
        reason: "the ports cannot read it, the test store damages only the view of its page",
        scene: Scene::ADamagedBlock,
        about: |of| of.contains("itself: damage"),
        answers: &[
            ("line", ["Here", "NotLoaded", "NotLoaded"]),
            ("line", ["Elsewhere", "NotLoaded", "NotLoaded"]),
            ("line", ["NotReachable", "NotLoaded", "NotLoaded"]),
        ],
    },
    Known {
        name: "damage where no page is",
        reason: "the test store damages only the view of a page with the mark",
        scene: Scene::ADamagedBlock,
        about: |of| {
            (of.starts_with(AT_THE_ROOT) || of.starts_with(BELOW_A_BLOCK)) && of.contains("damage")
        },
        answers: &[("page", ["Loaded", "Damaged", "Damaged"])],
    },
    Known {
        name: "a page two times in one document",
        reason: "Loro shows the smallest node, the test store says that it does not know",
        scene: Scene::ABrokenTree,
        about: |of| of.starts_with("page") && of.contains("itself: two nodes"),
        answers: &[("page", ["OrderNotKnown", "-", "Loaded"])],
    },
    Known {
        name: "a node without an id",
        reason: "Loro cannot say that a block is gone while a node has no id",
        scene: Scene::ABrokenTree,
        about: |of| is_in_no_document(of) && of.contains("a node without an id"),
        answers: &[
            ("page", ["Absent", "-", "OrderNotKnown"]),
            ("line", ["Deleted", "-", "NotHeld"]),
        ],
    },
    Known {
        name: "the documents of a view beside a node without an id",
        reason: "only a page that is known to be gone brings the documents of the record",
        scene: Scene::AShare,
        about: |of| of.contains("a node without an id"),
        answers: &[("holds", [WITH_THE_SHARE, "-", GLOBAL])],
    },
    Known {
        name: "a page that is not found while a share is not loaded",
        reason: "for Loro the share can hold it",
        scene: Scene::AShare,
        about: |of| is_in_no_document(of) && of.contains("share not loaded"),
        answers: &[("page", ["Absent", "-", "NotLoaded"])],
    },
    Known {
        name: "a version that names a share that is not loaded",
        reason: "Loro cannot compare it, so the store counts as older",
        scene: Scene::AShare,
        about: |of| of.contains("share not loaded"),
        answers: &[
            ("older", ["false", "-", "true"]),
            ("holds", [WITH_THE_SHARE, "-", GLOBAL]),
            ("line", ["Deleted", "-", "NotHeld"]),
            ("line", ["NotLoaded", "-", "NotHeld"]),
        ],
    },
    Known {
        name: "the documents of a view that finds only a line of the share",
        reason: "Loro names the document that has the line, the test store only those of pages",
        scene: Scene::AShare,
        about: |of| of.starts_with("known from before the share, one page asked"),
        answers: &[("holds", [GLOBAL, "-", WITH_THE_SHARE])],
    },
    Known {
        name: "the mount of a page inside a share",
        reason: "Loro gives the mount of the share to each page in it; the core does not read it",
        scene: Scene::AShare,
        about: |of| of.contains("inside the share"),
        answers: &[("page", ["Loaded", "-", "Loaded, another mount"])],
    },
    Known {
        name: "the place of the top page of a share",
        reason: "Loro gives its place in the share, the test store that of the mount",
        scene: Scene::AShare,
        about: |of| of.contains("the top of the share"),
        answers: &[
            ("page", ["Loaded", "-", "Loaded, another blocks: parent"]),
            ("page", ["Loaded", "-", "Loaded, another blocks: place"]),
            ("line", ["Here", "-", "Here, another parent"]),
            ("line", ["Here", "-", "Here, another place"]),
            ("line", ["Elsewhere", "-", "Elsewhere, another parent"]),
            ("line", ["Elsewhere", "-", "Elsewhere, another place"]),
        ],
    },
    Known {
        name: "a move below a block of another document",
        reason: "Loro reads only the documents that the change names, so it misses the parent",
        scene: Scene::AShare,
        about: |of| of == "move, with a share, below a block of another document, nothing changes",
        answers: &[("change", ["Never AcrossDocuments", "-", "Stale"])],
    },
    Known {
        name: "a move out of a share to the top",
        reason: "Loro does it, the port says never; the core never asks for it (read, not guarded)",
        scene: Scene::AShare,
        about: |of| of == "move, with a share, out of it to the top, nothing changes",
        answers: &[(
            "change",
            ["Never AcrossDocuments", "-", "Done, the number rises"],
        )],
    },
];

/// The entry of [`KNOWN`] and its answer.
fn known_as(kind: &Kind) -> Option<(usize, usize)> {
    KNOWN.iter().enumerate().find_map(|(at, known)| {
        let fits = |(ask, answers): &(&str, [&str; 3])| {
            let same = |i: usize| kind.answers[i] == answers[i];
            *ask == kind.ask && same(0) && (same(1) || kind.answers[1] == "-") && same(2)
        };
        let answer = known.answers.iter().position(fits)?;
        (known.about)(&kind.of).then_some((at, answer))
    })
}

/// One kind for answers of different arms, and one for each field in which
/// answers of one arm differ.
fn kinds_of<T>(
    ask: &'static str,
    of: &str,
    answers: &[Option<T>; 3],
    arm: impl Fn(&T) -> String,
    fields: impl Fn(&T, &T) -> Vec<String>,
) -> Vec<Kind> {
    let first = answers[0].as_ref().expect("the test store answers");
    let arms = answers.each_ref().map(|a| a.as_ref().map(&arm));
    let differ = answers
        .each_ref()
        .map(|a| a.as_ref().map_or(Vec::new(), |a| fields(first, a)));
    let kind = |field: Option<&String>| {
        let name = |i: usize| match (&arms[i], field) {
            (None, _) => "-".to_string(),
            (Some(arm), Some(field)) if differ[i].contains(field) => {
                format!("{arm}, another {field}")
            }
            (Some(arm), _) => arm.clone(),
        };
        Kind {
            ask,
            of: of.to_string(),
            answers: [name(0), name(1), name(2)],
        }
    };
    let apart = arms
        .iter()
        .flatten()
        .any(|arm| Some(arm) != arms[0].as_ref());
    let names: BTreeSet<&String> = differ.iter().flatten().collect();
    let fields = names.into_iter().map(|field| kind(Some(field)));
    apart
        .then(|| kind(None))
        .into_iter()
        .chain(fields)
        .collect()
}

const BELOW_A_PAGE: &str = "block without the mark, a page above";
const BELOW_A_BLOCK: &str = "block without the mark, a block above and no page";
const AT_THE_ROOT: &str = "block without the mark, nothing above";

/// How the block stands in the store, in words that make a kind.
fn stands(stores: &Stores, id: &EntityUri) -> String {
    let held = &stores.core.mem;
    let mut out = String::new();
    let Some(block) = held.blocks.get(id) else {
        let gone = held.deleted.contains_key(id);
        out += if gone {
            "deleted block"
        } else {
            "id that was never there"
        };
        if gone && held.doc_of(id) == share_doc() {
            out += " of the share";
        }
        if let Some(trouble) = stores.trouble {
            out.push_str(&format!(", {}", trouble_name(trouble)));
        }
        return out;
    };
    out += match (block.is_page(), held.page_of(id)) {
        (true, _) => "page",
        (false, Some(_)) => BELOW_A_PAGE,
        (false, None) if held.above(id).is_empty() => AT_THE_ROOT,
        (false, None) => BELOW_A_BLOCK,
    };
    if held.share.as_ref() == Some(id) {
        out += ", the top of the share";
    } else if held.doc_of(id) == share_doc() {
        out += ", inside the share";
    }
    if let (Some(trouble), hit) = (stores.trouble, &stores.hit) {
        let name = trouble_name(trouble);
        let above = held.above(id);
        let beside = match hit {
            None => format!(", {name}"),
            Some(hit) if hit == id => format!(", itself: {name}"),
            Some(hit) if above.iter().any(|b| b.id == *hit) => format!(", above it: {name}"),
            Some(hit) if held.is_live(hit) && held.above(hit).iter().any(|b| b.id == *id) => {
                format!(", below it: {name}")
            }
            Some(_) => format!(", beside it: {name}"),
        };
        out.push_str(&beside);
    }
    out
}

fn trouble_name(trouble: Trouble) -> &'static str {
    match trouble {
        Trouble::Damage(_) => "damage",
        Trouble::ShareNotLoaded => "share not loaded",
        Trouble::TwoNodes(_) => "two nodes",
        Trouble::NodeWithoutId => "a node without an id",
        Trouble::DeletedWithPages(_) => "deleted with its pages",
    }
}

#[derive(Default)]
struct Found {
    count: usize,
    in_a_fixed_case: bool,
    smallest: Option<(usize, Case, String)>,
}

#[derive(Default)]
struct Sums {
    kinds: BTreeMap<Kind, Found>,
    /// In how many cases each class of input or answer came, and how often.
    classes: BTreeMap<String, (usize, usize)>,
}

fn size(case: &Case) -> usize {
    2 * case.ops.len() + usize::from(case.share.is_some()) + usize::from(case.trouble.is_some())
}

// ---- one case ----

/// Every kind of difference with one example of it.
async fn run(case: &Case, classes: &mut BTreeMap<String, usize>) -> BTreeMap<Kind, String> {
    let mut stores = Stores::open().await;
    let mut out = BTreeMap::new();
    let mut story: Vec<String> = Vec::new();
    let share_at = case
        .share
        .map(|(at, _)| usize::from(at).min(case.ops.len()));
    let mut together = true;
    ask_all(&mut stores, &story, classes, &mut out).await;
    for step in 0..=case.ops.len() {
        if let Some((_, page)) = case.share.filter(|_| share_at == Some(step)) {
            let held = &stores.core.mem;
            let mut pages: Vec<EntityUri> = held.pages();
            pages.retain(|id| held.blocks[id].is_page());
            if let Some(page) = pick(&pages, page) {
                stores.share(&page).await;
                *classes.entry("step: share a page".into()).or_default() += 1;
                story.push(format!("share {}", page.id()));
                ask_all(&mut stores, &story, classes, &mut out).await;
            }
        }
        let Some(op) = case.ops.get(step) else { break };
        let Some((name, change)) = change_of(op, &stores.core.mem) else {
            continue;
        };
        *classes.entry(format!("step: {name}")).or_default() += 1;
        story.push(format!("{name}: {}", short(&change)));
        let was = stores.core.mem.clone();
        let ends = stores.apply(&change).await;
        let held = &stores.core.mem;
        let changes = (&was.blocks, &was.children) != (&held.blocks, &held.children);
        let same = |ends: &[Option<String>; 3]| {
            let arms: BTreeSet<&str> = ends
                .iter()
                .flatten()
                .map(|end| end.split([',', ' ']).next().expect("an arm"))
                .collect();
            arms.len() == 1
        };
        together = same(&ends) && !ends.iter().flatten().any(|end| end == "a panic");
        for end in ends.iter().flatten() {
            let arm = end.split(['[', '{', ',']).next().expect("an arm");
            *classes.entry(format!("end: {arm}")).or_default() += 1;
        }
        let shares = if stores.share.is_some() {
            ", with a share"
        } else {
            ""
        };
        let over = over_the_border(&change, &was);
        let nothing = if changes { "" } else { ", nothing changes" };
        let of = format!("{name}{shares}{over}{nothing}");
        for kind in kinds_of("change", &of, &ends, String::clone, |_, _| Vec::new()) {
            out.entry(kind).or_insert_with(|| story.join("; "));
        }
        if !together {
            break;
        }
        ask_all(&mut stores, &story, classes, &mut out).await;
    }
    if let Some(trouble) = case.trouble.filter(|_| together)
        && stores.make(trouble).await
    {
        let name = trouble_name(trouble);
        *classes.entry(format!("trouble: {name}")).or_default() += 1;
        let hit = stores.hit.as_ref().map_or("", |id| id.id());
        story.push(format!("{name} {hit}"));
        ask_all(&mut stores, &story, classes, &mut out).await;
    }
    stores.close().await;
    out
}

/// How a move leaves the document of its block.
fn over_the_border(change: &StoreChange, held: &StoreState) -> &'static str {
    let to = change.writes.iter().find_map(|write| match write {
        BlockWrite::Move { place, .. } => Some(&place.parent),
        _ => None,
    });
    match to {
        Some(to) if to.is_no_parent() && change.doc == share_doc() => ", out of it to the top",
        Some(to) if held.is_live(to) && held.doc_of(to) != change.doc => {
            ", below a block of another document"
        }
        _ => "",
    }
}

fn short(change: &StoreChange) -> String {
    let place = |p: &Place| {
        let after = p.after.as_ref().map_or("first", |id| id.id());
        format!("below {} after {after}", p.parent.id())
    };
    let one = |write: &BlockWrite| match write {
        BlockWrite::Create { block, .. } => {
            let page = if block.block.is_page() { "page " } else { "" };
            format!("+{page}{} {}", block.block.id.id(), place(&block.place))
        }
        BlockWrite::SetField { block, .. } => block.id().to_string(),
        BlockWrite::Move { block, place: to } => format!("{} {}", block.id(), place(to)),
        BlockWrite::Delete(block) => format!("-{}", block.id()),
    };
    change.writes.iter().map(one).collect::<Vec<_>>().join(", ")
}

/// Puts each question of this moment to the stores.
async fn ask_all(
    stores: &mut Stores,
    story: &[String],
    classes: &mut BTreeMap<String, usize>,
    out: &mut BTreeMap<Kind, String>,
) {
    let ids: Vec<EntityUri> = POOL.iter().map(|id| EntityUri::block(id)).collect();
    let lines = |in_base| -> Vec<WantedLine> {
        let of = |line: &EntityUri| WantedLine {
            line: line.clone(),
            in_base,
        };
        ids.iter().map(of).collect()
    };
    let step = stores.versions.len();
    // The first page counts for more than the others.
    let mut turned = ids.clone();
    turned.rotate_left(step % ids.len());
    let one = vec![turned[0].clone()];
    // After trouble the stores keep the versions of before.
    let mut asks = vec![
        (turned.clone(), false, KnownAs::None),
        (Vec::new(), true, KnownAs::None),
        (turned.clone(), true, KnownAs::OfAnotherStore),
    ];
    let old = [0, stores.before_share, step / 2, step];
    let old = old.map(|at| at.saturating_sub(1));
    for at in BTreeSet::from(old).into_iter().filter(|at| *at < step) {
        asks.push((one.clone(), true, KnownAs::At(at)));
        asks.push((turned.clone(), true, KnownAs::At(at)));
        asks.push((Vec::new(), at % 2 == 0, KnownAs::At(at)));
    }
    for (pages, in_base, known) in asks {
        let wants = Wants {
            pages,
            lines: lines(in_base),
            known: None,
        };
        let seen = stores.ask(&wants, &known).await;
        compare(stores, &wants, &known, &seen, story, classes, out);
        if known == KnownAs::None && !wants.pages.is_empty() {
            let versions = seen.map(|seen| seen.map(|seen| seen.version));
            stores.versions.push(versions);
        }
    }
}

fn compare(
    stores: &Stores,
    wants: &Wants,
    known: &KnownAs,
    seen: &[Option<StoreView>; 3],
    story: &[String],
    classes: &mut BTreeMap<String, usize>,
    out: &mut BTreeMap<Kind, String>,
) {
    let known_name = match known {
        KnownAs::None => "no known",
        KnownAs::OfAnotherStore => "known of another store",
        KnownAs::At(step) if *step < stores.before_share => "known from before the share",
        KnownAs::At(_) => "known of this store",
    };
    let mut note = |kinds: Vec<Kind>, answers: String| {
        for kind in kinds {
            let example = || format!("{} | {answers}", story.join("; "));
            out.entry(kind).or_insert_with(example);
        }
    };
    for (i, page) in wants.pages.iter().enumerate() {
        let answers = seen.each_ref().map(|s| s.as_ref().map(|s| &s.pages[i]));
        for (name, answer) in NAMES.iter().zip(&answers) {
            if let Some(answer) = answer {
                let class = format!("page question: {name} {}", arm_of_page(answer));
                *classes.entry(class).or_default() += 1;
                let stands = stands(stores, page);
                if stands.starts_with("block without the mark") {
                    let stands = stands.split(", ").take(2).collect::<Vec<_>>().join(", ");
                    let class = format!("page question, {stands}: {name} {}", arm_of_page(answer));
                    *classes.entry(class).or_default() += 1;
                }
            }
        }
        let first = if i == 0 && *known != KnownAs::None {
            ", first page"
        } else {
            ""
        };
        let of = match stores.core.mem.is_live(page) {
            true => stands(stores, page),
            false => format!("{}, {known_name}{first}", stands(stores, page)),
        };
        let kind = kinds_of(
            "page",
            &of,
            &answers,
            |p| arm_of_page(p).to_string(),
            |a, b| page_fields(a, b),
        );
        note(kind, format!("page {}", page.id()));
        let both = |seen: &StoreView| {
            let lost = seen.pages[i] == PageView::Absent
                && matches!(seen.lines[page], LineNow::NotReachable(_));
            let place = if lost { "in no file" } else { "has a place" };
            place.to_string()
        };
        let answers = seen.each_ref().map(|s| s.as_ref().map(both));
        if answers.iter().flatten().any(|a| a == "in no file") {
            // Red also when the stores agree.
            let answers = answers.map(|a| a.unwrap_or("-".into()));
            let (ask, of) = ("page and line", stands(stores, page));
            note(
                vec![Kind { ask, of, answers }],
                format!("page {}", page.id()),
            );
        }
    }
    for wanted in &wants.lines {
        let line = &wanted.line;
        let answers = seen.each_ref().map(|s| s.as_ref().map(|s| &s.lines[line]));
        for (name, answer) in NAMES.iter().zip(&answers) {
            if let Some(answer) = answer {
                let class = format!("line question: {name} {}", arm_of_line(answer));
                *classes.entry(class).or_default() += 1;
            }
        }
        let asked = |id: &EntityUri| wants.pages.contains(id);
        let own_page = stores.core.mem.page_of(line).is_some_and(|p| asked(&p));
        let base = if wanted.in_base {
            "in base"
        } else {
            "not in base"
        };
        let away = stores.core.mem.not_loaded.contains(line);
        let of = match stores.core.mem.is_live(line) && !away {
            true => stands(stores, line),
            false => {
                let page = if own_page {
                    "its page asked"
                } else {
                    "its page not asked"
                };
                format!("{}, {base}, {known_name}, {page}", stands(stores, line))
            }
        };
        let kind = kinds_of(
            "line",
            &of,
            &answers,
            |l| arm_of_line(l).to_string(),
            |a, b| line_fields(a, b),
        );
        note(kind, format!("line {}", line.id()));
    }
    let pages = match wants.pages.len() {
        0 => "no page asked",
        1 => "one page asked",
        _ => "all pages asked",
    };
    let trouble = stores.trouble.map_or("no trouble", trouble_name);
    let share = if stores.share.is_some() {
        "a share"
    } else {
        "no share"
    };
    let of = format!("{known_name}, {pages}, {share}, {trouble}");
    let holds = |s: &StoreView| {
        let docs: BTreeSet<_> = s.holds.iter().map(|(doc, _)| format!("{doc:?}")).collect();
        format!("{docs:?}")
    };
    type Answer = fn(&StoreView) -> String;
    let of_view: [(&'static str, Answer); 3] = [
        ("older", |s| s.older_than_known.to_string()),
        ("has shares", |s| s.has_shares.to_string()),
        ("holds", holds),
    ];
    for (ask, answer) in of_view {
        let kinds = kinds_of(ask, &of, seen, answer, |_, _| Vec::new());
        note(kinds, format!("known {known:?}"));
    }
}

// ---- the test ----

/// `case` without one of its parts.
fn smaller(case: &Case) -> Vec<Case> {
    let mut out = Vec::new();
    for at in 0..case.ops.len() {
        let mut less = case.clone();
        less.ops.remove(at);
        out.push(less);
    }
    if case.share.is_some() {
        let mut less = case.clone();
        less.share = None;
        out.push(less);
    }
    if case.trouble.is_some() {
        let mut less = case.clone();
        less.trouble = None;
        out.push(less);
    }
    out
}

type Runs = Mutex<BTreeMap<String, Arc<BTreeMap<Kind, String>>>>;

/// The search of the smallest cases ends in time for the list.
const SEARCH: std::time::Duration = std::time::Duration::from_secs(60);

/// Takes parts out of `case` for as long as `kind` still comes.
fn smallest(
    kind: &Kind,
    (mut case, mut example): (Case, String),
    runs: &Runs,
    runtime: &tokio::runtime::Runtime,
    start: std::time::Instant,
) -> (Case, String) {
    while let Some((less, told)) = smaller(&case).into_iter().find_map(|less| {
        if start.elapsed() > SEARCH {
            return None;
        }
        let name = format!("{less:?}");
        let known = runs.lock().expect("no panic").get(&name).cloned();
        let seen = known.unwrap_or_else(|| {
            let seen = Arc::new(runtime.block_on(run(&less, &mut BTreeMap::new())));
            runs.lock().expect("no panic").insert(name, seen.clone());
            seen
        });
        seen.get(kind).cloned().map(|told| (less, told))
    }) {
        (case, example) = (less, told);
    }
    (case, example)
}

fn keep(
    sums: &mut Sums,
    case: &Case,
    is_fixed: bool,
    classes: BTreeMap<String, usize>,
    found: BTreeMap<Kind, String>,
) {
    for (class, n) in classes {
        let sum = sums.classes.entry(class).or_default();
        *sum = (sum.0 + 1, sum.1 + n);
    }
    for (kind, example) in found {
        let at = sums.kinds.entry(kind).or_default();
        at.count += 1;
        at.in_a_fixed_case |= is_fixed;
        let size = size(case);
        if at.smallest.as_ref().is_none_or(|(was, ..)| size < *was) {
            at.smallest = Some((size, case.clone(), example));
        }
    }
}

/// `RANDOM_SEED=<number>` gives the cases of that seed again, `RANDOM_SEED=new`
/// new ones; without it the seeds are fixed.
fn random_seed() -> u64 {
    match std::env::var("RANDOM_SEED").as_deref() {
        Err(_) => 1,
        Ok("new") => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
        Ok(seed) => seed
            .parse()
            .unwrap_or_else(|e| panic!("RANDOM_SEED={seed} is no number: {e}")),
    }
}

/// The three stores answer each question alike, but for [`KNOWN`]. The test
/// collects every kind of difference before it ends, each with its smallest
/// case, so that one kind hides no other one.
fn stores_answer_alike(scene: Scene) {
    const THREADS: usize = 4;
    let start = std::time::Instant::now();
    let cases = (Config::default().cases as usize).div_ceil(4);
    let seed = random_seed();
    println!("SEED {seed}: RANDOM_SEED={seed} gives these cases again");
    let mut fixed = fixed_cases();
    fixed.retain(|case| scene_of(case) == scene);
    foreign();
    let sums = Mutex::new(Sums::default());
    std::thread::scope(|s| {
        for thread in 0..THREADS {
            let (sums, fixed) = (&sums, &fixed);
            s.spawn(move || {
                let runtime = runtime();
                let mut runner = TestRunner::new(Config {
                    failure_persistence: None,
                    rng_seed: RngSeed::Fixed(seed.wrapping_add(thread as u64)),
                    ..Config::default()
                });
                for i in (0..fixed.len() + cases).filter(|i| i % THREADS == thread) {
                    let case = fixed.get(i).cloned().unwrap_or_else(|| {
                        let drawn = case(scene).new_tree(&mut runner);
                        drawn.expect("a case").current()
                    });
                    let mut classes = BTreeMap::new();
                    let found = runtime.block_on(run(&case, &mut classes));
                    let mut sums = sums.lock().expect("no panic");
                    keep(&mut sums, &case, i < fixed.len(), classes, found);
                }
            });
        }
    });
    let mut sums = sums.into_inner().expect("no thread of the test panics");
    for (class, (cases, n)) in &sums.classes {
        println!("CLASS {scene:?} | {class} | cases {cases} | times {n}");
    }
    println!("DRAWN {scene:?} after {:?}", start.elapsed());
    let drawn = std::time::Instant::now();
    let runs = Runs::default();
    let new = sums
        .kinds
        .iter_mut()
        .filter(|(kind, _)| known_as(kind).is_none());
    let work: Mutex<Vec<(&Kind, &mut Found)>> = Mutex::new(new.collect());
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            s.spawn(|| {
                let runtime = runtime();
                loop {
                    let next = work.lock().expect("no panic").pop();
                    let Some((kind, found)) = next else { break };
                    let (_, case, example) = found.smallest.take().expect("a case");
                    let (case, example) = smallest(kind, (case, example), &runs, &runtime, drawn);
                    found.smallest = Some((size(&case), case, example));
                }
            });
        }
    });
    drop(work);
    let mut red = Vec::new();
    for (kind, found) in &sums.kinds {
        let (_, case, example) = found.smallest.as_ref().expect("a case");
        let known = known_as(kind).map(|(at, _)| &KNOWN[at]);
        let may = known.map_or("NEW".into(), |k| format!("{}: {}", k.name, k.reason));
        let answers = NAMES.iter().zip(&kind.answers);
        let answers: Vec<_> = answers.map(|(name, a)| format!("{name}: {a}")).collect();
        let line = format!(
            "DIFFERENCE [{may}] {} | {} | {} | cases {} | smallest: {example} | {case:?}",
            kind.ask,
            kind.of,
            answers.join(" / "),
            found.count
        );
        println!("{line}");
        if known.is_none() {
            red.push(line);
        }
    }
    let fixed_kinds = sums.kinds.iter().filter(|(_, found)| found.in_a_fixed_case);
    let used: BTreeSet<_> = fixed_kinds.filter_map(|(kind, _)| known_as(kind)).collect();
    for (at, known) in KNOWN.iter().enumerate().filter(|(_, k)| k.scene == scene) {
        for (i, answer) in known.answers.iter().enumerate() {
            if !used.contains(&(at, i)) {
                let line = format!("NEVER CAME {}: {answer:?}", known.name);
                println!("{line}");
                red.push(line);
            }
        }
    }
    println!(
        "THREE STORES {scene:?}: {cases} drawn cases, {} fixed, {} kinds of difference, {} red, {:?}",
        fixed.len(),
        sums.kinds.len(),
        red.len(),
        start.elapsed()
    );
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}

#[test]
fn stores_without_trouble_answer_alike() {
    stores_answer_alike(Scene::NoTrouble);
}

#[test]
fn stores_with_a_share_answer_alike() {
    stores_answer_alike(Scene::AShare);
}

#[test]
fn stores_with_a_damaged_block_answer_alike() {
    stores_answer_alike(Scene::ADamagedBlock);
}

#[test]
fn stores_with_a_broken_tree_answer_alike() {
    stores_answer_alike(Scene::ABrokenTree);
}
