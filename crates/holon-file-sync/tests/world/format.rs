//! A small outline format of the world, and a line merge.
//!
//! ```text
//! #+ID: <page id>
//! #+TITLE: <title>
//! #+P: <value of the field p of the page>
//! - <text> :p=<value>: <<id>>
//!   - <text of a child>
//! ```
//! The field `p` is shown. A property with a name that Holon keeps for itself
//! stands after the id as ` ?<name>=<value>`. Every other field of a line is a
//! loss of the render.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::LossKind;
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
use holon_file_sync::format::outside_name;
use holon_file_sync::format::written_name;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;
use holon_org_format::models::OrgDocumentExt;
use holon_org_format::org_props;

use super::org::bad_text;
use super::org::line_as_org;
use super::org::read_org;
use super::org::write_org;

pub const SHOWN: &str = "p";
/// The two formats refuse a text with this word; the reader of the judge takes
/// it as a word of its line.
pub const BROKEN: &str = "broken";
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
    if !is_org() {
        return content.contains("<<");
    }
    let good = ["[#A]", "[#B]", "[#C]"];
    good.iter()
        .fold(content.to_string(), |text, p| text.replace(p, ""))
        .contains("[#")
}

/// A line text that the format cannot write.
pub fn bad_line_text(word: &str) -> String {
    if is_org() {
        bad_text(word)
    } else {
        format!("{word} <<x")
    }
}

/// How the test writes a source block and an image: `src w7\nw8` in org, where
/// it has two lines, `src w7 w8` in the outline; `[[file:w7.png]]` in both.
pub const SOURCE: &str = "src ";
pub const IMAGE: &str = "[[file:";

pub fn is_block_text(text: &str) -> bool {
    text.starts_with(SOURCE) || text.starts_with(IMAGE)
}

/// Whether a source block below `parent` has the id of its place.
pub fn is_id_of_place(id: &str, parent: &str) -> bool {
    id.starts_with(&format!("{parent}::src::"))
}

/// Whether the file shows the id of this line of the store. An image has none
/// there, and neither has a source block that has the id of its place.
pub fn shows_id(block: &Block) -> bool {
    block.content_type != ContentType::Image
        && !block.content.starts_with(IMAGE)
        && !is_id_of_place(block.id.id(), block.parent_id.id())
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

/// The second key in the drawer of an org file.
pub const SECOND: &str = "q";
/// The text of a page before its first headline begins so.
pub const TOP: &str = "top ";
/// What an org file does not show when it stands on the page itself.
pub const PLAIN: [&str; 5] = [
    SHOWN,
    STATE,
    org_props::TASK_STATE_CATEGORY,
    org_props::PRIORITY,
    org_props::DEADLINE,
];

pub fn page_plain(page: &Block) -> BTreeMap<String, Value> {
    let plain = page.properties.iter();
    plain
        .filter(|(key, _)| is_org() && PLAIN.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// A value in the drawer of the file of an org page.
fn in_drawer(page: &Block, key: &str) -> Option<String> {
    let drawer = page
        .file_drawer()
        .expect("a drawer that the parser wrote")?;
    Some(drawer.get(key)?.as_str().expect("a text").to_string())
}

/// The field `p` of a page, as its file shows it.
pub fn page_shown(page: &Block) -> Option<String> {
    match is_org() {
        true => in_drawer(page, SHOWN),
        false => page.properties.get(SHOWN).and_then(shown_part),
    }
}

/// The second key in the drawer; only org has one.
pub fn page_second(page: &Block) -> Option<String> {
    in_drawer(page, SECOND).filter(|_| is_org())
}

/// The text of a page before its first line; only org has one.
pub fn page_top(page: &Block) -> Option<String> {
    let top = page.content.lines().skip(1).filter(|l| l.starts_with(TOP));
    let top: Vec<&str> = top.collect();
    (is_org() && !top.is_empty()).then(|| top.join("\n"))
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

/// No drawer of an org file can hold this key, and a write tells that loss.
pub const UNHELD: &str = "un held";

/// What no file shows of a block: its id, the key and the value.
pub type Unshown = (String, String, String);

/// NEWSORCOPY1987: "What the file could never hold".
pub fn unshown_values(block: &Block, page: &EntityUri) -> Vec<Unshown> {
    let mut values = match block.id == *page {
        true => page_plain(block),
        false => BTreeMap::new(),
    };
    let more = [hidden(), UNHELD].into_iter();
    values.extend(more.filter_map(|key| Some((key.into(), block.properties.get(key)?.clone()))));
    let of =
        |(key, value): (String, Value)| (block.id.id().to_string(), key, value.to_display_string());
    values.into_iter().map(of).collect()
}

/// The loss of a property that a text has no place for.
pub fn left_out(block: &EntityUri, key: &str, value: &Value) -> RenderLoss {
    RenderLoss {
        block: block.clone(),
        field: key.into(),
        value: value.to_display_string(),
        kind: match key {
            UNHELD => LossKind::NoHeadlineDrawerKey,
            _ => LossKind::NoPlace,
        },
    }
}

pub const STATE: &str = "task_state";
pub const CATEGORY: &str = "task_state_category";

/// An org page that becomes a line keeps its title in the drawer.
pub const WAS_TITLE: &str = "title";

/// Comes before a property whose name Holon keeps for itself.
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
    /// The properties whose names Holon keeps for itself, as the file calls
    /// them. In org also [`WAS_TITLE`].
    pub outside: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outline {
    pub page: Option<String>,
    pub title: Option<String>,
    /// The field `p` of the page.
    pub shown: Option<String>,
    /// The second key of the drawer; only org has one.
    pub second: Option<String>,
    /// The text before the first line; only org has one.
    pub top: Option<String>,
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
        } else if let Some(value) = raw.strip_prefix("#+P: ") {
            if !outline.lines.is_empty() || outline.shown.is_some() {
                return Err(format!("line {n}: #+P after the lines"));
            }
            outline.shown = Some(value.to_string());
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
    let mut outside = BTreeMap::new();
    while let Some((before, (name, value))) = rest
        .rsplit_once(TYPED_NAME)
        .and_then(|(b, p)| Some((b.to_string(), p.split_once('=')?)))
    {
        if outside
            .insert(name.to_string(), value.to_string())
            .is_some()
        {
            return Err(format!("the property {name} stands two times"));
        }
        rest = before;
    }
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
        outside,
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
    for (name, value) in &line.outside {
        out.push_str(&format!("{TYPED_NAME}{name}={value}"));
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
    if let Some(value) = &outline.shown {
        out.push_str(&format!("#+P: {value}\n"));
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
            Some((
                name,
                format!("{} :p={:?} {:?}", line.text, line.shown, line.outside),
            ))
        })
        .collect()
}

fn short_hash(text: &str) -> String {
    TextHash::of(text).0[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Off: `blocks` has a written id as often as the text, and `seconds` is
/// empty. The core reads no `seconds` yet and finds such lines itself.
const SECONDS_APART: bool = true;

pub struct OutlineFormat;

impl Format for OutlineFormat {
    fn version(&self) -> FormatVersion {
        FormatVersion("outline-1".into())
    }

    fn writes(&self, _: &FileKey) -> bool {
        true
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        if text.contains(BROKEN) {
            return Err(Reason("a broken line".into()));
        }
        let outline = read_outline(text).map_err(Reason)?;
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
        if let Some(value) = &outline.shown {
            let value = Value::String(value.clone());
            page.properties.insert(SHOWN.into(), value);
        }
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
        let mut seconds = BTreeMap::new();
        let mut written = BTreeSet::from([page_id.clone()]);
        for (n, line) in outline.lines.iter().enumerate() {
            let id = match &line.id {
                Some(id) if SECONDS_APART && !written.insert(EntityUri::block(id)) => {
                    let place =
                        EntityUri::block(&format!("f{file_tag}-{n}-{}", short_hash(&line.text)));
                    seconds.insert(place.clone(), EntityUri::block(id));
                    place
                }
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
            for (name, value) in &line.outside {
                block.properties.insert(
                    outside_name(name).into_owned(),
                    Value::String(value.clone()),
                );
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
            seconds,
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
            shown: page_shown(&page.block),
            ..Outline::default()
        };
        for (key, value) in &page.block.properties {
            if key == SHOWN && !shown_in_part(value) {
                continue;
            }
            losses.push(left_out(&page.block.id, key, value));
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
            let mut outside = BTreeMap::new();
            if block.collapsed {
                losses.push(left_out(&block.id, "collapsed", &Value::Boolean(true)));
            }
            if block.marks != marks_of(&block.content) {
                losses.push(RenderLoss {
                    block: block.id.clone(),
                    field: "marks".into(),
                    value: format!("{:?}", block.marks),
                    kind: LossKind::NoPlace,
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
                let name = written_name(key);
                if let (true, Value::String(value)) = (name != key, value) {
                    outside.insert(name.to_string(), value.clone());
                    continue;
                }
                if key == SHOWN {
                    shown = shown_part(value);
                }
                if key != SHOWN || shown_in_part(value) {
                    losses.push(left_out(&block.id, key, value));
                }
            }
            outline.lines.push(OutlineLine {
                depth,
                text: block.content.clone(),
                shown,
                id: shows_id(block).then(|| block.id.id().to_string()),
                outside,
            });
            depth_of.push((block.id.clone(), depth + 1));
        }
        Ok(Rendered {
            text: write_outline(&outline),
            losses,
        })
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        let page = text.lines().filter_map(|l| l.strip_prefix("#+ID: "));
        let lines = text
            .lines()
            .flat_map(|l| l.split("<<").skip(1))
            .filter_map(|l| Some(l.split_once(">>")?.0));
        page.chain(lines)
            .filter(|id| !id.is_empty())
            .map(EntityUri::block)
            .collect()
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
        if planted_faults::fault!(
            "holon-file-sync::world-a-title-gives-the-name-of-a-hidden-file",
            name.split('/').any(|part| part.starts_with('.')),
            false
        ) {
            return Err(Reason(
                "no listing shows a name that begins with a dot".into(),
            ));
        }
        FileKey::parse(&format!("{name}.outline")).map_err(|e| Reason(e.to_string()))
    }

    fn collision_key(&self, file: &FileKey) -> String {
        holon_api::caseless_fold(file.as_str())
    }

    fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
        None
    }
}

#[path = "char_merge.rs"]
mod char_merge;
pub use char_merge::CharMerge;
pub use char_merge::Edit;

/// Never joins two texts: the store takes one whole text of a line.
pub struct NoMerge;

impl Merge for NoMerge {
    fn merge(&self, _: &str, _: &str, _: &str) -> MergeEnd {
        MergeEnd::TooLarge
    }
}

/// Merges by words. Only two new words for one word of the base are joined, as
/// the real merge joins their letters.
pub struct WordMerge;

impl Merge for WordMerge {
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd {
        let [base, file, store] = [base, file, store].map(|t| Vec::from_iter(t.split(' ')));
        let of_store = Edit::between(&base, &store);
        let of_file = Edit::between(&base, &file);
        let mut out: Vec<String> = Vec::new();
        // What each side put between two words that stay, in the order of the
        // result, and whether both sides deleted a word there.
        let (mut new, mut by, mut both) = (Vec::new(), [false; 2], false);
        for gap in 0..=base.len() {
            for (side, edit) in [&of_store, &of_file].into_iter().enumerate() {
                let words = edit.inserts[gap].iter().copied();
                let words = Vec::from_iter(words.filter(|w| side == 0 || !store.contains(w)));
                by[side] |= !words.is_empty();
                new.extend(words);
            }
            let stays = base
                .get(gap)
                .filter(|_| of_store.keeps[gap] && of_file.keeps[gap]);
            both |= gap < base.len() && !of_store.keeps[gap] && !of_file.keeps[gap];
            if stays.is_some() || gap == base.len() {
                let new = std::mem::take(&mut new);
                match both && by == [true; 2] {
                    true => out.push(new.concat()),
                    false => out.extend(new.into_iter().map(str::to_string)),
                }
                out.extend(stays.map(|w| w.to_string()));
                (by, both) = ([false; 2], false);
            }
        }
        MergeEnd::Merged(out.join(" "))
    }
}

#[test]
fn merges_two_words_only_when_no_word_was_changed_by_both() {
    for (base, file, store, merged) in [
        ("a", "d", "c", "cd"),
        ("a", "d", "c more", "cmored"),
        ("a", "d", "a more", "d more"),
        ("page", "page w5", "page w6", "page w6 w5"),
        ("w1 w2", "w1 w5", "w6 w2", "w6 w5"),
        ("w1 w2", "w1", "w1 w2 w3", "w1 w3"),
        ("w1", "w5 w3", "w1 w3", "w5 w3"),
    ] {
        assert_eq!(
            WordMerge.merge(base, file, store),
            MergeEnd::Merged(merged.into()),
            "{base:?} {file:?} {store:?}"
        );
    }
}

#[test]
fn merges_like_the_real_one() {
    for (base, file, store, merged) in [
        ("w1", "w5", "w6", "w65"),
        ("w1", "w1 w4", "w5 w1", "w5 w1 w4"),
        ("w1", "w1 w4", "w5", "w5 w4"),
        ("w1 w4", "w1", "w1 w6", "w16"),
        ("", "w1", "w2", "w2w1"),
    ] {
        assert_eq!(
            CharMerge.merge(base, file, store),
            MergeEnd::Merged(merged.into()),
            "{base:?} {file:?} {store:?}"
        );
    }
}
