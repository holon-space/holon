//! `ObsidianMarkdownAdapter` — Tier R/O ingest of Obsidian-flavored `.md`.
//!
//! Obsidian is free-form Markdown, so it maps at **paragraph/heading-block**
//! granularity (not one-block-per-line like LogSeq): headings and the
//! indentation of list items form the tree, each paragraph / list item is a
//! child block. YAML frontmatter → document properties + `tags`/`aliases`; a
//! value that is no scalar and no flat list keeps its YAML source, and comments
//! are not stored. Wikilinks / `#tags` → marks + tag edge field. Callouts
//! (`> [!note]`), `%% comments %%`, code fences, and embeds and images on a
//! line of their own become disclosed opaque blocks (verbatim). Trailing
//! `^blockid` anchors are captured as ids.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::block::Block;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_core::file_format::WriteTier;

use crate::build::CodeFence;
use crate::build::IdLedger;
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

pub struct ObsidianMarkdownAdapter;

impl ObsidianMarkdownAdapter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ObsidianMarkdownAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// Markdown puts a tab stop at each fourth column.
const TAB: usize = 4;

#[derive(Debug, PartialEq)]
enum FrontmatterValue {
    /// A scalar, or the YAML source of a value that is no flat list.
    Text(String),
    List(Vec<String>),
}

/// The properties of the frontmatter, and the index of the first line of the
/// body. Lines that are no frontmatter as a whole are body.
fn split_frontmatter(lines: &[&str]) -> (Vec<(String, FrontmatterValue)>, usize) {
    let is_fence = |l: &&str| l.trim_end() == "---";
    if !lines.first().is_some_and(is_fence) {
        return (Vec::new(), 0);
    }
    let end = lines[1..].iter().position(is_fence).map(|n| n + 1);
    end.and_then(|end| Some((parse_frontmatter(&lines[1..end])?, end + 1)))
        .unwrap_or_default()
}

/// `None` when a line has no place in the YAML of a property list, or a key
/// occurs twice.
fn parse_frontmatter(lines: &[&str]) -> Option<Vec<(String, FrontmatterValue)>> {
    let mut entries: Vec<(&str, &str, Vec<&str>)> = Vec::new();
    let mut keys = HashSet::new();
    for line in lines {
        let below_key = entries.last().is_some_and(|(_, value, _)| {
            line.starts_with([' ', '\t']) || (value.is_empty() && line.starts_with("- "))
        });
        if line.trim().is_empty() || below_key {
            if let Some((_, _, below)) = entries.last_mut() {
                below.push(*line);
            }
        } else if line.starts_with([' ', '\t', '-']) {
            return None;
        } else if !line.starts_with('#') {
            let (key, value) = match line.split_once(": ") {
                Some((key, value)) => (key.trim(), value.trim()),
                None => (line.trim_end().strip_suffix(':')?.trim(), ""),
            };
            if key.is_empty() || !keys.insert(key.to_lowercase()) {
                return None;
            }
            entries.push((key, value, Vec::new()));
        }
    }
    let entries = entries.into_iter();
    Some(
        entries
            .map(|(key, value, below)| (key.to_string(), frontmatter_value(value, below)))
            .collect(),
    )
}

fn frontmatter_value(value: &str, mut below: Vec<&str>) -> FrontmatterValue {
    while below.last().is_some_and(|l| l.trim().is_empty()) {
        below.pop();
    }
    if below.is_empty() {
        let list = value.strip_prefix('[').and_then(|v| v.strip_suffix(']'));
        return match list.and_then(split_flow_list) {
            Some(items) => FrontmatterValue::List(items),
            None if value.is_empty() => FrontmatterValue::List(Vec::new()),
            None => FrontmatterValue::Text(unquote(value)),
        };
    }
    let written = || below.iter().filter(|l| !l.trim().is_empty());
    let indent = written().map(|l| indent_of(l, TAB)).min().unwrap_or(0);
    let items: Option<Vec<String>> = written()
        .map(|l| strip_indent(l, indent, TAB).strip_prefix("- ").map(unquote))
        .collect();
    match items {
        Some(items) if value.is_empty() => FrontmatterValue::List(items),
        _ => {
            let first = (!value.is_empty()).then_some(value);
            let below = below.iter().map(|l| strip_indent(l, indent, TAB));
            FrontmatterValue::Text(
                first
                    .into_iter()
                    .chain(below)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
    }
}

/// The items of an inline list `a, "b, c"`; `None` when an item is a list or a
/// map of its own.
fn split_flow_list(list: &str) -> Option<Vec<String>> {
    let mut items = Vec::new();
    let mut rest = list;
    loop {
        rest = rest.trim_start();
        let quoted = rest
            .chars()
            .next()
            .filter(|c| matches!(c, '"' | '\''))
            .and_then(|quote| rest[1..].find(quote))
            .map_or(0, |end| end + 2);
        let end = rest[quoted..].find(',').map(|n| quoted + n);
        let item = rest[..end.unwrap_or(rest.len())].trim();
        if item[quoted.min(item.len())..].contains(['[', ']', '{', '}']) {
            return None;
        }
        if !item.is_empty() {
            items.push(unquote(item));
        }
        match end {
            Some(end) => rest = &rest[end + 1..],
            None => return Some(items),
        }
    }
}

/// `text` without the one pair of quotes around it.
fn unquote(text: &str) -> String {
    let text = text.trim();
    let inner = ['"', '\''].into_iter().find_map(|quote| {
        let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
        (!inner.contains(quote)).then_some(inner)
    });
    inner.unwrap_or(text).to_string()
}

/// Split a trailing ` ^blockid` anchor off a line. Returns (content, id?).
fn split_block_anchor(line: &str) -> (String, Option<String>) {
    if let Some(pos) = line.rfind(" ^") {
        let id = &line[pos + 2..];
        if !id.is_empty() && id.chars().all(|c| c.is_alphanumeric() || c == '-') {
            return (line[..pos].to_string(), Some(id.to_string()));
        }
    }
    (line.to_string(), None)
}

impl FileFormatAdapter for ObsidianMarkdownAdapter {
    fn extensions(&self) -> &'static [&'static str] {
        &["md", "markdown"]
    }

    fn write_tier(&self) -> WriteTier {
        WriteTier::ReadOnly
    }

    fn format_name(&self) -> &'static str {
        "Obsidian markdown"
    }

    fn parse(
        &self,
        path: &Path,
        content: &str,
        parent_dir_id: &EntityUri,
        root: &Path,
    ) -> Result<FileFormatParseResult> {
        let all: Vec<&str> = content.lines().collect();
        let (frontmatter, body_start) = split_frontmatter(&all);

        let rel = relative_name(path, root)?;
        let is_title = |key: &str, text: &str| {
            key.eq_ignore_ascii_case("title") && !text.is_empty() && !text.contains('\n')
        };
        let title = frontmatter.iter().find_map(|(key, value)| match value {
            FrontmatterValue::Text(text) if is_title(key, text) => Some(text.clone()),
            _ => None,
        });
        let title = match title {
            Some(title) => title,
            None => file_title(path)?.to_string(),
        };

        let file_id = EntityUri::file(rel);
        let mut document = Block::new_text(file_id.clone(), parent_dir_id.clone(), title);
        document.set_page(true);
        for (key, value) in frontmatter {
            let names_page =
                key.eq_ignore_ascii_case("tags") || key.eq_ignore_ascii_case("aliases");
            let text = match value {
                FrontmatterValue::Text(text) if is_title(&key, &text) => continue,
                FrontmatterValue::Text(text) if names_page => {
                    // A scalar `tags: a, b` / `tags: project` is a shorthand
                    // list.
                    let names = text.split(|c: char| c == ',' || c.is_whitespace());
                    for name in names.filter(|n| !n.is_empty()) {
                        document.tags.insert(name.to_string());
                    }
                    continue;
                }
                FrontmatterValue::List(names) if names_page => {
                    for name in names {
                        document.tags.insert(name);
                    }
                    continue;
                }
                FrontmatterValue::Text(text) => text,
                FrontmatterValue::List(items) => items.join(", "),
            };
            refuse_unstorable_key(&key, "the frontmatter")
                .with_context(|| path.display().to_string())?;
            document.set_property(key, text);
        }

        let body = &all[body_start..];

        let mut blocks: Vec<Block> = Vec::new();
        let mut seq = 0usize;
        let mut heading_stack: Vec<(usize, EntityUri)> = Vec::new();
        // Text column and id of the list items around the current position.
        let mut items: Vec<(usize, EntityUri)> = Vec::new();
        let mut i = 0;

        let mut ids = IdLedger::default();
        ids.declare(&file_id, 1)
            .with_context(|| path.display().to_string())?;
        let mut mint = |seq: &mut usize,
                        file_id: &EntityUri,
                        explicit: Option<String>,
                        line: usize|
         -> anyhow::Result<EntityUri> {
            let id = match explicit {
                Some(e) => declared_block_id("a `^` block anchor", &e)
                    .with_context(|| format!("{} line {line}", path.display()))?,
                None => EntityUri::block(&format!("{}::b::{}", file_id.id(), seq)),
            };
            ids.declare(&id, line)
                .with_context(|| path.display().to_string())?;
            *seq += 1;
            Ok(id)
        };

        while i < body.len() {
            let line = body[i];
            let trimmed = line.trim_start();

            if trimmed.is_empty() {
                i += 1;
                continue;
            }

            // --- Heading
            if let Some(level) = heading_level(trimmed) {
                let (text, anchor) = split_block_anchor(trimmed[level..].trim());
                while let Some((l, _)) = heading_stack.last() {
                    if *l >= level {
                        heading_stack.pop();
                    } else {
                        break;
                    }
                }
                let parent = heading_stack
                    .last()
                    .map(|(_, id)| id.clone())
                    .unwrap_or_else(|| file_id.clone());
                let id = mint(&mut seq, &file_id, anchor, body_start + i + 1)?;
                blocks.push(plain_block(id.clone(), parent, &text));
                heading_stack.push((level, id));
                items.clear();
                i += 1;
                continue;
            }

            let indent = indent_of(line, TAB);
            while items.last().is_some_and(|(column, _)| *column > indent) {
                items.pop();
            }
            let around = items.last().or(heading_stack.last());
            let parent = around.map_or(&file_id, |(_, id)| id).clone();
            // The column where the lines of the item around this block start.
            let column = items.last().map_or(0, |(column, _)| *column);

            // --- Callout `> [!type]` (+ following `>` lines) → opaque
            if trimmed.starts_with("> [!") {
                let mut src = vec![line.to_string()];
                let mut j = i + 1;
                while j < body.len() && body[j].trim_start().starts_with('>') {
                    src.push(body[j].to_string());
                    j += 1;
                }
                let id = mint(&mut seq, &file_id, None, body_start + i + 1)?;
                blocks.push(opaque_block(id, parent, "callout", &src.join("\n")));
                i = j;
                continue;
            }

            // --- Standalone comment `%% ... %%` → opaque
            if let Some(after_open) = trimmed.strip_prefix("%%") {
                let mut src = vec![line.to_string()];
                let mut j = i;
                if !after_open.trim_end().ends_with("%%") {
                    j += 1;
                    while j < body.len() {
                        src.push(body[j].to_string());
                        if body[j].trim_end().ends_with("%%") {
                            break;
                        }
                        j += 1;
                    }
                }
                let id = mint(&mut seq, &file_id, None, body_start + i + 1)?;
                blocks.push(opaque_block(id, parent, "comment", &src.join("\n")));
                i = j + 1;
                continue;
            }

            // --- Embed `![[...]]` or image on its own line → opaque
            if is_embed(trimmed) {
                let id = mint(&mut seq, &file_id, None, body_start + i + 1)?;
                blocks.push(opaque_block(id, parent, "embed", trimmed));
                i += 1;
                continue;
            }

            // --- List item (task or plain) → one block per item
            if let Some(rest) = list_item_body(trimmed) {
                let marker = trimmed.len() - rest.len();
                let column = indent + marker;
                let (first, task) = checkbox_state(rest);
                let mut text = vec![first];
                let mut j = i + 1;
                if let Some((below, true)) = fence_below(first, &body[j..], column) {
                    let fence = &body[j..j + below];
                    text.extend(fence.iter().map(|l| strip_indent(l, column, TAB)));
                    j += below;
                }
                while j < body.len() && indent_of(body[j], TAB) >= column && !starts_block(body[j])
                {
                    text.push(strip_indent(body[j], column, TAB));
                    j += 1;
                }
                let (text, anchor) = split_block_anchor(&text.join("\n"));
                let id = mint(&mut seq, &file_id, anchor, body_start + i + 1)?;
                blocks.push(match task {
                    // `text_block` reads the marker back as the task state.
                    Some(marker) => text_block(id.clone(), parent, &format!("{marker} {text}")),
                    None => plain_block(id.clone(), parent, &text),
                });
                items.push((column, id));
                i = j;
                continue;
            }

            // --- Fenced code block → preserved verbatim as one block
            if let Some((below, _)) = fence_below(line, &body[i + 1..], column) {
                let id = mint(&mut seq, &file_id, None, body_start + i + 1)?;
                let source = body[i..=i + below].join("\n");
                blocks.push(opaque_block(id, parent, "code", &source));
                i += below + 1;
                continue;
            }

            // --- Paragraph: gather consecutive plain lines.
            let mut j = i + 1;
            while j < body.len() && !starts_block(body[j]) {
                j += 1;
            }
            let paragraph = body[i..j].iter().map(|l| strip_indent(l, column, TAB));
            let joined = paragraph.collect::<Vec<_>>().join("\n");
            let (text, anchor) = split_block_anchor(joined.trim_end());
            let id = mint(&mut seq, &file_id, anchor, body_start + i + 1)?;
            blocks.push(plain_block(id, parent, &text));
            i = j;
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
        Err(read_only_render("ObsidianMarkdownAdapter", path))
    }

    fn render_blocks(
        &self,
        _: &[Block],
        path: &Path,
        _: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        Err(read_only_render("ObsidianMarkdownAdapter", path))
    }

    fn doc_id_from_content(&self, _: &str) -> anyhow::Result<Option<EntityUri>> {
        // Obsidian identity is the path; a note embeds no stable id.
        Ok(None)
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
            "ObsidianMarkdownAdapter (Tier R/O) refuses write-back to foreign vault file {}",
            path.display()
        )
    }
}

fn heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ') {
        Some(hashes)
    } else {
        None
    }
}

fn list_item_body(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix("- ") {
        return Some(rest);
    }
    if let Some(rest) = trimmed.strip_prefix("* ") {
        return Some(rest);
    }
    // ordered `1. `
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let after = &trimmed[digits.len()..];
        if let Some(rest) = after.strip_prefix(". ") {
            return Some(rest);
        }
    }
    None
}

/// The text of a list item, and the task marker its checkbox stands for.
fn checkbox_state(body: &str) -> (&str, Option<&'static str>) {
    if let Some(rest) = body.strip_prefix("[ ] ") {
        (rest, Some("TODO"))
    } else if let Some(rest) = body
        .strip_prefix("[x] ")
        .or_else(|| body.strip_prefix("[X] "))
    {
        (rest, Some("DONE"))
    } else {
        (body, None)
    }
}

/// An embed `![[...]]` at the start of a line, or an image `![alt](url)` that
/// is the whole line.
fn is_embed(trimmed: &str) -> bool {
    let is_image = || {
        let (_, url) = trimmed.strip_prefix("![")?.split_once("](")?;
        (url.trim_end().find(')')? + 1 == url.trim_end().len()).then_some(())
    };
    trimmed.starts_with("![[") || is_image().is_some()
}

/// Whether `line` ends the paragraph above it.
fn starts_block(line: &str) -> bool {
    let line = line.trim_start();
    line.is_empty()
        || heading_level(line).is_some()
        || list_item_body(line).is_some()
        || line.starts_with("> [!")
        || is_embed(line)
        || CodeFence::open(line).is_some()
}

/// How many of the lines `below` belong to the code fence that `line` opens,
/// and whether the last one closes it. The fence ends with the list item whose
/// text starts at `column`, or with the text.
fn fence_below(line: &str, below: &[&str], column: usize) -> Option<(usize, bool)> {
    let fence = CodeFence::open(line)?;
    for (n, line) in below.iter().enumerate() {
        if !line.trim().is_empty() && indent_of(line, TAB) < column {
            return Some((n, false));
        }
        if fence.closed_by(line) {
            return Some((n + 1, true));
        }
    }
    Some((below.len(), false))
}
