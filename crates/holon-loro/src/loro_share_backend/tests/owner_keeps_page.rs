//! An owner who stops a share keeps the page.
//!
//! The generators, the raw view of a document and the two-device rig live
//! here once, for every property about the end of an owner's share.

use std::collections::BTreeMap;

use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::SourceBlock;
use holon_api::repository::CoreOperations;
use loro::Container;
use loro::ContainerTrait;
use loro::LoroValue;
use proptest::prelude::*;

use super::*;
use crate::loro_document::LoroDocument;

mod at_each_step;
mod beside_the_owners_end;

type CaseResult = std::result::Result<(), String>;

// ---- What a case draws ----

/// One of the lines that the page has when the pick is used.
#[derive(Clone, Copy, Debug)]
pub(super) struct Pick(usize);

impl Pick {
    fn index(self, len: usize) -> usize {
        self.0 % len
    }

    fn get<T>(self, from: &[T]) -> &T {
        &from[self.index(from.len())]
    }
}

fn drawn_pick() -> impl Strategy<Value = Pick> {
    (0usize..64).prop_map(Pick)
}

#[derive(Clone, Debug)]
pub(super) struct DrawnLine {
    /// Which of the lines before it is its parent.
    parent: Pick,
    content: BlockContent,
    properties: HashMap<String, Value>,
    edges: BlockEdges,
    times: (i64, i64),
    /// List containers under the line, a kind that no writer uses today.
    lists: bool,
    /// The line holds the share's mark as a property, as after an ingest of
    /// the page's file.
    marked_as_shared: bool,
}

#[derive(Clone, Debug)]
pub(super) struct DrawnPage {
    kind: SharedKind,
    root: DrawnLine,
    lines: Vec<DrawnLine>,
    brothers_before: usize,
    brothers_after: usize,
    /// A block that hangs under a plain block when it is shared.
    under_plain_block: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Who {
    Owner,
    Guest,
}

#[derive(Clone, Debug)]
pub(super) enum Edit {
    Write {
        line: Pick,
        content: BlockContent,
    },
    Add {
        parent: Pick,
        line: DrawnLine,
    },
    Move {
        line: Pick,
        parent: Pick,
        after: Option<Pick>,
    },
    Delete {
        line: Pick,
    },
    /// Removes every property of a line.
    DropProperties {
        line: Pick,
    },
    /// The owner moves the page among its brothers.
    PlacePage {
        after: Option<Pick>,
    },
    /// The owner writes a new brother of the page.
    AddBrother {
        after: Option<Pick>,
    },
}

#[derive(Clone, Debug)]
pub(super) struct SharedLife {
    page: DrawnPage,
    edits: Vec<(Who, Edit)>,
    /// The owner ends the share while the rows wait for the last edits.
    ends_at_once: bool,
    /// Before which of the edits, or after the last, an end of the share
    /// fails in its first step.
    /// `false`: the share is older than the record of who shared first.
    role_recorded: bool,
    failed_end: Option<(Pick, FailedEnd)>,
}

fn drawn_words() -> impl Strategy<Value = String> {
    proptest::string::string_regex("[a-zé🍳]{1,6}( [a-zü]{1,5}){0,2}").unwrap()
}

fn marked(text: String, from: Pick, to: Pick, mark: InlineMark) -> BlockContent {
    let len = text.chars().count();
    let (a, b) = (from.index(len), to.index(len));
    let marks = vec![MarkSpan::new(a.min(b), a.max(b) + 1, mark)];
    BlockContent::RichText { text, marks }
}

pub(super) fn drawn_content() -> impl Strategy<Value = BlockContent> {
    let mark = prop_oneof![
        Just(InlineMark::Bold),
        Just(InlineMark::Code),
        "[a-z]{1,5}".prop_map(|name| InlineMark::Link {
            target: holon_api::inline_mark::EntityRef::External {
                url: format!("https://example.invalid/{name}"),
            },
            label: name,
        }),
    ];
    prop_oneof![
        1 => Just(BlockContent::Text { raw: String::new() }),
        3 => drawn_words().prop_map(|raw| BlockContent::Text { raw }),
        4 => (drawn_words(), drawn_pick(), drawn_pick(), mark)
            .prop_map(|(text, from, to, mark)| marked(text, from, to, mark)),
        2 => (drawn_words(), proptest::option::of("[a-z]{1,5}")).prop_map(|(source, name)| {
            BlockContent::Source(SourceBlock {
                language: Some("python".into()),
                source: format!("{source}\n  print(1)"),
                name,
                header_args: HashMap::from([("results".into(), Value::String("table".into()))]),
            })
        }),
        1 => "[a-z]{1,5}".prop_map(|n| BlockContent::Image { path: format!("attachments/{n}.png") }),
    ]
}

fn drawn_edges() -> impl Strategy<Value = BlockEdges> {
    let targets =
        || proptest::collection::vec("[a-z]{1,4}".prop_map(|t| EntityUri::block(&t)), 0..3);
    (
        proptest::sample::subsequence(vec!["decision", "two_words"], 0..=2),
        targets(),
        targets(),
        targets(),
    )
        .prop_map(
            |(tags, requires, advice_suppressed, contributes_to)| BlockEdges {
                tags: holon_api::Tags::from_tag_iter(tags.into_iter().map(str::to_string)),
                requires,
                advice_suppressed,
                contributes_to,
            },
        )
}

pub(super) fn drawn_line() -> impl Strategy<Value = DrawnLine> {
    let property = prop_oneof![
        Just((
            "_drawer_order".to_string(),
            Value::String("effort,note".into())
        )),
        Just(("empty".to_string(), Value::String(String::new()))),
        Just(("note".to_string(), Value::String("one\ntwo".into()))),
        (1i64..9).prop_map(|n| ("effort".to_string(), Value::Integer(n))),
    ];
    (
        drawn_pick(),
        drawn_content(),
        proptest::collection::vec(property, 0..4),
        drawn_edges(),
        (1i64..1_000_000, 1i64..1_000_000),
        proptest::bool::weighted(0.2),
        proptest::bool::weighted(0.2),
    )
        .prop_map(
            |(parent, content, properties, edges, times, lists, marked_as_shared)| DrawnLine {
                parent,
                content,
                properties: properties.into_iter().collect(),
                edges,
                times,
                lists,
                marked_as_shared,
            },
        )
}

pub(super) fn drawn_page() -> impl Strategy<Value = DrawnPage> {
    (
        prop_oneof![Just(SharedKind::Page), Just(SharedKind::Block)],
        drawn_line(),
        proptest::collection::vec(drawn_line(), 0..12),
        0usize..3,
        0usize..3,
        any::<bool>(),
    )
        .prop_map(
            |(kind, mut root, lines, brothers_before, brothers_after, plain)| {
                let under_plain_block = plain && matches!(kind, SharedKind::Block);
                if matches!(kind, SharedKind::Page) {
                    root.content = BlockContent::Text {
                        raw: "Recipes é".into(),
                    };
                    let tags = root.edges.tags.to_vec();
                    root.edges.tags = holon_api::Tags::from_tag_iter(
                        tags.into_iter()
                            .chain([holon_api::block::PAGE_TAG.to_string()]),
                    );
                }
                DrawnPage {
                    kind,
                    root,
                    lines,
                    brothers_before,
                    brothers_after,
                    under_plain_block,
                }
            },
        )
}

fn drawn_edit() -> impl Strategy<Value = Edit> {
    let index = drawn_pick;
    prop_oneof![
        3 => (index(), drawn_content()).prop_map(|(line, content)| Edit::Write { line, content }),
        2 => (index(), drawn_line()).prop_map(|(parent, line)| Edit::Add { parent, line }),
        3 => (index(), index(), proptest::option::of(index()))
            .prop_map(|(line, parent, after)| Edit::Move { line, parent, after }),
        1 => index().prop_map(|line| Edit::Delete { line }),
        1 => index().prop_map(|line| Edit::DropProperties { line }),
    ]
}

/// An edit beside the shared page, where only its owner sees it.
fn drawn_edit_beside() -> impl Strategy<Value = Edit> {
    let after = || proptest::option::of(drawn_pick());
    prop_oneof![
        after().prop_map(|after| Edit::PlacePage { after }),
        after().prop_map(|after| Edit::AddBrother { after }),
    ]
}

/// Why the first end of a share fails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FailedEnd {
    /// A sync of the share panicked.
    PanickedSync,
    FileHeld,
    /// The hold begins after the end asked for the first time.
    FileHeldMeanwhile,
}

impl FailedEnd {
    const ALL: [Self; 3] = [Self::PanickedSync, Self::FileHeld, Self::FileHeldMeanwhile];
}

/// The file sync of the owner: its next answers, then "not held".
#[derive(Default)]
struct PageFile(std::sync::Mutex<std::collections::VecDeque<Option<String>>>);

const HOLD: &str = "Holon holds no Base for the file";

#[async_trait]
impl holon_filesystem::ShareFileHolds for PageFile {
    async fn hold_of(&self, _page: &EntityUri) -> anyhow::Result<Option<String>> {
        Ok(self.0.lock().unwrap().pop_front().flatten())
    }
}

fn shared_life() -> impl Strategy<Value = SharedLife> {
    let who = prop_oneof![Just(Who::Owner), Just(Who::Guest)];
    let edit = prop_oneof![
        3 => (who, drawn_edit()),
        1 => (Just(Who::Owner), drawn_edit_beside()),
    ];
    (
        drawn_page(),
        proptest::collection::vec(edit, 0..6),
        any::<bool>(),
        proptest::bool::weighted(0.7),
        proptest::option::of((drawn_pick(), proptest::sample::select(&FailedEnd::ALL[..]))),
    )
        .prop_map(
            |(page, edits, ends_at_once, role_recorded, failed_end)| SharedLife {
                page,
                edits,
                ends_at_once,
                role_recorded,
                failed_end,
            },
        )
}

// ---- The raw view of a document ----

/// A line as the document holds it: every key of its `meta` by the kind of
/// its container, read without the block model, which drops times and empty
/// values.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RawLine {
    id: String,
    meta: BTreeMap<String, RawValue>,
    children: Vec<RawLine>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum RawValue {
    Plain(LoroValue),
    Text(ChildKind, String),
    Map(ChildKind, BTreeMap<String, RawValue>),
    List(Vec<LoroValue>),
    MovableList(Vec<LoroValue>),
}

/// Whether two devices that make the child at the same time get one child.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ChildKind {
    Mergeable,
    Own,
}

fn child_kind(id: loro::ContainerID) -> ChildKind {
    match id {
        loro::ContainerID::Root { .. } => ChildKind::Mergeable,
        loro::ContainerID::Normal { .. } => ChildKind::Own,
    }
}

fn raw_map(map: &loro::LoroMap) -> BTreeMap<String, RawValue> {
    map.keys()
        .map(|key| {
            let value = match map.get(&key).expect("a key that `keys` names") {
                loro::ValueOrContainer::Value(v) => RawValue::Plain(v),
                loro::ValueOrContainer::Container(Container::Text(t)) => {
                    RawValue::Text(child_kind(t.id()), format!("{:?}", t.get_richtext_value()))
                }
                loro::ValueOrContainer::Container(Container::Map(m)) => {
                    RawValue::Map(child_kind(m.id()), raw_map(&m))
                }
                loro::ValueOrContainer::Container(Container::List(l)) => RawValue::List(l.to_vec()),
                loro::ValueOrContainer::Container(Container::MovableList(l)) => {
                    RawValue::MovableList(match l.get_deep_value() {
                        LoroValue::List(items) => items.to_vec(),
                        other => panic!("a movable list reads as {other:?}"),
                    })
                }
                other => panic!("no raw view of {key}: {other:?}"),
            };
            (key.to_string(), value)
        })
        .collect()
}

fn raw_line(tree: &loro::LoroTree, node: TreeID) -> RawLine {
    let mut meta = raw_map(&tree.get_meta(node).unwrap());
    meta.remove(crate::loro_backend::STABLE_ID);
    RawLine {
        id: read_stable_id(tree, node).expect("a settled line has an id"),
        meta,
        children: raw_children(tree, tree.children(node).unwrap_or_default()),
    }
}

fn raw_children(tree: &loro::LoroTree, nodes: Vec<TreeID>) -> Vec<RawLine> {
    nodes.into_iter().map(|n| raw_line(tree, n)).collect()
}

pub(super) fn raw_forest(doc: &LoroDocument) -> Vec<RawLine> {
    doc.with_read(|doc| {
        let tree = doc.get_tree(crate::loro_backend::TREE_NAME);
        Ok(raw_children(&tree, tree.roots()))
    })
    .unwrap()
}

impl RawLine {
    fn walk<'a>(&'a self, out: &mut Vec<&'a RawLine>) {
        out.push(self);
        self.children.iter().for_each(|c| c.walk(out));
    }

    fn properties(&self) -> Vec<&String> {
        match self.meta.get("properties_map") {
            Some(RawValue::Map(_, properties)) => properties.keys().collect(),
            None => Vec::new(),
            other => panic!("the properties of {} are {other:?}", self.id),
        }
    }

    /// A line whose id an earlier line has gets a new one: two roots of a share
    /// can be the same line, made again on two devices.
    fn with_ids_once(mut self, seen: &mut HashSet<String>) -> Self {
        let mut level = vec![&mut self];
        while !level.is_empty() {
            let mut below = Vec::new();
            for line in level {
                if !seen.insert(line.id.clone()) {
                    line.id = NEW_ID.into();
                }
                below.extend(line.children.iter_mut());
            }
            level = below;
        }
        self
    }

    fn without_share_mark(mut self) -> Self {
        if let Some(RawValue::Map(_, properties)) = self.meta.get_mut("properties_map") {
            properties.remove(SHARED_TREE_ID_PROPERTY);
        }
        self.children = self
            .children
            .into_iter()
            .map(Self::without_share_mark)
            .collect();
        self
    }
}

/// Stands for an id that the end of a share makes.
const NEW_ID: &str = "a new id";

pub(super) fn lines_of(forest: &[RawLine]) -> Vec<&RawLine> {
    let mut out = Vec::new();
    forest.iter().for_each(|root| root.walk(&mut out));
    out
}

/// `forest` with the line `id` replaced by `page`.
fn with_page_at(forest: Vec<RawLine>, id: &str, page: Option<&RawLine>) -> Vec<RawLine> {
    forest
        .into_iter()
        .filter_map(|mut line| {
            if line.id == id {
                return page.cloned();
            }
            line.children = with_page_at(line.children, id, page);
            Some(line)
        })
        .collect()
}

// ---- The rows of the main document ----

/// The product's projection of the main document over the rows of the rig. It
/// needs the documents of a backend that takes the projection when it is made.
#[derive(Default)]
struct MainRows(std::sync::OnceLock<crate::loro_sync_controller::LoroProjection>);

impl MainRows {
    async fn attach(&self, backend: &LoroShareBackend, sql: &Arc<RecordingSqlOps>, dir: &TempDir) {
        let clock = Arc::new(holon_api::commit_clock::CommitClock::new());
        let views = holon_views::engine::ViewEngine::start(clock.clone(), |error| {
            panic!("the view engine stopped: {error}")
        });
        let projection = crate::loro_sync_controller::LoroProjection::new(
            backend.store.clone(),
            loro::Frontiers::default(),
            sql.clone(),
            sql.clone(),
            dir.path().join("rows.sync"),
            holon_api::block_read_model::BlockReadModel::new(),
            Arc::new(ConditionBus::new()),
            clock,
            Arc::new(views),
        )
        .with_shared_trees(backend.manager.clone());
        projection.install_doc_subscriptions().await.unwrap();
        projection.arm();
        assert!(self.0.set(projection).is_ok(), "one device, one projection");
    }

    fn projection(&self) -> &crate::loro_sync_controller::LoroProjection {
        self.0.get().expect("the rig attaches the device")
    }
}

#[async_trait]
impl holon_core::DownstreamProjection for MainRows {
    async fn flush(&self) -> holon_core::traits::Result<holon_core::ProjectionPass> {
        self.projection().flush().await
    }

    async fn hold_passes(&self) -> holon_core::PassHold<'_> {
        self.projection().hold_passes().await
    }

    fn disclose_degraded(&self, why: String) {
        panic!("no pass of this rig fails: {why}");
    }

    async fn consolidator_behind_sink(&self) -> holon_core::traits::Result<bool> {
        self.projection().consolidator_behind_sink().await
    }
}

#[async_trait]
impl holon_core::SinkReader for RecordingSqlOps {
    async fn read_blocks(
        &self,
    ) -> anyhow::Result<HashMap<String, holon_api::block::SnapshotBlock>> {
        let rows = self.rows.lock().unwrap();
        rows.iter()
            .map(|(id, row)| {
                let columns = holon_api::schema::BLOCK.columns_with_source();
                let (mut row, properties): (StorageEntity, StorageEntity) =
                    row.clone().into_iter().partition(|(key, _)| {
                        columns.iter().any(|(name, _)| *name == &**key)
                            || holon_api::EdgeField::ALL
                                .iter()
                                .any(|f| f.column() == &**key)
                    });
                row.insert(
                    "properties".into(),
                    Value::Object(
                        properties
                            .into_iter()
                            .map(|(key, value)| (key.to_string(), value))
                            .collect(),
                    ),
                );
                for field in holon_api::EdgeField::ALL {
                    row.entry(field.column().into())
                        .or_insert_with(|| Value::Array(Vec::new()));
                }
                row.entry("block_type".into()).or_insert(Value::Null);
                // The store stamps a row that is made without its times.
                for time in ["created_at", "updated_at"] {
                    row.entry(time.into()).or_insert(Value::Integer(0));
                }
                let sort_key = row["sort_key"].as_string().expect("a key").to_string();
                let block = holon_api::block::Block::try_from(row)?;
                Ok((
                    id.clone(),
                    holon_api::block::SnapshotBlock { block, sort_key },
                ))
            })
            .collect()
    }
}

/// The first line that the rows and the document do not say alike. A line that
/// the document holds without its times has the times of the store in its row.
fn unlike_the_document(
    held: &HashMap<String, holon_api::block::SnapshotBlock>,
    rows: &HashMap<String, holon_api::block::SnapshotBlock>,
) -> Option<String> {
    let ids: std::collections::BTreeSet<&String> = held.keys().chain(rows.keys()).collect();
    let as_row = |id: &String| {
        let mut line = held.get(id)?.clone();
        if let Some(row) = rows.get(id)
            && line.block.created_at == 0
        {
            line.block.created_at = row.block.created_at;
            line.block.updated_at = row.block.updated_at;
        }
        Some(line)
    };
    ids.into_iter()
        .find(|id| as_row(id).as_ref() != rows.get(*id))
        .map(|id| {
            format!(
                "the row of {id} is {:?}, the document holds {:?}",
                rows.get(id),
                held.get(id)
            )
        })
}

/// The first line of `forest` whose children are others, or in another order,
/// than the rows draw.
fn misdrawn(forest: &[RawLine], rows: &HashMap<String, StorageEntity>) -> Option<String> {
    let text = |row: &StorageEntity, key: &str| row[key].as_string().unwrap().to_string();
    lines_of(forest).into_iter().find_map(|line| {
        let id = format!("block:{}", line.id);
        let mut drawn: Vec<(String, &String)> = rows
            .iter()
            .filter(|(_, row)| text(row, "parent_id") == id)
            .map(|(child, row)| (text(row, "sort_key"), child))
            .collect();
        drawn.sort();
        let drawn: Vec<&str> = drawn.iter().map(|(_, child)| child.as_str()).collect();
        let held: Vec<String> = line
            .children
            .iter()
            .map(|c| format!("block:{}", c.id))
            .collect();
        (drawn != held).then(|| {
            format!("the rows draw the lines {drawn:?} under {id}, the document holds {held:?}")
        })
    })
}

// ---- The rig: an owner and a guest ----

pub(super) struct OwnedShare {
    pub(super) owner: Arc<LoroShareBackend>,
    sql: Arc<RecordingSqlOps>,
    file: Arc<PageFile>,
    guest: Option<Arc<LoroShareBackend>>,
    pub(super) id: SharedTreeId,
    /// What `unshare` takes: the page, or the container of a block share.
    pub(super) handle: String,
    /// The id of the mount's own node.
    mount: String,
    /// What another device takes to join.
    ticket: String,
    added: usize,
    dirs: Vec<TempDir>,
}

const ROOT_LINE: &str = "recipes";

async fn write_line(
    backend: &Arc<LoroShareBackend>,
    parent: &str,
    id: &str,
    line: &DrawnLine,
) -> CaseResult {
    let authority = authority_of(backend).await;
    let mut properties = line.properties.clone();
    if line.marked_as_shared {
        properties.insert(
            SHARED_TREE_ID_PROPERTY.into(),
            Value::String("the share".into()),
        );
    }
    authority
        .create_block_with_properties(
            EntityUri::block(parent),
            line.content.clone(),
            Some(EntityUri::block(id)),
            &properties,
            &line.edges,
        )
        .await
        .map_err(|e| format!("write line {id}: {e}"))?;
    let (doc, node) = authority
        .resolve_node(&format!("block:{id}"))
        .map_err(|e| format!("find line {id}: {e}"))?;
    LoroDocument::from_existing(doc, "a drawn line".to_string())
        .with_write(WriteOrigin::BlockOps, |txn| {
            let meta = txn
                .doc()
                .get_tree(crate::loro_backend::TREE_NAME)
                .get_meta(node)?;
            meta.insert("created_at", line.times.0)?;
            meta.insert("updated_at", line.times.1)?;
            if line.lists {
                let list = meta.insert_container("a_list", loro::LoroList::new())?;
                list.push("one")?;
                list.push(2)?;
                let movable =
                    meta.insert_container("a_movable_list", loro::LoroMovableList::new())?;
                movable.push("first")?;
                movable.push("second")?;
            }
            Ok(())
        })
        .map_err(|e| format!("write the raw keys of line {id}: {e:#}"))
}

impl OwnedShare {
    pub(super) async fn start(
        page: &DrawnPage,
        with_guest: bool,
    ) -> std::result::Result<Self, String> {
        let projection = Arc::new(MainRows::default());
        let file = Arc::new(PageFile::default());
        let (owner, sql, dir) =
            make_backend_with_file(Some(projection.clone()), Some(file.clone()));
        projection.attach(&owner, &sql, &dir).await;
        let mut dirs = vec![dir];
        seed_page(&owner, "host", None, "Host").await;
        for n in 0..page.brothers_before {
            seed_block(&owner, &format!("before-{n}"), Some("host"), "a brother").await;
        }
        seed_block(&owner, "plain", Some("host"), "a plain block").await;
        let parent = if page.under_plain_block {
            "plain"
        } else {
            "host"
        };
        write_line(&owner, parent, ROOT_LINE, &page.root).await?;
        let mut ids = vec![ROOT_LINE.to_string()];
        for (n, line) in page.lines.iter().enumerate() {
            let id = format!("line-{n}");
            write_line(&owner, line.parent.get(&ids), &id, line).await?;
            ids.push(id);
        }
        for n in 0..page.brothers_after {
            seed_block(&owner, &format!("after-{n}"), Some("host"), "a brother").await;
        }

        let answer = owner
            .share_subtree(&format!("block:{ROOT_LINE}"), Retention::None)
            .await
            .map_err(|e| format!("share: {e:#}"))?;
        let answer = response_json(answer);
        let mount = answer["mount_block_id"].as_str().unwrap().to_string();
        let id: SharedTreeId = serde_json::from_value(answer["shared_tree_id"].clone()).unwrap();
        let handle = match page.kind {
            SharedKind::Page => format!("block:{ROOT_LINE}"),
            SharedKind::Block => mount.clone(),
        };
        // The share puts its mount last; the user moves it to where the page
        // was.
        if page.brothers_after > 0 {
            authority_of(&owner)
                .await
                .move_block(
                    &EntityUri::parse(&handle).unwrap(),
                    EntityUri::block("host"),
                    Some(EntityUri::block("plain")),
                )
                .await
                .map_err(|e| format!("move the shared page between its brothers: {e}"))?;
        }

        let ticket = answer["ticket"].as_str().unwrap().to_string();
        let guest = if with_guest {
            let (guest, dir) = make_backend();
            dirs.push(dir);
            seed_page(&guest, "root-b", None, "Root B").await;
            guest
                .accept_shared_subtree("block:root-b", holon_api::Secret::new(ticket.clone()))
                .await
                .map_err(|e| format!("accept: {e:#}"))?;
            Some(guest)
        } else {
            None
        };
        Ok(Self {
            owner,
            sql,
            file,
            guest,
            id,
            handle,
            mount: mount.trim_start_matches("block:").to_string(),
            ticket,
            added: 0,
            dirs,
        })
    }

    fn shared_doc(&self, backend: &LoroShareBackend) -> LoroDocument {
        let doc = backend
            .manager
            .get_doc(&self.id)
            .expect("the share is loaded");
        LoroDocument::from_existing(doc, self.id.to_string())
    }

    /// The guest dials the owner: both hold every edit of the other after it.
    async fn sync(&self) -> CaseResult {
        let Some(guest) = &self.guest else {
            return Ok(());
        };
        let peers = guest
            .sync_with_peers(&self.id)
            .await
            .map_err(|e| format!("sync: {e:#}"))?;
        if peers != 1 {
            return Err(format!("the guest reached {peers} peers, not its owner"));
        }
        Ok(())
    }

    /// A child of the page's parent page that is not `own`, as an edit names
    /// it.
    async fn brother(&self, pick: &Option<Pick>, own: &str) -> Option<EntityUri> {
        let main = raw_forest(&self.owner.global_doc().await.unwrap());
        let brothers: Vec<&RawLine> = lines_of(&main)
            .into_iter()
            .find(|line| line.id == "host")
            .expect("the rig writes the parent page")
            .children
            .iter()
            .filter(|line| line.id != own)
            .collect();
        let brother = pick.as_ref()?.get::<&RawLine>(&brothers);
        Some(if brother.id == self.mount {
            EntityUri::parse(&self.handle).unwrap()
        } else {
            EntityUri::block(&brother.id)
        })
    }

    /// Moves a line of the main document to a place under the parent page.
    async fn place(
        &self,
        line: &str,
        after: Option<EntityUri>,
    ) -> std::result::Result<(), holon_api::ApiError> {
        authority_of(&self.owner)
            .await
            .move_block(
                &EntityUri::parse(line).unwrap(),
                EntityUri::block("host"),
                after,
            )
            .await
    }

    /// Runs `edit` where `who` sees the page. Answers what it did, `None`
    /// when the page has no line for it.
    pub(super) async fn edit(
        &mut self,
        who: Who,
        edit: &Edit,
    ) -> std::result::Result<Option<&'static str>, String> {
        self.sync().await?;
        let backend = match who {
            Who::Owner => self.owner.clone(),
            Who::Guest => self
                .guest
                .clone()
                .expect("a case with a guest's edit has a guest"),
        };
        let forest = raw_forest(&self.shared_doc(&backend));
        let lines = lines_of(&forest);
        let below: Vec<&RawLine> = lines
            .iter()
            .copied()
            .filter(|l| l.id != ROOT_LINE)
            .collect();
        let authority = authority_of(&backend).await;
        let uri = |line: &RawLine| EntityUri::block(&line.id);
        let done = match edit {
            Edit::Write { line, content } if !below.is_empty() => {
                let line = line.get::<&RawLine>(&below);
                let is_source = line.meta.contains_key("source_code");
                let id = uri(line).to_string();
                let (text, mut marks) = match content {
                    BlockContent::RichText { text, marks } => (text.clone(), marks.clone()),
                    BlockContent::Text { raw } => (raw.clone(), Vec::new()),
                    BlockContent::Source(source) => (source.source.clone(), Vec::new()),
                    BlockContent::Image { path } => (path.clone(), Vec::new()),
                };
                // The writer refuses marks in a source line.
                if is_source {
                    marks.clear();
                }
                authority
                    .update_block_marked(&id, &text, &marks)
                    .await
                    .map(|()| if is_source { "write source" } else { "write" })
            }
            Edit::Add { parent, line } => {
                let id = format!("added-{}", self.added);
                self.added += 1;
                write_line(&backend, &parent.get(&lines).id, &id, line).await?;
                Ok("add")
            }
            Edit::Move {
                line,
                parent,
                after,
            } if !below.is_empty() => {
                let moved = line.get(&below);
                let mut own = Vec::new();
                moved.walk(&mut own);
                let places: Vec<&RawLine> = lines
                    .iter()
                    .copied()
                    .filter(|l| own.iter().all(|o| o.id != l.id))
                    .collect();
                let parent = parent.get(&places);
                let brothers: Vec<&RawLine> = parent
                    .children
                    .iter()
                    .filter(|c| c.id != moved.id)
                    .collect();
                let after = after
                    .filter(|_| !brothers.is_empty())
                    .map(|after| uri(after.get::<&RawLine>(&brothers)));
                authority
                    .move_block(&uri(moved), uri(parent), after)
                    .await
                    .map(|()| "move")
            }
            Edit::Delete { line } if !below.is_empty() => authority
                .delete_block(uri(line.get::<&RawLine>(&below)).as_str())
                .await
                .map(|()| "delete"),
            Edit::DropProperties { line } => {
                let holders: Vec<(&RawLine, Vec<&String>)> = lines
                    .iter()
                    .map(|line| (*line, line.properties()))
                    .filter(|(_, properties)| !properties.is_empty())
                    .collect();
                if holders.is_empty() {
                    return Ok(None);
                }
                let (line, properties) = line.get(&holders);
                let removed = properties
                    .iter()
                    .map(|key| (key.to_string(), Value::REMOVED))
                    .collect();
                authority
                    .update_block_properties(uri(line).as_str(), &removed)
                    .await
                    .map(|()| "properties dropped")
            }
            Edit::PlacePage { after } => {
                let after = self.brother(after, &self.mount).await;
                self.place(&self.handle, after).await.map(|()| "page moved")
            }
            Edit::AddBrother { after } => {
                let id = format!("added-{}", self.added);
                self.added += 1;
                seed_block(&self.owner, &id, Some("host"), "a new brother").await;
                let after = self.brother(after, &id).await;
                self.place(&format!("block:{id}"), after)
                    .await
                    .map(|()| "new brother")
            }
            _ => return Ok(None),
        }
        .map_err(|e| format!("{who:?} {edit:?}: {e}"))?;
        self.sync().await?;
        Ok(Some(done))
    }

    async fn close(self) {
        for backend in [Some(self.owner), self.guest].into_iter().flatten() {
            backend.advertiser_for_test().close_all().await.unwrap();
        }
    }
}

// ---- The property ----

/// What the fixed and the drawn cases of one property had, so that a kind that
/// no case has is a failure and not a green.
#[derive(Default)]
struct Tally(std::sync::Mutex<BTreeMap<String, usize>>);

impl Tally {
    const KINDS: [&str; 31] = [
        "page share",
        "block share",
        "block from under a plain block",
        "brother after the page",
        "bold",
        "link",
        "text of more than one byte",
        "source",
        "image",
        "_drawer_order",
        "empty property",
        "property with a line break",
        "requires",
        "advice_suppressed",
        "contributes_to",
        "tags",
        "list",
        "share mark in a line",
        "guest's edit",
        "move",
        "write source",
        "page moved",
        "new brother",
        "properties dropped",
        "row of a deleted line at the end",
        "row with a dropped property at the end",
        "edit after a failed end",
        "share without a role",
        "end fails: PanickedSync",
        "end fails: FileHeld",
        "end fails: FileHeldMeanwhile",
    ];

    fn hit(&self, kind: &str) {
        *self.0.lock().unwrap().entry(kind.to_string()).or_default() += 1;
    }

    fn count_page(&self, page: &DrawnPage, forest: &[RawLine]) {
        self.hit(match page.kind {
            SharedKind::Page => "page share",
            SharedKind::Block => "block share",
        });
        if page.under_plain_block {
            self.hit("block from under a plain block");
        }
        if page.brothers_after > 0 {
            self.hit("brother after the page");
        }
        for line in lines_of(forest) {
            let meta = format!("{:?}", line.meta);
            let edge = |field: holon_api::EdgeField| line.meta.contains_key(field.column());
            for (kind, seen) in [
                ("bold", meta.contains("bold")),
                ("link", meta.contains("example.invalid")),
                ("text of more than one byte", !meta.is_ascii()),
                ("source", meta.contains("print(1)")),
                ("image", meta.contains("attachments/")),
                ("_drawer_order", meta.contains("_drawer_order")),
                ("empty property", meta.contains("\"empty\"")),
                ("property with a line break", meta.contains("\"note\"")),
                ("requires", edge(holon_api::EdgeField::Requires)),
                (
                    "advice_suppressed",
                    edge(holon_api::EdgeField::AdviceSuppressed),
                ),
                ("contributes_to", edge(holon_api::EdgeField::ContributesTo)),
                ("tags", edge(holon_api::EdgeField::Tags)),
                ("list", line.meta.contains_key("a_list")),
                (
                    "share mark in a line",
                    meta.contains(SHARED_TREE_ID_PROPERTY),
                ),
            ] {
                if seen {
                    self.hit(kind);
                }
            }
        }
    }

    /// What the rows still say at the end that the shared page does not.
    fn count_late_rows(
        &self,
        page: &RawLine,
        main: &[RawLine],
        rows: &HashMap<String, StorageEntity>,
    ) {
        let lines = lines_of(std::slice::from_ref(page));
        let held: HashSet<String> = lines
            .iter()
            .copied()
            .chain(lines_of(main))
            .map(|line| format!("block:{}", line.id))
            .collect();
        if rows.keys().any(|id| !held.contains(id)) {
            self.hit("row of a deleted line at the end");
        }
        let dropped = |line: &&RawLine| {
            let held = line.properties();
            rows.get(&format!("block:{}", line.id)).is_some_and(|row| {
                ["_drawer_order", "empty", "note", "effort"]
                    .iter()
                    .any(|key| row.contains_key(*key) && !held.iter().any(|h| h == key))
            })
        };
        if lines.iter().any(dropped) {
            self.hit("row with a dropped property at the end");
        }
    }

    /// The kinds that a drawn case asks for, read from the draw alone. Where a
    /// kind also depends on the run, this is what the draw must have for it.
    fn count_draw(&self, life: &SharedLife) {
        let SharedLife { page, edits, .. } = life;
        let edited = |wanted: fn(&Edit) -> bool| edits.iter().any(|(_, edit)| wanted(edit));
        // Not the root: a shared page gives it a title and a tag of its own.
        let lines: Vec<&DrawnLine> = page
            .lines
            .iter()
            .chain(edits.iter().filter_map(|(_, edit)| match edit {
                Edit::Add { line, .. } => Some(line),
                _ => None,
            }))
            .collect();
        let line = |wanted: &dyn Fn(&DrawnLine) -> bool| lines.iter().any(|line| wanted(line));
        let mark = |wanted: fn(&InlineMark) -> bool| {
            line(&|line| match &line.content {
                BlockContent::RichText { marks, .. } => marks.iter().any(|span| wanted(&span.mark)),
                _ => false,
            })
        };
        let property = |key| line(&|line| line.properties.contains_key(key));
        let source = line(&|line| matches!(line.content, BlockContent::Source(_)));
        for (kind, seen) in [
            ("page share", matches!(page.kind, SharedKind::Page)),
            ("block share", matches!(page.kind, SharedKind::Block)),
            ("block from under a plain block", page.under_plain_block),
            ("brother after the page", page.brothers_after > 0),
            ("bold", mark(|mark| matches!(mark, InlineMark::Bold))),
            ("link", mark(|mark| matches!(mark, InlineMark::Link { .. }))),
            (
                "text of more than one byte",
                line(&|line| match &line.content {
                    BlockContent::Text { raw: text } | BlockContent::RichText { text, .. } => {
                        !text.is_ascii()
                    }
                    _ => false,
                }),
            ),
            ("source", source),
            (
                "image",
                line(&|line| matches!(line.content, BlockContent::Image { .. })),
            ),
            ("_drawer_order", property("_drawer_order")),
            ("empty property", property("empty")),
            ("property with a line break", property("note")),
            ("requires", line(&|line| !line.edges.requires.is_empty())),
            (
                "advice_suppressed",
                line(&|line| !line.edges.advice_suppressed.is_empty()),
            ),
            (
                "contributes_to",
                line(&|line| !line.edges.contributes_to.is_empty()),
            ),
            ("tags", line(&|line| !line.edges.tags.to_vec().is_empty())),
            ("list", line(&|line| line.lists)),
            ("share mark in a line", line(&|line| line.marked_as_shared)),
            (
                "guest's edit",
                edits.iter().any(|(who, _)| *who == Who::Guest),
            ),
            ("move", edited(|edit| matches!(edit, Edit::Move { .. }))),
            (
                "write source",
                source && edited(|edit| matches!(edit, Edit::Write { .. })),
            ),
            (
                "page moved",
                edited(|edit| matches!(edit, Edit::PlacePage { .. })),
            ),
            (
                "new brother",
                edited(|edit| matches!(edit, Edit::AddBrother { .. })),
            ),
            (
                "properties dropped",
                edited(|edit| matches!(edit, Edit::DropProperties { .. })),
            ),
            (
                "row of a deleted line at the end",
                life.ends_at_once && edited(|edit| matches!(edit, Edit::Delete { .. })),
            ),
            (
                "row with a dropped property at the end",
                life.ends_at_once && edited(|edit| matches!(edit, Edit::DropProperties { .. })),
            ),
            ("share without a role", !life.role_recorded),
        ] {
            if seen {
                self.hit(kind);
            }
        }
        if let Some((at, cause)) = life.failed_end {
            self.hit(&format!("end fails: {cause:?}"));
            if at.index(edits.len() + 1) < edits.len() {
                self.hit("edit after a failed end");
            }
        }
    }

    fn assert_every_kind_was_drawn(&self) {
        let drawn = self.0.lock().unwrap();
        println!("cases had: {drawn:?}");
        for kind in Self::KINDS {
            assert!(drawn.contains_key(kind), "no case has {kind}: {drawn:?}");
        }
    }
}

/// The page as the main document must hold it after the end: the lines the
/// share `held`, without the share's mark, where the mount stands in `main`.
fn forest_after_the_end(
    share: &OwnedShare,
    held: Vec<RawLine>,
    main: Vec<RawLine>,
) -> (Option<RawLine>, Vec<RawLine>) {
    let mut held = held.into_iter();
    let page = held.next().map(|mut page| {
        page.children.extend(held);
        page.without_share_mark().with_ids_once(&mut HashSet::new())
    });
    let after = with_page_at(main, &share.mount, page.as_ref());
    (page, after)
}

/// `forest` with `NEW_ID` in the place of each id that is not `known`.
fn with_new_ids_named(mut forest: Vec<RawLine>, known: &HashSet<String>) -> Vec<RawLine> {
    for line in &mut forest {
        if !known.contains(&line.id) {
            line.id = NEW_ID.into();
        }
        line.children = with_new_ids_named(std::mem::take(&mut line.children), known);
    }
    forest
}

fn first_difference(want: &[RawLine], got: &[RawLine]) -> Option<String> {
    let (want, got) = (lines_of(want), lines_of(got));
    let ids = |lines: &[&RawLine]| lines.iter().map(|l| l.id.clone()).collect::<Vec<_>>();
    if ids(&want) != ids(&got) {
        return Some(format!(
            "the order of the lines is {:?}, not {:?}",
            ids(&got),
            ids(&want)
        ));
    }
    want.iter().zip(&got).find_map(|(want, got)| {
        let children = |l: &RawLine| l.children.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        (want.meta != got.meta || children(want) != children(got)).then(|| {
            format!(
                "line {}: {:?} with children {:?}, not {:?} with children {:?}",
                want.id,
                got.meta,
                children(got),
                want.meta,
                children(want)
            )
        })
    })
}

/// An end of the share that fails for `cause`. The owner reads the error and no
/// notice, and both documents stay as they are.
async fn fail_the_end(share: &OwnedShare, cause: FailedEnd) -> CaseResult {
    let main = share.owner.global_doc().await.map_err(|e| e.to_string())?;
    let before = (
        raw_forest(&main),
        raw_forest(&share.shared_doc(&share.owner)),
    );
    let notices_before = share.owner.degraded_bus().current();
    match cause {
        FailedEnd::PanickedSync => {
            let kick = tokio::spawn(async { panic!("{PLANTED_IN_KICK}") });
            // The end aborts a kick that has not panicked yet, and that is no
            // failure.
            while !kick.is_finished() {
                tokio::task::yield_now().await;
            }
            share
                .owner
                .kicks
                .lock()
                .unwrap()
                .push((share.id.clone(), kick));
        }
        FailedEnd::FileHeld => *share.file.0.lock().unwrap() = [Some(HOLD.into())].into(),
        FailedEnd::FileHeldMeanwhile => {
            *share.file.0.lock().unwrap() = [None, Some(HOLD.into())].into()
        }
    }
    let ended = share.owner.unshare(&share.handle).await;
    if !ended
        .as_ref()
        .is_err_and(|e| match (cause, e.downcast_ref::<UnshareRefusal>()) {
            (FailedEnd::PanickedSync, Some(UnshareRefusal::StillShared { share: id, .. })) => {
                *id == share.id
            }
            (
                FailedEnd::FileHeld | FailedEnd::FileHeldMeanwhile,
                Some(UnshareRefusal::FileHeld { page, hold }),
            ) => *page == share.handle && hold == HOLD,
            _ => false,
        })
    {
        return Err(format!(
            "the end that fails for {cause:?} answered {ended:?}"
        ));
    }
    if !share.file.0.lock().unwrap().is_empty() {
        return Err("the end did not ask for the file a second time".into());
    }
    let after = (
        raw_forest(&main),
        raw_forest(&share.shared_doc(&share.owner)),
    );
    if after != before {
        return Err(format!("the failed end changed {before:?} to {after:?}"));
    }
    if !is_mounted(&share.owner, &share.id).await {
        return Err("the failed end took the mount away".into());
    }
    let notices = share.owner.degraded_bus().current();
    if format!("{notices:?}") != format!("{notices_before:?}") {
        return Err(format!("the failed end left the notices {notices:?}"));
    }
    Ok(())
}

/// The share's own projection has brought the text of each line to its row.
async fn rows_follow_the_share(share: &OwnedShare) -> CaseResult {
    rows_follow(
        share,
        &share.owner.manager.get_doc(&share.id).expect("shared"),
    )
    .await
}

async fn rows_follow(share: &OwnedShare, doc: &LoroDoc) -> CaseResult {
    let read = holon_core::SinkReader::read_blocks(share.sql.as_ref())
        .await
        .map_err(|e| format!("read the rows: {e:#}"))?;
    for (id, line) in crate::loro_backend::snapshot_blocks_from_doc(doc) {
        let row = read.get(&id).map(|row| &row.block.content);
        if row != Some(&line.block.content) {
            return Err(format!(
                "the row of {id} says {row:?}, the share {:?}",
                line.block.content
            ));
        }
    }
    Ok(())
}

async fn keeps_the_page(life: SharedLife, tally: &Tally) -> CaseResult {
    let with_guest = life.edits.iter().any(|(who, _)| *who == Who::Guest);
    let mut share = OwnedShare::start(&life.page, with_guest).await?;
    if !life.role_recorded {
        erase_mount_record(&share.owner, &share.id, false).await?;
        tally.hit("share without a role");
    }
    let failed_end = life
        .failed_end
        .map(|(pick, cause)| (pick.index(life.edits.len() + 1), cause));
    let fail_at = |n: usize| {
        failed_end
            .filter(|(at, _)| *at == n)
            .map(|(_, cause)| cause)
    };
    for (n, (who, edit)) in life.edits.iter().enumerate() {
        if let Some(cause) = fail_at(n) {
            fail_the_end(&share, cause).await?;
            tally.hit(&format!("end fails: {cause:?}"));
        }
        if let Some(done) = share.edit(*who, edit).await? {
            tally.hit(done);
            if failed_end.is_some_and(|(failed, _)| failed <= n) {
                tally.hit("edit after a failed end");
            }
            if *who == Who::Guest {
                tally.hit("guest's edit");
            }
        }
    }
    if let Some(cause) = fail_at(life.edits.len()) {
        fail_the_end(&share, cause).await?;
        tally.hit(&format!("end fails: {cause:?}"));
    }
    if !life.ends_at_once {
        share
            .owner
            .wait_for_workers_idle(SettleScope::IncludingSync)
            .await;
        let projection = share.owner.downstream_projection.as_ref();
        projection
            .expect("the rig projects the main document")
            .flush()
            .await
            .map_err(|e| format!("project the edits beside the page: {e}"))?;
        rows_follow_the_share(&share)
            .await
            .map_err(|e| format!("before the end: {e}"))?;
    }
    let main = raw_forest(&share.owner.global_doc().await.unwrap());
    let held = raw_forest(&share.shared_doc(&share.owner));
    let (page, _) = forest_after_the_end(&share, held.clone(), main.clone());
    let page = page.expect("no edit of this property deletes the root");
    tally.count_page(&life.page, &held);
    tally.count_late_rows(&page, &main, &share.sql.rows.lock().unwrap());
    end_keeps_the_page(share, &life.page.kind).await
}

/// Ends the share: every line that it holds is in the main document then, the
/// rows say the same, and the page can be shared again.
async fn end_keeps_the_page(share: OwnedShare, kind: &SharedKind) -> CaseResult {
    let main_doc = share.owner.global_doc().await.map_err(|e| e.to_string())?;
    let main = raw_forest(&main_doc);
    let held = raw_forest(&share.shared_doc(&share.owner));
    let (page, want) = forest_after_the_end(&share, held.clone(), main);
    if let Some(guest) = &share.guest {
        let theirs = raw_forest(&share.shared_doc(guest));
        if let Some(difference) = first_difference(&held, &theirs) {
            return Err(format!(
                "the rig did not bring both devices in step: {difference}"
            ));
        }
    }
    let notices_before = share.owner.degraded_bus().current();
    let role_recorded = mount_info(&share.owner, &share.id).await.role.is_some();
    let root_text = page.as_ref().map_or_else(String::new, |page| {
        let shared = share.owner.manager.get_doc(&share.id).expect("shared");
        crate::loro_backend::snapshot_blocks_from_doc(&shared)[&format!("block:{}", page.id)]
            .block
            .content
            .clone()
    });

    share
        .owner
        .unshare(&share.handle)
        .await
        .map_err(|e| format!("unshare: {e:#}"))?;

    let told = take_unknown_sharer_notices(&share.owner);
    let expected = match (&page, role_recorded) {
        (Some(page), false) => vec![(format!("block:{}", page.id), root_text)],
        _ => vec![],
    };
    if told != expected {
        return Err(format!("the owner reads {told:?}, not {expected:?}"));
    }

    page_is_home(
        &share,
        kind,
        page.as_ref(),
        &want,
        &raw_forest(&main_doc),
        &format!("{notices_before:?}"),
    )
    .await?;
    if page.is_some() {
        share
            .owner
            .share_subtree(&format!("block:{ROOT_LINE}"), Retention::None)
            .await
            .map_err(|e| format!("share the page again: {e:#}"))?;
    }
    share.close().await;
    Ok(())
}

/// The main document `got` is the forest `want` with the lines of `page`, the
/// rows say the same, and the owner reads no new notice.
async fn page_is_home(
    share: &OwnedShare,
    kind: &SharedKind,
    page: Option<&RawLine>,
    want: &[RawLine],
    got: &[RawLine],
    notices_before: &str,
) -> CaseResult {
    let known: HashSet<String> = lines_of(want).iter().map(|l| l.id.clone()).collect();
    let kept: HashSet<&str> = lines_of(got).iter().map(|l| l.id.as_str()).collect();
    if kept.len() != lines_of(got).len() {
        return Err("two lines of the main document have the same id".into());
    }
    let lost: Vec<&str> = page
        .map_or_else(Vec::new, |page| lines_of(std::slice::from_ref(page)))
        .iter()
        .map(|l| l.id.as_str())
        .filter(|id| *id != NEW_ID && !kept.contains(id))
        .collect();
    if !lost.is_empty() {
        return Err(format!("lines {lost:?} are in no document"));
    }
    let named = with_new_ids_named(got.to_vec(), &known);
    if let Some(difference) = first_difference(want, &named) {
        return Err(difference);
    }

    let rows = share.sql.rows.lock().unwrap().clone();
    let held = authority_of(&share.owner).await.snapshot_blocks().await;
    let read = holon_core::SinkReader::read_blocks(share.sql.as_ref())
        .await
        .map_err(|e| format!("read the rows: {e:#}"))?;
    if let Some(difference) = unlike_the_document(&held, &read) {
        return Err(difference);
    }
    if let Some(misdrawn) = misdrawn(got, &rows) {
        return Err(misdrawn);
    }
    if matches!(kind, SharedKind::Block) && share.sql.get(&share.handle).is_some() {
        return Err("the container of the block share still has a row".into());
    }

    let notices = share.owner.degraded_bus().current();
    if format!("{notices:?}") != notices_before {
        return Err(format!("the owner lost nothing and reads {notices:?}"));
    }
    if is_mounted(&share.owner, &share.id).await {
        return Err("the main document still mounts the share".into());
    }
    Ok(())
}

async fn mount_info(backend: &LoroShareBackend, id: &SharedTreeId) -> shared_tree::MountInfo {
    let main = backend.global_doc().await.unwrap();
    main.with_read(|doc| {
        let tree = doc.get_tree(crate::loro_backend::TREE_NAME);
        let mount = shared_tree::find_mount_node(&tree, id).expect("the share is mounted");
        Ok(shared_tree::read_mount_info(&tree, mount)?.expect("a mount"))
    })
    .unwrap()
}

/// The main document as a Holon before the record of the role wrote it, and
/// with `and_kind` before the record of the kind.
async fn erase_mount_record(
    backend: &LoroShareBackend,
    id: &SharedTreeId,
    and_kind: bool,
) -> CaseResult {
    let main = backend.global_doc().await.map_err(|e| e.to_string())?;
    main.with_write(WriteOrigin::ShareLifecycle, |txn| {
        let tree = txn.doc().get_tree(crate::loro_backend::TREE_NAME);
        let mount = shared_tree::find_mount_node(&tree, id).expect("the share is mounted");
        let meta = tree.get_meta(mount)?;
        shared_tree::erase_role(&meta)?;
        if and_kind {
            shared_tree::erase_kind(&meta)?;
        }
        txn.commit();
        Ok(())
    })
    .map_err(|e| format!("make the mount old: {e:#}"))
}

/// Takes the notices about a page whose first sharer is not known off the bus:
/// the page and the title of each.
fn take_unknown_sharer_notices(backend: &LoroShareBackend) -> Vec<(String, String)> {
    let bus = backend.degraded_bus();
    let mut told = Vec::new();
    for notice in bus.current() {
        if let ConditionKind::KeptPageOfUnknownSharer { title } = &notice.reason {
            told.push((notice.subject.clone(), title.clone()));
            bus.clear(&holon_conditions::ConditionKey {
                subject: notice.subject.clone(),
                kind: ConditionKind::KEPT_PAGE_OF_UNKNOWN_SHARER,
            });
        }
    }
    told
}

async fn is_mounted(backend: &LoroShareBackend, id: &SharedTreeId) -> bool {
    backend
        .global_doc()
        .await
        .unwrap()
        .with_read(|doc| {
            let tree = doc.get_tree(crate::loro_backend::TREE_NAME);
            Ok(shared_tree::find_mount_node(&tree, id).is_some())
        })
        .unwrap()
}

fn plain_line(content: BlockContent) -> DrawnLine {
    DrawnLine {
        parent: Pick(0),
        content,
        properties: HashMap::new(),
        edges: BlockEdges::default(),
        times: (11, 22),
        lists: false,
        marked_as_shared: false,
    }
}

/// After an owner's `unshare` the main document holds the page as the share
/// held it: each line with its id, place, text with marks, properties, edge
/// fields and times.
#[test]
#[serial_test::serial]
fn an_owner_who_unshares_keeps_the_page() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let tally = Tally::default();
    let text = |raw: &str| BlockContent::Text { raw: raw.into() };
    let page = |kind| {
        let mut root = plain_line(text("Recipes"));
        if matches!(kind, SharedKind::Page) {
            root.edges.tags =
                holon_api::Tags::from_tag_iter([holon_api::block::PAGE_TAG.to_string()]);
        }
        DrawnPage {
            kind,
            root,
            lines: vec![plain_line(text("Eggs"))],
            brothers_before: 1,
            brothers_after: 1,
            under_plain_block: false,
        }
    };
    // The guest adds "2 eggs", for each kind of share.
    for kind in [SharedKind::Page, SharedKind::Block] {
        let life = SharedLife {
            page: page(kind),
            edits: vec![(
                Who::Guest,
                Edit::Add {
                    parent: Pick(0),
                    line: plain_line(text("2 eggs")),
                },
            )],
            ends_at_once: false,
            role_recorded: true,
            failed_end: None,
        };
        rt.block_on(keeps_the_page(life.clone(), &tally))
            .unwrap_or_else(|e| panic!("{kind:?} share with a guest's line: {e}"));
        for cause in FailedEnd::ALL {
            let life = SharedLife {
                failed_end: Some((Pick(0), cause)),
                ..life.clone()
            };
            rt.block_on(keeps_the_page(life, &tally))
                .unwrap_or_else(|e| {
                    panic!("{kind:?} share whose first end failed for {cause:?}: {e}")
                });
        }
    }
    // The owner drops a property and deletes a line, then ends the share before
    // the rows follow.
    for kind in [SharedKind::Page, SharedKind::Block] {
        let mut page = page(kind);
        page.lines[0].properties = HashMap::from([("effort".to_string(), Value::Integer(3))]);
        page.lines.push(plain_line(text("Milk")));
        let life = SharedLife {
            page,
            edits: vec![
                (Who::Owner, Edit::DropProperties { line: Pick(0) }),
                (Who::Owner, Edit::Delete { line: Pick(1) }),
            ],
            ends_at_once: true,
            role_recorded: kind == SharedKind::Page,
            failed_end: None,
        };
        rt.block_on(keeps_the_page(life, &tally))
            .unwrap_or_else(|e| panic!("{kind:?} share that ends at once: {e}"));
    }
    // Each kind that the cases above do not have: 48 drawn cases can miss one.
    let source = |code: &str| {
        BlockContent::Source(SourceBlock {
            language: Some("python".into()),
            source: format!("{code}\n  print(1)"),
            name: None,
            header_args: HashMap::new(),
        })
    };
    let link = InlineMark::Link {
        target: holon_api::inline_mark::EntityRef::External {
            url: "https://example.invalid/salt".into(),
        },
        label: "salt".into(),
    };
    let word = |text: &str, mark| marked(text.into(), Pick(0), Pick(1), mark);
    let other = || vec![EntityUri::block("other")];
    let full = DrawnLine {
        properties: HashMap::from([
            (
                "_drawer_order".to_string(),
                Value::String("effort,note".into()),
            ),
            ("empty".to_string(), Value::String(String::new())),
            ("note".to_string(), Value::String("one\ntwo".into())),
        ]),
        edges: BlockEdges {
            requires: other(),
            advice_suppressed: other(),
            contributes_to: other(),
            ..BlockEdges::default()
        },
        lists: true,
        marked_as_shared: true,
        ..plain_line(text("Crème 🍳"))
    };
    let life = SharedLife {
        page: DrawnPage {
            lines: vec![
                plain_line(source("a = 1")),
                plain_line(word("Butter", InlineMark::Bold)),
                plain_line(word("Salt", link)),
                plain_line(BlockContent::Image {
                    path: "attachments/cake.png".into(),
                }),
                full,
            ],
            under_plain_block: true,
            ..page(SharedKind::Block)
        },
        edits: vec![
            (
                Who::Owner,
                Edit::Write {
                    line: Pick(0),
                    content: source("a = 2"),
                },
            ),
            (
                Who::Owner,
                Edit::Move {
                    line: Pick(1),
                    parent: Pick(1),
                    after: None,
                },
            ),
            (Who::Owner, Edit::PlacePage { after: None }),
            (Who::Owner, Edit::AddBrother { after: None }),
        ],
        ends_at_once: false,
        role_recorded: true,
        failed_end: None,
    };
    rt.block_on(keeps_the_page(life, &tally))
        .unwrap_or_else(|e| panic!("a share with a line of each kind: {e}"));
    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 48,
        failure_persistence: None,
        ..Default::default()
    });
    runner
        .run(&shared_life(), |life| {
            rt.block_on(keeps_the_page(life, &tally))
                .map_err(TestCaseError::fail)
        })
        .unwrap();
    tally.assert_every_kind_was_drawn();
}

/// The fixed cases of `an_owner_who_unshares_keeps_the_page` have every kind,
/// so only the draws alone show that the generator still has it too. The seed
/// is fixed: a red is a changed generator and never chance.
#[test]
fn the_generator_draws_every_kind() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::Config;
    use proptest::test_runner::RngAlgorithm;
    use proptest::test_runner::TestRng;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::new_with_rng(
        Config::default(),
        TestRng::deterministic_rng(RngAlgorithm::ChaCha),
    );
    let tally = Tally::default();
    for _ in 0..3000 {
        let life = shared_life().new_tree(&mut runner).unwrap().current();
        tally.count_draw(&life);
    }
    tally.assert_every_kind_was_drawn();
}

/// The page of `an_old_share_ends_and_its_page_is_free` as the main document
/// has it.
async fn page_in_main(owner: &LoroShareBackend) -> Option<RawLine> {
    let main = raw_forest(&owner.global_doc().await.unwrap());
    lines_of(&main)
        .into_iter()
        .find(|line| line.id == ROOT_LINE)
        .cloned()
}

async fn pairing_refusal(owner: &LoroShareBackend) -> Option<String> {
    use crate::device_pairing_op::unreached_pairing_parts::UnreachedParts;
    let pairing = crate::device_pairing_op::DevicePairing::new(
        owner.store.read().await.clone(),
        owner.identity.clone(),
        Arc::new(UnreachedParts),
        Arc::new(UnreachedParts),
        None,
        owner.degraded_bus.clone(),
    );
    let refused = pairing.refuse_holding_mounts().await;
    refused.err().map(|e| e.to_string())
}

/// A share from a store that records neither its kind nor who shared first
/// ends, and its page is then an ordinary one: all lines are there, also after
/// a restart, the pairing is not refused for it, and it can be deleted.
///
/// An example for each kind of share: `an_owner_who_unshares_keeps_the_page`
/// draws the lines and the edits of such a share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial]
async fn an_old_share_ends_and_its_page_is_free() {
    use holon_core::cell_registry::EntityCellRegistry;

    for kind in [SharedKind::Page, SharedKind::Block] {
        let (owner, keychain, dir) = make_backend_with_keychain();
        seed_page(&owner, "host", None, "Host").await;
        let text = |raw: &str| BlockContent::Text { raw: raw.into() };
        let mut root = plain_line(text("Recipes"));
        if kind == SharedKind::Page {
            root.edges.tags =
                holon_api::Tags::from_tag_iter([holon_api::block::PAGE_TAG.to_string()]);
        }
        write_line(&owner, "host", ROOT_LINE, &root).await.unwrap();
        for (id, parent) in [("eggs", ROOT_LINE), ("two", "eggs"), ("milk", ROOT_LINE)] {
            write_line(&owner, parent, id, &plain_line(text(id)))
                .await
                .unwrap();
        }
        let answer = owner
            .share_subtree(&format!("block:{ROOT_LINE}"), Retention::None)
            .await
            .unwrap();
        let answer = response_json(answer);
        let id: SharedTreeId = serde_json::from_value(answer["shared_tree_id"].clone()).unwrap();
        let handle = match kind {
            SharedKind::Page => format!("block:{ROOT_LINE}"),
            SharedKind::Block => answer["mount_block_id"].as_str().unwrap().to_string(),
        };
        erase_mount_record(&owner, &id, true).await.unwrap();
        shared_tree::erase_share_record(&owner.manager.get_doc(&id).unwrap()).unwrap();
        owner.save_main_document("host").await.unwrap();
        owner.flush_all().await;
        owner.advertiser_for_test().close_all().await.unwrap();
        drop(owner);

        let owner = make_backend_at(dir.path(), test_credentials(keychain.clone()));
        assert_eq!(rehydrate_over(&owner).await, 1, "{kind:?}: the share loads");
        assert_eq!(mount_info(&owner, &id).await.role, None);
        let refusal = pairing_refusal(&owner).await.expect("a share is held");
        assert!(refusal.contains(&handle), "{refusal}");
        let page = EntityUri::block(ROOT_LINE);
        let to_delete = EntityUri::parse(&handle).unwrap();
        let registry = registry_of(&owner).await;
        let refused = registry.delete_exiting_shares(&to_delete).await;
        assert!(
            refused.is_err(),
            "{kind:?}: a delete before the end answers {refused:?}"
        );
        let shared = LoroDocument::from_existing(
            owner.manager.get_doc(&id).expect("the share is loaded"),
            id.to_string(),
        );
        let held = raw_forest(&shared).remove(0).without_share_mark();
        assert_eq!(lines_of(std::slice::from_ref(&held)).len(), 4);

        owner.unshare(&handle).await.unwrap();

        assert_eq!(
            take_unknown_sharer_notices(&owner),
            [(page.to_string(), "Recipes".to_string())]
        );
        assert_eq!(page_in_main(&owner).await.as_ref(), Some(&held), "{kind:?}");
        owner.advertiser_for_test().close_all().await.unwrap();
        drop(owner);

        let owner = make_backend_at(dir.path(), test_credentials(keychain));
        assert_eq!(
            rehydrate_over(&owner).await,
            0,
            "{kind:?}: no share is left"
        );
        assert_eq!(page_in_main(&owner).await.as_ref(), Some(&held), "{kind:?}");
        assert_eq!(pairing_refusal(&owner).await, None);
        let registry = registry_of(&owner).await;
        registry.delete_exiting_shares(&page).await.unwrap();
        assert_eq!(page_in_main(&owner).await, None, "{kind:?}");
        owner.advertiser_for_test().close_all().await.unwrap();
    }
}

// ---- The roots of a share ----

/// An act on a line that could give the share another root than its page.
#[derive(Clone, Copy, Debug)]
enum RootAct {
    /// `move_block` to the top.
    MoveToTop(Pick),
    /// The field write of the parent, to the top.
    ParentToTop(Pick),
    /// Under one of the lines, which can be a line below the moved one.
    MoveUnder(Pick, Pick),
    AddAtTop,
    Delete(Pick),
    /// A batch deletes the line and fails, so Holon takes the batch back.
    DeleteTakenBack(Pick),
}

fn root_act() -> impl Strategy<Value = RootAct> {
    let line = || prop_oneof![Just(Pick(0)), drawn_pick()];
    prop_oneof![
        1 => line().prop_map(RootAct::MoveToTop),
        1 => line().prop_map(RootAct::ParentToTop),
        1 => (line(), drawn_pick()).prop_map(|(a, b)| RootAct::MoveUnder(a, b)),
        1 => Just(RootAct::AddAtTop),
        1 => line().prop_map(RootAct::Delete),
        6 => line().prop_map(RootAct::DeleteTakenBack),
    ]
}

impl OwnedShare {
    fn roots(&self, backend: &LoroShareBackend) -> Vec<TreeID> {
        self.shared_doc(backend)
            .with_read(|doc| Ok(doc.get_tree(crate::loro_backend::TREE_NAME).roots()))
            .unwrap()
    }

    /// Runs `act` on one device, which can refuse it.
    async fn act(&self, backend: &Arc<LoroShareBackend>, act: RootAct) {
        use holon_core::batch_rollback::BatchRollback;
        let forest = raw_forest(&self.shared_doc(backend));
        let lines = lines_of(&forest);
        if lines.is_empty() {
            return;
        }
        let authority = authority_of(backend).await;
        let uri = |pick: Pick| EntityUri::block(&pick.get::<&RawLine>(&lines).id);
        let id = format!("top-{}", Uuid::new_v4());
        let _refused_or_done = match act {
            RootAct::MoveToTop(line) => {
                authority
                    .move_block(&uri(line), EntityUri::no_parent(), None)
                    .await
            }
            RootAct::ParentToTop(line) => {
                authority
                    .update_parent_id(uri(line).as_str(), EntityUri::no_parent().to_string())
                    .await
            }
            RootAct::MoveUnder(line, parent) => {
                authority.move_block(&uri(line), uri(parent), None).await
            }
            RootAct::AddAtTop => authority
                .create_block_with_properties(
                    EntityUri::no_parent(),
                    BlockContent::text("at the top"),
                    Some(EntityUri::block(&id)),
                    &HashMap::new(),
                    &BlockEdges::default(),
                )
                .await
                .map(drop),
            RootAct::Delete(line) => authority.delete_block(uri(line).as_str()).await,
            RootAct::DeleteTakenBack(line) => {
                let ops = crate::LoroBlockOperations::new(
                    backend.store.clone(),
                    std::sync::Arc::new(holon_api::SystemClock),
                )
                .with_shared_trees(
                    backend.manager.clone() as Arc<dyn crate::shared_tree::SharedTreeStore>
                );
                let batch = ops.open().await.unwrap();
                let deleted = batch
                    .id()
                    .scope(authority.delete_block(uri(line).as_str()))
                    .await;
                batch.roll_back().await.expect("no share left in the batch");
                deleted
            }
        };
    }
}

/// Whatever both devices do to the lines at the same time, the end keeps the
/// lines of every root that the share has then.
#[test]
#[serial_test::serial]
fn an_owner_who_unshares_keeps_the_lines_of_every_root() {
    type Round = (RootAct, Option<RootAct>);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let ends = std::sync::Mutex::new(BTreeMap::<&str, usize>::new());
    let run = |page: DrawnPage, rounds: Vec<Round>| -> CaseResult {
        rt.block_on(async {
            let share = OwnedShare::start(&page, true).await?;
            let guest = share.guest.clone().expect("started with a guest");
            let first = share.roots(&share.owner);
            for (theirs, ours) in rounds {
                share.act(&guest, theirs).await;
                if let Some(ours) = ours {
                    share.act(&share.owner, ours).await;
                }
                share.sync().await?;
            }
            let end = match share.roots(&share.owner).as_slice() {
                [] => "no root",
                [one] if *one == first[0] => "the shared root",
                [_] => "the root made again",
                _ => "two roots",
            };
            *ends.lock().unwrap().entry(end).or_default() += 1;
            end_keeps_the_page(share, &page.kind)
                .await
                .map_err(|e| format!("{end}: {e}"))
        })
    };
    let root = Pick(0);
    let fixed: [Round; 3] = [
        (RootAct::Delete(root), None),
        (RootAct::DeleteTakenBack(root), None),
        (
            RootAct::DeleteTakenBack(root),
            Some(RootAct::DeleteTakenBack(root)),
        ),
    ];
    let text = |raw: &str| BlockContent::Text { raw: raw.into() };
    for round in fixed {
        let page = DrawnPage {
            kind: SharedKind::Block,
            root: plain_line(text("Recipes")),
            lines: vec![plain_line(text("Eggs"))],
            brothers_before: 1,
            brothers_after: 1,
            under_plain_block: false,
        };
        run(page, vec![round]).unwrap_or_else(|e| panic!("{round:?}: {e}"));
    }
    let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: 32,
        failure_persistence: None,
        ..Default::default()
    });
    let rounds = proptest::collection::vec((root_act(), proptest::option::of(root_act())), 1..4);
    let page = prop_oneof![
        1 => drawn_page(),
        3 => drawn_page().prop_filter("a block share", |page| {
            matches!(page.kind, SharedKind::Block)
        }),
    ];
    runner
        .run(&(page, rounds), |(page, rounds)| {
            run(page, rounds).map_err(TestCaseError::fail)
        })
        .unwrap();
    println!("ends: {:?}", ends.lock().unwrap());
    assert_eq!(ends.lock().unwrap().len(), 4, "an end that never came");
}
