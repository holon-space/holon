//! Shared block-construction helpers for the markdown flavors: turning a raw
//! inline line into a `Block` with marks, tags, task state, and (when a
//! construct is unsupported) a disclosed opaque block.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

use holon_api::EntityUri;
use holon_api::Priority;
use holon_api::StateCategory;
use holon_api::TaskState;
use holon_api::Timestamp;
use holon_api::block::Block;
use holon_org_format::OrgBlockExt;

use crate::inline::scan_inline;

/// Internal property naming the unsupported construct kind carried by an opaque
/// block (`_`-prefixed = DECLARED internal per ADR 0025; never round-trips as
/// user content, but disclosed in the UI as "unsupported: <kind>").
pub const FOREIGN_OPAQUE_KEY: &str = "_foreign_opaque";

/// LogSeq/org task markers recognized at the start of a block's content.
pub const TASK_MARKERS: &[&str] = &[
    "TODO",
    "DOING",
    "DONE",
    "LATER",
    "NOW",
    "WAITING",
    "CANCELED",
    "CANCELLED",
    "IN-PROGRESS",
];
const DONE_MARKERS: &[&str] = &["DONE", "CANCELED", "CANCELLED"];

/// The block URI for a bare id, or why org could not carry the id: a declared
/// block can be moved into an org file, so only an id an org id line can hold
/// as the same id is accepted.
pub fn block_id(value: &str) -> Result<EntityUri, impl std::fmt::Display> {
    holon_org_format::DrawerId::parse(value).map(|id| EntityUri::block(id.as_str()))
}

/// The block id a file declares (`carrier` names where), refused by name when
/// [`block_id`] refuses it.
pub fn declared_block_id(carrier: &str, value: &str) -> anyhow::Result<EntityUri> {
    block_id(value).map_err(|e| anyhow::anyhow!("{carrier} declares an unusable id: {e}"))
}

/// Source lines of the ids one file has declared so far, so a second
/// declaration of an id is refused instead of overwriting the first block.
#[derive(Default)]
pub struct IdLedger(HashMap<String, usize>);

impl IdLedger {
    /// `line` is 1-based.
    pub fn declare(&mut self, id: &EntityUri, line: usize) -> anyhow::Result<()> {
        match self.0.entry(id.to_string()) {
            Entry::Occupied(first) => anyhow::bail!(
                "the id {:?} is declared on line {} and again on line {line}",
                id.id(),
                first.get()
            ),
            Entry::Vacant(slot) => {
                slot.insert(line);
                Ok(())
            }
        }
    }
}

/// Refuse an authored property key the store cannot hold as a property: a
/// `block_raw` column name, or an internal key (hidden from the drawer, so it
/// would reach neither the store nor the disk). `at` says where the key was
/// authored.
pub fn refuse_unstorable_key(key: &str, at: impl std::fmt::Display) -> anyhow::Result<()> {
    if holon_api::schema::is_block_column(key)
        || holon_org_format::models::is_hidden_drawer_key(key)
    {
        anyhow::bail!(
            "{at}: the property `{key}` names a storage column or an internal key and cannot be stored as a property; rename the property"
        );
    }
    Ok(())
}

/// The error of a render call on a read-only adapter: a write to a foreign
/// vault is loss until anchored write-back exists, so the caller's write fails
/// instead of the app.
pub fn read_only_render(adapter: &str, path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "{adapter} is read-only (Tier R/O): refused to render {}",
        path.display()
    )
}

/// `path` relative to `root` as UTF-8 text, the vault-relative name a file
/// URI is built from.
pub fn relative_name<'a>(path: &'a Path, root: &Path) -> anyhow::Result<&'a str> {
    path.strip_prefix(root)
        .map_err(|_| {
            anyhow::anyhow!(
                "{} is not under the vault root {}",
                path.display(),
                root.display()
            )
        })?
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{} is not valid UTF-8", path.display()))
}

/// The file stem of `path`, as the title of a page that declares none.
pub fn file_title(path: &Path) -> anyhow::Result<&str> {
    path.file_stem()
        .ok_or_else(|| anyhow::anyhow!("{} has no file name", path.display()))?
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("{} is not valid UTF-8", path.display()))
}

/// Build a block from text whose first word is a word: only inline markup is
/// read. `raw` has no bullet or heading prefix.
pub fn plain_block(id: EntityUri, parent_id: EntityUri, raw: &str) -> Block {
    let parsed = scan_inline(raw);
    let mut block = if parsed.marks.is_empty() {
        Block::new_text(id, parent_id, parsed.content)
    } else {
        Block::new_rich(id, parent_id, parsed.content, parsed.marks)
    };
    for t in parsed.tags {
        block.tags.insert(t);
    }
    block
}

/// Like [`plain_block`], for an outline item: a leading task marker and a
/// `[#A]` priority become typed fields.
pub fn text_block(id: EntityUri, parent_id: EntityUri, raw: &str) -> Block {
    let (raw, task) = split_task_marker(raw);
    let (raw, priority) = split_priority(&raw);
    let mut block = plain_block(id, parent_id, &raw);
    if let Some(ts) = task {
        block.set_task_state(Some(ts));
    }
    if let Some(p) = priority {
        block.set_priority(Some(p));
    }
    block
}

/// A disclosed opaque block: exact source bytes preserved in `content`, kind
/// recorded under the internal `_foreign_opaque` property. Never dropped.
pub fn opaque_block(id: EntityUri, parent_id: EntityUri, kind: &str, source: &str) -> Block {
    let mut block = Block::new_text(id, parent_id, source.to_string());
    block.set_property(FOREIGN_OPAQUE_KEY, kind.to_string());
    block
}

/// The planning dates of one block.
#[derive(Default)]
pub struct Planning {
    scheduled: Option<Timestamp>,
    deadline: Option<Timestamp>,
}

impl Planning {
    pub fn set_on(self, block: &mut Block) {
        if self.scheduled.is_some() {
            block.set_scheduled(self.scheduled);
        }
        if self.deadline.is_some() {
            block.set_deadline(self.deadline);
        }
    }
}

/// Whether `planning` took `line`. It takes a `SCHEDULED:` or `DEADLINE:` line
/// that holds a date and nothing else, once each. Every other line is text of
/// the block, and the caller must keep it.
#[must_use]
pub fn apply_planning(planning: &mut Planning, line: &str) -> bool {
    let line = line.trim();
    let (slot, date) = if let Some(date) = line.strip_prefix("SCHEDULED:") {
        (&mut planning.scheduled, date.trim())
    } else if let Some(date) = line.strip_prefix("DEADLINE:") {
        (&mut planning.deadline, date.trim())
    } else {
        return false;
    };
    let alone = match date.strip_prefix('<') {
        Some(rest) => rest.find('>').is_some_and(|end| end + 1 == rest.len()),
        None => !date.contains(char::is_whitespace),
    };
    match Timestamp::parse(date) {
        Ok(date) if alone && slot.is_none() => {
            *slot = Some(date);
            true
        }
        _ => false,
    }
}

/// The columns of indentation before the text of `line`; a tab goes to the
/// next multiple of `tab`.
pub fn indent_of(line: &str, tab: usize) -> usize {
    let mut column = 0;
    for c in line.chars() {
        match c {
            ' ' => column += 1,
            '\t' => column += tab - column % tab,
            _ => break,
        }
    }
    column
}

/// `line` without its indentation left of `column`. A tab that crosses
/// `column` stays.
pub fn strip_indent(line: &str, column: usize, tab: usize) -> &str {
    let mut at = 0;
    for (n, c) in line.char_indices() {
        at = match c {
            ' ' => at + 1,
            '\t' => at + tab - at % tab,
            _ => return &line[n..],
        };
        if at > column {
            return &line[n..];
        }
    }
    ""
}

/// An open code fence.
pub struct CodeFence {
    mark: char,
    len: usize,
}

impl CodeFence {
    /// The fence `line` opens: at least three backticks or tildes, and after
    /// backticks no further one, because that is a code span.
    pub fn open(line: &str) -> Option<Self> {
        let line = line.trim_start();
        let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let info = line.trim_start_matches(mark);
        let len = line.len() - info.len();
        (len >= 3 && !(mark == '`' && info.contains('`'))).then_some(Self { mark, len })
    }

    pub fn closed_by(&self, line: &str) -> bool {
        let line = line.trim();
        line.len() >= self.len && line.chars().all(|c| c == self.mark)
    }
}

/// Finds the closing lines of the code fences of one text. It remembers which
/// fences have none, so a text of unclosed fences is not searched once for
/// each.
#[derive(Default)]
pub struct FenceSearch {
    unclosed: HashMap<char, usize>,
}

impl FenceSearch {
    /// How many of the lines `below` belong to the fence that `line` opens, its
    /// closing line included; `None` when `line` opens no fence or nothing
    /// closes it. For one search, `below` must always end at the same line.
    pub fn lines_below<'a>(
        &mut self,
        line: &str,
        mut below: impl Iterator<Item = &'a str>,
    ) -> Option<usize> {
        let fence = CodeFence::open(line)?;
        if self
            .unclosed
            .get(&fence.mark)
            .is_some_and(|len| fence.len >= *len)
        {
            return None;
        }
        match below.position(|l| fence.closed_by(l)) {
            Some(n) => Some(n + 1),
            None => {
                self.unclosed.insert(fence.mark, fence.len);
                None
            }
        }
    }
}

fn split_task_marker(raw: &str) -> (String, Option<TaskState>) {
    for m in TASK_MARKERS {
        if let Some(rest) = raw.strip_prefix(m) {
            if rest.is_empty() || rest.starts_with(' ') {
                let cat = if DONE_MARKERS.contains(m) {
                    StateCategory::Done
                } else {
                    StateCategory::Active
                };
                return (rest.trim_start().to_string(), Some(TaskState::new(*m, cat)));
            }
        }
    }
    (raw.to_string(), None)
}

fn split_priority(raw: &str) -> (String, Option<Priority>) {
    // `[#A]` immediately after the (already-stripped) task marker.
    let t = raw.trim_start();
    if let Some(rest) = t.strip_prefix("[#") {
        if rest.len() >= 2 && rest.as_bytes()[1] == b']' {
            let letter = rest.as_bytes()[0] as char;
            if let Ok(p) = Priority::from_letter(letter) {
                return (rest[2..].trim_start().to_string(), Some(p));
            }
        }
    }
    (raw.to_string(), None)
}
