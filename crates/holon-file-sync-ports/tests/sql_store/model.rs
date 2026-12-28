//! The tree the test typed, what a change does to it, and the view of it.
//! Shared by the tests of the SQL store port.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EntityName;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::Tags;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;

/// Pages first: an id that starts with `p` begins with the tag `Page`.
pub const POOL: [&str; 9] = ["p0", "p1", "p2", "a", "b", "c", "d", "e", "f"];

pub fn root() -> String {
    EntityUri::no_parent().as_str().to_string()
}

pub fn uri(id: &str) -> EntityUri {
    EntityUri::parse(id).expect("an id of the test")
}

pub fn pool_id(bare: &str) -> String {
    EntityUri::block(bare).as_str().to_string()
}

pub fn starts_as_page(id: &str) -> bool {
    uri(id).id().starts_with('p')
}

/// A block with nothing but its text, and the tag of a page.
pub fn bare_block(id: &str, parent: &str, content: &str) -> Block {
    Block {
        id: uri(id),
        parent_id: uri(parent),
        content: content.to_string(),
        tags: Tags::from_tag_iter(starts_as_page(id).then(|| "Page".to_string())),
        created_at: 5,
        updated_at: 7,
        ..Block::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// As written: marks can end after the text.
    pub block: Block,
    /// The trace of the last write of the row.
    pub origin: u128,
    pub write_seq: i64,
}

/// (source, target, kind) to the id it resolves to.
pub type Links = BTreeMap<(String, String, String), Option<String>>;

/// What a change does, without the number of `Done`.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done,
    Stale(Vec<EntityUri>),
    /// The `why` of a `NoValue` is empty.
    Never(StoreRefusal),
}

/// What is wrong with the rows of the tree, beside what the model holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Spoiled {
    /// Nobody can read this value of the block.
    Row { id: String, column: &'static str },
    /// The parents of `gone` do not lead to the root, because of a block that
    /// is one of `cause`. `circle`: they lead back to it.
    Tree {
        circle: bool,
        gone: Vec<String>,
        cause: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub nodes: BTreeMap<String, Node>,
    /// Every node and the root, with its children by their sort keys.
    pub kids: BTreeMap<String, Vec<String>>,
    pub links: Links,
    /// (anchor, lesson) that a rebuild kept, of blocks that are not there.
    pub kept_advice: BTreeSet<(String, String)>,
}

/// The tables as text, apart from the sort keys.
#[derive(Debug, Clone, PartialEq)]
pub struct Tables {
    pub rows: BTreeMap<String, Row>,
    pub kids: BTreeMap<String, Vec<String>>,
    pub links: Links,
    pub kept_advice: BTreeSet<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub columns: BTreeMap<String, Option<String>>,
    /// (table, target)
    pub edges: BTreeSet<(String, String)>,
    pub origin: u128,
}

impl Default for Model {
    fn default() -> Self {
        Model {
            nodes: BTreeMap::new(),
            kids: BTreeMap::from([(root(), Vec::new())]),
            links: Links::new(),
            kept_advice: BTreeSet::new(),
        }
    }
}

/// JSON with the keys of each object sorted.
fn sorted_json(v: &Value) -> String {
    let quoted = |s: &str| serde_json::to_string(s).expect("a text is JSON");
    match v {
        Value::String(s) | Value::DateTime(s) => quoted(s),
        Value::Integer(i) => i.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Null => "null".to_string(),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .expect("a number that JSON has")
            .to_string(),
        Value::Object(map) => {
            let map: BTreeMap<_, _> = map.iter().collect();
            let inner: Vec<String> = map
                .into_iter()
                .map(|(k, v)| format!("{}:{}", quoted(k), sorted_json(v)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        // The test draws it as the store spells it.
        Value::Json(s) => s.clone(),
        other => panic!("the test draws no {other:?}"),
    }
}

/// Whether one of `marks` is a link that covers no text, so that a read would
/// lose its target.
pub fn has_empty_link(marks: &[MarkSpan]) -> bool {
    marks
        .iter()
        .any(|m| m.start == m.end && matches!(m.mark, InlineMark::Link { .. }))
}

/// Whether one of `marks` ends before it starts, which no read takes.
pub fn has_backward(marks: &[MarkSpan]) -> bool {
    marks.iter().any(|m| m.start > m.end)
}

pub fn raw_marks(json: &str) -> Vec<MarkSpan> {
    serde_json::from_str(json).expect("marks of the test")
}

/// `marks` as a read gives them: in order, and none without a length.
fn tidy(mut marks: Vec<MarkSpan>) -> Vec<MarkSpan> {
    marks.retain(|m| m.start < m.end);
    marks.sort_by_key(|m| {
        let whole = holon_api::marks_to_json(std::slice::from_ref(m));
        (m.start, m.end, m.mark.loro_key(), whole)
    });
    marks
}

/// Whether a read of the property gives `v` again. JSON has no NaN and no
/// infinity, and only the value of a whole property has its kind beside it.
pub fn json_has(v: &Value) -> bool {
    fn inside(v: &Value) -> bool {
        !matches!(v, Value::DateTime(_) | Value::Json(_)) && json_has(v)
    }
    match v {
        Value::Float(f) => f.is_finite(),
        Value::Object(map) => map.values().all(inside),
        Value::Array(items) => items.iter().all(inside),
        _ => *v != Value::REMOVED,
    }
}

/// The lists of ids, which the store keeps as sets.
pub fn list<'b>(b: &'b mut Block, field: &str) -> Option<&'b mut Vec<EntityUri>> {
    match field {
        "requires" => Some(&mut b.requires),
        "advice_suppressed" => Some(&mut b.advice_suppressed),
        "contributes_to" => Some(&mut b.contributes_to),
        _ => None,
    }
}

/// `b` with its lists as a read gives them: each id once, sorted.
pub fn with_sets(mut b: Block) -> Block {
    for name in ["requires", "advice_suppressed", "contributes_to"] {
        let ids = list(&mut b, name).expect("a list");
        let set: BTreeSet<String> = ids.iter().map(|i| i.as_str().to_string()).collect();
        *ids = set.iter().map(|i| uri(i)).collect();
    }
    b
}

/// `None` for a value that says "not set"; a list of ids as a read gives it.
pub fn unset(field: &BlockWriteField, value: Option<Value>) -> Option<Value> {
    if let Some(Value::Array(told)) = &value
        && list(&mut Block::default(), field.as_str()).is_some()
    {
        let sorted: BTreeSet<&str> = told
            .iter()
            .map(|i| i.as_string().expect("a text of the test"))
            .collect();
        let sorted: Vec<Value> = sorted
            .into_iter()
            .map(|i| Value::String(i.to_string()))
            .collect();
        return (!sorted.is_empty()).then_some(Value::Array(sorted));
    }
    value.filter(|v| *v != Value::Null).filter(|v| match field {
        BlockWriteField::Collapsed | BlockWriteField::WidgetOnly => *v != Value::Boolean(false),
        BlockWriteField::Tags => *v != Value::Array(Vec::new()),
        BlockWriteField::Marks => {
            // An expected value can be drawn for another field: no block has
            // it.
            let marks = v.as_string().map(serde_json::from_str::<Vec<MarkSpan>>);
            !matches!(marks, Some(Ok(marks)) if tidy(marks.clone()).is_empty())
        }
        _ => true,
    })
}

fn ids_value(ids: &[EntityUri]) -> Option<Value> {
    let ids: Vec<Value> = ids
        .iter()
        .map(|i| Value::String(i.as_str().to_string()))
        .collect();
    (!ids.is_empty()).then_some(Value::Array(ids))
}

/// Puts `value` into `field`; `false`: the field cannot hold it.
pub fn set_field(b: &mut Block, field: &BlockWriteField, value: &Option<Value>) -> bool {
    if let Some(ids) = list(b, field.as_str()) {
        *ids = match value {
            None => Vec::new(),
            Some(Value::Array(told)) => told
                .iter()
                .map(|i| uri(i.as_string().expect("an id of the test")))
                .collect(),
            Some(other) => panic!("the test draws no list {other:?}"),
        };
        return true;
    }
    let string = value.as_ref().map(|v| match v {
        Value::String(s) => s.clone(),
        _ => String::new(),
    });
    match field {
        BlockWriteField::Content => match string {
            Some(s) => b.content = s,
            None => return false,
        },
        BlockWriteField::ContentType => {
            b.content_type = match string.as_deref() {
                Some("text") => ContentType::Text,
                Some("source") => ContentType::Source,
                Some("image") => ContentType::Image,
                _ => return false,
            }
        }
        BlockWriteField::SourceLanguage => {
            b.source_language = string.map(|s| s.parse().expect("a language of the test"))
        }
        BlockWriteField::SourceName => b.source_name = string,
        BlockWriteField::Marks => {
            let marks = string.map(|s| serde_json::from_str::<Vec<MarkSpan>>(&s));
            b.marks = match marks {
                Some(Err(_)) => return false,
                Some(Ok(marks)) if has_empty_link(&marks) => return false,
                Some(Ok(marks)) => Some(tidy(marks)),
                None => None,
            };
        }
        BlockWriteField::Collapsed => b.collapsed = *value == Some(Value::Boolean(true)),
        BlockWriteField::WidgetOnly => b.widget_only = *value == Some(Value::Boolean(true)),
        BlockWriteField::BlockType => {
            b.block_type = string
                .filter(|s| !s.is_empty())
                .map(|s| EntityName::try_from(Value::String(s)).expect("a type of the test"))
        }
        BlockWriteField::Tags => {
            b.tags = Tags::from_tag_iter(match value {
                Some(Value::Array(tags)) => tags
                    .iter()
                    .map(|t| t.as_string().expect("a tag of the test").to_string())
                    .collect(),
                _ => Vec::new(),
            })
        }
        BlockWriteField::TaskState | BlockWriteField::Property(_) => {
            if !value.as_ref().is_none_or(json_has) {
                return false;
            }
            match value {
                Some(v) => b.properties.insert(field.as_str().to_string(), v.clone()),
                None => b.properties.remove(field.as_str()),
            };
        }
    }
    true
}

fn row(n: &Node) -> Row {
    let b = &n.block;
    let flag = |on: bool| Some(i64::from(on).to_string());
    let kinds: BTreeMap<&str, &str> = b
        .properties
        .iter()
        .filter_map(|(name, v)| match v {
            Value::DateTime(_) => Some((name.as_str(), "date_time")),
            Value::Json(_) => Some((name.as_str(), "json")),
            _ => None,
        })
        .collect();
    let columns = [
        ("parent_id", Some(b.parent_id.as_str().to_string())),
        ("content", Some(b.content.clone())),
        ("content_type", Some(b.content_type.to_string())),
        (
            "source_language",
            b.source_language.as_ref().map(ToString::to_string),
        ),
        ("source_name", b.source_name.clone()),
        (
            "properties",
            (!b.properties.is_empty())
                .then(|| sorted_json(&Value::Object(b.properties.clone().into_iter().collect()))),
        ),
        (
            "property_kinds",
            (!kinds.is_empty()).then(|| serde_json::to_string(&kinds).expect("kinds are JSON")),
        ),
        (
            "marks",
            b.marks.as_ref().map(|m| holon_api::marks_to_json(m)),
        ),
        ("collapsed", flag(b.collapsed)),
        ("widget_only", flag(b.widget_only)),
        (
            "block_type",
            b.block_type.as_ref().map(|t| t.as_str().to_string()),
        ),
        ("created_at", Some(b.created_at.to_string())),
        ("updated_at", Some(b.updated_at.to_string())),
        ("write_seq", Some(n.write_seq.to_string())),
    ];
    let ids = |table: &str, ids: &[EntityUri]| {
        ids.iter()
            .map(|i| (table.to_string(), i.as_str().to_string()))
            .collect::<Vec<_>>()
    };
    Row {
        columns: columns
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        edges: b
            .tags
            .to_vec()
            .into_iter()
            .map(|t| ("block_tags".to_string(), t))
            .chain(ids("block_requires", &b.requires))
            .chain(ids("advice_suppressed", &b.advice_suppressed))
            .chain(ids("block_contributes_to", &b.contributes_to))
            .collect(),
        origin: n.origin,
    }
}

impl Model {
    pub fn tables(&self) -> Tables {
        Tables {
            rows: self
                .nodes
                .iter()
                .map(|(id, n)| (id.clone(), row(n)))
                .collect(),
            kids: self.kids.clone(),
            links: self.links.clone(),
            kept_advice: self.kept_advice.clone(),
        }
    }

    pub fn here(&self, id: &str) -> bool {
        id == root() || self.nodes.contains_key(id)
    }

    pub fn present(&self) -> Vec<String> {
        self.nodes.keys().cloned().collect()
    }

    pub fn parent(&self, id: &str) -> String {
        self.nodes[id].block.parent_id.as_str().to_string()
    }

    pub fn is_page(&self, id: &str) -> bool {
        self.nodes
            .get(id)
            .is_some_and(|n| n.block.tags.contains("Page"))
    }

    /// Adds `block` as the last child of its parent.
    pub fn add_last(&mut self, block: Block, origin: u128, write_seq: i64) {
        let id = block.id.as_str().to_string();
        let parent = block.parent_id.as_str().to_string();
        self.nodes.insert(
            id.clone(),
            Node {
                block,
                origin,
                write_seq,
            },
        );
        self.take_kept_advice(&id);
        self.kids.insert(id.clone(), Vec::new());
        self.kids.get_mut(&parent).expect("parent").push(id);
    }

    fn take_kept_advice(&mut self, id: &str) {
        let (own, rest) = std::mem::take(&mut self.kept_advice)
            .into_iter()
            .partition(|(anchor, _)| anchor == id);
        self.kept_advice = rest;
        let own: BTreeSet<(String, String)> = own;
        let lessons = &mut self
            .nodes
            .get_mut(id)
            .expect("node")
            .block
            .advice_suppressed;
        for (_, lesson) in own {
            if !lessons.contains(&uri(&lesson)) {
                lessons.push(uri(&lesson));
            }
        }
    }

    pub fn take_from_parent(&mut self, id: &str) {
        let parent = self.parent(id);
        self.kids
            .get_mut(&parent)
            .expect("parent")
            .retain(|k| k != id);
    }

    /// The block as a read gives it: a mark ends with the text at the latest,
    /// the marks are in order, and the three lists are sets.
    pub fn block(&self, id: &str) -> Block {
        let mut b = with_sets(self.nodes[id].block.clone());
        let len = b.content.chars().count();
        if let Some(marks) = &mut b.marks {
            marks.iter_mut().for_each(|m| m.end = m.end.min(len));
        }
        b.marks = b.marks.map(tidy);
        b
    }

    /// The page that a link by name means now.
    fn page_named(&self, target: &str) -> Option<String> {
        let parts: Vec<&str> = target.split('/').collect();
        let title = parts[parts.len() - 1].trim();
        let hint = parts.len().checked_sub(2).map(|i| parts[i].trim());
        let mut pages: Vec<(bool, String)> = self
            .nodes
            .iter()
            .filter(|(id, n)| self.is_page(id) && !title.is_empty() && n.block.content == title)
            .map(|(id, _)| {
                let above = self.parent(id);
                let above = self.nodes.get(&above).map(|n| n.block.content.as_str());
                (hint.is_some() && above != hint, id.clone())
            })
            .collect();
        pages.sort();
        pages.into_iter().next().map(|(_, id)| id)
    }

    /// The target and the kind of each link in the marks of `id`.
    fn link_targets(&self, id: &str) -> BTreeSet<(String, &'static str)> {
        let marks = self.nodes[id].block.marks.iter().flatten();
        marks
            .filter_map(|m| match &m.mark {
                InlineMark::Link { target, .. } => match target {
                    EntityRef::Name { name } => Some((name.clone(), "page")),
                    EntityRef::Scheme { raw } => Some((raw.clone(), "block")),
                    EntityRef::External { .. } => None,
                },
                _ => None,
            })
            .collect()
    }

    fn write_links(&mut self, id: &str) {
        self.links.retain(|(source, _, _), _| source != id);
        for (target, kind) in self.link_targets(id) {
            let to = match kind {
                "page" => self.page_named(&target),
                _ => Some(target.clone()),
            };
            self.links
                .insert((id.to_string(), target, kind.to_string()), to);
        }
    }

    /// The marks of `id` end with its text at the latest; whether this cut one.
    fn cut_marks(&mut self, id: &str) -> bool {
        let marks = self.block(id).marks;
        let stored = &mut self.nodes.get_mut(id).expect("node").block.marks;
        let cut = *stored != marks;
        *stored = marks;
        cut
    }

    /// The page `id` has a new title: links by this name that wait find it.
    fn resolve_waiting(&mut self, id: &str) {
        let title = self.nodes[id].block.content.clone();
        for ((_, target, kind), to) in &mut self.links {
            let named = *target == title || target.ends_with(&format!("/{title}"));
            if to.is_none() && kind == "page" && !title.is_empty() && named {
                *to = Some(id.to_string());
            }
        }
    }

    /// Code blocks, then images, then headlines, as a file shows them.
    pub fn rank(&self, id: &str) -> u8 {
        match self.nodes[id].block.content_type {
            ContentType::Source => 0,
            ContentType::Image => 1,
            ContentType::Text => 2,
        }
    }

    fn shown(&self, parent: &str) -> Vec<String> {
        let mut kids = self.kids[parent].clone();
        kids.sort_by_key(|id| self.rank(id));
        kids
    }

    pub fn place(&self, id: &str) -> Place {
        let parent = self.parent(id);
        let kids = self.shown(&parent);
        let at = kids
            .iter()
            .position(|k| k == id)
            .expect("a node is a child");
        Place {
            parent: uri(&parent),
            after: at.checked_sub(1).map(|i| uri(&kids[i])),
        }
    }

    pub fn stored(&self, id: &str) -> StoredBlock {
        StoredBlock {
            block: self.block(id),
            place: self.place(id),
        }
    }

    pub fn subtree(&self, id: &str) -> Vec<String> {
        let mut out = vec![id.to_string()];
        let mut at = 0;
        while at < out.len() {
            out.extend(self.kids[&out[at]].iter().cloned());
            at += 1;
        }
        out
    }

    /// The blocks of the sub-tree of `id` and the pages directly below them,
    /// in document order.
    pub fn parts(&self, id: &str) -> (Vec<String>, Vec<String>) {
        let (mut blocks, mut pages) = (vec![id.to_string()], Vec::new());
        let mut stack: Vec<String> = self.shown(id).into_iter().rev().collect();
        while let Some(at) = stack.pop() {
            if self.is_page(&at) {
                pages.push(at);
                continue;
            }
            stack.extend(self.shown(&at).into_iter().rev());
            blocks.push(at);
        }
        (blocks, pages)
    }

    /// The nodes above `id`, from the top.
    pub fn above(&self, id: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut at = self.parent(id);
        while at != root() {
            chain.push(at.clone());
            at = self.parent(&at);
        }
        chain.reverse();
        chain
    }

    pub fn below(&self, id: &str, ancestor: &str) -> bool {
        let mut at = id.to_string();
        while at != root() {
            if at == ancestor {
                return true;
            }
            at = self.parent(&at);
        }
        false
    }

    pub fn page_belows(&self, pages: &[String]) -> Vec<PageBelow> {
        pages
            .iter()
            .map(|p| PageBelow {
                page: uri(p),
                place: self.place(p),
            })
            .collect()
    }

    /// `life`: the version that the port gave in this life of the block
    /// table. A known version of another life or store is older.
    pub fn view(&self, wants: &Wants, life: &str) -> StoreView {
        self.view_beside(None, wants, life)
    }

    /// The view while the rows are `spoiled`. A `Damaged` has no `why`, and
    /// names the first of the blocks that it can name.
    pub fn view_beside(&self, spoiled: Option<&Spoiled>, wants: &Wants, life: &str) -> StoreView {
        let gone = |id: &str| match spoiled {
            Some(Spoiled::Tree { gone, .. }) => gone.iter().any(|g| g == id),
            _ => false,
        };
        let row = |id: &str| matches!(spoiled, Some(Spoiled::Row { id: x, .. }) if x == id);
        let bad = |id: &str, name: &str| matches!(spoiled, Some(Spoiled::Row { id: x, column }) if x == id && *column == name);
        let tag = |id: &str| bad(id, "tag");
        let mut seen = self.clone();
        seen.nodes.retain(|id, _| !gone(id));
        seen.kids.retain(|id, _| !gone(id));
        seen.kids
            .values_mut()
            .for_each(|l| l.retain(|id| !gone(id)));
        let damaged = |id: &str| PageView::Damaged {
            block: uri(id),
            why: String::new(),
        };
        let pages = wants
            .pages
            .iter()
            .map(|p| {
                let p = p.as_str();
                if !self.here(p) {
                    return PageView::Absent;
                }
                if let Some(Spoiled::Tree { cause, .. }) = spoiled
                    && gone(p)
                {
                    return damaged(&cause[0]);
                }
                let page_above = || {
                    let mut above = seen.above(p).into_iter().rev();
                    above.find(|a| tag(a) || seen.is_page(a))
                };
                if !tag(p)
                    && !seen.is_page(p)
                    && let Some(above) = page_above()
                {
                    return if tag(&above) {
                        damaged(&above)
                    } else {
                        PageView::Absent
                    };
                }
                let (blocks, below) = seen.parts(p);
                if let Some(x) = blocks
                    .iter()
                    .find(|b| row(b))
                    .or(below.iter().find(|b| tag(b) || bad(b, "sort_key")))
                {
                    return damaged(x);
                }
                let above = |a: &String| {
                    if !row(a) {
                        return seen.block(a);
                    }
                    let n = &seen.nodes[a].block;
                    let text = if bad(a, "content") { "" } else { &n.content };
                    Block {
                        created_at: 0,
                        updated_at: 0,
                        ..Block::new_text(n.id.clone(), n.parent_id.clone(), text)
                    }
                };
                PageView::Loaded {
                    doc: StoreDoc::Global,
                    mount: None,
                    above: seen.above(p).iter().map(above).collect(),
                    blocks: blocks.iter().map(|b| seen.stored(b)).collect(),
                    below: seen.page_belows(&below),
                }
            })
            .collect();
        let line = |w: &WantedLine| {
            let id = w.line.as_str();
            if !self.here(id) {
                return match (&wants.known, w.in_base) {
                    (Some(k), true) if k.0 == life => LineNow::Deleted,
                    _ => LineNow::NotHeld,
                };
            }
            if gone(id) || row(id) {
                return LineNow::NotLoaded;
            }
            let here = Box::new(seen.stored(id));
            let page = std::iter::once(id.to_string())
                .chain(seen.above(id).into_iter().rev())
                .find(|a| tag(a) || seen.is_page(a));
            match page {
                None => LineNow::NotReachable(here),
                Some(p) if tag(&p) => LineNow::NotLoaded,
                Some(p) if wants.pages.contains(&uri(&p)) => LineNow::Here(here),
                Some(p) => LineNow::Elsewhere {
                    page: uri(&p),
                    block: here,
                },
            }
        };
        StoreView {
            pages,
            lines: wants
                .lines
                .iter()
                .map(|w| (w.line.clone(), line(w)))
                .collect(),
            version: StoreVersion(life.to_string()),
            // The model has no counter of the changes: the test looks at this
            // field alone.
            holds: Vec::new(),
            has_shares: false,
            older_than_known: wants.known.as_ref().is_some_and(|k| k.0 != life),
        }
    }

    /// The value of `field` as a read gives it; `None`: not set.
    pub fn field(&self, id: &str, field: &BlockWriteField) -> Option<Value> {
        let mut b = self.block(id);
        let core = unset(
            field,
            holon_file_sync::fields(&with_sets(b.clone())).remove(field.as_str()),
        );
        if let Some(ids) = list(&mut b, field.as_str()) {
            let value = ids_value(ids);
            assert_eq!(value, core, "the core names {field:?} in another form");
            return value;
        }
        let text = |s: String| Value::String(s);
        let value = match field {
            BlockWriteField::Content => Some(text(b.content)),
            BlockWriteField::ContentType => Some(text(b.content_type.to_string())),
            BlockWriteField::SourceLanguage => b.source_language.map(|l| text(l.to_string())),
            BlockWriteField::SourceName => b.source_name.map(text),
            BlockWriteField::Marks => b.marks.map(|m| text(holon_api::marks_to_json(&m))),
            BlockWriteField::Collapsed => Some(Value::Boolean(b.collapsed)),
            BlockWriteField::WidgetOnly => Some(Value::Boolean(b.widget_only)),
            BlockWriteField::BlockType => b.block_type.map(|t| text(t.as_str().to_string())),
            BlockWriteField::Tags => Some(Value::Array(
                b.tags.to_vec().into_iter().map(text).collect(),
            )),
            BlockWriteField::TaskState | BlockWriteField::Property(_) => {
                b.properties.get(field.as_str()).cloned()
            }
        };
        let value = unset(field, value);
        assert_eq!(value, core, "the core names {field:?} in another form");
        value
    }

    fn put(&mut self, id: &str, place: &Place) {
        let parent = place.parent.as_str().to_string();
        let list = &self.kids[&parent];
        let rank = self.rank(id);
        let first = list.iter().position(|k| self.rank(k) == rank);
        let at = match (&place.after, first) {
            (None, _) => 0,
            (Some(a), Some(first)) if self.rank(a.as_str()) < rank => first,
            (Some(a), _) => 1 + list.iter().position(|k| k == a.as_str()).expect("checked"),
        };
        let list = self.kids.get_mut(&parent).expect("checked parent");
        list.insert(at, id.to_string());
    }

    fn missing_in(&self, place: &Place) -> Option<EntityUri> {
        let parent = place.parent.as_str();
        if !self.here(parent) {
            return Some(place.parent.clone());
        }
        match &place.after {
            Some(a) if !self.kids[parent].iter().any(|k| k == a.as_str()) => Some(a.clone()),
            _ => None,
        }
    }

    pub fn differing(&self, expect: &Expect) -> Vec<EntityUri> {
        let differs = |same: bool, id: &EntityUri| if same { vec![] } else { vec![id.clone()] };
        match expect {
            Expect::Field {
                block,
                field,
                value,
            } => {
                let normal = unset(field, value.clone());
                let here = self.nodes.contains_key(block.as_str());
                differs(here && self.field(block.as_str(), field) == normal, block)
            }
            Expect::Place { block, place } => {
                let here = self.nodes.contains_key(block.as_str());
                differs(here && self.place(block.as_str()) == *place, block)
            }
            Expect::Absent(id) => differs(!self.nodes.contains_key(id.as_str()), id),
            Expect::Subtree { blocks, pages } => {
                let root = blocks[0].block.id.clone();
                if !self.nodes.contains_key(root.as_str()) {
                    return vec![root];
                }
                let (ids, below) = self.parts(root.as_str());
                let now: Vec<StoredBlock> = ids.iter().map(|i| self.stored(i)).collect();
                let blocks: Vec<StoredBlock> = blocks
                    .iter()
                    .map(|e| StoredBlock {
                        block: with_sets(e.block.clone()),
                        place: e.place.clone(),
                    })
                    .collect();
                let mut out: Vec<EntityUri> = blocks
                    .iter()
                    .filter(|e| !now.contains(e))
                    .map(|e| e.block.id.clone())
                    .chain(
                        now.iter()
                            .filter(|n| !blocks.iter().any(|e| e.block.id == n.block.id))
                            .map(|n| n.block.id.clone()),
                    )
                    .collect();
                if self.page_belows(&below) != *pages {
                    out.push(root);
                }
                out
            }
        }
    }

    /// What `change`, written under the trace `origin`, does to this state, and
    /// the state after it. A sibling that only gets a new sort key keeps its
    /// old origin here.
    pub fn predict(&self, change: &StoreChange, origin: u128) -> (Outcome, Model) {
        if change.doc != StoreDoc::Global {
            return (
                Outcome::Never(StoreRefusal::NoSuchDocument(change.doc.clone())),
                self.clone(),
            );
        }
        let stale = |mut ids: Vec<EntityUri>| {
            ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            ids.dedup();
            Outcome::Stale(ids)
        };
        let differ: Vec<EntityUri> = change
            .expects
            .iter()
            .flat_map(|(_, e)| self.differing(e))
            .collect();
        if !differ.is_empty() {
            return (stale(differ), self.clone());
        }
        let no_value = |block: &EntityUri, field: &str| {
            Outcome::Never(StoreRefusal::NoValue {
                block: block.clone(),
                field: field.to_string(),
                why: String::new(),
            })
        };
        let mut m = self.clone();
        // The blocks with a new text or new marks, and if their marks were cut.
        let mut marked: BTreeMap<String, bool> = BTreeMap::new();
        // The blocks whose marks the change names.
        let mut named: BTreeSet<String> = BTreeSet::new();
        for write in &change.writes {
            let stop = match write {
                BlockWrite::Create { block, .. } => {
                    let id = block.block.id.as_str();
                    if m.nodes.contains_key(id) {
                        Some(stale(vec![block.block.id.clone()]))
                    } else if let Some(missing) = m.missing_in(&block.place) {
                        Some(stale(vec![missing]))
                    } else if let Some(name) = unheld(&block.block) {
                        Some(no_value(&block.block.id, &name))
                    } else {
                        marked.insert(id.to_string(), false);
                        named.insert(id.to_string());
                        m.nodes.insert(
                            id.to_string(),
                            Node {
                                block: block.block.clone(),
                                origin,
                                write_seq: 0,
                            },
                        );
                        m.take_kept_advice(id);
                        m.kids.insert(id.to_string(), Vec::new());
                        m.write_links(id);
                        if m.is_page(id) {
                            m.resolve_waiting(id);
                        }
                        m.put(id, &block.place);
                        None
                    }
                }
                BlockWrite::SetField {
                    block,
                    field,
                    value,
                } => {
                    let id = block.as_str();
                    let title =
                        |m: &Model| m.is_page(id).then(|| m.nodes[id].block.content.clone());
                    if !m.nodes.contains_key(id) {
                        Some(stale(vec![block.clone()]))
                    } else {
                        let was = title(&m);
                        let of_the_text =
                            [BlockWriteField::Content, BlockWriteField::Marks].contains(field);
                        if of_the_text && !marked.contains_key(id) {
                            let links = m.link_targets(id);
                            m.cut_marks(id);
                            marked.insert(id.to_string(), m.link_targets(id) != links);
                        }
                        let n = m.nodes.get_mut(id).expect("node");
                        n.origin = origin;
                        if set_field(&mut n.block, field, value) {
                            if *field == BlockWriteField::Marks {
                                m.write_links(id);
                                marked.insert(id.to_string(), false);
                                named.insert(id.to_string());
                            }
                            if title(&m).is_some() && title(&m) != was {
                                m.resolve_waiting(id);
                            }
                            None
                        } else {
                            Some(no_value(block, field.as_str()))
                        }
                    }
                }
                BlockWrite::Move { block, place } => {
                    let id = block.as_str();
                    if !m.nodes.contains_key(id) {
                        Some(stale(vec![block.clone()]))
                    } else if let Some(missing) = m.missing_in(place) {
                        Some(stale(vec![missing]))
                    } else if m.below(place.parent.as_str(), id) {
                        Some(Outcome::Never(StoreRefusal::Cycle(block.clone())))
                    } else {
                        m.take_from_parent(id);
                        let n = m.nodes.get_mut(id).expect("node");
                        n.block.parent_id = place.parent.clone();
                        n.origin = origin;
                        m.put(id, place);
                        None
                    }
                }
                BlockWrite::Delete(block) => {
                    let id = block.as_str();
                    if !m.nodes.contains_key(id) {
                        Some(stale(vec![block.clone()]))
                    } else if let Some(page) = m.parts(id).1.first() {
                        Some(Outcome::Never(StoreRefusal::PageBelow {
                            deleted: block.clone(),
                            page: uri(page),
                        }))
                    } else {
                        m.take_from_parent(id);
                        for gone in m.subtree(id) {
                            m.nodes.remove(&gone);
                            m.kids.remove(&gone);
                            m.links.retain(|(source, _, _), _| *source != gone);
                            for to in m.links.values_mut() {
                                if *to == Some(gone.clone()) {
                                    *to = None;
                                }
                            }
                        }
                        None
                    }
                }
            };
            if let Some(stop) = stop {
                return (stop, self.clone());
            }
        }
        for (id, lost_a_link) in marked {
            if named.contains(&id) && m.nodes.get(&id).is_some_and(|n| loses_a_link(&n.block)) {
                return (no_value(&uri(&id), "marks"), self.clone());
            }
            // A link goes with its mark, so the links are written anew.
            if m.nodes.contains_key(&id) && (m.cut_marks(&id) || lost_a_link) {
                m.write_links(&id);
            }
        }
        (Outcome::Done, m)
    }
}

/// Whether a link of `b` has no text left, because the text ends before it.
pub fn loses_a_link(b: &Block) -> bool {
    let len = b.content.chars().count();
    let mut links = b.marks.iter().flatten();
    links.any(|m| matches!(m.mark, InlineMark::Link { .. }) && m.start >= len)
}

/// The first field of `b` with a value that the store cannot give back.
pub fn unheld(b: &Block) -> Option<String> {
    b.properties
        .iter()
        .filter(|(_, v)| !json_has(v))
        .map(|(name, _)| name.clone())
        .min()
        .or_else(|| {
            let marks = b.marks.as_deref().unwrap_or_default();
            (has_empty_link(marks) || has_backward(marks)).then(|| "marks".to_string())
        })
}
