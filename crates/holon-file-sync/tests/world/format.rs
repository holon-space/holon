//! A small outline format of the world, and a line merge.
//!
//! ```text
//! #+ID: <page id>
//! #+TITLE: <title>
//! - <text> :p=<value>: <<id>>
//!   - <text of a child>
//! ```
//! The field `p` is shown; every other field of a line is a loss of the render.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::RenderLoss;
use holon_api::Rendered;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::format::Follows;
use holon_file_sync::format::Format;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use holon_file_sync::format::Parsed;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;

use super::org::bad_text;
use super::org::line_as_org;
use super::org::read_org;
use super::org::write_org;

pub const SHOWN: &str = "p";
/// Org shows each field whose key does not begin with `_`.
pub fn hidden() -> &'static str {
    if is_org() { "_h" } else { "h" }
}

thread_local! {
    // One case runs on one thread.
    static ORG: Cell<bool> = const { Cell::new(false) };
}

pub fn use_org(org: bool) {
    ORG.set(org);
}

pub fn is_org() -> bool {
    ORG.get()
}

/// The text has the id of this line.
pub fn has_id(text: &str, id: &str) -> bool {
    if is_org() {
        text.contains(&format!(":ID: {id}\n"))
    } else {
        text.contains(&format!("<<{id}>>"))
    }
}

/// The format cannot write a line with this text.
pub fn is_bad(content: &str) -> bool {
    content.contains(if is_org() { "[#" } else { "<<" })
}

/// A line text that the format cannot write.
pub fn bad_line_text(word: &str) -> String {
    if is_org() {
        bad_text(word)
    } else {
        format!("{word} <<x")
    }
}

/// The text of a line of the store, as the file shows it.
pub fn shown_text(block: &Block) -> String {
    if is_org() {
        line_as_org(block).expect("a line that the test can write")
    } else {
        block.content.clone()
    }
}

/// The title of a page of the store, as the file shows it.
pub fn shown_title(page: &Block) -> String {
    match page.properties.get("title") {
        Some(Value::String(title)) if is_org() => title.clone(),
        _ => page.content.clone(),
    }
}

/// The part of a stored value that a line shows: only a text, up to a `~`.
pub fn shown_part(value: &Value) -> Option<String> {
    match value {
        Value::String(v) if is_org() => Some(v.clone()),
        Value::String(v) => Some(v.split('~').next().unwrap().to_string()),
        _ => None,
    }
}

/// The store has more of this value than a line can show.
pub fn shown_in_part(value: &Value) -> bool {
    shown_part(value).map(Value::String).as_ref() != Some(value)
}

pub const STATE: &str = "task_state";
pub const CATEGORY: &str = "task_state_category";

/// Comes before the name of a typed field in a line. The parser hands the
/// name over as a property, and the core refuses the file.
pub const TYPED_NAME: &str = " ?";
pub const TYPED_NAMES: [&str; 5] = ["content", "content_type", "marks", "tags", "block_type"];

/// A text that begins with a star is bold.
pub fn marks_of(content: &str) -> Option<Vec<MarkSpan>> {
    content
        .starts_with('*')
        .then(|| vec![MarkSpan::new(0, content.chars().count(), InlineMark::Bold)])
}

/// The keyword and its category: a shown value that begins with `!` is one.
pub fn task_of(shown: Option<&Value>) -> [(&'static str, Option<Value>); 2] {
    let task = match shown {
        Some(Value::String(v)) => v.strip_prefix("!w"),
        _ => None,
    };
    let state = task.map(|n| format!("T{n}"));
    let category = state.as_deref().map(category_of);
    [
        (STATE, state.map(Value::String)),
        (CATEGORY, category.map(|c| Value::String(c.into()))),
    ]
}

/// Two keywords can have one category.
pub fn category_of(state: &str) -> &'static str {
    if state.ends_with(['0', '2', '4', '6', '8']) {
        "done"
    } else {
        "open"
    }
}

/// The parent of a page in the world store.
pub fn root() -> EntityUri {
    EntityUri::no_parent()
}

/// One line of the outline, as the test reads it. `id` is `None` for a line
/// without an id in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineLine {
    pub depth: usize,
    pub text: String,
    pub shown: Option<String>,
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outline {
    pub page: Option<String>,
    pub title: Option<String>,
    pub lines: Vec<OutlineLine>,
}

pub fn read_outline(text: &str) -> Result<Outline, String> {
    if is_org() {
        let outline = read_org(text)?;
        return match outline.lines.iter().find(|l| is_bad(&l.text)) {
            Some(line) => Err(format!(
                "{:?} has a priority that org cannot hold",
                line.text
            )),
            None => Ok(outline),
        };
    }
    if text.contains(TYPED_NAME) {
        return Err("a property has the name of a typed field".into());
    }
    let mut outline = Outline::default();
    for (n, raw) in text.lines().enumerate() {
        if let Some(id) = raw.strip_prefix("#+ID: ") {
            if n != 0 || id.is_empty() {
                return Err(format!("line {n}: #+ID must be the first line"));
            }
            outline.page = Some(id.to_string());
        } else if let Some(title) = raw.strip_prefix("#+TITLE: ") {
            if !outline.lines.is_empty() || outline.title.is_some() {
                return Err(format!("line {n}: #+TITLE after the lines"));
            }
            outline.title = Some(title.to_string());
        } else {
            outline
                .lines
                .push(read_line(raw).map_err(|e| format!("line {n}: {e}"))?);
        }
    }
    let mut depth = 0;
    for line in &outline.lines {
        if line.depth > depth {
            return Err(format!("{:?} is two levels below its parent", line.text));
        }
        depth = line.depth + 1;
    }
    Ok(outline)
}

/// Whether the head of `text`, the lines before its first line of the page,
/// has the line of a title; a line below the head that cannot be read does not
/// change it.
pub fn has_title_line(text: &str) -> Result<bool, String> {
    let in_head = |l: &&str| match is_org() {
        true => !l.starts_with('*'),
        false => l.starts_with("#+"),
    };
    let head: String = text
        .lines()
        .take_while(in_head)
        .map(|l| format!("{l}\n"))
        .collect();
    read_outline(&head).map(|o| o.title.is_some())
}

fn read_line(raw: &str) -> Result<OutlineLine, String> {
    let body = raw.trim_start_matches(' ');
    let indent = raw.len() - body.len();
    if indent % 2 != 0 {
        return Err("odd indent".into());
    }
    let mut rest = body.strip_prefix("- ").ok_or("no '- '")?.to_string();
    let mut id = None;
    if rest.ends_with(">>") {
        let open = rest.rfind(" <<").ok_or("'>>' without ' <<'")?;
        id = Some(rest[open + 3..rest.len() - 2].to_string());
        rest.truncate(open);
    }
    let mut shown = None;
    if rest.ends_with(':')
        && let Some(open) = rest.rfind(" :p=")
    {
        shown = Some(rest[open + 4..rest.len() - 1].to_string());
        rest.truncate(open);
    }
    Ok(OutlineLine {
        depth: indent / 2,
        text: rest,
        shown,
        id,
    })
}

pub fn write_line(line: &OutlineLine) -> String {
    let mut out = format!("{}- {}", "  ".repeat(line.depth), line.text);
    if let Some(value) = &line.shown {
        out.push_str(&format!(" :p={value}:"));
    }
    if let Some(id) = &line.id {
        out.push_str(&format!(" <<{id}>>"));
    }
    out
}

pub fn write_outline(outline: &Outline) -> String {
    if is_org() {
        return write_org(outline);
    }
    let mut out = String::new();
    if let Some(page) = &outline.page {
        out.push_str(&format!("#+ID: {page}\n"));
    }
    if let Some(title) = &outline.title {
        out.push_str(&format!("#+TITLE: {title}\n"));
    }
    for line in &outline.lines {
        out.push_str(&write_line(line));
        out.push('\n');
    }
    out
}

/// The name and the value of each line of a text, and of its title. A line
/// without an id has its text as its name; what is no line has none.
pub fn line_values(text: &str) -> BTreeSet<(String, String)> {
    if is_org() {
        let Ok(outline) = read_org(text) else {
            return BTreeSet::new();
        };
        let title = outline.title.map(|title| ("#+TITLE".to_string(), title));
        let lines = outline.lines.into_iter().map(|line| {
            let name = line.id.map_or(line.text.clone(), |id| format!("<<{id}>>"));
            (name, format!("{} :p={:?}", line.text, line.shown))
        });
        return title.into_iter().chain(lines).collect();
    }
    text.lines()
        .filter_map(|raw| {
            if let Some(title) = raw.strip_prefix("#+TITLE: ") {
                return Some(("#+TITLE".to_string(), title.to_string()));
            }
            let line = read_line(raw).ok()?;
            let name = line.id.map_or(line.text.clone(), |id| format!("<<{id}>>"));
            Some((name, format!("{} :p={:?}", line.text, line.shown)))
        })
        .collect()
}

fn short_hash(text: &str) -> String {
    TextHash::of(text).0[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub struct OutlineFormat;

impl Format for OutlineFormat {
    fn version(&self) -> FormatVersion {
        FormatVersion("outline-1".into())
    }

    fn writes(&self, _: &FileKey) -> bool {
        true
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        // The core refuses such a name, not the format.
        let mut typed_name = None;
        let mut plain = text.to_string();
        if let Some((at, name)) = text
            .lines()
            .enumerate()
            .find_map(|(n, l)| Some((n, l.split_once(TYPED_NAME)?.1)))
        {
            typed_name = Some((
                text.lines()
                    .take(at)
                    .filter(|l| !l.starts_with("#+"))
                    .count(),
                name.to_string(),
            ));
            plain = plain.replace(&format!("{TYPED_NAME}{name}"), "");
        }
        let outline = read_outline(&plain).map_err(Reason)?;
        let mut without_id = BTreeSet::new();
        let file_tag = short_hash(file.as_str());
        let page_id = match &outline.page {
            Some(id) => EntityUri::block(id),
            None => {
                let id = EntityUri::block(&format!("f{file_tag}-page"));
                without_id.insert(id.clone());
                id
            }
        };
        let mut page = Block::new_text(
            page_id.clone(),
            root(),
            outline.title.clone().unwrap_or_default(),
        );
        page.set_page(true);
        let mut blocks = vec![StoredBlock {
            block: page,
            place: Place {
                parent: root(),
                after: None,
            },
        }];
        // The last block seen at each depth, and the last child of each depth.
        let mut parents: Vec<EntityUri> = vec![page_id.clone()];
        let mut last_child: Vec<Option<EntityUri>> = vec![None];
        for (n, line) in outline.lines.iter().enumerate() {
            let id = match &line.id {
                Some(id) => EntityUri::block(id),
                None => {
                    let id =
                        EntityUri::block(&format!("f{file_tag}-{n}-{}", short_hash(&line.text)));
                    without_id.insert(id.clone());
                    id
                }
            };
            parents.truncate(line.depth + 1);
            last_child.truncate(line.depth + 1);
            let parent = parents[line.depth].clone();
            let mut block = Block::new_text(id.clone(), parent.clone(), line.text.clone());
            if let Some(value) = &line.shown {
                block
                    .properties
                    .insert(SHOWN.into(), Value::String(value.clone()));
            }
            let task = task_of(block.properties.get(SHOWN));
            block.properties.extend(
                task.into_iter()
                    .filter_map(|(key, value)| Some((key.to_string(), value?))),
            );
            block.marks = marks_of(&line.text);
            if let Some((at, name)) = &typed_name
                && *at == n
            {
                let (key, value) = name.split_once('=').unwrap();
                block
                    .properties
                    .insert(key.into(), Value::String(value.into()));
            }
            blocks.push(StoredBlock {
                block,
                place: Place {
                    parent,
                    after: last_child[line.depth].clone(),
                },
            });
            last_child[line.depth] = Some(id.clone());
            parents.push(id);
            last_child.push(None);
        }
        Ok(Parsed {
            page: outline.page.as_ref().map(|_| page_id),
            blocks,
            without_id,
        })
    }

    fn render(&self, _: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        let (page, lines) = blocks
            .split_first()
            .ok_or_else(|| Reason("render without a page".into()))?;
        let mut losses = Vec::new();
        let mut depth_of: Vec<(EntityUri, usize)> = vec![(page.block.id.clone(), 0)];
        let mut outline = Outline {
            page: Some(page.block.id.id().to_string()),
            title: Some(page.block.content.clone()),
            lines: Vec::new(),
        };
        for key in page.block.properties.keys() {
            losses.push(RenderLoss {
                block: page.block.id.clone(),
                detail: key.clone(),
            });
        }
        for stored in lines {
            let block = &stored.block;
            let depth = depth_of
                .iter()
                .find(|(id, _)| *id == block.parent_id)
                .map(|(_, d)| *d)
                .ok_or_else(|| Reason(format!("{} comes before its parent", block.id)))?;
            if block.content.contains('\n') || block.content.contains("<<") {
                return Err(Reason(format!(
                    "{} has text the outline cannot hold",
                    block.id
                )));
            }
            let mut shown = None;
            if block.marks != marks_of(&block.content) {
                losses.push(RenderLoss {
                    block: block.id.clone(),
                    detail: "marks".into(),
                });
            }
            let task = task_of(block.properties.get(SHOWN));
            for (key, value) in &block.properties {
                if task
                    .iter()
                    .any(|(k, v)| k == key && v.as_ref() == Some(value))
                {
                    continue;
                }
                if key == SHOWN {
                    shown = shown_part(value);
                }
                if key != SHOWN || shown_in_part(value) {
                    losses.push(RenderLoss {
                        block: block.id.clone(),
                        detail: key.clone(),
                    });
                }
            }
            outline.lines.push(OutlineLine {
                depth,
                text: block.content.clone(),
                shown,
                id: Some(block.id.id().to_string()),
            });
            depth_of.push((block.id.clone(), depth + 1));
        }
        Ok(Rendered {
            text: write_outline(&outline),
            losses,
        })
    }

    fn follows(&self, _: &FileKey, text: &str) -> Follows {
        Follows {
            rows: text.contains(" :p="),
            images: false,
        }
    }

    fn is_layout(&self, _: &str) -> bool {
        false
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        // The first word of a title names the file, so a new title is no new
        // path.
        let first = |title: &&str| title.split(' ').next().unwrap_or_default().to_string();
        let name = titles.iter().map(first).collect::<Vec<_>>().join("/");
        if name.is_empty() {
            return Err(Reason("a page without a title has no path".into()));
        }
        FileKey::parse(&format!("{name}.outline")).map_err(|e| Reason(e.to_string()))
    }

    fn collision_key(&self, file: &FileKey) -> String {
        file.as_str().to_lowercase()
    }

    fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
        None
    }
}

/// Three-way merge by lines: a region that both sides changed in two ways is
/// too large.
pub struct LineMerge;

impl Merge for LineMerge {
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd {
        let base: Vec<&str> = base.lines().collect();
        let a: Vec<&str> = file.lines().collect();
        let b: Vec<&str> = store.lines().collect();
        let in_a = kept_lines(&base, &a);
        let in_b = kept_lines(&base, &b);
        let mut out: Vec<&str> = Vec::new();
        let (mut i, mut ja, mut jb) = (0, 0, 0);
        loop {
            // Next base line that both sides kept.
            let next = (i..base.len()).find(|&k| in_a[k].is_some() && in_b[k].is_some());
            let (end_base, end_a, end_b) = match next {
                Some(k) => (k, in_a[k].unwrap(), in_b[k].unwrap()),
                None => (base.len(), a.len(), b.len()),
            };
            let (cb, ca, cbb) = (&base[i..end_base], &a[ja..end_a], &b[jb..end_b]);
            if ca == cb {
                out.extend_from_slice(cbb);
            } else if cbb == cb || ca == cbb {
                out.extend_from_slice(ca);
            } else {
                return MergeEnd::TooLarge;
            }
            match next {
                Some(k) => {
                    out.push(base[k]);
                    (i, ja, jb) = (k + 1, end_a + 1, end_b + 1);
                }
                None => break,
            }
        }
        let mut text = out.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        MergeEnd::Merged(text)
    }
}

/// For each base line, its index in `side` when a longest common subsequence
/// keeps it.
fn kept_lines(base: &[&str], side: &[&str]) -> Vec<Option<usize>> {
    let mut kept = vec![None; base.len()];
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, base, side) {
        if let similar::DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for k in 0..len {
                kept[old_index + k] = Some(new_index + k);
            }
        }
    }
    kept
}
