//! The port says only what the store holds. A change lands whole, after a
//! second writer, or not at all; a saved change survives the end of the
//! process; a view reads its page, not the document; and each doubt is "not
//! known", never `Absent` or `Deleted`. The oracle is what the test wrote.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use holon_api::BlockWriteField;
use holon_api::Clock;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::SystemClock;
use holon_api::TestClock;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_file_sync_ports::loro_store::lost_parent;
use holon_loro::CONTENT_RAW;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::mergeable_child::ensure_text;
use loro::LoroDoc;
use loro::LoroList;
use loro::LoroMap;
use loro::LoroText;
use loro::LoroTree;
use loro::LoroValue;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Seen;
use super::setup::count;
use super::setup::counts;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;
use crate::setup::copy_dir;

// ---- the oracle: what the test wrote ----

#[derive(Clone, Debug, PartialEq)]
struct Model {
    /// The children of each block in order; "" holds the top pages.
    kids: BTreeMap<String, Vec<String>>,
    text: BTreeMap<String, String>,
    folded: BTreeSet<String>,
    /// Every page in the order of its seed, also those below a line.
    pages: Vec<String>,
}

/// A block as a page shows it: id, parent, text, folded.
type Row = (String, String, String, bool);

/// A page directly below a block: page, parent, the neighbour before.
type Below = (String, String, Option<String>);

/// A page below a line of the model: which line, whether a new line comes
/// between, whether a second page joins it.
#[derive(Clone, Copy, Debug)]
struct PageSpec {
    pick: usize,
    deep: bool,
    twin: bool,
}

impl Model {
    fn new(pages: &[usize]) -> Self {
        let mut m = Model {
            kids: BTreeMap::new(),
            text: BTreeMap::new(),
            folded: BTreeSet::new(),
            pages: Vec::new(),
        };
        for (p, lines) in pages.iter().enumerate() {
            m.add_page(&format!("p{p}"), "", *lines);
        }
        m
    }

    fn add_page(&mut self, page: &str, parent: &str, lines: usize) {
        self.insert(page, parent, usize::MAX);
        self.pages.push(page.to_string());
        for l in 0..lines {
            let name = page.strip_prefix('p').unwrap_or(page);
            self.insert(&format!("l{name}x{l}"), page, usize::MAX);
        }
    }

    /// Pages below lines. A new line goes first among its siblings and a page
    /// last, so that the seed, which appends, keeps the order.
    fn with_pages_below(mut self, specs: &[PageSpec]) -> Self {
        for (i, spec) in specs.iter().enumerate() {
            let lines = self.lines();
            let mut parent = lines[spec.pick % lines.len()].clone();
            if spec.deep {
                let line = format!("d{i}");
                self.insert(&line, &parent, 0);
                parent = line;
                count("page below: two lines deep".into());
            }
            self.add_page(&format!("q{i}"), &parent, 1);
            if spec.twin {
                self.add_page(&format!("q{i}t"), &parent, 1);
                count("page below: two below one line".into());
            }
        }
        self
    }

    fn seed(&self) -> Vec<(String, Option<String>, String, bool)> {
        let mut out = Vec::new();
        for page in self.pages() {
            let parent = self.parent(&page);
            out.push((
                page.clone(),
                (!parent.is_empty()).then_some(parent),
                self.text[&page].clone(),
                true,
            ));
            for row in self.rows(&page).into_iter().skip(1) {
                out.push((
                    row.0,
                    Some(EntityUri::parse(&row.1).unwrap().id().to_string()),
                    row.2,
                    false,
                ));
            }
        }
        out
    }

    fn pages(&self) -> Vec<String> {
        self.pages
            .iter()
            .filter(|p| self.text.contains_key(*p))
            .cloned()
            .collect()
    }

    fn is_page(&self, id: &str) -> bool {
        self.pages.iter().any(|p| p == id)
    }

    fn lines(&self) -> Vec<String> {
        self.text
            .keys()
            .filter(|id| !self.is_page(id))
            .cloned()
            .collect()
    }

    fn parent(&self, id: &str) -> String {
        self.kids
            .iter()
            .find(|(_, k)| k.iter().any(|c| c == id))
            .map(|(p, _)| p.clone())
            .unwrap_or_else(|| panic!("{id} has no parent"))
    }

    fn page_of(&self, id: &str) -> String {
        if self.is_page(id) {
            id.to_string()
        } else {
            self.page_of(&self.parent(id))
        }
    }

    fn insert(&mut self, id: &str, parent: &str, at: usize) {
        let kids = self.kids.entry(parent.to_string()).or_default();
        kids.insert(at.min(kids.len()), id.to_string());
        self.text.insert(id.to_string(), format!("w{id}"));
    }

    fn remove(&mut self, id: &str) {
        let parent = self.parent(id);
        self.kids.get_mut(&parent).unwrap().retain(|c| c != id);
        let mut stack = vec![id.to_string()];
        while let Some(at) = stack.pop() {
            self.text.remove(&at);
            stack.extend(self.kids.remove(&at).unwrap_or_default());
        }
    }

    fn move_to(&mut self, id: &str, parent: &str, at: usize) {
        let old = self.parent(id);
        self.kids.get_mut(&old).unwrap().retain(|c| c != id);
        self.kids
            .entry(parent.to_string())
            .or_default()
            .insert(at, id.to_string());
    }

    /// `id` and every block below it, pages and their blocks too.
    fn all_below(&self, id: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut stack = vec![id.to_string()];
        while let Some(at) = stack.pop() {
            stack.extend(self.kids.get(&at).cloned().unwrap_or_default());
            out.insert(at);
        }
        out
    }

    /// `id` and every block below it in document order, without the pages
    /// below them; and those pages.
    fn walk(&self, id: &str) -> (Vec<Row>, Vec<Below>) {
        fn visit(m: &Model, at: &str, parent: String, rows: &mut Vec<Row>, below: &mut Vec<Below>) {
            rows.push((
                at.to_string(),
                parent,
                m.text[at].clone(),
                m.folded.contains(at),
            ));
            let kids = m.kids.get(at).cloned().unwrap_or_default();
            for (i, kid) in kids.iter().enumerate() {
                if m.is_page(kid) {
                    let after = i.checked_sub(1).map(|j| kids[j].clone());
                    below.push((kid.clone(), at.to_string(), after));
                } else {
                    visit(m, kid, uri(at).to_string(), rows, below);
                }
            }
        }
        let parent = match self.parent(id) {
            p if p.is_empty() => EntityUri::no_parent().to_string(),
            p => uri(&p).to_string(),
        };
        let (mut rows, mut below) = (Vec::new(), Vec::new());
        visit(self, id, parent, &mut rows, &mut below);
        (rows, below)
    }

    fn rows(&self, id: &str) -> Vec<Row> {
        self.walk(id).0
    }

    /// The pages below `id` as [`Expect::Subtree`] and a page view name them.
    fn below(&self, id: &str) -> Vec<PageBelow> {
        self.walk(id)
            .1
            .into_iter()
            .map(|(page, parent, after)| PageBelow {
                page: uri(&page),
                place: Place {
                    parent: uri(&parent),
                    after: after.map(|a| uri(&a)),
                },
            })
            .collect()
    }
}

fn rows_of(view: &PageView) -> Vec<Row> {
    let PageView::Loaded { blocks, .. } = view else {
        panic!("the page is not loaded: {view:?}");
    };
    blocks
        .iter()
        .map(|b| {
            assert_eq!(b.block.parent_id, b.place.parent, "{}", b.block.id);
            (
                b.block.id.id().to_string(),
                b.place.parent.to_string(),
                b.block.content.clone(),
                b.block.collapsed,
            )
        })
        .collect()
}

// ---- one device with the plain port ----

fn open_store(dir: &Path) -> Device<LoroStore> {
    open_store_at(dir, Arc::new(SystemClock))
}

fn open_store_at(dir: &Path, clock: Arc<dyn Clock>) -> Device<LoroStore> {
    open(
        dir,
        &Arc::new(RecordingSql::default()),
        &mut Seen::default(),
        |documents, backend, rows| LoroStore::new(documents.clone(), backend.clone(), rows, clock),
    )
}

/// Drop everything as a killed process does, and open the store again from
/// the temp dir only.
async fn restart(device: Device<LoroStore>, dir: &Path) -> Device<LoroStore> {
    restart_at(device, dir, Arc::new(SystemClock)).await
}

async fn restart_at(
    device: Device<LoroStore>,
    dir: &Path,
    clock: Arc<dyn Clock>,
) -> Device<LoroStore> {
    device.close_shares().await;
    device.backend.kill_workers().await.unwrap();
    drop(device);
    open_store_at(dir, clock)
}

async fn view(
    device: &Device<LoroStore>,
    pages: &[String],
    lines: &[&str],
    known: Option<StoreVersion>,
) -> StoreView {
    device
        .store
        .view(&Wants {
            pages: pages.iter().map(|p| uri(p)).collect(),
            lines: lines
                .iter()
                .map(|l| WantedLine {
                    line: uri(l),
                    in_base: true,
                })
                .collect(),
            known,
        })
        .await
        .unwrap()
}

/// Creates the line `id` as the first of `page`, and expects nothing.
async fn create(device: &Device<LoroStore>, id: &str, page: &str) -> Applied {
    create_in(device, StoreDoc::Global, id, page).await
}

async fn create_in(device: &Device<LoroStore>, doc: StoreDoc, id: &str, page: &str) -> Applied {
    let create = BlockWrite::Create {
        block: Box::new(StoredBlock {
            block: Block::new_text(uri(id), uri(page), "wcopy"),
            place: Place {
                parent: uri(page),
                after: None,
            },
        }),
        moved_from: None,
    };
    device
        .store
        .apply(StoreChange {
            doc,
            expects: vec![],
            writes: vec![create],
        })
        .await
        .unwrap()
}

async fn check(device: &Device<LoroStore>, model: &Model) {
    let pages = model.pages();
    let seen = view(device, &pages, &[], None).await;
    for (page, now) in pages.iter().zip(&seen.pages) {
        assert_eq!(rows_of(now), model.rows(page), "page {page}");
        let PageView::Loaded { below, .. } = now else {
            unreachable!("rows_of took it")
        };
        assert_eq!(*below, model.below(page), "the pages below page {page}");
    }
    // A record can name the version of each view, also of one without its page,
    // and the store is asked for it without a page.
    for wanted in [vec![], vec!["nowhere".to_string()], pages] {
        let now = view(device, &wanted, &[], None).await;
        assert_eq!(now.version, seen.version, "the version beside {wanted:?}");
        assert_eq!(now.holds, seen.holds, "the documents beside {wanted:?}");
        let again = view(device, &wanted, &[], Some(now.version)).await;
        assert!(
            !again.older_than_known,
            "the store has the version of {wanted:?}"
        );
    }
}

/// A raw write of a second writer into the global document, in one commit.
fn raw(
    global: &LoroDocument,
    f: impl FnOnce(&LoroDoc, &LoroTree, &dyn Fn(&str) -> loro::TreeID) -> anyhow::Result<()>,
) {
    global
        .with_write(WriteOrigin::BlockOps, |txn| {
            let doc = txn.doc();
            let tree = doc.get_tree(TREE_NAME);
            let node = |id: &str| {
                global
                    .find_by_stable_id(id)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{id} is live"))
            };
            f(doc, &tree, &node)
        })
        .unwrap();
}

fn raw_node(
    doc: &LoroDoc,
    tree: &LoroTree,
    parent: loro::TreeID,
    at: usize,
    id: &str,
) -> anyhow::Result<()> {
    let node = tree.create_at(parent, at)?;
    holon_loro::write_stable_id(doc, node, id)?;
    ensure_text(&tree.get_meta(node)?, CONTENT_RAW)?.insert(0, &format!("w{id}"))?;
    Ok(())
}

fn len_ops(global: &LoroDocument) -> u64 {
    global.with_read(|d| Ok(d.len_ops() as u64)).unwrap()
}

// ---- a change lands whole, after a second writer, or not at all ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Edit,
    /// Folds or unfolds; the expected value is `false` half of the time.
    Fold,
    Move,
    Create,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beside {
    Nothing,
    /// The second writer changes the value that the main write expects.
    ChangesTheExpected,
    /// The second writer deletes the page that a move goes to; no expected
    /// value names it.
    DeletesTheTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Saved,
    RestartBeforeSave,
    RestartAfterSave,
}

#[derive(Clone, Debug)]
struct Step {
    kind: Kind,
    pick: usize,
    to: usize,
    beside: Beside,
    end: End,
}

fn step() -> impl Strategy<Value = Step> {
    let kind = prop_oneof![
        1 => Just(Kind::Edit),
        2 => Just(Kind::Fold),
        1 => Just(Kind::Move),
        1 => Just(Kind::Create),
        2 => Just(Kind::Delete)
    ];
    let beside = prop_oneof![
        2 => Just(Beside::Nothing),
        2 => Just(Beside::ChangesTheExpected),
        1 => Just(Beside::DeletesTheTarget),
    ];
    let end = prop_oneof![
        Just(End::Saved),
        Just(End::RestartBeforeSave),
        Just(End::RestartAfterSave)
    ];
    (kind, any::<usize>(), any::<usize>(), beside, end).prop_map(|(kind, pick, to, beside, end)| {
        Step {
            kind,
            pick,
            to,
            beside,
            end,
        }
    })
}

type Times = BTreeMap<EntityUri, (i64, i64)>;

/// When each block on the pages was made and last changed.
fn times_of(seen: &StoreView) -> Times {
    let mut times = Times::new();
    for page in &seen.pages {
        let PageView::Loaded { blocks, .. } = page else {
            panic!("a page is not loaded: {page:?}");
        };
        let of = |b: &StoredBlock| (b.block.id.clone(), (b.block.created_at, b.block.updated_at));
        times.extend(blocks.iter().map(of));
    }
    times
}

fn check_times(before: &Times, after: &Times, named: &BTreeSet<EntityUri>, now: i64) {
    for (id, (made, changed)) in after {
        let Some(was) = before.get(id) else {
            continue;
        };
        assert_eq!(*made, was.0, "{id} was made at another time");
        if named.contains(id) {
            assert_eq!(*changed, now, "{id} changed and has another time");
            count("times: a changed line has the time of its change".into());
        } else {
            assert_eq!(*changed, was.1, "{id} did not change and has another time");
            count("times: another line keeps its time".into());
        }
    }
}

async fn run_steps(pages: Vec<usize>, below: Vec<PageSpec>, steps: Vec<Step>) {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new(1_000));
    let mut device = open_store_at(dir.path(), clock.clone());
    let mut model = Model::new(&pages).with_pages_below(&below);
    seed(&*device.global().await, &model.seed());
    device.store.save(&StoreDoc::Global).await.unwrap();
    for (k, step) in steps.into_iter().enumerate() {
        let lines = model.lines();
        if lines.len() < 2 {
            count("step: fewer than two lines".into());
            continue;
        }
        // Most folds go to a folded line, so that a fold also expects `true`,
        // and most deletes to a line with a page below.
        let aimed = match step.kind {
            Kind::Fold => model.folded.iter().find(|f| lines.contains(f)),
            Kind::Delete => lines.iter().find(|l| !model.below(l).is_empty()),
            _ => None,
        };
        let target = match aimed {
            Some(line) if step.pick % 8 != 0 => line.clone(),
            _ => lines[step.pick % lines.len()].clone(),
        };
        let touch = lines[(step.pick + 1) % lines.len()].clone();
        if model.all_below(&target).contains(&touch) {
            count("step: the touched line is below the target".into());
            continue;
        }
        let all = model.pages();
        let to = all[step.to % all.len()].clone();
        if step.kind == Kind::Move && model.all_below(&target).contains(&to) {
            count("step: the target page is below the moved line".into());
            continue;
        }
        let seen = view(&device, &all, &[], None).await;
        let stored = |id: &str| -> StoredBlock {
            seen.pages
                .iter()
                .flat_map(|p| match p {
                    PageView::Loaded { blocks, .. } => blocks.clone(),
                    other => panic!("a page is not loaded: {other:?}"),
                })
                .find(|b| b.block.id == uri(id))
                .unwrap_or_else(|| panic!("{id} is in the view"))
        };
        let text = |s: String| Some(Value::String(s));
        let field = |id: &str, now: &str, new: String| {
            (
                (
                    StoreDoc::Global,
                    Expect::Field {
                        block: uri(id),
                        field: BlockWriteField::Content,
                        value: text(now.to_string()),
                    },
                ),
                BlockWrite::SetField {
                    block: uri(id),
                    field: BlockWriteField::Content,
                    value: text(new),
                },
            )
        };
        // Now and then the same text again.
        let again = step.pick % 4 == 0;
        let touched = match again {
            true => model.text[&touch].clone(),
            false => format!("wt{k}"),
        };
        let (touch_expect, touch_write) = field(&touch, &model.text[&touch], touched.clone());
        let new = format!("n{k}");
        let mut moved_away = Vec::new();
        let (expect, writes) = match step.kind {
            Kind::Edit => {
                let (expect, write) = field(&target, &model.text[&target], format!("we{k}"));
                (expect, vec![write])
            }
            Kind::Fold => {
                let folded = model.folded.contains(&target);
                count(format!("fold: expects {folded}"));
                (
                    (
                        StoreDoc::Global,
                        Expect::Field {
                            block: uri(&target),
                            field: BlockWriteField::Collapsed,
                            value: Some(Value::Boolean(folded)),
                        },
                    ),
                    vec![BlockWrite::SetField {
                        block: uri(&target),
                        field: BlockWriteField::Collapsed,
                        value: Some(Value::Boolean(!folded)),
                    }],
                )
            }
            Kind::Move => (
                (
                    StoreDoc::Global,
                    Expect::Place {
                        block: uri(&target),
                        place: stored(&target).place,
                    },
                ),
                vec![BlockWrite::Move {
                    block: uri(&target),
                    place: Place {
                        parent: uri(&to),
                        after: None,
                    },
                }],
            ),
            Kind::Create => (
                (StoreDoc::Global, Expect::Absent(uri(&new))),
                vec![BlockWrite::Create {
                    block: Box::new(StoredBlock {
                        block: Block::new_text(uri(&new), uri(&target), format!("w{new}")),
                        place: Place {
                            parent: uri(&target),
                            after: None,
                        },
                    }),
                    moved_from: None,
                }],
            ),
            Kind::Delete => {
                let blocks = model.rows(&target).iter().map(|r| stored(&r.0)).collect();
                let pages = model.below(&target);
                let mut writes = Vec::new();
                // Half of the time the pages below go to the place of the line.
                if !pages.is_empty() && step.to % 2 == 0 {
                    let mut after = stored(&target).place.after;
                    for p in &pages {
                        writes.push(BlockWrite::Move {
                            block: p.page.clone(),
                            place: Place {
                                parent: stored(&target).place.parent,
                                after: after.replace(p.page.clone()),
                            },
                        });
                        moved_away.push(p.page.id().to_string());
                    }
                }
                writes.push(BlockWrite::Delete(uri(&target)));
                (
                    (StoreDoc::Global, Expect::Subtree { blocks, pages }),
                    writes,
                )
            }
        };
        let pages_below = model.below(&target);
        let mut all_writes = vec![touch_write];
        all_writes.extend(writes);
        let change = StoreChange {
            doc: StoreDoc::Global,
            expects: vec![touch_expect, expect],
            writes: all_writes,
        };

        let global = device.global().await;
        let beside = match (step.beside, step.kind) {
            (Beside::DeletesTheTarget, Kind::Move) if !model.all_below(&to).contains(&touch) => {
                Beside::DeletesTheTarget
            }
            (Beside::DeletesTheTarget, _) | (Beside::ChangesTheExpected, Kind::Fold) => {
                Beside::Nothing
            }
            (b, _) => b,
        };
        let saved = model.clone();
        match (beside, step.kind) {
            (Beside::Nothing, _) => {}
            (Beside::DeletesTheTarget, _) => {
                raw(&global, |_, tree, node| Ok(tree.delete(node(&to))?));
                model.remove(&to);
            }
            (Beside::ChangesTheExpected, Kind::Fold) => unreachable!("a fold has no second writer"),
            (Beside::ChangesTheExpected, Kind::Edit) => {
                raw(&global, |_, tree, node| {
                    Ok(ensure_text(&tree.get_meta(node(&target))?, CONTENT_RAW)?
                        .insert(0, "ws ")?)
                });
                let t = model.text.get_mut(&target).unwrap();
                *t = format!("ws {t}");
            }
            (Beside::ChangesTheExpected, Kind::Move) => {
                let parent = model.parent(&target);
                let at = model.kids[&parent]
                    .iter()
                    .position(|c| *c == target)
                    .unwrap();
                let id = format!("s{k}");
                raw(&global, |doc, tree, node| {
                    raw_node(doc, tree, node(&parent), at, &id)
                });
                model.insert(&id, &parent, at);
            }
            (Beside::ChangesTheExpected, Kind::Create) => {
                let page = model.page_of(&target);
                raw(&global, |doc, tree, node| {
                    raw_node(doc, tree, node(&page), 0, &new)
                });
                model.insert(&new, &page, 0);
            }
            (Beside::ChangesTheExpected, Kind::Delete) => {
                let id = format!("s{k}");
                raw(&global, |doc, tree, node| {
                    raw_node(doc, tree, node(&target), 0, &id)
                });
                model.insert(&id, &target, 0);
            }
        }
        let before = model.clone();

        let stays = step.kind == Kind::Move
            && stored(&target).place
                == Place {
                    parent: uri(&to),
                    after: None,
                };
        let mut named: BTreeSet<EntityUri> = (change.writes.iter())
            .filter_map(|w| match w {
                BlockWrite::SetField { block, .. } | BlockWrite::Move { block, .. } => {
                    Some(block.clone())
                }
                BlockWrite::Create { .. } | BlockWrite::Delete(_) => None,
            })
            .collect();
        if again {
            named.remove(&uri(&touch));
            count("times: the same text again".into());
        }
        if stays {
            named.remove(&uri(&target));
        }
        let now = clock.advance(1);
        let applied = device.store.apply(change).await.unwrap();
        match (&applied, beside) {
            (Applied::Done(n), Beside::Nothing) => {
                let after = times_of(&view(&device, &all, &[], None).await);
                check_times(&times_of(&seen), &after, &named, now);
                assert_eq!(n.0, len_ops(&global), "the number of the own change");
                model.text.insert(touch.clone(), touched.clone());
                match step.kind {
                    Kind::Edit => drop(model.text.insert(target.clone(), format!("we{k}"))),
                    Kind::Fold => {
                        if !model.folded.remove(&target) {
                            model.folded.insert(target.clone());
                        }
                    }
                    Kind::Move => model.move_to(&target, &to, 0),
                    Kind::Create => model.insert(&new, &target, 0),
                    Kind::Delete => {
                        assert_eq!(
                            moved_away.len(),
                            pages_below.len(),
                            "a delete with a page below that stays landed"
                        );
                        let parent = model.parent(&target);
                        for page in &moved_away {
                            let at = model.kids[&parent]
                                .iter()
                                .position(|c| *c == target)
                                .unwrap();
                            model.move_to(page, &parent, at);
                        }
                        if !moved_away.is_empty() {
                            count("Delete with a page below: moved away, done".into());
                        }
                        model.remove(&target);
                    }
                }
            }
            (Applied::Never(StoreRefusal::PageBelow { deleted, page }), Beside::Nothing) => {
                assert_eq!(step.kind, Kind::Delete, "{applied:?}");
                assert!(
                    moved_away.is_empty(),
                    "the pages were moved away: {applied:?}"
                );
                assert_eq!(*deleted, uri(&target));
                assert!(
                    pages_below.iter().any(|p| p.page == *page),
                    "{page} is not below {target}"
                );
                count("Delete with a page below: refused".into());
            }
            (Applied::Stale(ids), Beside::ChangesTheExpected | Beside::DeletesTheTarget) => {
                assert!(!ids.is_empty(), "Stale names a block");
            }
            (other, _) => panic!("{:?} beside {beside:?}: {other:?}", step.kind),
        }
        count(format!(
            "{:?} beside {beside:?}: {}",
            step.kind,
            match applied {
                Applied::Done(_) => "done",
                Applied::Stale(_) => "stale",
                Applied::Never(_) => "never",
            }
        ));
        check(&device, &model).await;
        drop(global);

        device = match step.end {
            End::Saved => {
                device.store.save(&StoreDoc::Global).await.unwrap();
                device
            }
            End::RestartAfterSave => {
                let no = device.store.save(&StoreDoc::Global).await.unwrap();
                let device = restart_at(device, dir.path(), clock.clone()).await;
                assert!(
                    no.0 <= len_ops(&*device.global().await),
                    "the saved change is on the disk"
                );
                check(&device, &model).await;
                count("end: restart after the save".into());
                device
            }
            End::RestartBeforeSave => {
                let device = restart_at(device, dir.path(), clock.clone()).await;
                let pages = saved.pages();
                let now = view(&device, &pages, &[], None).await;
                let holds = |m: &Model| {
                    pages.iter().zip(&now.pages).all(|(p, v)| match v {
                        PageView::Absent => !m.pages().contains(p),
                        v => m.pages().contains(p) && rows_of(v) == m.rows(p),
                    })
                };
                let (name, found) = [
                    ("before the second writer", &saved),
                    ("before the change", &before),
                    ("after the change", &model),
                ]
                .into_iter()
                .find(|(_, m)| holds(m))
                .unwrap_or_else(|| {
                    panic!("after a restart before the save the store holds a state that nobody wrote: {now:?}")
                });
                count(format!(
                    "end: restart before the save found the state {name}"
                ));
                model = found.clone();
                device
            }
        };
    }
}

/// Each class that the test must show, as a fixed case: the pages, the pages
/// below lines, the steps.
fn fixed_cases() -> Vec<(Vec<usize>, Vec<PageSpec>, Vec<Step>)> {
    let step = |kind, to, beside, end| Step {
        kind,
        pick: 1,
        to,
        beside,
        end,
    };
    let pages = vec![3, 2];
    let below = |pick, deep| PageSpec {
        pick,
        deep,
        twin: true,
    };
    let mut out = Vec::new();
    for kind in [Kind::Edit, Kind::Move, Kind::Create, Kind::Delete] {
        for beside in [Beside::Nothing, Beside::ChangesTheExpected] {
            let one = step(kind, 1, beside, End::RestartAfterSave);
            out.push((pages.clone(), vec![], vec![one]));
        }
    }
    let deleted = step(Kind::Move, 1, Beside::DeletesTheTarget, End::Saved);
    out.push((pages.clone(), vec![], vec![deleted]));
    let fold = step(Kind::Fold, 1, Beside::Nothing, End::Saved);
    out.push((pages.clone(), vec![], vec![fold.clone(), fold]));
    let stays = step(Kind::Delete, 1, Beside::Nothing, End::Saved);
    out.push((pages.clone(), vec![below(0, true)], vec![stays]));
    let away = step(Kind::Delete, 0, Beside::Nothing, End::Saved);
    let three = vec![below(0, false), below(1, false), below(3, false)];
    out.push((pages, three, vec![away.clone(), away.clone(), away]));
    out
}

#[test]
fn a_change_lands_whole_or_not_at_all() {
    let rt = runtime();
    for (pages, below, steps) in fixed_cases() {
        rt.block_on(run_steps(pages, below, steps));
    }
    let mut runner = TestRunner::new(Config {
        cases: 48,
        failure_persistence: None,
        ..Config::default()
    });
    let spec = (any::<usize>(), any::<bool>(), any::<bool>())
        .prop_map(|(pick, deep, twin)| PageSpec { pick, deep, twin });
    let draw = (
        prop::collection::vec(1usize..4, 2..4),
        prop::collection::vec(spec, 0..3),
        prop::collection::vec(step(), 2..7),
    );
    runner
        .run(&draw, |(pages, below, steps)| {
            rt.block_on(run_steps(pages, below, steps));
            Ok(())
        })
        .unwrap();
    let counts = counts().lock().unwrap().clone();
    println!("counts: {counts:#?}");
    for kind in ["Edit", "Move", "Create", "Delete"] {
        for (beside, end) in [("Nothing", "done"), ("ChangesTheExpected", "stale")] {
            let key = format!("{kind} beside {beside}: {end}");
            assert!(
                counts.get(&key).copied().unwrap_or(0) > 0,
                "no case for {key}"
            );
        }
    }
    for key in [
        "Fold beside Nothing: done",
        "fold: expects false",
        "fold: expects true",
        "Move beside DeletesTheTarget: stale",
        "end: restart after the save",
        "page below: two lines deep",
        "page below: two below one line",
        "Delete with a page below: refused",
        "times: a changed line has the time of its change",
        "times: another line keeps its time",
        "times: the same text again",
    ] {
        assert!(
            counts.get(key).copied().unwrap_or(0) > 0,
            "no case for {key}"
        );
    }
    let moved_away = "Delete with a page below: moved away, done";
    assert!(
        counts.get(moved_away).copied().unwrap_or(0) >= 3,
        "too few cases for {moved_away}"
    );
}

// ---- a view reads its page, not the document ----

/// Another page of the document of the cost test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Share {
    None,
    Mounted,
    /// Loaded, and its mount is deleted.
    WithoutMount,
}

#[test]
fn the_port_reads_one_page_not_the_document() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: 16,
        failure_persistence: None,
        ..Config::default()
    });
    let share = prop_oneof![
        Just(Share::None),
        Just(Share::Mounted),
        Just(Share::WithoutMount)
    ];
    let draw = (
        prop::collection::vec(1usize..6, 3..30),
        any::<usize>(),
        share,
    );
    runner
        .run(&draw, |(pages, pick, share)| {
            rt.block_on(async {
                let dir = TempDir::new().unwrap();
                let device = open_store(dir.path());
                let model = Model::new(&pages);
                seed(&*device.global().await, &model.seed());
                let page = format!("p{}", pick % (pages.len() - 1));
                if share != Share::None {
                    device.share_page(&format!("p{}", pages.len() - 1)).await;
                }
                if share == Share::WithoutMount {
                    raw(&*device.global().await, |doc, tree, _| {
                        for mount in holon_loro::shared_tree::live_mounts(doc) {
                            tree.delete(mount)?;
                        }
                        Ok(())
                    });
                }
                let rows = model.rows(&page);
                let lines: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
                let size = rows.len();
                let start = device.store.blocks_read();
                let seen = view(&device, std::slice::from_ref(&page), &lines, None).await;
                let read = device.store.blocks_read() - start;
                assert_eq!(rows_of(&seen.pages[0]), rows);
                // Each block once for the page and once as a wanted line.
                assert!(
                    read <= 2 * size,
                    "{share:?}: a view of {size} blocks read {read} of {}",
                    model.text.len()
                );
                let line = &model.rows(&page)[1].0;
                let start = device.store.blocks_read();
                let applied = device
                    .store
                    .apply(StoreChange {
                        doc: StoreDoc::Global,
                        expects: vec![(
                            StoreDoc::Global,
                            Expect::Field {
                                block: uri(line),
                                field: BlockWriteField::Content,
                                value: Some(Value::String(model.text[line].clone())),
                            },
                        )],
                        writes: vec![BlockWrite::SetField {
                            block: uri(line),
                            field: BlockWriteField::Content,
                            value: Some(Value::String("wnew".into())),
                        }],
                    })
                    .await
                    .unwrap();
                assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
                let read = device.store.blocks_read() - start;
                assert!(
                    read <= 2,
                    "a change of one line read {read} blocks of {}",
                    model.text.len()
                );
                let start = device.store.blocks_read();
                let applied = create(&device, "new", &page).await;
                assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
                let read = device.store.blocks_read() - start;
                assert!(
                    read <= 2,
                    "a create of one line read {read} blocks of {}",
                    model.text.len()
                );
                count(format!(
                    "one page of {size} beside the share {share:?} among {}",
                    if model.text.len() > 50 {
                        "more than 50"
                    } else {
                        "50 or fewer"
                    }
                ));
            });
            Ok(())
        })
        .unwrap();
}

/// What a view of a page that the store does not hold reads, after one new
/// line: the blocks of the port and the nodes of the id index.
async fn cost_of_a_new_page(pages: &[usize], share: Share) -> (usize, u64) {
    let dir = TempDir::new().unwrap();
    let device = open_store(dir.path());
    let model = Model::new(pages);
    let global = device.global().await;
    seed(&global, &model.seed());
    let last = format!("p{}", pages.len() - 1);
    if share != Share::None {
        device.share_page(&last).await;
    }
    if share == Share::WithoutMount {
        raw(&global, |doc, tree, _| {
            for mount in holon_loro::shared_tree::live_mounts(doc) {
                tree.delete(mount)?;
            }
            Ok(())
        });
    }
    let new = ["new".to_string()];
    view(&device, &new, &[], None).await;
    let applied = create(&device, "line", "p0").await;
    assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
    let blocks = device.store.blocks_read();
    let nodes = global.stable_id_index_stats().unwrap().nodes_visited;
    let seen = view(&device, &new, &[], None).await;
    assert!(
        !matches!(seen.pages[0], PageView::Loaded { .. }),
        "{:?}",
        seen.pages[0]
    );
    (
        device.store.blocks_read() - blocks,
        global.stable_id_index_stats().unwrap().nodes_visited - nodes,
    )
}

#[test]
fn a_new_page_costs_the_same_in_a_larger_document() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: 16,
        failure_persistence: None,
        ..Config::default()
    });
    let share = prop_oneof![
        Just(Share::None),
        Just(Share::Mounted),
        Just(Share::WithoutMount)
    ];
    let pages = |n| prop::collection::vec(1usize..6, n);
    runner
        .run(
            &(pages(2..5), pages(1..30), share),
            |(small, more, share)| {
                let large = [more, small.clone()].concat();
                let (few, many) = rt.block_on(async {
                    (
                        cost_of_a_new_page(&small, share).await,
                        cost_of_a_new_page(&large, share).await,
                    )
                });
                prop_assert_eq!(
                    few,
                    many,
                    "(blocks, nodes) read among {} and {} pages, {:?}",
                    small.len(),
                    large.len(),
                    share
                );
                Ok(())
            },
        )
        .unwrap();
}

/// What is shared of the last page of [`ManyLines`].
#[derive(Clone, Copy, Debug)]
enum Shared {
    Nothing,
    Page,
    Line(Index),
}

/// The pages of a document, and what a merge can leave on each but the last.
#[derive(Clone, Debug)]
struct ManyLines {
    pages: Vec<usize>,
    /// A line below each of these lines.
    below: Vec<Index>,
    /// A second node of a line: the line, and the page and place of the node.
    twins: Vec<(Index, Index, Index)>,
    /// A node without an id: its page and place.
    nameless: Vec<(Index, Index)>,
    shared: Shared,
    first: usize,
}

fn many_lines() -> impl Strategy<Value = ManyLines> {
    let shared = prop_oneof![
        Just(Shared::Nothing),
        Just(Shared::Page),
        any::<Index>().prop_map(Shared::Line),
    ];
    (
        prop::collection::vec(1usize..8, 2..4),
        prop::collection::vec(any::<Index>(), 0..5),
        prop::collection::vec(any::<(Index, Index, Index)>(), 0..3),
        prop::collection::vec(any::<(Index, Index)>(), 0..2),
        shared,
        any::<usize>(),
    )
        .prop_map(|(pages, below, twins, nameless, shared, first)| ManyLines {
            pages,
            below,
            twins,
            nameless,
            shared,
            first,
        })
}

async fn look_at_many_lines(drawn: ManyLines) {
    let dir = TempDir::new().unwrap();
    let device = open_store(dir.path());
    let global = device.global().await;
    let mut model = Model::new(&drawn.pages);
    for (i, line) in drawn.below.iter().enumerate() {
        let lines = model.lines();
        model.insert(&format!("d{i}"), &lines[line.index(lines.len())], 0);
    }
    seed(&global, &model.seed());
    let (last, others) = model.pages.split_last().expect("two pages or more");
    let rows = model.rows(last);
    let mut wanted: Vec<String> = model.text.keys().cloned().collect();
    wanted.push("nowhere".into());
    match drawn.shared {
        Shared::Nothing => {}
        Shared::Page => {
            device.share_page(last).await;
        }
        Shared::Line(line) => {
            device
                .share_page(&rows[1 + line.index(rows.len() - 1)].0)
                .await;
            let seen = view(&device, std::slice::from_ref(last), &[], None).await;
            let PageView::Loaded { below, .. } = &seen.pages[0] else {
                panic!("the page of the shared line is {:?}", seen.pages[0]);
            };
            wanted.push(below[0].page.id().to_string());
        }
    }
    let lines: Vec<String> = others
        .iter()
        .flat_map(|page| model.rows(page).into_iter().skip(1).map(|row| row.0))
        .collect();
    raw(&global, |doc, tree, node| {
        let place = |page: Index, at: Index| {
            let page = node(&others[page.index(others.len())]);
            let count = tree.children(page).map_or(0, |kids| kids.len());
            (page, at.index(count + 1))
        };
        for (line, page, at) in &drawn.twins {
            let (page, at) = place(*page, *at);
            raw_node(doc, tree, page, at, &lines[line.index(lines.len())])?;
        }
        for (page, at) in &drawn.nameless {
            let (page, at) = place(*page, *at);
            tree.create_at(page, at)?;
        }
        Ok(())
    });
    let first = drawn.first % wanted.len();
    wanted.rotate_left(first);
    let wanted: Vec<&str> = wanted.iter().map(String::as_str).collect();

    let start = device.store.lists_read();
    let together = view(&device, &[], &wanted, None).await;
    let read = device.store.lists_read() - start;
    // The top of a shared document is one more parent.
    let parents = model.kids.len() + usize::from(!matches!(drawn.shared, Shared::Nothing));
    assert!(
        read <= parents,
        "a view of {} lines below {parents} parents read {read} lists of children",
        wanted.len()
    );
    for line in wanted {
        let alone = view(&device, &[], &[line], None).await;
        assert_eq!(
            together.lines[&uri(line)],
            alone.lines[&uri(line)],
            "{line} among others and alone, in {drawn:?}"
        );
        if model.text.contains_key(line) && alone.lines[&uri(line)] == LineNow::NotHeld {
            count("many lines: one behind a node without a name".into());
        }
    }
    count(format!("many lines: twins {}", !drawn.twins.is_empty()));
    let shared = match drawn.shared {
        Shared::Line(_) => "a line",
        Shared::Page => "a page",
        Shared::Nothing => "nothing",
    };
    count(format!("many lines: shared {shared}"));
}

/// What no other test assures: a line is told the same among many as alone,
/// and the work for many lines below one parent grows with their number only.
#[test]
fn many_lines_are_told_as_each_alone_and_no_list_is_read_twice() {
    let rt = runtime();
    rt.block_on(look_at_many_lines(ManyLines {
        pages: vec![100, 1],
        below: vec![],
        twins: vec![],
        nameless: vec![],
        shared: Shared::Nothing,
        first: 0,
    }));
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&many_lines(), |drawn| {
            rt.block_on(look_at_many_lines(drawn));
            Ok(())
        })
        .unwrap();
    let seen = counts().lock().unwrap();
    for case in [
        "one behind a node without a name",
        "twins true",
        "shared a line",
        "shared a page",
        "shared nothing",
    ] {
        let n = seen.get(&format!("many lines: {case}")).copied();
        println!("many lines: {case}: {n:?}");
        assert!(n.is_some(), "never drawn: {case}");
    }
}

// ---- a doubt is never Absent or Deleted ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Doubt {
    /// No doubt: the control, `Deleted` and `Absent` must come.
    None,
    KnownNotGiven,
    KnownIsNewer,
    /// A version that names no document proves nothing.
    KnownIsEmpty,
    HalfBornNode,
    /// A share made after `known`, not loaded: it can hold the line.
    ShareNotLoaded,
    /// A share mounted already in `known`, not loaded: it cannot hold a line
    /// that `known` had, but it can hold one of its own wanted page.
    ShareMountedBefore,
    /// As `ShareMountedBefore`, with a second live mount of the same share.
    ShareMountedTwice,
    /// The record of `known` does not have the line in its base.
    NotInBase,
}

async fn one_doubt(doubt: Doubt) {
    let dir = TempDir::new().unwrap();
    let mut device = open_store(dir.path());
    let model = Model::new(&[2, 2]);
    seed(&*device.global().await, &model.seed());
    let gone = "l0x0";
    let shared_line = "l1x0";
    let mut share = match doubt {
        Doubt::ShareMountedBefore | Doubt::ShareMountedTwice => {
            Some(device.share_page("p1").await.0)
        }
        _ => None,
    };
    if doubt == Doubt::ShareMountedTwice {
        raw(&*device.global().await, |doc, tree, _| {
            let [mount] = <[loro::TreeID; 1]>::try_from(
                holon_loro::shared_tree::live_mounts(doc)
                    .into_iter()
                    .collect::<Vec<_>>(),
            )
            .expect("one mount");
            let meta = tree.get_meta(mount)?;
            let twin = tree.get_meta(tree.create(None)?)?;
            for (key, value) in meta.get_deep_value().into_map().unwrap().iter() {
                twin.insert(key, value.clone())?;
            }
            Ok(())
        });
    }
    let applied = device
        .store
        .apply(StoreChange {
            doc: StoreDoc::Global,
            expects: vec![],
            writes: vec![BlockWrite::Delete(uri(gone))],
        })
        .await
        .unwrap();
    assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
    device.store.save(&StoreDoc::Global).await.unwrap();
    let p0 = vec!["p0".to_string()];
    let mut known = Some(view(&device, &p0, &[], None).await.version);
    match doubt {
        Doubt::None => {}
        Doubt::KnownNotGiven => known = None,
        Doubt::KnownIsNewer => {
            let fork = TempDir::new().unwrap();
            copy_dir(dir.path(), fork.path());
            let other = open_store(fork.path());
            raw(&*other.global().await, |doc, tree, node| {
                raw_node(doc, tree, node("p0"), 0, "fork")
            });
            known = Some(view(&other, &p0, &[], None).await.version);
        }
        Doubt::KnownIsEmpty => known = Some(StoreVersion("{}".into())),
        Doubt::HalfBornNode => {
            raw(&*device.global().await, |_, tree, node| {
                tree.create(node("p0"))?;
                Ok(())
            });
        }
        Doubt::ShareNotLoaded => share = Some(device.share_page("p1").await.0),
        Doubt::ShareMountedBefore | Doubt::ShareMountedTwice | Doubt::NotInBase => {}
    }
    if let Some(id) = share {
        device.store.save(&StoreDoc::Share(id)).await.unwrap();
        device.store.save(&StoreDoc::Global).await.unwrap();
        device = restart(device, dir.path()).await;
    }
    if let Doubt::ShareMountedBefore | Doubt::ShareMountedTwice = doubt {
        // Without the page of the share: it cannot hold the line or the first
        // page of `known`. `known` says nothing about the other pages.
        let look = |pages: &[&str], lines: &[&'static str], known: &Option<StoreVersion>| {
            let pages: Vec<String> = pages.iter().map(|p| p.to_string()).collect();
            let (lines, known) = (lines.to_vec(), known.clone());
            let device = &device;
            async move { view(device, &pages, &lines, known).await }
        };
        let without = look(&["p0", "nowhere"], &[gone], &known).await;
        assert_eq!(without.pages[1], PageView::NotLoaded, "not the first page");
        assert_eq!(without.lines[&uri(gone)], LineNow::Deleted, "{doubt:?}");
        let first = look(&["nowhere", "p1"], &[], &known).await;
        assert_eq!(first.pages[0], PageView::Absent, "the page of `known`");
        assert_eq!(first.pages[1], PageView::NotLoaded);
        let first = look(&["nowhere"], &[], &None).await;
        assert_eq!(first.pages[0], PageView::NotLoaded, "no `known`");
        // With it: the share can hold its own page and line.
        let with = look(&["p1"], &[shared_line], &known).await;
        assert!(!with.older_than_known, "`known` is a version of p0");
        assert_eq!(with.pages[0], PageView::NotLoaded);
        assert_eq!(
            with.lines[&uri(shared_line)],
            LineNow::NotLoaded,
            "its page is wanted"
        );
        count(format!("doubt {doubt:?}"));
        return;
    }
    let wanted = ["p0", "p1", "nowhere"];
    let seen = device
        .store
        .view(&Wants {
            pages: wanted.iter().map(|p| uri(p)).collect(),
            lines: [gone, shared_line]
                .iter()
                .map(|l| WantedLine {
                    line: uri(l),
                    in_base: doubt != Doubt::NotInBase,
                })
                .collect(),
            known,
        })
        .await
        .unwrap();
    let page = |i: usize| &seen.pages[i];
    let line = |l: &str| &seen.lines[&uri(l)];
    match doubt {
        Doubt::None => {
            assert_eq!(page(2), &PageView::Absent);
            assert_eq!(line(gone), &LineNow::Deleted);
        }
        Doubt::KnownNotGiven | Doubt::KnownIsNewer | Doubt::KnownIsEmpty => {
            assert_eq!(line(gone), &LineNow::NotHeld);
            assert_eq!(seen.older_than_known, doubt != Doubt::KnownNotGiven);
        }
        Doubt::HalfBornNode => {
            assert_eq!(page(2), &PageView::OrderNotKnown);
            assert_eq!(line(gone), &LineNow::NotHeld);
        }
        Doubt::ShareNotLoaded => {
            assert_eq!(page(1), &PageView::NotLoaded);
            assert_eq!(page(2), &PageView::NotLoaded);
            assert_eq!(line(gone), &LineNow::NotLoaded);
            assert_eq!(line(shared_line), &LineNow::NotLoaded);
        }
        Doubt::ShareMountedBefore | Doubt::ShareMountedTwice => unreachable!("looked above"),
        Doubt::NotInBase => {
            assert_eq!(page(2), &PageView::Absent);
            assert_eq!(line(gone), &LineNow::NotHeld);
        }
    }
    count(format!("doubt {doubt:?}"));
}

/// Each step deletes the page, or makes it again, and the process is killed
/// after it. `shared`: the page stands in a shared document. `saves`: whether
/// its document is saved before.
async fn a_page_goes_and_comes_back(shared: bool, saves: Vec<bool>) {
    let dir = TempDir::new().unwrap();
    let mut device = open_store(dir.path());
    seed(&*device.global().await, &Model::new(&[1, 1]).seed());
    let (doc, parent) = if shared {
        let (id, _) = device.share_page("p1").await;
        (StoreDoc::Share(id), uri("p1"))
    } else {
        (StoreDoc::Global, EntityUri::no_parent())
    };
    let make = || {
        let mut block = Block::new_text(uri("sub"), parent.clone(), "sub");
        block.set_page(true);
        BlockWrite::Create {
            block: Box::new(StoredBlock {
                block,
                place: Place {
                    parent: parent.clone(),
                    after: None,
                },
            }),
            moved_from: None,
        }
    };
    let made = apply(&device, &doc, vec![make()]).await;
    assert!(matches!(made, Applied::Done(_)), "{made:?}");
    device.store.save(&doc).await.unwrap();
    device.store.save(&StoreDoc::Global).await.unwrap();
    let page = ["sub".to_string()];
    let is_there = |seen: &StoreView| match &seen.pages[0] {
        PageView::Loaded { .. } => true,
        PageView::Absent => false,
        other => panic!("one page that is there or not: {other:?}"),
    };
    let first = view(&device, &page, &[], None).await;
    assert!(is_there(&first));
    let mut there = true;
    let mut named = vec![first.version.clone()];
    let mut landed = vec![first.version];
    for saved in saves {
        if let (true, StoreDoc::Share(id)) = (there, &doc) {
            // The file sync deletes no page of a share, so another writer does.
            raw(&device.share(id), |_, tree, node| {
                Ok(tree.delete(node("sub"))?)
            });
        } else {
            let write = if there {
                BlockWrite::Delete(uri("sub"))
            } else {
                make()
            };
            let applied = apply(&device, &doc, vec![write]).await;
            assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
        }
        let now = view(&device, &page, &[], landed.last().cloned()).await;
        assert_eq!(is_there(&now), !there);
        assert!(now.holds.iter().any(|(held, _)| *held == doc), "{now:?}");
        assert!(
            !named.contains(&now.version),
            "a new state has a new version"
        );
        named.push(now.version.clone());
        if saved {
            device.store.save(&doc).await.unwrap();
        }
        device = restart(device, dir.path()).await;
        if shared {
            device.rehydrate().await;
        }
        let back = view(&device, &page, &["sub"], Some(now.version.clone())).await;
        let on_disk = is_there(&back) != there;
        assert!(on_disk || !saved, "the saved change is on the disk");
        assert_eq!(back.older_than_known, !on_disk, "{now:?}");
        if on_disk && there {
            // Else a start after a kill beside the removal takes the file in
            // again.
            assert_eq!(back.lines[&uri("sub")], LineNow::Deleted);
        }
        count(format!(
            "page goes and comes back, shared {shared}: on the disk {on_disk}"
        ));
        if on_disk {
            there = !there;
            landed.push(now.version);
        }
        for known in &landed {
            let seen = view(&device, &page, &[], Some(known.clone())).await;
            assert!(!seen.older_than_known, "{known:?} was saved");
        }
    }
}

#[test]
fn the_version_of_a_view_without_its_page_tells_if_the_store_has_the_deletion() {
    let rt = runtime();
    for shared in [false, true] {
        for saves in [vec![true, true, true], vec![false, true, false, true]] {
            rt.block_on(a_page_goes_and_comes_back(shared, saves));
        }
    }
    let mut runner = TestRunner::new(Config {
        cases: 16,
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (any::<bool>(), prop::collection::vec(any::<bool>(), 1..6));
    runner
        .run(&draw, |(shared, saves)| {
            rt.block_on(a_page_goes_and_comes_back(shared, saves));
            Ok(())
        })
        .unwrap();
    let counts = counts().lock().unwrap().clone();
    for shared in [false, true] {
        for on_disk in [true, false] {
            let key = format!("page goes and comes back, shared {shared}: on the disk {on_disk}");
            assert!(counts.contains_key(&key), "no case for {key}");
        }
    }
}

/// How the document of a shared page can be missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missed {
    /// The person deleted the page: its document and its mount are gone.
    Deleted,
    /// Another device of the person deleted it: only the mount is gone, until
    /// the next start.
    DeletedElsewhere,
    /// The mount is live.
    NotLoaded,
    /// The mount is gone, but the store lacks a change that `known` has, and
    /// has one that `known` lacks.
    OlderStore,
}

fn delete_the_mount(global: &LoroDocument) {
    raw(global, |doc, tree, _| {
        for mount in holon_loro::shared_tree::live_mounts(doc) {
            tree.delete(mount)?;
        }
        Ok(())
    });
}

/// `known` is the version of the shared page itself.
async fn a_shared_page_is_missed(missed: Missed, lines: usize, restarts: usize) {
    let dir = TempDir::new().unwrap();
    let mut device = open_store(dir.path());
    seed(&*device.global().await, &Model::new(&[1, lines]).seed());
    let (share, _) = device.share_page("p1").await;
    device
        .store
        .save(&StoreDoc::Share(share.clone()))
        .await
        .unwrap();
    device.store.save(&StoreDoc::Global).await.unwrap();
    let older = TempDir::new().unwrap();
    copy_dir(dir.path(), older.path());
    if missed == Missed::OlderStore {
        let made = create(&device, "newer", "p0").await;
        assert!(matches!(made, Applied::Done(_)), "{made:?}");
    }
    let page = ["p1".to_string()];
    let line_ids: Vec<String> = (0..lines).map(|i| format!("l1x{i}")).collect();
    let wanted: Vec<&str> = std::iter::once("p1")
        .chain(line_ids.iter().map(String::as_str))
        .collect();
    let first = view(&device, &page, &wanted, None).await;
    assert!(matches!(first.pages[0], PageView::Loaded { .. }));
    let mut known = first.version;
    let mut at = dir.path();
    let doc = StoreDoc::Share(share.clone());
    let mut last = None;
    if missed == Missed::Deleted {
        for n in 0..=restarts {
            let made = create_in(&device, doc.clone(), &format!("late{n}"), "p1").await;
            let Applied::Done(no) = made else {
                panic!("{made:?}");
            };
            last = Some(no);
        }
    }
    match missed {
        Missed::Deleted => device
            .backend
            .exit_share(&share, holon_loro::shared_tree::ExitRoot::WithSubtree)
            .await
            .unwrap(),
        Missed::DeletedElsewhere => delete_the_mount(&*device.global().await),
        Missed::NotLoaded => device = restart(device, at).await,
        Missed::OlderStore => {
            device.close_shares().await;
            at = older.path();
            device = open_store(at);
            delete_the_mount(&*device.global().await);
            for id in ["other0", "other1"] {
                let made = create(&device, id, "p0").await;
                assert!(matches!(made, Applied::Done(_)), "{made:?}");
            }
        }
    }
    let deleted = matches!(missed, Missed::Deleted | Missed::DeletedElsewhere);
    // No more tries for a share that left, and more for one that is only not
    // loaded.
    match (missed, device.store.save(&doc).await) {
        (Missed::Deleted, saved) => {
            let last = last.expect("a change went into it");
            assert!(
                saved.as_ref().is_ok_and(|no| *no >= last),
                "{last:?}: {saved:?}"
            );
        }
        (Missed::NotLoaded, saved) => assert!(saved.is_err(), "{saved:?}"),
        (Missed::DeletedElsewhere | Missed::OlderStore, _) => {}
    }
    for look in 0..=restarts {
        if look > 0 {
            device.store.save(&StoreDoc::Global).await.unwrap();
            device = restart(device, at).await;
        }
        let seen = view(&device, &page, &wanted, Some(known.clone())).await;
        assert_eq!(seen.older_than_known, !deleted, "{missed:?}, look {look}");
        if deleted {
            assert_eq!(seen.pages[0], PageView::Absent, "{missed:?}, look {look}");
            known = seen.version;
        } else if missed == Missed::NotLoaded {
            assert_eq!(seen.pages[0], PageView::NotLoaded);
        }
        // Also when the page of the line is not asked for.
        let beside = view(&device, &["p0".into()], &wanted, Some(known.clone())).await;
        for line in &wanted {
            for now in [&seen.lines[&uri(line)], &beside.lines[&uri(line)]] {
                assert_eq!(
                    *now == LineNow::Deleted,
                    deleted,
                    "{missed:?}, look {look}, {line}: {now:?}"
                );
            }
        }
    }
    count(format!("a shared page is missed: {missed:?}"));
}

#[test]
fn a_shared_page_is_deleted_only_when_the_store_has_its_deletion() {
    let rt = runtime();
    let mut red = Vec::new();
    for missed in [
        Missed::Deleted,
        Missed::DeletedElsewhere,
        Missed::NotLoaded,
        Missed::OlderStore,
    ] {
        let mut runner = TestRunner::new(Config {
            cases: 6,
            failure_persistence: None,
            ..Config::default()
        });
        let seen = runner.run(&(0usize..4, 0usize..3), |(lines, restarts)| {
            rt.block_on(a_shared_page_is_missed(missed, lines, restarts));
            Ok(())
        });
        red.extend(seen.err().map(|e| format!("{missed:?}: {e}")));
    }
    assert!(red.is_empty(), "{}", red.join("\n"));
}

#[test]
fn a_doubt_is_never_absent_or_deleted() {
    let rt = runtime();
    for doubt in [
        Doubt::None,
        Doubt::KnownNotGiven,
        Doubt::KnownIsNewer,
        Doubt::KnownIsEmpty,
        Doubt::HalfBornNode,
        Doubt::ShareNotLoaded,
        Doubt::ShareMountedBefore,
        Doubt::ShareMountedTwice,
        Doubt::NotInBase,
    ] {
        rt.block_on(one_doubt(doubt));
    }
    let counts = counts().lock().unwrap().clone();
    println!("counts: {counts:#?}");
}

// ---- a share that was never on this device ----

/// `trace`: the ending of the one file of the share that is left here.
async fn a_new_file_beside_an_unloaded_share(lines: usize, trace: Option<&str>) {
    let dir = TempDir::new().unwrap();
    let mut device = open_store(dir.path());
    seed(&*device.global().await, &Model::new(&[1, lines]).seed());
    let before = view(&device, &["p0".into()], &[], None).await.version;
    let (share, _) = device.share_page("p1").await;
    let doc = StoreDoc::Share(share.clone());
    device.store.save(&doc).await.unwrap();
    device.store.save(&StoreDoc::Global).await.unwrap();
    device = restart(device, dir.path()).await;

    let shares = dir.path().join("shares");
    let away = TempDir::new().unwrap();
    let mut moved = Vec::new();
    for file in std::fs::read_dir(&shares).unwrap() {
        let name = file.unwrap().file_name();
        if name.to_string_lossy().starts_with(&format!("{share}.")) {
            std::fs::rename(shares.join(&name), away.path().join(&name)).unwrap();
            moved.push(name);
        }
    }
    assert!(!moved.is_empty(), "a share has files");
    let left = trace.map(|ending| shares.join(format!("{share}.{ending}")));
    if let Some(left) = &left {
        std::fs::write(left, "").unwrap();
    }
    // The start tries to load it: a damaged snapshot goes aside.
    let loaded = device.rehydrate().await;
    assert!(loaded.is_empty(), "the share has no readable snapshot");

    // A file without an id, a file with an id that the share holds too, and the
    // file of the shared page.
    let new = ["nowhere", "l1x0", "p1"].map(String::from);
    let seen = view(&device, &new, &["fresh"], None).await;
    let free = match trace {
        None => PageView::Absent,
        Some(_) => PageView::NotLoaded,
    };
    assert_eq!(seen.pages, [free.clone(), free, PageView::NotLoaded]);
    assert_eq!(seen.lines[&uri("fresh")], LineNow::NotHeld);
    // A record knows the page: its file waits for the share.
    for page in &new {
        let pages = std::slice::from_ref(page);
        let seen = view(&device, pages, &[], Some(before.clone())).await;
        assert_eq!(seen.pages, [PageView::NotLoaded], "{page} with a record");
        // Also a synced record or a slot without a version of the store.
        let seen = view(&device, pages, &[page], None).await;
        assert_eq!(
            seen.pages,
            [PageView::NotLoaded],
            "{page} without a version"
        );
    }
    // A new line and an edit in the file of an old page.
    for known in [None, Some(before)] {
        let seen = view(&device, &["p0".into()], &["l0x0"], known).await;
        assert!(matches!(seen.pages[0], PageView::Loaded { .. }));
        assert!(matches!(seen.lines[&uri("l0x0")], LineNow::Here(_)));
    }
    count(format!(
        "a new file beside a share with the trace {trace:?}"
    ));
    if left.is_some() {
        return;
    }

    // The new file comes in, then the share arrives with the same id.
    let mut block = Block::new_text(uri("l1x0"), EntityUri::no_parent(), "wnew");
    block.tags = holon_api::Tags::from_tag_iter([holon_api::PAGE_TAG.to_string()]);
    let place = Place {
        parent: EntityUri::no_parent(),
        after: None,
    };
    let block = Box::new(StoredBlock { block, place });
    let made = device
        .store
        .apply(StoreChange {
            doc: StoreDoc::Global,
            expects: vec![],
            writes: vec![BlockWrite::Create {
                block,
                moved_from: None,
            }],
        })
        .await
        .unwrap();
    assert!(matches!(made, Applied::Done(_)), "{made:?}");
    let page = ["l1x0".to_string()];
    let own = view(&device, &page, &[], None).await;
    assert!(matches!(own.pages[0], PageView::Loaded { .. }), "{own:?}");
    for name in &moved {
        std::fs::rename(away.path().join(name), shares.join(name)).unwrap();
    }
    device.rehydrate().await;
    for known in [None, Some(own.version)] {
        let twice = view(&device, &page, &["l1x0"], known).await;
        assert_eq!(twice.pages, [PageView::OrderNotKnown], "the user is told");
        assert_eq!(twice.lines[&uri("l1x0")], LineNow::NotHeld);
    }
}

/// Assures that a file without a record waits for a share only when something
/// of the share was on this device, that a file with a record always waits, and
/// that no copy goes when the share arrives with the id of a new page.
#[test]
fn a_share_that_was_never_here_holds_back_no_new_file() {
    const NEVER_HERE: Option<&str> = None;
    const DAMAGED: Option<&str> = Some("loro");
    const TRACES: [Option<&str>; 6] = [
        NEVER_HERE,
        DAMAGED,
        Some("loro.corrupt-20261227T055000Z"),
        Some("roster.json"),
        Some("peers.json"),
        Some("gen"),
    ];
    let rt = runtime();
    for trace in TRACES {
        rt.block_on(a_new_file_beside_an_unloaded_share(1, trace));
    }
    let mut runner = TestRunner::new(Config {
        cases: 16,
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (1..6_usize, prop::sample::select(&TRACES[..]));
    runner
        .run(&draw, |(lines, trace)| {
            rt.block_on(a_new_file_beside_an_unloaded_share(lines, trace));
            Ok(())
        })
        .unwrap();
}

// ---- a deleted line keeps what was below it ----

#[test]
fn a_deleted_line_keeps_what_was_below_it() {
    let rt = runtime();
    rt.block_on(async {
        let dir = TempDir::new().unwrap();
        let mut device = open_store(dir.path());
        let mut model = Model::new(&[3]);
        model.insert("c0", "l0x1", 0);
        model.insert("c1", "l0x1", 1);
        model.insert("g0", "c0", 0);
        seed(&*device.global().await, &model.seed());
        let below: Vec<Row> = model.rows("l0x1").into_iter().skip(1).collect();
        let applied = device
            .store
            .apply(StoreChange {
                doc: StoreDoc::Global,
                expects: vec![],
                writes: vec![BlockWrite::Delete(uri("l0x1"))],
            })
            .await
            .unwrap();
        assert!(matches!(applied, Applied::Done(_)), "{applied:?}");
        device.store.save(&StoreDoc::Global).await.unwrap();
        let moved = MovedFrom {
            old: uri("l0x1"),
            doc: StoreDoc::Global,
            copied: BTreeMap::new(),
        };
        for end in ["before a restart", "after a restart"] {
            let [old] = <[_; 1]>::try_from(
                device
                    .store
                    .old_lines(std::slice::from_ref(&moved))
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert!(!old.alive, "{end}");
            let line = old.line.expect("the store knows the deleted line");
            assert_eq!(line.content, "wl0x1", "{end}");
            assert_eq!(
                line.parent_id,
                lost_parent(),
                "{end}: the place of a deleted root is lost"
            );
            let rows: Vec<Row> = old
                .below
                .iter()
                .map(|b| {
                    (
                        b.block.id.id().to_string(),
                        b.place.parent.to_string(),
                        b.block.content.clone(),
                        b.block.collapsed,
                    )
                })
                .collect();
            assert_eq!(rows, below, "{end}");
            count(format!("old line {end}"));
            if end == "before a restart" {
                device = restart(device, dir.path()).await;
            }
        }

        // Put back (undo): a second node carries the id; the deleted one and
        // what is below it go into `below`.
        raw(&*device.global().await, |doc, tree, node| {
            raw_node(doc, tree, node("p0"), 1, "l0x1")
        });
        let [old] = <[_; 1]>::try_from(
            device
                .store
                .old_lines(std::slice::from_ref(&moved))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(old.alive, "the put-back line lives");
        let line = old.line.expect("the store holds the line");
        assert_eq!(line.parent_id, uri("p0"), "the live node is the line");
        let rows: Vec<Row> = old
            .below
            .iter()
            .map(|b| {
                (
                    b.block.id.id().to_string(),
                    b.place.parent.to_string(),
                    b.block.content.clone(),
                    b.block.collapsed,
                )
            })
            .collect();
        let mut expected = vec![(
            "l0x1".to_string(),
            lost_parent().to_string(),
            "wl0x1".to_string(),
            false,
        )];
        expected.extend(below);
        assert_eq!(rows, expected, "the deleted node and its sub-tree");
        count("old line put back".into());
    });
}

/// Exhaustive over the ways in which the store holds an id, not a property.
/// Another device can bring the id of a create between the decision and the
/// write.
#[test]
fn a_create_of_a_held_id_is_stale() {
    runtime().block_on(async {
        let dir = TempDir::new().unwrap();
        let device = open_store(dir.path());
        seed(&*device.global().await, &Model::new(&[2, 1]).seed());
        device.share_page("p1").await;
        let global = device.global().await;
        let stale = |id: &str| Applied::Stale(vec![uri(id)]);
        let before = len_ops(&global);
        assert_eq!(create(&device, "l0x1", "p0").await, stale("l0x1"), "a line");
        assert_eq!(create(&device, "p1", "p0").await, stale("p1"), "a mount");
        assert_eq!(len_ops(&global), before, "nothing written");
        raw(&global, |_, tree, node| {
            tree.create_at(node("p0"), 1)?;
            Ok(())
        });
        let before = len_ops(&global);
        assert_eq!(
            create(&device, "l0x1", "p0").await,
            stale("l0x1"),
            "a line after a node without an id"
        );
        assert_eq!(len_ops(&global), before, "nothing written");
    });
}

// ---- each value that a change names ----

async fn apply(device: &Device<LoroStore>, doc: &StoreDoc, writes: Vec<BlockWrite>) -> Applied {
    device
        .store
        .apply(StoreChange {
            doc: doc.clone(),
            expects: vec![],
            writes,
        })
        .await
        .unwrap()
}

fn write(id: &str, field: &str, value: Option<Value>) -> BlockWrite {
    BlockWrite::SetField {
        block: uri(id),
        field: BlockWriteField::parse(field).unwrap(),
        value,
    }
}

fn set(id: &str, field: &str, value: Value) -> BlockWrite {
    write(id, field, Some(value))
}

fn string(value: &str) -> Value {
    Value::String(value.into())
}

/// `n` characters, some of them longer than one byte.
fn chars(n: usize) -> Value {
    Value::String("aü🙂b".chars().cycle().take(n).collect())
}

fn marks(spans: &[(usize, usize, InlineMark)]) -> Value {
    let spans: Vec<MarkSpan> = spans
        .iter()
        .map(|(start, end, mark)| MarkSpan::new(*start, *end, mark.clone()))
        .collect();
    Value::String(holon_api::marks_to_json(&spans))
}

/// The fields of a block that have a value, by name.
type Values = BTreeMap<String, Value>;

const FIELDS: [&str; 15] = [
    "content",
    "content_type",
    "marks",
    "source_language",
    "source_name",
    "tags",
    "collapsed",
    "widget_only",
    "block_type",
    "task_state",
    "colour",
    "requires",
    "advice_suppressed",
    "contributes_to",
    HEADER,
];

/// The header values of a source line, as one JSON text.
const HEADER: &str = "_source_header_args";

fn header(names: &[&str]) -> Value {
    let values: Vec<_> = names.iter().map(|n| format!("{n:?}:\"v{n}\"")).collect();
    string(&format!("{{{}}}", values.join(",")))
}

/// The names in the order in which the text has them.
fn header_names(value: &Value) -> Vec<String> {
    let text = value.as_string().expect("the header values are a text");
    let inner = text.trim_matches(['{', '}']);
    let pairs = inner.split(',').filter(|pair| !pair.is_empty());
    pairs
        .map(|pair| pair.split('"').nth(1).unwrap().to_string())
        .collect()
}

fn header_by(value: &Value, order: fn(&mut Vec<String>)) -> Value {
    let mut names = header_names(value);
    order(&mut names);
    header(&names.iter().map(String::as_str).collect::<Vec<_>>())
}

/// The fields that hold a list of blocks.
const EDGES: [&str; 3] = ["requires", "advice_suppressed", "contributes_to"];

/// The edge of [`Change::doubled`].
const DOUBLED: &str = "requires";

/// Names that the store takes for itself: it reads no property under them.
const RESERVED: [&str; 8] = [
    "depth",
    "completed",
    "created_at",
    "updated_at",
    "id",
    "parent_id",
    "sort_key",
    "_change_origin",
];

fn is_content(field: &str) -> bool {
    FIELDS[..5].contains(&field)
}

fn is_property(field: &str) -> bool {
    !is_content(field) && !is_set(field)
}

fn is_set(field: &str) -> bool {
    field == "tags" || EDGES.contains(&field)
}

/// How the store holds the block before the change.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    /// The change creates it.
    New,
    Stored,
    /// All properties in one string.
    OldBag,
    /// Another one beside the map of today: the store reads only the map.
    BagBesideMap,
    /// This key holds a plain string.
    OldString(&'static str),
    /// This key holds a container that two devices cannot merge.
    OldContainer(&'static str),
    /// A key that no block has holds a list, or a tree.
    ListBeside,
    TreeBeside,
}

const TEXT: &str = CONTENT_RAW;
const SOURCE: &str = "source_code";
const PROPERTIES: &str = "properties_map";

/// The property that only the bag of [`Form::BagBesideMap`] has.
const IN_THE_BAG: &str = "shape";

const FORMS: [Form; 12] = [
    Form::New,
    Form::Stored,
    Form::OldBag,
    Form::BagBesideMap,
    Form::OldString(TEXT),
    Form::OldString(SOURCE),
    Form::OldString(PROPERTIES),
    Form::OldContainer(TEXT),
    Form::OldContainer(SOURCE),
    Form::OldContainer(PROPERTIES),
    Form::ListBeside,
    Form::TreeBeside,
];

#[derive(Clone, Debug)]
struct Change {
    form: Form,
    start: Values,
    writes: Vec<(&'static str, Option<Value>)>,
    beside: Good,
    /// The page of the block is a share.
    shared: bool,
    /// The create says that the block comes from another document.
    moved: bool,
    /// The create has a property under the name of an edge that it also has.
    doubled: bool,
}

/// Good writes of another line before and after.
#[derive(Clone, Copy, Debug)]
struct Good {
    before: usize,
    after: usize,
    /// They bring a value that could fail.
    proved: bool,
}

/// Whether some store could hold `value` in `field`.
fn fits(field: &str, value: &Value) -> bool {
    match (field, value) {
        ("content" | "source_language" | "source_name", v) => matches!(v, Value::String(_)),
        ("content_type", v) => {
            matches!(v, Value::String(s) if ["text", "image", "source"].contains(&s.as_str()))
        }
        ("marks", v) => {
            matches!(v, Value::String(json) if holon_api::marks_from_json(json).is_ok())
        }
        ("collapsed" | "widget_only", v) => matches!(v, Value::Boolean(_)),
        ("block_type", v) => matches!(v, Value::String(s) if !s.contains(' ')),
        ("tags", Value::Array(tags)) => tags
            .iter()
            .all(|t| matches!(t, Value::String(t) if !t.contains(','))),
        ("tags", _) => false,
        (field, Value::Array(to)) if EDGES.contains(&field) => to
            .iter()
            .all(|id| matches!(id, Value::String(id) if id.starts_with("block:"))),
        (field, _) if EDGES.contains(&field) => false,
        (field, _) if RESERVED.contains(&field) => false,
        (_, Value::Float(f)) => f.is_finite(),
        // The only object that the tests write looks like a removal.
        (_, Value::Object(_) | Value::Removed(_)) => false,
        _ => true,
    }
}

fn spans_of(marks: &Value) -> Vec<MarkSpan> {
    match marks {
        Value::String(json) => holon_api::marks_from_json(json).unwrap_or_default(),
        other => panic!("the tests write marks as a string, not as {other:?}"),
    }
}

fn mark_spans(values: &Values) -> Vec<MarkSpan> {
    values.get("marks").map_or(vec![], spans_of)
}

fn length(values: &Values) -> usize {
    match values.get("content") {
        Some(Value::String(s)) => s.chars().count(),
        _ => 0,
    }
}

/// The fields whose values do not go together: a text has no language, only a
/// text has marks, and no mark ends after it.
fn apart(values: &Values) -> BTreeSet<&'static str> {
    let kind = values.get("content_type");
    let mut out = BTreeSet::new();
    if kind != Some(&string("source")) {
        for field in ["source_language", "source_name"] {
            if values.contains_key(field) {
                out.insert(field);
            }
        }
    }
    let spans = mark_spans(values);
    let past = spans.iter().any(|m| m.end > length(values));
    if past || (kind != Some(&string("text")) && !spans.is_empty()) || apart_in_a_file(&spans) {
        out.insert("marks");
    }
    out
}

/// A mark of which a file can hold two equal ones that touch.
fn stands_alone(mark: &InlineMark) -> bool {
    matches!(
        mark,
        InlineMark::Link { .. } | InlineMark::Sub | InlineMark::Super
    )
}

/// The store keeps two such marks as one, which is another text in the file.
fn apart_in_a_file(spans: &[MarkSpan]) -> bool {
    spans.iter().any(|a| {
        stands_alone(&a.mark) && spans.iter().any(|b| a.end == b.start && a.mark == b.mark)
    })
}

/// Whether the change names a value of the block `new` that could fail.
fn needs_a_proof(change: &Change) -> bool {
    let plain_text =
        change.start["content_type"] == string("text") && mark_spans(&change.start).is_empty();
    change.writes.iter().any(|(field, value)| match value {
        Some(Value::String(_)) => {
            !(["colour", HEADER].contains(field) || (*field == "content" && plain_text))
        }
        _ => true,
    })
}

/// What the view shows after the change, or the fields of which the refusal
/// names one.
fn oracle(change: &Change) -> Result<Values, BTreeSet<&'static str>> {
    let mut now = change.start.clone();
    let mut wrong = BTreeSet::new();
    let new = change.form == Form::New;
    if new {
        wrong.extend(apart(&now));
        for field in FIELDS.into_iter().chain(RESERVED) {
            if now.get(field).is_some_and(|v| !fits(field, v)) {
                wrong.insert(field);
            }
        }
        if change.doubled {
            wrong.insert(DOUBLED);
        }
    }
    let mut marks_named = new;
    for (field, value) in &change.writes {
        marks_named |= *field == "marks";
        match value {
            None | Some(Value::Removed(_)) if ["content", "content_type"].contains(field) => {
                wrong.insert(field);
            }
            None | Some(Value::Removed(_)) => drop(now.remove(*field)),
            Some(v) if !fits(field, v) => drop(wrong.insert(field)),
            Some(v) => drop(now.insert(field.to_string(), v.clone())),
        }
    }
    if !marks_named {
        let len = length(&now);
        let mut spans = mark_spans(&now);
        spans.retain(|m| m.start < len);
        spans.iter_mut().for_each(|m| m.end = m.end.min(len));
        now.insert(
            "marks".into(),
            Value::String(holon_api::marks_to_json(&spans)),
        );
    }
    wrong.extend(apart(&now));
    if let Form::OldString(key) | Form::OldContainer(key) = change.form {
        let text_key = if now.get("content_type") == Some(&string("source")) {
            SOURCE
        } else {
            TEXT
        };
        for (field, _) in &change.writes {
            if (is_content(field) && key == text_key) || (is_property(field) && key == PROPERTIES) {
                wrong.insert(field);
            }
        }
    }
    if matches!(change.form, Form::ListBeside | Form::TreeBeside) && needs_a_proof(change) {
        wrong.extend(change.writes.iter().map(|(field, _)| *field));
    }
    // A property write would bring the value of the bag back.
    if change.form == Form::BagBesideMap && change.writes.iter().any(|(f, _)| is_property(f)) {
        wrong.insert(IN_THE_BAG);
    }
    if wrong.is_empty() {
        Ok(now)
    } else {
        Err(wrong)
    }
}

/// Without the values that mean "not set"; the tags and each edge as the sets
/// that they are, each mark that [`stands_alone`] as its span, and the other
/// marks as the set of the characters that each one covers.
fn normal(mut values: Values) -> Values {
    let marked: BTreeSet<(usize, usize, String)> = mark_spans(&values)
        .into_iter()
        .flat_map(|m| {
            let step = if stands_alone(&m.mark) {
                m.end - m.start
            } else {
                1
            };
            let mark = format!("{:?}", m.mark);
            (m.start..m.end)
                .step_by(step.max(1))
                .map(move |at| (at, at + step, mark.clone()))
        })
        .collect();
    values.remove("marks");
    if !marked.is_empty() {
        values.insert("marks".into(), string(&format!("{marked:?}")));
    }
    for (field, value) in &mut values {
        if field == HEADER {
            *value = header_by(value, |names| names.sort());
        }
        if let Value::Array(items) = value
            && is_set(field)
        {
            items.sort_by_key(|item| item.as_string().map(str::to_string));
            items.dedup();
        }
    }
    values.retain(|field, v| match (field.as_str(), v) {
        ("collapsed" | "widget_only", Value::Boolean(b)) => *b,
        (field, Value::Array(items)) if is_set(field) => !items.is_empty(),
        _ => true,
    });
    values
}

fn seen_values(block: &Block) -> Values {
    let mut out: Values = block.properties.clone().into_iter().collect();
    if let Some(held) = out.get(HEADER) {
        let sorted = header_by(held, |names| names.sort());
        assert_eq!(*held, sorted, "the order of the header values");
    }
    let mut put = |field: &str, value: Option<Value>| {
        if let Some(value) = value {
            assert!(out.insert(field.into(), value).is_none(), "{field} twice");
        }
    };
    put("content", Some(Value::String(block.content.clone())));
    put(
        "content_type",
        Some(Value::String(block.content_type.to_string())),
    );
    put(
        "marks",
        block
            .marks
            .as_ref()
            .map(|m| Value::String(holon_api::marks_to_json(m))),
    );
    let language = block.source_language.as_ref();
    put(
        "source_language",
        language.map(|l| Value::String(l.to_string())),
    );
    put("source_name", block.source_name.clone().map(Value::String));
    let tags = block.tags.to_vec().into_iter().map(Value::String);
    put("tags", Some(Value::Array(tags.collect())));
    for (edge, to) in EDGES.into_iter().zip([
        &block.requires,
        &block.advice_suppressed,
        &block.contributes_to,
    ]) {
        let to = to.iter().map(|id| Value::String(id.to_string()));
        put(edge, Some(Value::Array(to.collect())));
    }
    put("collapsed", Some(Value::Boolean(block.collapsed)));
    put("widget_only", Some(Value::Boolean(block.widget_only)));
    put("block_type", block.block_type.clone().map(Value::from));
    out
}

/// The create of the block `new` with these values. One that its typed slot
/// cannot take goes in as a property.
fn create_of(values: &Values, moved: bool) -> BlockWrite {
    let ids = |v: &[Value]| -> Vec<EntityUri> {
        let ids = v.iter().map(|id| id.as_string().unwrap().to_string());
        ids.map(|id| EntityUri::parse_owned(id).unwrap()).collect()
    };
    let mut block = Block::new_text(uri("new"), uri("p0"), "");
    for (field, value) in values {
        match (field.as_str(), value) {
            ("content", Value::String(s)) => block.content = s.clone(),
            ("content_type", v) => block.content_type = v.clone().try_into().unwrap(),
            ("marks", _) => block.marks = Some(mark_spans(values)),
            ("source_language", v) => block.source_language = Some(v.clone().try_into().unwrap()),
            ("source_name", Value::String(s)) => block.source_name = Some(s.clone()),
            ("tags", Value::Array(tags)) => {
                let tags = tags.iter().map(|t| t.as_string().unwrap().to_string());
                block.tags = tags.collect::<Vec<_>>().into();
            }
            ("requires", Value::Array(to)) => block.requires = ids(to),
            ("advice_suppressed", Value::Array(to)) => block.advice_suppressed = ids(to),
            ("contributes_to", Value::Array(to)) => block.contributes_to = ids(to),
            ("collapsed", Value::Boolean(b)) => block.collapsed = *b,
            ("widget_only", Value::Boolean(b)) => block.widget_only = *b,
            ("block_type", v) if fits(field, v) => {
                block.block_type = Some(v.clone().try_into().unwrap());
            }
            (_, v) => block.set_property(field.clone(), v.clone()),
        }
    }
    BlockWrite::Create {
        block: Box::new(StoredBlock {
            block,
            place: Place {
                parent: uri("p0"),
                after: None,
            },
        }),
        moved_from: moved.then(|| MovedFrom {
            old: uri("old"),
            doc: StoreDoc::Share("other".into()),
            copied: BTreeMap::new(),
        }),
    }
}

/// The start without what its form cannot hold.
fn held_by(form: Form, mut start: Values) -> Values {
    if form == Form::New {
        return start;
    }
    for field in apart(&start).into_iter().chain(RESERVED) {
        start.remove(field);
    }
    match form {
        Form::OldString(TEXT) | Form::OldContainer(TEXT) => drop(start.remove("marks")),
        Form::OldString(PROPERTIES) => start.retain(|field, _| !is_property(field)),
        _ => {}
    }
    start
}

/// Brings the block `new` from the form of today into `form`.
#[allow(deprecated)]
fn make_old(global: &LoroDocument, form: Form) {
    raw(global, |_, tree, node| {
        let meta = tree.get_meta(node("new"))?;
        let held = |key: &str| meta.get(key).map(|v| v.get_deep_value());
        let properties = || -> Vec<(String, String)> {
            let Some(LoroValue::Map(map)) = held(PROPERTIES) else {
                panic!("the port writes properties as a map");
            };
            map.iter()
                .map(|(k, v)| (k.to_string(), v.as_string().unwrap().to_string()))
                .collect()
        };
        match form {
            Form::New | Form::Stored => {}
            Form::OldBag => {
                let bag: BTreeMap<String, serde_json::Value> = properties()
                    .into_iter()
                    .map(|(k, json)| (k, serde_json::from_str(&json).unwrap()))
                    .collect();
                meta.delete(PROPERTIES)?;
                meta.insert("properties", serde_json::to_string(&bag)?.as_str())?;
            }
            Form::BagBesideMap => {
                let bag = serde_json::json!({ IN_THE_BAG: "round" });
                meta.insert("properties", bag.to_string().as_str())?;
            }
            Form::ListBeside => meta
                .insert_container("gallery", LoroList::new())?
                .push("one")?,
            Form::TreeBeside => {
                meta.insert_container("gallery", LoroTree::new())?
                    .create(None)?;
            }
            Form::OldString(PROPERTIES) => meta.insert(PROPERTIES, "old")?,
            Form::OldContainer(PROPERTIES) => {
                let entries = properties();
                meta.delete(PROPERTIES)?;
                let map = meta.insert_container(PROPERTIES, LoroMap::new())?;
                for (key, json) in entries {
                    map.insert(&key, json.as_str())?;
                }
            }
            Form::OldString(key) | Form::OldContainer(key) => {
                let text = match held(key) {
                    Some(LoroValue::String(s)) => s.to_string(),
                    _ => "old".to_string(),
                };
                if form == Form::OldString(key) {
                    meta.insert(key, text.as_str())?;
                } else {
                    meta.delete(key)?;
                    meta.insert_container(key, LoroText::new())?
                        .insert(0, &text)?;
                }
            }
        }
        Ok(())
    });
}

fn landed(what: &str, n: usize) -> String {
    format!("a change that lands: {what}: {n}")
}

async fn one_change(change: Change) {
    let dir = TempDir::new().unwrap();
    let device = open_store(dir.path());
    let global = device.global().await;
    seed(&global, &Model::new(&[1]).seed());
    let share = match change.shared {
        true => Some(device.share_page("p0").await.0),
        false => None,
    };
    let held = share.as_ref().map(|id| device.share(id));
    let held: &LoroDocument = held.as_ref().unwrap_or(&global);
    let doc = share.map_or(StoreDoc::Global, StoreDoc::Share);
    let look = async || {
        let seen = view(&device, &["p0".to_string()], &["new", "l0x0"], None).await;
        assert!(
            matches!(seen.pages[0], PageView::Loaded { .. }),
            "{change:?}: {:?}",
            seen.pages[0]
        );
        seen.lines
    };
    let mut expects = vec![];
    if change.form != Form::New {
        let create = create_of(&change.start, change.moved);
        let applied = apply(&device, &doc, vec![create]).await;
        assert!(
            matches!(applied, Applied::Done(_)),
            "{change:?}: {applied:?}"
        );
        make_old(held, change.form);
        let LineNow::Here(line) = &look().await[&uri("new")] else {
            panic!("{change:?}: the block is not on its page");
        };
        assert_eq!(
            normal(seen_values(&line.block)),
            normal(change.start.clone()),
            "{change:?}: before the change"
        );
        let seen = seen_values(&line.block);
        for field in FIELDS {
            let mut value = seen.get(field).cloned();
            if is_set(field)
                && let Some(Value::Array(items)) = &mut value
            {
                items.reverse();
            }
            if field == HEADER {
                value = value.map(|v| header_by(&v, |names| names.reverse()));
            }
            expects.push((doc.clone(), expect(field, value)));
        }
        for field in EDGES.into_iter().chain(["tags"]) {
            let end = device
                .store
                .apply(StoreChange {
                    doc: doc.clone(),
                    expects: vec![(doc.clone(), expect(field, Some(edge(&["other"]))))],
                    writes: vec![set("l0x0", "content", string("wother"))],
                })
                .await;
            assert_eq!(
                end.unwrap(),
                Applied::Stale(vec![uri("new")]),
                "{change:?}: another {field}"
            );
        }
    }
    let before = (look().await, len_ops(held));
    let good = |i: usize| {
        let text = string(&format!("wgood{i}"));
        if change.beside.proved {
            ("tags", Value::Array(vec![text]))
        } else {
            ("content", text)
        }
    };
    let set_good = |i: usize| set("l0x0", good(i).0, good(i).1);
    let (first, last) = (change.beside.before, change.beside.after);
    let mut writes: Vec<BlockWrite> = (0..first).map(set_good).collect();
    if change.form == Form::New {
        let mut create = create_of(&change.start, change.moved);
        if let BlockWrite::Create { block, .. } = &mut create
            && change.doubled
        {
            block.block.requires = vec![uri("x")];
            block.block.set_property(DOUBLED, string("3"));
        }
        writes.push(create);
    }
    let named = change.writes.iter().cloned();
    writes.extend(named.map(|(field, value)| write("new", field, value)));
    writes.extend((first..first + last).map(set_good));

    let expected = oracle(&change);
    let proved = device.store.blocks_proved();
    let end = device
        .store
        .apply(StoreChange {
            doc,
            expects,
            writes,
        })
        .await;
    let now = look().await;
    device.close_shares().await;
    match (&expected, &end) {
        (Ok(values), Ok(Applied::Done(_))) => {
            let LineNow::Here(line) = &now[&uri("new")] else {
                panic!("{change:?}: {:?}", now[&uri("new")]);
            };
            assert_eq!(
                normal(seen_values(&line.block)),
                normal(values.clone()),
                "{change:?}: after Done"
            );
            let LineNow::Here(line) = &now[&uri("l0x0")] else {
                panic!("{change:?}: {:?}", now[&uri("l0x0")]);
            };
            if first + last > 0 {
                let (field, value) = good(first + last - 1);
                assert_eq!(seen_values(&line.block)[field], value, "{change:?}");
            }
        }
        (Err(wrong), Ok(Applied::Never(StoreRefusal::NoValue { block, field, why }))) => {
            assert_eq!((&now, len_ops(held)), (&before.0, before.1), "{change:?}");
            assert_eq!(*block, uri("new"), "{change:?}: {why}");
            assert!(
                wrong.contains(field.as_str()),
                "{change:?}: names {field} ({why}), at fault are {wrong:?}"
            );
            assert!(!why.is_empty(), "{change:?}");
        }
        _ => panic!("{change:?}\nended with {end:?}\nexpected {expected:?}"),
    }
    let kind = match change.form {
        Form::New => "a new block",
        Form::Stored => "a stored block",
        _ => "a block of an old form",
    };
    count(format!("a change of {kind}: lands {}", expected.is_ok()));
    if expected.is_ok() {
        let proved = device.store.blocks_proved() - proved;
        count(landed("blocks proved", proved));
        if change.shared {
            count(landed("in a share, blocks proved", proved));
        }
        if change.form == Form::New && change.moved {
            count(landed("from another document", 1));
        }
        for (field, value) in &change.writes {
            if EDGES.contains(field) {
                let way = if value.is_some() {
                    "written"
                } else {
                    "removed"
                };
                count(landed(&format!("{field} {way}"), 1));
            }
        }
        if change.form == Form::New && EDGES.iter().any(|e| change.start.contains_key(*e)) {
            count(landed("a new block with edges", 1));
        }
    }
    let named = change.writes.iter().filter(|(field, _)| *field == "marks");
    if named
        .filter_map(|(_, v)| v.as_ref())
        .any(|v| apart_in_a_file(&spans_of(v)))
    {
        count("two equal marks that touch and stay two".into());
    }
    if change.form == Form::New && change.doubled {
        count("a property under the name of an edge that the block has".into());
    }
    if RESERVED.iter().any(|name| change.start.contains_key(*name)) {
        count("a property under a reserved name".into());
    }
}

fn expect(field: &str, value: Option<Value>) -> Expect {
    Expect::Field {
        block: uri("new"),
        field: BlockWriteField::parse(field).unwrap(),
        value,
    }
}

fn edge(to: &[&str]) -> Value {
    Value::Array(to.iter().map(|id| string(uri(id).as_str())).collect())
}

/// A value in each field that `kind` can have.
fn full(kind: &str) -> Values {
    let mut out: Values = [
        ("content", chars(6)),
        ("content_type", string(kind)),
        ("tags", Value::Array(vec![string("a")])),
        ("collapsed", Value::Boolean(true)),
        ("widget_only", Value::Boolean(true)),
        ("block_type", string("book")),
        ("task_state", string("TODO")),
        ("colour", string("red")),
        ("requires", edge(&["x", "y"])),
        ("advice_suppressed", edge(&["y"])),
        ("contributes_to", edge(&["x"])),
    ]
    .map(|(field, value)| (field.to_string(), value))
    .into();
    if kind == "source" {
        out.insert("source_language".into(), string("python"));
        out.insert("source_name".into(), string("q"));
        out.insert(HEADER.into(), header(&["results", "connection", "dir"]));
    } else {
        out.insert("marks".into(), marks(&[(0, 6, InlineMark::Bold)]));
    }
    out
}

/// Values that no store can hold in the field.
fn misfits() -> Vec<(&'static str, Value)> {
    let like_a_removal =
        Value::Object([("__holon_removed".to_string(), Value::Boolean(true))].into());
    vec![
        ("content", Value::Integer(1)),
        ("content_type", string("drawing")),
        ("marks", string("bold")),
        ("marks", marks(&[(0, 99, InlineMark::Bold)])),
        ("block_type", string("my thing")),
        ("collapsed", string("t")),
        ("tags", string("x")),
        ("tags", Value::Array(vec![string("a,b")])),
        ("colour", Value::Float(f64::NAN)),
        ("colour", like_a_removal),
        ("requires", string("block:x")),
        ("advice_suppressed", string("block:x")),
        ("contributes_to", string("block:x")),
        ("requires", Value::Array(vec![string("x")])),
        ("advice_suppressed", Value::Array(vec![string("")])),
        ("contributes_to", Value::Array(vec![Value::Integer(1)])),
    ]
}

/// Each field set and removed, alone and beside a shorter text, in each form;
/// each value that does not fit; and what a draw rarely makes.
fn fixed_changes() -> Vec<Change> {
    let mut out = Vec::new();
    let mut add = |form: Form, start: Values, writes: Vec<(&'static str, Option<Value>)>| {
        let n = out.len();
        out.push(Change {
            form,
            start: held_by(form, start),
            writes,
            beside: Good {
                before: n % 2,
                after: n / 2 % 2,
                proved: n % 3 == 0,
            },
            // A share takes half a second.
            shared: n % 41 == 0,
            moved: n % 7 == 0,
            doubled: false,
        });
    };
    for form in FORMS {
        for kind in ["text", "source"] {
            for field in FIELDS {
                let other = match field {
                    "content" => chars(9),
                    "content_type" => string("image"),
                    "marks" => marks(&[(1, 3, InlineMark::Italic)]),
                    "tags" => Value::Array(vec![string("b"), string("c")]),
                    "collapsed" | "widget_only" => Value::Boolean(false),
                    "colour" => Value::Integer(7),
                    "requires" => edge(&["z", "x", "z"]),
                    "advice_suppressed" | "contributes_to" => edge(&["z"]),
                    HEADER => header(&["var", "dir"]),
                    _ => string("other"),
                };
                for value in [Some(other), None] {
                    add(form, full(kind), vec![(field, value.clone())]);
                    let mut both = vec![("content", Some(chars(4))), (field, value)];
                    if out_of_order(field) {
                        both.reverse();
                    }
                    add(form, full(kind), both);
                }
            }
        }
    }
    for (field, value) in misfits() {
        add(
            Form::Stored,
            full("text"),
            vec![(field, Some(value.clone()))],
        );
        add(Form::New, full("text"), vec![(field, Some(value.clone()))]);
        // A new block has no slot for these.
        let bad_ids = EDGES.contains(&field) && matches!(value, Value::Array(_));
        if !["content", "content_type"].contains(&field) && value != string("bold") && !bad_ids {
            let mut start = full("text");
            start.insert(field.into(), value);
            if field != "tags" || matches!(start["tags"], Value::Array(_)) {
                add(Form::New, start, vec![]);
            }
        }
    }
    let reserved = RESERVED.map(|name| (name, string("3 m")));
    for (field, value) in [("colour", Value::REMOVED)].into_iter().chain(reserved) {
        let mut start = full("text");
        start.insert(field.into(), value);
        add(Form::New, start, vec![]);
    }
    // Nothing else in these blocks asks for a proof.
    for field in RESERVED.into_iter().chain(EDGES) {
        let start = [
            ("content", chars(3)),
            ("content_type", string("text")),
            (field, string("3 m")),
        ];
        let start = start.map(|(field, v)| (field.to_string(), v)).into();
        add(Form::New, start, vec![]);
    }
    let removed = vec![("colour", Some(Value::REMOVED))];
    add(Form::Stored, full("text"), removed);
    for form in FORMS {
        let blue = vec![("colour", Some(string("blue")))];
        add(form, full("text"), blue);
    }
    let to_text = vec![
        ("content_type", Some(string("text"))),
        ("source_language", None),
        ("source_name", None),
    ];
    let to_source = vec![
        ("content_type", Some(string("source"))),
        ("marks", None),
        ("source_language", Some(string("sql"))),
    ];
    let touching = marks(&[
        (0, 2, InlineMark::Bold),
        (2, 4, InlineMark::Bold),
        (3, 5, InlineMark::Bold),
    ]);
    let link = |name: &str| InlineMark::Link {
        target: EntityRef::Name { name: name.into() },
        label: "ab".into(),
    };
    let equal_links = marks(&[(0, 2, link("a")), (2, 4, link("a"))]);
    let other_links = marks(&[(0, 2, link("a")), (2, 4, link("b"))]);
    let equal_subs = marks(&[(1, 2, InlineMark::Sub), (2, 3, InlineMark::Sub)]);
    let mut start = full("text");
    start.insert("marks".into(), equal_links.clone());
    add(Form::New, start, vec![]);
    for form in FORMS {
        for links in [&equal_links, &other_links, &equal_subs] {
            add(form, full("text"), vec![("marks", Some(links.clone()))]);
        }
        add(form, full("source"), to_text.clone());
        add(form, full("text"), to_source.clone());
        add(form, full("text"), vec![("marks", Some(touching.clone()))]);
        for value in [
            Value::DateTime("2026-12-23T01:00:00Z".into()),
            Value::Json("{\"a\":1}".into()),
            Value::Null,
        ] {
            add(form, full("text"), vec![("colour", Some(value))]);
        }
    }
    let one = |form: Form, field: &'static str, value: Value| Change {
        form,
        start: full("text"),
        writes: vec![(field, Some(value))],
        beside: Good {
            before: 0,
            after: 0,
            proved: false,
        },
        shared: form != Form::New,
        moved: false,
        doubled: form == Form::New,
    };
    out.extend([
        one(Form::Stored, "colour", string("blue")),
        one(Form::Stored, "requires", edge(&["z"])),
        one(Form::New, "colour", string("blue")),
    ]);
    out
}

fn out_of_order(field: &str) -> bool {
    FIELDS.iter().position(|f| *f == field).unwrap() % 2 == 1
}

fn drawn_value(field: &'static str) -> BoxedStrategy<Option<Value>> {
    let some = match field {
        "content" => (0usize..12).prop_map(chars).boxed(),
        "content_type" => prop::sample::select(vec!["text", "text", "source", "image"])
            .prop_map(string)
            .boxed(),
        "marks" => {
            let link = |target| InlineMark::Link {
                target,
                label: "l".into(),
            };
            let kinds = vec![
                InlineMark::Bold,
                InlineMark::Italic,
                InlineMark::Code,
                InlineMark::Verbatim,
                InlineMark::Strike,
                InlineMark::Underline,
                InlineMark::Sub,
                InlineMark::Super,
                link(EntityRef::External {
                    url: "https://a.example".into(),
                }),
                link(EntityRef::Scheme {
                    raw: "block:x".into(),
                }),
                link(EntityRef::Name { name: "a b".into() }),
            ];
            let span = (0usize..4, 1usize..5, prop::sample::select(kinds))
                .prop_map(|(start, len, mark)| (start, start + len, mark));
            (prop::collection::vec(span, 0..4), prop::bool::weighted(0.3))
                .prop_map(|(mut spans, twice)| {
                    if let Some((start, end, mark)) = spans.first().cloned()
                        && twice
                    {
                        spans.insert(1, (end, 2 * end - start, mark));
                    }
                    // Two marks of one kind on one character: the store keeps
                    // one of them.
                    let mut kept: Vec<(usize, usize, InlineMark)> = Vec::new();
                    for (start, end, mark) in spans {
                        let free = |(s, e, m): &(usize, usize, InlineMark)| {
                            m.loro_key() != mark.loro_key() || *e <= start || end <= *s
                        };
                        if kept.iter().all(free) {
                            kept.push((start, end, mark));
                        }
                    }
                    marks(&kept)
                })
                .boxed()
        }
        "source_language" => prop::sample::select(vec!["python", "sql", "holon_prql"])
            .prop_map(string)
            .boxed(),
        "tags" => prop::sample::subsequence(vec!["a", "b", "Page2"], 0..4)
            .prop_map(|tags| Value::Array(tags.into_iter().map(string).collect()))
            .boxed(),
        "collapsed" | "widget_only" => any::<bool>().prop_map(Value::Boolean).boxed(),
        HEADER => prop::sample::subsequence(vec!["connection", "dir", "results", "var"], 0..5)
            .prop_shuffle()
            .prop_map(|names| header(&names))
            .boxed(),
        "requires" | "advice_suppressed" | "contributes_to" => {
            prop::collection::vec(prop::sample::select(vec!["x", "y", "z"]), 0..4)
                .prop_map(|to| edge(&to))
                .boxed()
        }
        "colour" => prop_oneof![
            "[a-z \n]{0,4}".prop_map(Value::String),
            any::<i64>().prop_map(Value::Integer),
            Just(Value::Float(1.5)),
            Just(Value::Array(vec![string("x"), Value::Integer(1)])),
        ]
        .boxed(),
        _ => prop::sample::select(vec!["one", "two"])
            .prop_map(string)
            .boxed(),
    };
    prop::option::weighted(0.7, some).boxed()
}

fn drawn_good() -> impl Strategy<Value = Good> {
    (0usize..3, 0usize..2, any::<bool>()).prop_map(|(before, after, proved)| Good {
        before,
        after,
        proved,
    })
}

/// Only values that no store refuses.
fn plain_change() -> impl Strategy<Value = Change> {
    let field = prop::sample::select(vec!["content", "colour"]);
    let write = (field, "[a-z \n]{0,4}").prop_map(|(field, v)| (field, Some(Value::String(v))));
    let writes = prop::collection::vec(write, 1..4);
    let form = prop::sample::select(FORMS.to_vec());
    let shared = prop::bool::weighted(0.2);
    (form, writes, drawn_good(), shared).prop_map(|(form, writes, beside, shared)| {
        let start = [
            ("content", chars(3)),
            ("content_type", string("text")),
            ("colour", string("red")),
        ];
        let start = start.map(|(field, v)| (field.to_string(), v)).into();
        Change {
            form,
            start: held_by(form, start),
            writes,
            beside,
            shared,
            moved: false,
            doubled: false,
        }
    })
}

fn drawn_change() -> impl Strategy<Value = Change> {
    let start: Vec<_> = FIELDS
        .into_iter()
        .map(|field| drawn_value(field).prop_map(move |v| (field, v)))
        .collect();
    let good = prop::sample::select(FIELDS.to_vec())
        .prop_flat_map(|field| (Just(field), drawn_value(field)));
    let misfit = prop::sample::select(misfits()).prop_map(|(field, v)| (field, Some(v)));
    let writes = prop::collection::vec(prop_oneof![15 => good, 1 => misfit], 1..5);
    let form = prop_oneof![
        Just(Form::New),
        Just(Form::Stored),
        prop::sample::select(FORMS.to_vec())
    ];
    let reserved = prop::option::weighted(0.1, prop::sample::select(RESERVED.to_vec()));
    let create = (any::<bool>(), prop::bool::weighted(0.1));
    let block = (form, start, reserved, prop::bool::weighted(0.2));
    (block, writes, drawn_good(), create).prop_map(|(block, writes, beside, (moved, doubled))| {
        let (form, start, reserved, shared) = block;
        let mut values: Values = start
            .into_iter()
            .filter_map(|(field, v)| Some((field.to_string(), v?)))
            .collect();
        values.entry("content".into()).or_insert(chars(3));
        values
            .entry("content_type".into())
            .or_insert(string("text"));
        for field in apart(&values) {
            values.remove(field);
        }
        values.extend(reserved.map(|name| (name.to_string(), string("3 m"))));
        Change {
            form,
            start: held_by(form, values),
            writes,
            beside,
            shared,
            moved,
            doubled,
        }
    })
}

/// After `Done` the view shows each value that the change names, also a removed
/// one, and no other value is changed. A change with one value that the store
/// cannot hold is `Never`, names it, and writes nothing.
#[test]
fn done_means_that_each_value_is_in_the_store() {
    let rt = runtime();
    let mut failed = BTreeMap::new();
    for change in fixed_changes() {
        let name = format!("{:?} {:?}", change.form, change.writes);
        let one = std::panic::AssertUnwindSafe(|| rt.block_on(one_change(change)));
        if let Err(e) = std::panic::catch_unwind(one) {
            let why = e
                .downcast_ref::<String>()
                .cloned()
                .unwrap_or_else(|| "a panic without a text".into());
            failed.insert(name, why);
        }
    }
    let mut runner = TestRunner::new(Config {
        cases: 256,
        failure_persistence: None,
        ..Config::default()
    });
    let ways = [
        landed("blocks proved", 0),
        landed("blocks proved", 1),
        landed("blocks proved", 2),
        landed("in a share, blocks proved", 0),
        landed("in a share, blocks proved", 1),
        landed("from another document", 1),
        landed("a new block with edges", 1),
        "two equal marks that touch and stay two".to_string(),
        "a property under a reserved name".to_string(),
        "a property under the name of an edge that the block has".to_string(),
        landed("requires written", 1),
        landed("requires removed", 1),
        landed("advice_suppressed written", 1),
        landed("advice_suppressed removed", 1),
        landed("contributes_to written", 1),
        landed("contributes_to removed", 1),
    ];
    // Too few in 256 cases to be sure of one.
    let rare = [&ways[3..4], &ways[7..8], &ways[9..]].concat();
    let count_of = |way: &String| counts().lock().unwrap().get(way).copied().unwrap_or(0);
    let fixed = ways.each_ref().map(count_of);
    let changes = prop_oneof![3 => drawn_change(), 1 => plain_change()];
    let drawn = runner.run(&changes, |change| {
        rt.block_on(one_change(change));
        Ok(())
    });
    for name in failed.keys() {
        println!("FAILED {name}");
    }
    assert!(
        failed.is_empty() && drawn.is_ok(),
        "{} fixed changes fail, the first: {:?}\ndrawn: {drawn:?}",
        failed.len(),
        failed.first_key_value()
    );
    for (way, fixed) in ways.iter().zip(fixed) {
        let drawn = count_of(way) - fixed;
        println!("COUNT {way}: {fixed} fixed, {drawn} drawn");
        assert!(fixed > 0 && (drawn > 0 || rare.contains(way)), "{way}");
    }
}

/// Two live nodes of `l0x0` on `p0`, one below the other, and the page `inner`
/// below it.
fn put_l0x0_below_itself(global: &LoroDocument) {
    raw(global, |doc, tree, node| {
        let (line, page) = (node("l0x0"), node("p0"));
        raw_node(doc, tree, line, 0, "inner")?;
        let inner = tree.children(line).unwrap()[0];
        tree.get_meta(inner)?.insert("tags", "[\"Page\"]")?;
        raw_node(doc, tree, page, 0, "l0x0")?;
        let twin = tree.children(page).unwrap()[0];
        tree.mov(line, twin)?;
        Ok(())
    });
}

/// Example, not a property: one state, which only a merge leaves. The page with
/// the block and the page below it are damaged, and every other one is told.
#[test]
fn a_block_below_a_node_with_its_own_id_holds_only_its_own_pages() {
    runtime().block_on(async {
        let dir = TempDir::new().unwrap();
        let device = open_store(dir.path());
        let global = device.global().await;
        seed(&global, &Model::new(&[1, 1]).seed());
        put_l0x0_below_itself(&global);
        let wants = Wants {
            pages: ["p0", "inner", "p1"].map(uri).to_vec(),
            lines: ["l0x0", "l1x0"]
                .map(|line| WantedLine {
                    line: uri(line),
                    in_base: true,
                })
                .to_vec(),
            known: None,
        };
        let view = device.store.view(&wants).await.unwrap();
        for page in &view.pages[..2] {
            assert!(
                matches!(page, PageView::Damaged { block, .. } if *block == uri("l0x0")),
                "{page:?}"
            );
        }
        assert!(
            matches!(view.pages[2], PageView::Loaded { .. }),
            "{:?}",
            view.pages[2]
        );
        assert_eq!(view.lines[&uri("l0x0")], LineNow::NotLoaded);
        assert!(matches!(view.lines[&uri("l1x0")], LineNow::Here(_)));
    });
}

/// Exhaustive over the writes, not a property. Two live nodes carry one id,
/// one below the other, as a merge of two devices can leave them.
#[test]
fn a_block_below_a_node_with_its_own_id_ends_the_call() {
    let writes = [
        set("l0x0", "content", string("wnew")),
        BlockWrite::Move {
            block: uri("l1x0"),
            place: Place {
                parent: uri("l0x0"),
                after: None,
            },
        },
        BlockWrite::Delete(uri("p0")),
    ];
    for write in writes {
        let name = format!("{write:?}");
        let (tell, told) = std::sync::mpsc::channel();
        // Its own thread: a call that goes round for ever gives no way to end
        // it.
        std::thread::spawn(move || {
            let end = runtime().block_on(async {
                let dir = TempDir::new().unwrap();
                let device = open_store(dir.path());
                let global = device.global().await;
                seed(&global, &Model::new(&[1, 1]).seed());
                put_l0x0_below_itself(&global);
                let before = len_ops(&global);
                let applied = apply(&device, &StoreDoc::Global, vec![write]).await;
                (applied, len_ops(&global) - before)
            });
            tell.send(end).expect("the test waits for the end");
        });
        let end = told
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|e| panic!("hang guard: {name} does not end: {e}"));
        assert_eq!(end, (Applied::Stale(vec![uri("l0x0")]), 0), "{name}");
    }
}

// ---- the place of a page among damaged neighbours ----

/// What stands below a folder, in the order of the document.
#[derive(Clone, Debug)]
enum Neighbour {
    Page,
    Line(&'static str),
    /// A node without an id.
    Nameless,
}

#[derive(Clone, Debug)]
struct Folder {
    neighbours: Vec<Neighbour>,
    /// A second node of one of the named neighbours: which, and its place.
    twins: Vec<(Index, Index)>,
    /// The place of a page with two nodes, one below the other.
    damaged: Vec<Index>,
    /// The folder has two nodes, and the second holds the neighbours from here.
    split: Option<Index>,
}

fn folder() -> impl Strategy<Value = Folder> {
    let neighbour = prop_oneof![
        8 => Just(Neighbour::Page),
        6 => prop::sample::select(vec!["text", "image", "source"]).prop_map(Neighbour::Line),
        1 => Just(Neighbour::Nameless),
    ];
    (
        prop::collection::vec(neighbour, 1..10),
        prop::collection::vec(any::<(Index, Index)>(), 0..3),
        prop::collection::vec(any::<Index>(), 0..4),
        any::<Option<Index>>(),
    )
        .prop_map(|(neighbours, twins, damaged, split)| Folder {
            neighbours,
            twins,
            damaged,
            split,
        })
}

/// A node below the folder, as the test wrote it.
#[derive(Clone, Debug)]
struct Stands {
    node: loro::TreeID,
    id: Option<String>,
    rank: u8,
    shown: bool,
}

async fn look_below_a_folder(drawn: Folder) {
    let dir = TempDir::new().unwrap();
    let device = open_store(dir.path());
    let global = device.global().await;
    seed(&global, &[("folder".into(), None, "wfolder".into(), true)]);
    let mut stand: Vec<Stands> = Vec::new();
    let (mut pages, mut lines, mut damaged) = (vec![], vec![], vec![]);
    raw(&global, |doc, tree, node| {
        let folder = node("folder");
        let tag = |n: loro::TreeID| tree.get_meta(n)?.insert("tags", "[\"Page\"]");
        for (i, neighbour) in drawn.neighbours.iter().enumerate() {
            let id = format!("n{i}");
            let mut rank = 2;
            match neighbour {
                Neighbour::Nameless => {
                    tree.create_at(folder, i)?;
                }
                Neighbour::Page => {
                    raw_node(doc, tree, folder, i, &id)?;
                    pages.push(id.clone());
                }
                Neighbour::Line(kind) => {
                    raw_node(doc, tree, folder, i, &id)?;
                    lines.push(id.clone());
                    rank = ["source", "image", "text"]
                        .iter()
                        .position(|k| k == kind)
                        .unwrap() as u8;
                }
            }
            let new = tree.children(folder).unwrap()[i];
            match neighbour {
                Neighbour::Page => tag(new)?,
                Neighbour::Line(kind) => tree.get_meta(new)?.insert("content_type", *kind)?,
                Neighbour::Nameless => {}
            }
            let id = (!matches!(neighbour, Neighbour::Nameless)).then_some(id);
            stand.push(Stands {
                node: new,
                id,
                rank,
                shown: true,
            });
        }
        let named: Vec<Stands> = stand.iter().filter(|s| s.id.is_some()).cloned().collect();
        for (of, at) in &drawn.twins {
            if named.is_empty() {
                continue;
            }
            let of = of.get(&named);
            let at = at.index(stand.len() + 1);
            raw_node(doc, tree, folder, at, of.id.as_ref().unwrap())?;
            let node = tree.children(folder).unwrap()[at];
            stand.insert(
                at,
                Stands {
                    node,
                    id: None,
                    rank: 2,
                    shown: false,
                },
            );
        }
        for (i, at) in drawn.damaged.iter().enumerate() {
            let id = format!("damaged{i}");
            let end = stand.len();
            raw_node(doc, tree, folder, end, &id)?;
            let inner = tree.children(folder).unwrap()[end];
            let at = at.index(end + 1);
            raw_node(doc, tree, folder, at, &id)?;
            let outer = tree.children(folder).unwrap()[at];
            tag(inner)?;
            tag(outer)?;
            tree.mov(inner, outer)?;
            stand.insert(
                at,
                Stands {
                    node: outer,
                    id: None,
                    rank: 2,
                    shown: false,
                },
            );
            damaged.push(id);
        }
        if let Some(from) = drawn.split {
            raw_node(doc, tree, folder, 0, "folder")?;
            let second = tree.children(folder).unwrap()[0];
            tree.mov(second, None::<loro::TreeID>)?;
            tag(second)?;
            let from = from.index(stand.len());
            for (i, s) in stand[from..].iter().enumerate() {
                tree.mov_to(s.node, second, i)?;
            }
        }
        Ok(())
    });
    // The full walk: every shown node, sorted by its rank.
    let mut order: Vec<&Stands> = stand.iter().filter(|s| s.shown).collect();
    order.sort_by_key(|s| s.rank);
    let expected = |id: &str| -> Option<Place> {
        let at = order
            .iter()
            .position(|s| s.id.as_deref() == Some(id))
            .unwrap();
        let after = match at.checked_sub(1).map(|i| order[i]) {
            None => None,
            Some(before) => Some(uri(before.id.as_ref()?)),
        };
        Some(Place {
            parent: uri("folder"),
            after,
        })
    };
    for page in &pages {
        let start = device.store.lists_read();
        let seen = view(&device, std::slice::from_ref(page), &[], None).await;
        let read = device.store.lists_read() - start;
        assert!(
            read <= 2,
            "the look at {page} read {read} lists, its own and its folder's are enough"
        );
        match (&seen.pages[0], expected(page)) {
            (PageView::Loaded { blocks, .. }, Some(place)) => {
                assert_eq!(blocks[0].place, place, "the place of {page} in {drawn:?}");
                count(format!(
                    "folder: told beside a damaged page {}",
                    !damaged.is_empty()
                ));
            }
            (PageView::OrderNotKnown, None) => count("folder: behind a node without a name".into()),
            (seen, place) => panic!("{page} is {seen:?}, not at {place:?}, in {drawn:?}"),
        }
    }
    let start = device.store.lists_read();
    let wanted: Vec<&str> = lines.iter().map(String::as_str).collect();
    let seen = view(&device, &[], &wanted, None).await;
    let read = device.store.lists_read() - start;
    assert!(
        read <= 1,
        "{} lines below one block read {read} lists",
        lines.len()
    );
    for line in &lines {
        match (&seen.lines[&uri(line)], expected(line)) {
            (LineNow::Elsewhere { block, .. }, Some(place)) => {
                assert_eq!(block.place, place, "the place of {line} in {drawn:?}");
            }
            (LineNow::NotHeld, None) => {}
            (seen, place) => panic!("{line} is {seen:?}, not at {place:?}, in {drawn:?}"),
        }
    }
    // Nobody looks at a neighbour, and the refusal names the page itself.
    for page in &damaged {
        let seen = view(&device, std::slice::from_ref(page), &[page], None).await;
        assert!(
            matches!(&seen.pages[0], PageView::Damaged { block, .. } if *block == uri(page)),
            "{page} is {:?} in {drawn:?}",
            seen.pages[0]
        );
        assert_eq!(
            seen.lines[&uri(page)],
            LineNow::NotLoaded,
            "{page} in {drawn:?}"
        );
        count("folder: damaged page refused".into());
    }
    if drawn.split.is_some() {
        count("folder: two nodes".into());
    }
}

/// What no other test assures: a page with a damaged neighbour is told at the
/// place that a walk of the whole folder gives, and the damaged page is refused
/// also when nobody looks at a neighbour.
#[test]
fn a_damaged_page_holds_back_only_itself_in_its_folder() {
    let rt = runtime();
    for n in [10, 100] {
        rt.block_on(look_below_a_folder(Folder {
            neighbours: vec![Neighbour::Line("text"); n],
            twins: vec![],
            damaged: vec![],
            split: None,
        }));
    }
    let mut runner = TestRunner::new(Config {
        cases: 256,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&folder(), |drawn| {
            rt.block_on(look_below_a_folder(drawn));
            Ok(())
        })
        .unwrap();
    let seen = counts().lock().unwrap();
    for case in [
        "told beside a damaged page true",
        "told beside a damaged page false",
        "behind a node without a name",
        "damaged page refused",
        "two nodes",
    ] {
        let n = seen.get(&format!("folder: {case}")).copied();
        println!("folder: {case}: {n:?}");
        assert!(n.is_some(), "never drawn: {case}");
    }
}
