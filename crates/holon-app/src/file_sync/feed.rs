use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;

use anyhow::Context;
use anyhow::bail;
use holon::sync::MatviewManager;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::block::PAGE_TAG;
use holon_api::live_data::DeliveryCursor;
use holon_api::live_data::reporting_to;
use holon_api::streaming::BatchWithMetadata;
use holon_api::streaming::Change;
use holon_api::uri_from_row;
use holon_file_sync::types::PageId;
use holon_turso::turso::DbHandle;
use holon_turso::turso::RowChange;
use holon_turso::turso::RowChangeStream;
use tokio_stream::StreamExt;

use crate::writeback_remedy::LineKind;
use crate::writeback_remedy::Placed;
use crate::writeback_remedy::Titles;
use crate::writeback_remedy::language_name;

pub(super) type Batch = BatchWithMetadata<RowChange>;

/// The changes of the store as changes of pages.
///
/// It listens to the view itself and not to the `BlockFeed`: only the batch
/// says exactly how far the loop heard, also when no row of it is different.
pub(super) struct Feed {
    index: Index,
    batches: RowChangeStream,
    db: DbHandle,
    heard: Arc<DeliveryCursor>,
}

impl Feed {
    pub(super) async fn open(
        views: &MatviewManager,
        heard: Arc<DeliveryCursor>,
    ) -> anyhow::Result<Self> {
        let watch = views.watch("SELECT * FROM block");
        let watch = reporting_to(heard.clone(), watch).await?;
        let mut index = Index::default();
        for row in &watch.initial_rows {
            index.put(row);
        }
        // Titles can have changed before this feed.
        index.retitled = true;
        Ok(Self {
            index,
            batches: watch.stream,
            db: views.db().clone(),
            heard,
        })
    }

    pub(super) fn pages(&self) -> Vec<PageId> {
        let blocks = self.index.blocks.iter();
        blocks
            .filter(|(_, block)| block.page.is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub(super) fn titles(&self) -> Titles {
        let blocks = self.index.blocks.keys();
        Titles {
            of: blocks
                .filter_map(|id| {
                    let page = self.index.page_around(id)?;
                    Some((id.clone(), self.index.blocks[page].page.clone()?))
                })
                .collect(),
            same_code: self.index.same_code(),
            placed: self.index.placed(),
        }
    }

    pub(super) fn title(&self, page: &PageId) -> Option<&String> {
        self.index.blocks.get(page)?.page.as_ref()
    }

    /// Some title of [`Self::titles`] is different since the last call.
    pub(super) fn take_retitled(&mut self) -> bool {
        std::mem::take(&mut self.index.retitled)
    }

    /// `None`: the loop was too slow, and changes of the store are missed.
    pub(super) async fn next(&mut self) -> Option<Batch> {
        tokio::select! {
            biased;
            batch = self.batches.next() => batch,
            () = self.db.closed() => panic!("the database closed under the file sync"),
        }
    }

    /// Each page whose view can be different after the batch.
    pub(super) fn apply(&mut self, batch: Batch) -> BTreeSet<PageId> {
        self.index
            .apply(batch.inner.items.into_iter().map(Into::into))
    }

    /// The number of the last change that the store told. A feed that opens
    /// later holds it.
    pub(super) fn told(&self) -> u64 {
        self.db.cdc_emitted_watermark()
    }

    pub(super) fn cursor(&self) -> Arc<DeliveryCursor> {
        self.heard.clone()
    }

    pub(super) fn heard(&self, seq: u64) {
        self.heard.applied_through(seq);
    }

    /// Ends the listening.
    pub(super) fn into_index(self) -> Index {
        self.index
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    parent: EntityUri,
    /// Its name, when the block is a page.
    page: Option<String>,
    code: Option<Code>,
    is_image: bool,
}

/// What a notice says of a code block.
#[derive(Debug, Clone, PartialEq)]
struct Code {
    /// Of the text.
    hash: u64,
    language: String,
}

impl Code {
    fn of(text: &str, language: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.trim_end().hash(&mut hasher);
        Self {
            hash: hasher.finish(),
            language: language.to_string(),
        }
    }
}

fn seen(row: &StorageEntity) -> anyhow::Result<(EntityUri, Seen)> {
    let id = uri_from_row(row, "id")?;
    let parent = match row.get("parent_id") {
        Some(Value::Null) => EntityUri::no_parent(),
        _ => uri_from_row(row, "parent_id")?,
    };
    let is_page = match row.get("tags") {
        Some(Value::Array(tags)) => tags.iter().any(|tag| tag.as_string() == Some(PAGE_TAG)),
        Some(Value::Json(tags) | Value::String(tags)) => serde_json::from_str::<Vec<String>>(tags)
            .with_context(|| format!("the tags of {id}"))?
            .iter()
            .any(|tag| tag == PAGE_TAG),
        other => bail!("the tags of {id} are {other:?}"),
    };
    let page = if is_page {
        let text = row.get("content").and_then(Value::as_string);
        let text = text.with_context(|| format!("the page {id} has no text"))?;
        Some(text.lines().next().unwrap_or_default().to_string())
    } else {
        None
    };
    let column = |name: &str| row.get(name).and_then(Value::as_string);
    let code = match (column("content_type"), column("content")) {
        (Some("source"), Some(text)) => Some(Code::of(
            text,
            column("source_language").unwrap_or_default(),
        )),
        _ => None,
    };
    let is_image = column("content_type") == Some("image");
    let seen = Seen {
        parent,
        page,
        code,
        is_image,
    };
    Ok((id, seen))
}

/// Where each block stands, only to find the pages of a change.
#[derive(Default)]
pub(super) struct Index {
    blocks: HashMap<EntityUri, Seen>,
    children: HashMap<EntityUri, BTreeSet<EntityUri>>,
    retitled: bool,
}

impl Index {
    fn apply(&mut self, changes: impl Iterator<Item = Change<StorageEntity>>) -> BTreeSet<PageId> {
        let mut pages = BTreeSet::new();
        for change in changes {
            match change {
                Change::Created { data, .. } | Change::Updated { data, .. } => {
                    let Some((id, new)) = read(&data) else {
                        continue;
                    };
                    let stays = self.blocks.get(&id) == Some(&new);
                    self.retitled |= !stays;
                    self.pages_of(&id, !stays, &mut pages);
                    self.set(id.clone(), new);
                    self.pages_of(&id, !stays, &mut pages);
                }
                Change::Deleted { id, .. } => {
                    let id = EntityUri::parse(&id).expect("a deleted row names its block");
                    self.retitled = true;
                    self.pages_of(&id, true, &mut pages);
                    self.remove(&id);
                }
                Change::FieldsChanged { entity_id, .. } => {
                    unreachable!("a view tells whole rows, not fields of {entity_id}")
                }
            }
        }
        pages
    }

    fn same_code(&self) -> BTreeMap<EntityUri, Vec<String>> {
        let mut same = BTreeMap::new();
        for below in self.children.values() {
            let mut blocks: HashMap<u64, Vec<(&EntityUri, String)>> = HashMap::new();
            for id in below {
                if let Some(code) = &self.blocks[id].code {
                    let begin = format!("#+begin_src {}", language_name(&code.language));
                    let named = format!("{} ({id})", begin.trim_end());
                    blocks.entry(code.hash).or_default().push((id, named));
                }
            }
            for blocks in blocks.into_values().filter(|blocks| blocks.len() > 1) {
                let (ids, named): (Vec<_>, Vec<_>) = blocks.into_iter().unzip();
                same.extend(ids.into_iter().map(|id| (id.clone(), named.clone())));
            }
        }
        same
    }

    fn placed(&self) -> BTreeMap<EntityUri, Placed> {
        let kind_of = |seen: &Seen| match seen {
            Seen { page: Some(_), .. } => None,
            Seen { code: Some(_), .. } => Some(LineKind::CodeBlock),
            Seen { is_image: true, .. } => Some(LineKind::Image),
            _ => Some(LineKind::Headline),
        };
        let blocks = self.blocks.iter();
        blocks
            .filter_map(|(id, seen)| {
                let parent = self.blocks.get(&seen.parent)?;
                let at_top = parent.page.is_some();
                Some((
                    id.clone(),
                    Placed {
                        kind: kind_of(seen)?,
                        at_top,
                    },
                ))
            })
            .collect()
    }

    fn put(&mut self, row: &StorageEntity) {
        if let Some((id, seen)) = read(row) {
            self.set(id, seen);
        }
    }

    fn set(&mut self, id: EntityUri, seen: Seen) {
        self.remove(&id);
        let below = self.children.entry(seen.parent.clone()).or_default();
        below.insert(id.clone());
        self.blocks.insert(id, seen);
    }

    fn remove(&mut self, id: &EntityUri) {
        let Some(old) = self.blocks.remove(id) else {
            return;
        };
        let below = self
            .children
            .get_mut(&old.parent)
            .expect("each block stands below its parent");
        below.remove(id);
        if below.is_empty() {
            self.children.remove(&old.parent);
        }
    }

    /// The pages that show the block, and with `below` those whose path goes
    /// through it.
    fn pages_of(&self, id: &EntityUri, below: bool, pages: &mut BTreeSet<PageId>) {
        let Some(block) = self.blocks.get(id) else {
            return;
        };
        pages.extend(self.page_around(id).cloned());
        if block.page.is_some() {
            pages.extend(self.page_around(&block.parent).cloned());
        }
        if !below {
            return;
        }
        let mut met = BTreeSet::from([id]);
        let mut left = vec![id];
        while let Some(at) = left.pop() {
            for child in self.children.get(at).into_iter().flatten() {
                if !met.insert(child) {
                    continue;
                }
                if self.blocks[child].page.is_some() {
                    pages.insert(child.clone());
                }
                left.push(child);
            }
        }
    }

    /// `None`: the block is below no page, or below itself.
    fn page_around<'a>(&'a self, id: &'a EntityUri) -> Option<&'a PageId> {
        let mut at = id;
        for _ in 0..self.blocks.len() {
            let block = self.blocks.get(at)?;
            if block.page.is_some() {
                return Some(at);
            }
            if block.parent.is_no_parent() {
                return None;
            }
            at = &block.parent;
        }
        None
    }
}

/// A row that names no place stands in no page, so no file waits for it.
fn read(row: &StorageEntity) -> Option<(EntityUri, Seen)> {
    match seen(row) {
        Ok(read) => Some(read),
        Err(e) => {
            tracing::error!("the file sync leaves a row of the store out: {e:#}");
            None
        }
    }
}
