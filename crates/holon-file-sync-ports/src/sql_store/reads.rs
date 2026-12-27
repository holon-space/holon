//! The fixed reads of the port, and what one snapshot of them holds.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::LazyLock;

use anyhow::Context;
use anyhow::bail;
use holon_api::EntityUri;
use holon_api::MarkSpan;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::block::parse_stored_block_type;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_turso::block_table_names::HYDRATED_BLOCK_COLUMNS;

use super::Stmt;
use super::fields;
use super::fields::text;
use super::is_page;

/// What a read gives for each block that it is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    /// The block.
    Row,
    /// The sibling directly before the block.
    Prev,
    /// The places of all children of the block.
    Kids,
    /// The block and all below it, down to the rows of the pages below it.
    Down,
    /// The block and all blocks above it.
    Up,
}

/// What a view or a change has to know.
pub(super) type Asks = BTreeSet<(Kind, EntityUri)>;

/// One statement, for at most [`IDS_IN_ONE_READ`] blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Read {
    kind: Kind,
    ids: Vec<EntityUri>,
}

const IDS_IN_ONE_READ: usize = 500;

/// The columns of a block, read so that no value stops the statement, and with
/// it all other blocks: holon-turso refuses a BLOB, and parses a column with
/// the name `properties` or `property_kinds` itself.
static COLUMNS: LazyLock<String> = LazyLock::new(|| {
    let mut columns = HYDRATED_BLOCK_COLUMNS.to_string();
    let mut read_as = |name: &str, sql: String| {
        let plain = format!("b.{name}, ");
        assert!(columns.contains(&plain), "no column {name}");
        columns = columns.replacen(&plain, &format!("{sql}, "), 1);
    };
    for (name, alias) in [
        ("id", "id"),
        ("parent_id", "parent_id"),
        ("sort_key", "sort_key"),
        ("content", "content"),
        ("content_type", "content_type"),
        ("source_language", "source_language"),
        ("source_name", "source_name"),
        ("properties", "stored_properties"),
        ("property_kinds", "stored_kinds"),
        ("marks", "marks"),
        ("block_type", "block_type"),
    ] {
        read_as(
            name,
            format!("{} AS {alias}", no_blob(&format!("b.{name}"))),
        );
    }
    for name in ["collapsed", "widget_only", "created_at", "updated_at"] {
        read_as(
            name,
            format!(
                "CASE typeof(b.{name}) WHEN 'integer' THEN b.{name} ELSE 'no integer' END AS {name}"
            ),
        );
    }
    for name in ["tag", "required_id", "lesson_id", "target_id"] {
        let plain = format!("json_group_array({name})");
        assert!(columns.contains(&plain), "no list of {name}");
        columns = columns.replacen(&plain, &format!("json_group_array({})", no_blob(name)), 1);
    }
    columns
});

/// A number where a text has to be is a value that the parse refuses.
fn no_blob(column: &str) -> String {
    format!("CASE typeof({column}) WHEN 'blob' THEN -1 ELSE {column} END")
}

/// [`crate::order_rank`] of the row `row`.
fn rank_of(row: &str) -> String {
    let [source, image, other] = ["source", "image", "text"].map(|k| crate::order_rank(Some(k)));
    format!(
        "CASE {row}.content_type WHEN 'source' THEN {source} WHEN 'image' THEN {image} \
         ELSE {other} END"
    )
}

fn reads_below_a_page() -> bool {
    planted_faults::fault!(
        "holon-file-sync-ports::sql-down-reads-below-a-page",
        false,
        true
    )
}

impl Read {
    pub(super) fn sql(&self) -> Stmt {
        let columns = &*COLUMNS;
        let ids = (1..=self.ids.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = match self.kind {
            Kind::Row => format!("SELECT {columns} FROM block_raw b WHERE b.id IN ({ids})"),
            Kind::Prev => format!(
                "SELECT o.id, (SELECT {id} FROM block_raw s WHERE s.parent_id = o.parent_id \
                 AND s.id <> 'sentinel:no_parent' AND ({of_s} < {of_o} OR ({of_s} = {of_o} \
                 AND (s.sort_key < o.sort_key OR (s.sort_key = o.sort_key AND s.id < o.id)))) \
                 ORDER BY {of_s} DESC, s.sort_key DESC, s.id DESC LIMIT 1) AS prev \
                 FROM block_raw o WHERE o.id IN ({ids})",
                id = no_blob("s.id"),
                of_s = rank_of("s"),
                of_o = rank_of("o"),
            ),
            Kind::Kids => format!(
                "SELECT {} AS id, {} AS sort_key, {} AS content_type, s.parent_id FROM block_raw s \
                 WHERE s.parent_id IN ({ids}) AND s.id <> 'sentinel:no_parent'",
                no_blob("s.id"),
                no_blob("s.sort_key"),
                no_blob("s.content_type")
            ),
            // A page below is the row of its own file. `UNION` ends also on a
            // circle of parents in bad data.
            Kind::Down => {
                let enters = if reads_below_a_page() {
                    String::new()
                } else {
                    format!(
                        " AND (NOT EXISTS (SELECT 1 FROM block_tags t WHERE t.block_id = d.id \
                         AND t.tag = 'Page') OR d.id IN ({ids}))"
                    )
                };
                format!(
                    "SELECT {columns} FROM block_raw b WHERE b.id IN (WITH RECURSIVE down(id) AS \
                     (SELECT id FROM block_raw WHERE id IN ({ids}) \
                     UNION SELECT c.id FROM block_raw c JOIN down d ON c.parent_id = d.id \
                     WHERE c.id <> 'sentinel:no_parent'{enters}) SELECT id FROM down)"
                )
            }
            Kind::Up => format!(
                "SELECT {columns} FROM block_raw b WHERE b.id IN (WITH RECURSIVE up(id) AS \
                 (SELECT id FROM block_raw WHERE id IN ({ids}) \
                 UNION SELECT p.parent_id FROM block_raw p JOIN up u ON p.id = u.id \
                 WHERE p.id <> 'sentinel:no_parent') SELECT id FROM up) \
                 AND b.id <> 'sentinel:no_parent'"
            ),
        };
        (sql, self.ids.iter().map(|id| text(id.as_str())).collect())
    }
}

/// The reads for all in `asks` that `known` does not hold.
pub(super) fn missing(asks: &Asks, known: &Known) -> Vec<Read> {
    let in_one = planted_faults::fault!(
        "holon-file-sync-ports::sql-one-read-for-each-block",
        IDS_IN_ONE_READ,
        1
    );
    let mut by_kind: Vec<(Kind, Vec<EntityUri>)> = Vec::new();
    for (kind, id) in asks {
        assert!(
            !id.is_no_parent() || *kind == Kind::Kids,
            "{kind:?} of the root"
        );
        if known.holds(*kind, id) {
            continue;
        }
        match by_kind.last_mut() {
            Some((last, ids)) if last == kind => ids.push(id.clone()),
            _ => by_kind.push((*kind, vec![id.clone()])),
        }
    }
    by_kind
        .iter()
        .flat_map(|(kind, ids)| {
            ids.chunks(in_one).map(|ids| Read {
                kind: *kind,
                ids: ids.to_vec(),
            })
        })
        .collect()
}

/// The store holds a value of `block` that nobody can read.
#[derive(Debug, thiserror::Error)]
#[error("{block} cannot be read: {why}")]
pub(super) struct Unreadable {
    pub block: EntityUri,
    pub why: String,
}

fn unreadable(block: &EntityUri, why: &str) -> anyhow::Error {
    Unreadable {
        block: block.clone(),
        why: why.to_string(),
    }
    .into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Node {
    pub parent: EntityUri,
    pub key: String,
    /// See [`crate::order_rank`].
    pub rank: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Presence {
    Here,
    Gone,
    /// No read of the snapshot says.
    NotRead,
}

/// A row with a value that cannot be read.
#[derive(Debug)]
struct Damaged {
    why: String,
    /// What a page below the block shows for it.
    stand_in: Block,
    /// `None`: a tag that nobody can read can be the tag of a page.
    is_page: Option<bool>,
    /// The tag of a page is there, so the read of a sub-tree ends here.
    ends_read: bool,
}

/// Children by their sort keys. A file can show them in another order, see
/// [`Known::children`].
pub(super) type Kids = BTreeSet<(String, EntityUri)>;

/// What one snapshot of reads says about the store.
#[derive(Debug, Default)]
pub(super) struct Known {
    pub blocks: HashMap<EntityUri, Block>,
    damaged: HashMap<EntityUri, Damaged>,
    /// Blocks whose stored marks name a link that `blocks` does not hold: its
    /// text is gone, but its row in `block_links` can be there.
    pub lost_a_link: HashSet<EntityUri>,
    /// Not of a block whose parent cannot be read.
    pub nodes: HashMap<EntityUri, Node>,
    pub gone: HashSet<EntityUri>,
    /// Complete child lists.
    pub kids: HashMap<EntityUri, Kids>,
    /// The child that leaves a child list without a known order; the parent
    /// stands for a child whose id cannot be read.
    no_order: HashMap<EntityUri, (EntityUri, String)>,
    /// Children whose sort key cannot be read; their place in `kids` says
    /// nothing.
    pub no_key: HashSet<EntityUri>,
    /// The sibling directly before a block; `None`: it is the first; an error:
    /// its id cannot be read.
    pub prev: HashMap<EntityUri, Result<Option<EntityUri>, String>>,
}

impl Known {
    /// Adds the rows of more reads of the same snapshot.
    pub(super) fn add(
        &mut self,
        reads: &[Read],
        rows: Vec<Vec<StorageEntity>>,
    ) -> anyhow::Result<()> {
        if reads.len() != rows.len() {
            bail!("{} reads got {} answers", reads.len(), rows.len());
        }
        for (read, rows) in reads.iter().zip(rows) {
            self.absorb(read, rows).with_context(|| {
                format!(
                    "the store answered {:?} of {} blocks with rows it cannot hold",
                    read.kind,
                    read.ids.len()
                )
            })?;
        }
        Ok(())
    }

    /// Whether the rows of a read would say nothing new about `id`.
    fn holds(&self, kind: Kind, id: &EntityUri) -> bool {
        if self.gone.contains(id) {
            return true;
        }
        match kind {
            Kind::Row => self.has_row(id),
            Kind::Prev => {
                self.prev.contains_key(id)
                    || self
                        .nodes
                        .get(id)
                        .is_some_and(|n| self.ordered(&n.parent).is_some())
            }
            Kind::Kids => self.kids.contains_key(id),
            Kind::Down => {
                let mut seen = HashSet::from([id]);
                let mut stack = vec![id];
                while let Some(at) = stack.pop() {
                    if !self.has_row(at) {
                        return false;
                    }
                    if at != id && self.ends_read(at) {
                        continue;
                    }
                    let Some(kids) = self.kids.get(at) else {
                        return false;
                    };
                    stack.extend(kids.iter().map(|(_, k)| k).filter(|k| seen.insert(k)));
                }
                true
            }
            Kind::Up => match self.chain(id) {
                Ok(above) => self.has_row(id) && above.iter().all(|a| self.has_row(a)),
                Err(e) => e.is::<Unreadable>(),
            },
        }
    }

    fn has_row(&self, id: &EntityUri) -> bool {
        self.blocks.contains_key(id) || self.damaged.contains_key(id)
    }

    pub(super) fn presence(&self, id: &EntityUri) -> Presence {
        if id.is_no_parent() || self.nodes.contains_key(id) || self.damaged.contains_key(id) {
            Presence::Here
        } else if self.gone.contains(id) {
            Presence::Gone
        } else {
            Presence::NotRead
        }
    }

    pub(super) fn block(&self, id: &EntityUri) -> anyhow::Result<&Block> {
        if let Some(d) = self.damaged.get(id) {
            return Err(unreadable(id, &d.why));
        }
        self.blocks
            .get(id)
            .with_context(|| format!("no read gave the fields of {id}"))
    }

    /// A block above a page: its title names a folder, so a value that cannot
    /// be read leaves only the text.
    pub(super) fn block_above(&self, id: &EntityUri) -> anyhow::Result<&Block> {
        match self.damaged.get(id) {
            Some(d)
                if !planted_faults::fault!(
                    "holon-file-sync-ports::sql-damaged-folder-stops-the-page",
                    false,
                    true
                ) =>
            {
                Ok(&d.stand_in)
            }
            _ => self.block(id),
        }
    }

    pub(super) fn is_page(&self, id: &EntityUri) -> anyhow::Result<bool> {
        match self.damaged.get(id) {
            Some(d) => d.is_page.ok_or_else(|| unreadable(id, &d.why)),
            None => self.block(id).map(is_page),
        }
    }

    /// Whether the read of a sub-tree gives this block but nothing below it.
    fn ends_read(&self, id: &EntityUri) -> bool {
        match self.damaged.get(id) {
            Some(d) => d.ends_read,
            None => self.blocks.get(id).is_some_and(is_page),
        }
    }

    /// The child list of `parent`, when it was read and has a known order.
    fn ordered(&self, parent: &EntityUri) -> Option<&Kids> {
        self.kids
            .get(parent)
            .filter(|_| !self.no_order.contains_key(parent))
    }

    fn node(&self, id: &EntityUri) -> anyhow::Result<&Node> {
        match (self.nodes.get(id), self.damaged.get(id)) {
            (Some(node), _) => Ok(node),
            (None, Some(d)) => Err(unreadable(id, &d.why)),
            (None, None) => bail!("no read gave the place of {id}"),
        }
    }

    /// The children in the order in which a file shows them: another writer can
    /// give a code block a key behind a headline.
    pub(super) fn children(&self, parent: &EntityUri) -> anyhow::Result<Vec<&EntityUri>> {
        let mut children: Vec<_> = self.by_key(parent)?.iter().map(|(_, id)| id).collect();
        children.sort_by_key(|id| self.nodes[*id].rank);
        Ok(children)
    }

    pub(super) fn by_key(&self, parent: &EntityUri) -> anyhow::Result<&Kids> {
        if let Some((child, why)) = self.no_order.get(parent) {
            return Err(unreadable(child, why));
        }
        self.kids
            .get(parent)
            .with_context(|| format!("no read gave all children of {parent}"))
    }

    /// The blocks above `id`, the nearest first. They end at the root.
    pub(super) fn chain(&self, id: &EntityUri) -> anyhow::Result<Vec<&EntityUri>> {
        let mut above = Vec::new();
        if id.is_no_parent() {
            return Ok(above);
        }
        let mut at = id;
        let mut steps = 0;
        loop {
            let parent = &self.node(at)?.parent;
            if parent.is_no_parent() {
                return Ok(above);
            }
            if self.gone.contains(parent) {
                return Err(unreadable(at, &format!("its parent {parent} is not there")));
            }
            steps += 1;
            if steps <= self.nodes.len() {
                above.push(parent);
            } else if !planted_faults::fault!(
                "holon-file-sync-ports::sql-parent-cycle-has-no-end",
                false,
                true
            ) {
                return Err(unreadable(id, "its parents form a circle"));
            }
            at = parent;
        }
    }

    /// The place of `id`, from the child list of its parent or from its
    /// sibling before it.
    pub(super) fn place(&self, id: &EntityUri) -> anyhow::Result<Place> {
        let Node { parent, key, rank } = self.node(id)?;
        let after = if let Some(kids) = self.ordered(parent) {
            let has =
                |rank: u8| move |(_, kid): &&(String, EntityUri)| self.nodes[kid].rank == rank;
            kids.range(..(key.clone(), id.clone()))
                .rev()
                .find(has(*rank))
                .or_else(|| {
                    (0..*rank)
                        .rev()
                        .find_map(|rank| kids.iter().rev().find(has(rank)))
                })
                .map(|(_, before)| before.clone())
        } else {
            match self.prev.get(id) {
                Some(Ok(prev)) => prev.clone(),
                Some(Err(why)) => return Err(unreadable(id, why)),
                None => bail!("no read gave the sibling before {id}"),
            }
        };
        Ok(Place {
            parent: parent.clone(),
            after,
        })
    }

    pub(super) fn stored(&self, id: &EntityUri) -> anyhow::Result<StoredBlock> {
        Ok(StoredBlock {
            block: self.block(id)?.clone(),
            place: self.place(id)?,
        })
    }

    fn absorb(&mut self, read: &Read, rows: Vec<StorageEntity>) -> anyhow::Result<()> {
        match read.kind {
            Kind::Row => {
                self.hydrate_all(rows)?;
                self.absent_are_gone(&read.ids);
            }
            Kind::Up => {
                let ids = self.hydrate_all(rows)?;
                self.absent_are_gone(&read.ids);
                let above: Vec<EntityUri> = ids
                    .iter()
                    .filter_map(|id| Some(self.nodes.get(id)?.parent.clone()))
                    .filter(|parent| !parent.is_no_parent())
                    .collect();
                self.absent_are_gone(&above);
            }
            Kind::Prev => {
                for row in rows {
                    let id = id_of(&row)?;
                    let prev = match row.get("prev") {
                        Some(Value::Null) => Ok(None),
                        Some(Value::String(s)) => match EntityUri::parse(s) {
                            Ok(prev) => Ok(Some(prev)),
                            Err(_)
                                if planted_faults::fault!(
                                    "holon-file-sync-ports::sql-bad-neighbour-is-no-neighbour",
                                    false,
                                    true
                                ) =>
                            {
                                Ok(None)
                            }
                            Err(e) => Err(format!("the sibling before it: {e:#}")),
                        },
                        other => Err(format!("the id of the sibling before it is {other:?}")),
                    };
                    if let Some(was) = self.prev.insert(id.clone(), prev.clone())
                        && was != prev
                    {
                        bail!("two reads of one snapshot differ on the sibling before {id}");
                    }
                }
            }
            Kind::Kids => {
                let mut ids = Vec::with_capacity(rows.len());
                for row in &rows {
                    if let Some(id) = self.named(row) {
                        if let (Some(node), _) = self.node_of(&id, row) {
                            self.set_node(&id, node)?;
                        }
                        ids.push(id);
                    }
                }
                self.lists(read.ids.iter().cloned().collect(), &ids)?;
            }
            Kind::Down => {
                let ids = self.hydrate_all(rows)?;
                self.absent_are_gone(&read.ids);
                let asked: HashSet<&EntityUri> = read.ids.iter().collect();
                // The content of a page below is not read: its list stays
                // unknown.
                let mut entered = HashSet::new();
                for id in &ids {
                    if asked.contains(id) || reads_below_a_page() || !self.ends_read(id) {
                        entered.insert(id.clone());
                    }
                }
                self.lists(entered, &ids)?;
            }
        }
        Ok(())
    }

    /// The child lists of `parents`; all their children are among `ids`.
    fn lists(&mut self, parents: HashSet<EntityUri>, ids: &[EntityUri]) -> anyhow::Result<()> {
        let mut lists: HashMap<EntityUri, Kids> =
            parents.into_iter().map(|p| (p, Kids::new())).collect();
        for id in ids {
            if let Some(node) = self.nodes.get(id)
                && let Some(list) = lists.get_mut(&node.parent)
            {
                list.insert((node.key.clone(), id.clone()));
            }
        }
        for (parent, list) in lists {
            if let Some(was) = self.kids.get(&parent)
                && *was != list
            {
                bail!("two reads of one snapshot differ on the children of {parent}");
            }
            self.kids.insert(parent, list);
        }
        Ok(())
    }

    fn absent_are_gone(&mut self, ids: &[EntityUri]) {
        for id in ids {
            if self.presence(id) == Presence::NotRead {
                self.gone.insert(id.clone());
            }
        }
    }

    /// The id of a row. A row whose id cannot be read leaves its parent without
    /// a known order.
    fn named(&mut self, row: &StorageEntity) -> Option<EntityUri> {
        match id_of(row) {
            Ok(id) => Some(id),
            Err(e) => {
                // When this parent cannot be read either, its own row says so.
                if let Ok(parent) = uri(row, "parent_id") {
                    self.no_order.insert(
                        parent.clone(),
                        (parent, format!("a block directly below it: {e:#}")),
                    );
                }
                None
            }
        }
    }

    /// The node of a row, and why the row is damaged when its place cannot be
    /// read.
    fn node_of(&mut self, id: &EntityUri, row: &StorageEntity) -> (Option<Node>, Option<String>) {
        let parent = match uri(row, "parent_id") {
            Ok(parent) => parent,
            Err(e) => return (None, Some(format!("{e:#}"))),
        };
        // ALLOW(ok): the read of the line refuses a kind that cannot be read.
        let rank = crate::order_rank(string(row, "content_type").ok());
        match string(row, "sort_key").map(str::to_string) {
            Ok(key) => (Some(Node { parent, key, rank }), None),
            Err(e) => {
                let why = format!("{e:#}");
                self.no_order
                    .insert(parent.clone(), (id.clone(), why.clone()));
                self.no_key.insert(id.clone());
                let key = String::new();
                (Some(Node { parent, key, rank }), Some(why))
            }
        }
    }

    /// Takes in whole rows; returns the ids that can be read.
    fn hydrate_all(&mut self, rows: Vec<StorageEntity>) -> anyhow::Result<Vec<EntityUri>> {
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(id) = self.named(&row) {
                self.hydrate(&id, row)?;
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// A row that cannot be read is damaged, never absent.
    fn hydrate(&mut self, id: &EntityUri, mut row: StorageEntity) -> anyhow::Result<()> {
        let (node, bad_place) = self.node_of(id, &row);
        let parent = node
            .as_ref()
            .map_or_else(EntityUri::no_parent, |n| n.parent.clone());
        let content = match row.get("content") {
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        let tags: Vec<serde_json::Value> = serde_json::from_str(string(&row, "tags")?)
            .with_context(|| format!("the tags of {id}"))?;
        let bag = fields::stored_bag(row.remove("stored_properties"), row.remove("stored_kinds"));
        // The parse of a block takes such a type for no type, and a write of
        // the page would then remove it from the file.
        let bad_type = match row.get("block_type") {
            Some(Value::String(s)) => parse_stored_block_type(s).err(),
            _ => None,
        }
        .filter(|_| {
            planted_faults::fault!(
                "holon-file-sync-ports::sql-unknown-type-is-no-type",
                true,
                false
            )
        });
        let stored_marks = match row.get("marks") {
            Some(Value::Json(s) | Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        };
        let block = match (bad_place.or(bad_type), bag) {
            (Some(why), _) => Err(why),
            (None, Err(e)) => Err(format!("{e:#}")),
            (None, Ok(bag)) => {
                row.insert("properties".into(), Value::Object(bag));
                Block::try_from(row).map_err(|e| format!("{e:#}"))
            }
        };
        match block {
            Ok(mut block) => {
                fields::as_sets(&mut block);
                if planted_faults::fault!(
                    "holon-file-sync-ports::sql-lists-in-another-order",
                    false,
                    true
                ) {
                    block.requires.reverse();
                }
                if let Some(was) = self.blocks.get(id)
                    && *was != block
                {
                    bail!("two reads of one snapshot differ on {id}");
                }
                if let Some(json) = stored_marks {
                    let stored: Vec<MarkSpan> = serde_json::from_str(&json)
                        .with_context(|| format!("the marks of {id}"))?;
                    let links = |marks: &[MarkSpan]| holon_api::derive_block_links(marks).len();
                    if links(&stored) != links(block.marks.as_deref().unwrap_or_default()) {
                        self.lost_a_link.insert(id.clone());
                    }
                }
                self.blocks.insert(id.clone(), block);
            }
            Err(_)
                if planted_faults::fault!(
                    "holon-file-sync-ports::sql-unparsable-row-is-absent",
                    false,
                    true
                ) =>
            {
                self.gone.insert(id.clone());
                return Ok(());
            }
            Err(why) => {
                let stand_in = Block {
                    created_at: 0,
                    updated_at: 0,
                    ..Block::new_text(id.clone(), parent, content)
                };
                let ends_read = tags.iter().any(|t| t == "Page");
                let is_page = tags.iter().all(|t| t.is_string()).then_some(ends_read);
                self.damaged.insert(
                    id.clone(),
                    Damaged {
                        why,
                        stand_in,
                        is_page,
                        ends_read,
                    },
                );
            }
        }
        match node {
            Some(node) => self.set_node(id, node),
            None => Ok(()),
        }
    }

    fn set_node(&mut self, id: &EntityUri, node: Node) -> anyhow::Result<()> {
        if self.gone.contains(id) {
            bail!("{id} is read as absent and as present");
        }
        if let Some(was) = self.nodes.get(id)
            && *was != node
        {
            bail!("two reads of one snapshot place {id} at {was:?} and {node:?}");
        }
        self.nodes.insert(id.clone(), node);
        Ok(())
    }
}

fn string<'r>(row: &'r StorageEntity, column: &str) -> anyhow::Result<&'r str> {
    match row.get(column) {
        Some(Value::String(s)) => Ok(s),
        other => bail!("the column {column} holds {other:?}, not a text"),
    }
}

fn uri(row: &StorageEntity, column: &str) -> anyhow::Result<EntityUri> {
    EntityUri::parse(string(row, column)?).with_context(|| format!("the column {column}"))
}

fn id_of(row: &StorageEntity) -> anyhow::Result<EntityUri> {
    uri(row, "id")
}
