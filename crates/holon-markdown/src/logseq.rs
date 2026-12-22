//! `LogseqMarkdownAdapter` — Tier R/O ingest of LogSeq-flavored `.md`.
//!
//! LogSeq's outline-per-block model maps 1:1 onto the Holon block substrate:
//! every `-` bullet is a block, indentation is the tree, `key:: value` lines
//! are block/page properties, `((uuid))`/`[[Page]]`/`#tag` are marks, and
//! `TODO/DOING/…` + `SCHEDULED:`/`DEADLINE:` are task fields. `{{query}}` /
//! `{{embed}}` standalone bullets and closed `:LOGBOOK:` drawers become
//! disclosed opaque blocks (verbatim); a drawer is the first child of its
//! bullet. Each paragraph above the first bullet is a text block of the page.
//! A line that fits none of these is text of its bullet. The value of
//! `collapsed::` is the one thing not stored.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use holon_api::EdgeField;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::block::Block;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_core::file_format::WriteTier;
use holon_org_format::drawer::TypedDrawerKey;

use crate::build::FenceSearch;
use crate::build::IdLedger;
use crate::build::Planning;
use crate::build::apply_planning;
use crate::build::declared_block_id;
use crate::build::file_title;
use crate::build::indent_of;
use crate::build::opaque_block;
use crate::build::plain_block;
use crate::build::read_only_render;
use crate::build::refuse_unstorable_key;
use crate::build::relative_name;
use crate::build::strip_indent;
use crate::build::text_block;
use crate::params::build_block_params;

pub struct LogseqMarkdownAdapter;

impl LogseqMarkdownAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LogseqMarkdownAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// LogSeq counts one tab as one outline level.
const TAB: usize = 2;

fn is_bullet(line: &str) -> bool {
    line.trim_start().starts_with("- ") || line.trim() == "-"
}

/// A property line `key:: value`. A key is one word of letters, digits, `_`,
/// `-` and `.`, and a space or the end of the line follows the `::`, so code
/// (`std::cout`) and addresses stay text.
fn parse_property(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.trim().split_once("::")?;
    let in_key = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.');
    let is_property = !key.is_empty()
        && key.chars().all(in_key)
        && (value.is_empty() || value.starts_with(char::is_whitespace));
    is_property.then(|| (key, value.trim()))
}

/// The `key:: value` lines of one page or bullet.
#[derive(Default)]
struct Properties {
    /// Key, value and 1-based line.
    entries: Vec<(String, String, usize)>,
    keys: HashSet<String>,
}

impl Properties {
    /// Whether `line` is a property that these properties can hold beside the
    /// ones they have. A second value of a key would replace the first one, so
    /// it is not taken, except for the keys whose values add up.
    #[must_use]
    fn take(&mut self, line: &str, number: usize) -> bool {
        let Some((key, value)) = parse_property(line) else {
            return false;
        };
        let typed = TypedDrawerKey::parse(key);
        let adds_up = matches!(
            typed,
            Some(TypedDrawerKey::Dependency | TypedDrawerKey::Edge(EdgeField::Tags))
        );
        let mut name = key.to_lowercase();
        if typed.is_some() {
            name = name.replace('_', "-");
        }
        if !self.keys.insert(name) && !adds_up {
            return false;
        }
        self.entries
            .push((key.to_string(), value.to_string(), number));
        true
    }

    /// Value and line of `key`.
    fn get(&self, key: &str) -> Option<(&str, usize)> {
        self.entries
            .iter()
            .find(|(k, _, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, value, line)| (value.as_str(), *line))
    }
}

/// The properties at the top of a page, and the index of the first line that is
/// neither a property nor blank.
fn page_properties(lines: &[&str]) -> (Properties, usize) {
    let mut properties = Properties::default();
    let end = lines
        .iter()
        .enumerate()
        .position(|(n, l)| !l.trim().is_empty() && !properties.take(l, n + 1))
        .unwrap_or(lines.len());
    (properties, end)
}

/// The tags of a `tags::` value: separated by commas, and a comma in `[[...]]`
/// is part of the name.
fn split_tags(value: &str) -> Vec<&str> {
    let last_close = value.rfind("]]").unwrap_or(0);
    let mut tags = Vec::new();
    let (mut start, mut at) = (0, 0);
    while let Some(n) = value[at..].find([',', '[']) {
        at += n;
        if value[at..].starts_with(',') {
            tags.push(&value[start..at]);
            start = at + 1;
        } else if at < last_close && value[at..].starts_with("[[") {
            at += value[at..].find("]]").expect("a `]]` follows");
        }
        at += 1;
    }
    tags.push(&value[start..]);
    tags.into_iter()
        .map(|t| {
            let t = t.trim();
            t.strip_prefix("[[")
                .and_then(|t| t.strip_suffix("]]"))
                .filter(|name| !name.contains("]]"))
                .unwrap_or(t)
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn is_journal(rel: &str) -> bool {
    Path::new(rel)
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == "journals")
}

impl FileFormatAdapter for LogseqMarkdownAdapter {
    fn extensions(&self) -> &'static [&'static str] {
        &["md", "markdown"]
    }

    fn write_tier(&self) -> WriteTier {
        WriteTier::ReadOnly
    }

    fn format_name(&self) -> &'static str {
        "LogSeq markdown"
    }

    fn parse(
        &self,
        path: &Path,
        content: &str,
        parent_dir_id: &EntityUri,
        root: &Path,
    ) -> Result<FileFormatParseResult> {
        let rel = relative_name(path, root)?;
        let lines: Vec<&str> = content.lines().collect();
        let (page_props, mut idx) = page_properties(&lines);
        let title = match page_props.get("title") {
            Some((title, _)) => title.to_string(),
            None => file_title(path)?.to_string(),
        };
        let page_id = page_props.get("id");
        let page_id_line = page_id.map_or(1, |(_, line)| line);
        let file_id = match page_id {
            Some((id, line)) => declared_block_id("the page's `id::`", id)
                .with_context(|| format!("{} line {line}", path.display()))?,
            None => EntityUri::file(rel),
        };
        let mut ids = IdLedger::default();
        ids.declare(&file_id, page_id_line)
            .with_context(|| path.display().to_string())?;
        let mut document = Block::new_text(file_id.clone(), parent_dir_id.clone(), title);
        document.set_page(true);
        for (k, v, line) in &page_props.entries {
            if k.eq_ignore_ascii_case("id") {
                continue;
            }
            if k.eq_ignore_ascii_case("tags") {
                for t in split_tags(v) {
                    document.tags.insert(t);
                }
            } else {
                refuse_unstorable_key(k, format_args!("line {line}"))
                    .with_context(|| path.display().to_string())?;
                // `take` lets a key come again only when its values add up.
                let value = match document.get_property_str(k) {
                    Some(earlier) => format!("{earlier} {v}").trim().to_string(),
                    None => v.clone(),
                };
                document.set_property(k.clone(), value);
            }
        }
        if is_journal(rel) {
            document.tags.insert("journal".to_string());
        }

        let mut seq = 0usize;
        let mut mint = |explicit: Option<&str>, line: usize| -> Result<EntityUri> {
            let id = match explicit {
                Some(id) => declared_block_id("a block's `id::`", id)
                    .with_context(|| format!("{} line {line}", path.display()))?,
                None => EntityUri::block(&format!("{}::b::{}", file_id.id(), seq)),
            };
            ids.declare(&id, line)
                .with_context(|| path.display().to_string())?;
            seq += 1;
            Ok(id)
        };

        let mut blocks: Vec<Block> = Vec::new();
        // Indentation and id of the bullets around the current position.
        let mut stack: Vec<(usize, EntityUri)> = Vec::new();
        let mut prose_fences = FenceSearch::default();

        while idx < lines.len() {
            let line = lines[idx];
            if line.trim().is_empty() {
                idx += 1;
                continue;
            }
            let number = idx + 1;

            // A bullet takes every line up to the next one, so this is text
            // above the first bullet.
            if !is_bullet(line) {
                let start = idx;
                while idx < lines.len() && !lines[idx].trim().is_empty() && !is_bullet(lines[idx]) {
                    let below = lines[idx + 1..].iter().copied();
                    idx += 1 + prose_fences.lines_below(lines[idx], below).unwrap_or(0);
                }
                let text = lines[start..idx].join("\n");
                blocks.push(plain_block(mint(None, number)?, file_id.clone(), &text));
                continue;
            }

            let indent = indent_of(line, TAB);
            let text_column = indent + 2;
            let first = if line.trim() == "-" {
                ""
            } else {
                &line.trim_start()[2..]
            };
            idx += 1;

            // A bullet left of the text column ends the item also in a fence.
            let item_from = |from: usize| {
                lines[from..]
                    .iter()
                    .copied()
                    .take_while(|l| !is_bullet(l) || indent_of(l, TAB) >= text_column)
            };
            let own = |line| strip_indent(line, text_column, TAB);
            let mut text = vec![first];
            let mut props = Properties::default();
            let mut planning = Planning::default();
            let mut drawers: Vec<String> = Vec::new();
            let mut fences = FenceSearch::default();
            let mut may_have_drawer = true;
            if let Some(below) = fences.lines_below(first, item_from(idx)) {
                text.extend(lines[idx..idx + below].iter().copied().map(own));
                idx += below;
            }
            while idx < lines.len() && !is_bullet(lines[idx]) {
                let l = lines[idx];
                if l.trim().is_empty() {
                    idx += 1;
                    continue;
                }
                if let Some(below) = fences.lines_below(l, item_from(idx + 1)) {
                    text.extend(lines[idx..=idx + below].iter().copied().map(own));
                    idx += below + 1;
                    continue;
                }
                if may_have_drawer && l.trim() == ":LOGBOOK:" {
                    let mut below = lines[idx + 1..].iter().take_while(|l| !is_bullet(l));
                    if let Some(n) = below.position(|l| l.trim() == ":END:") {
                        drawers.push(lines[idx..=idx + 1 + n].join("\n"));
                        idx += n + 2;
                        continue;
                    }
                    may_have_drawer = false;
                }
                let is_planning = ["SCHEDULED:", "DEADLINE:"]
                    .iter()
                    .any(|word| l.trim().starts_with(word));
                let taken = if is_planning {
                    apply_planning(&mut planning, l)
                } else {
                    props.take(l, idx + 1)
                };
                if !taken {
                    text.push(own(l));
                }
                idx += 1;
            }

            while stack.last().is_some_and(|(open, _)| *open >= indent) {
                stack.pop();
            }
            let parent = stack.last().map_or(&file_id, |(_, id)| id).clone();
            let block_id = mint(props.get("id").map(|(id, _)| id), number)?;

            let full = text.join("\n");
            let mut block = if is_macro_only(&full) {
                opaque_block(block_id.clone(), parent, macro_kind(&full), &full)
            } else {
                text_block(block_id.clone(), parent, &full)
            };
            let mut others = Vec::new();
            for (k, v, _) in props.entries {
                if TypedDrawerKey::parse(&k) == Some(TypedDrawerKey::Edge(EdgeField::Tags)) {
                    for t in split_tags(&v) {
                        block.tags.insert(t);
                    }
                } else {
                    others.push((k, v));
                }
            }
            let others = holon_org_format::parser::lift_edge_properties(&mut block, &others, None)
                .with_context(|| format!("block {block_id}"))?;
            for (k, v) in &others {
                if k.eq_ignore_ascii_case("id") {
                    continue;
                }
                if k.eq_ignore_ascii_case("collapsed") {
                    continue; // document state, not user content
                }
                refuse_unstorable_key(k, format_args!("line {number}"))
                    .with_context(|| path.display().to_string())?;
                block.set_property(k.clone(), v.clone());
            }
            planning.set_on(&mut block);
            blocks.push(block);
            for drawer in &drawers {
                let id = mint(None, number)?;
                blocks.push(opaque_block(id, block_id.clone(), "logbook", drawer));
            }
            stack.push((indent, block_id));
        }

        Ok(FileFormatParseResult {
            document,
            blocks,
            blocks_needing_ids: Vec::new(),
            typed_rows: Vec::new(),
        })
    }

    fn render_document(
        &self,
        _: &Block,
        _: &[Block],
        path: &Path,
        _: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        Err(read_only_render("LogseqMarkdownAdapter", path))
    }

    fn render_blocks(
        &self,
        _: &[Block],
        path: &Path,
        _: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        Err(read_only_render("LogseqMarkdownAdapter", path))
    }

    fn doc_id_from_content(&self, content: &str) -> anyhow::Result<Option<EntityUri>> {
        let lines: Vec<&str> = content.lines().collect();
        let (properties, _) = page_properties(&lines);
        properties
            .get("id")
            .map(|(id, _)| declared_block_id("the page's `id::`", id))
            .transpose()
    }

    fn build_block_params(
        &self,
        block: &Block,
        parent_id: &EntityUri,
        document_uri: &EntityUri,
        previous: Option<&Block>,
    ) -> StorageEntity {
        build_block_params(block, parent_id, document_uri, previous)
    }

    fn content_differs(&self, a: &Block, b: &Block) -> bool {
        crate::params::content_differs(a, b)
    }

    fn writeback_drops(
        &self,
        path: &Path,
        _source: &str,
        _rendered: &str,
        _sibling_renders: &[(&Path, &str)],
        _sanctioned_removals: &std::collections::HashSet<String>,
        _root: &Path,
    ) -> Result<holon_core::file_format::WritebackDropVerdict> {
        anyhow::bail!(
            "LogseqMarkdownAdapter (Tier R/O) refuses write-back to foreign vault file {}",
            path.display()
        )
    }
}

/// A bullet whose entire content is a single `{{...}}` macro.
fn is_macro_only(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("{{") && t.ends_with("}}") && !t[2..].contains("{{")
}

fn macro_kind(s: &str) -> &'static str {
    let t = s.trim().trim_start_matches("{{").trim();
    if t.starts_with("query") {
        "query"
    } else if t.starts_with("embed") {
        "embed"
    } else {
        "macro"
    }
}
