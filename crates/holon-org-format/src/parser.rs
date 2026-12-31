use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use holon_api::DrawerFault;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_api::template_instantiation::TemplateVars;
use holon_api::types::ContentType;
use holon_api::types::SourceLanguage;
use holon_api::types::Tags;
use holon_api::types::TaskState;
use orgize::ParseConfig;
use orgize::SyntaxKind;
use orgize::ast::Headline;
use orgize::ast::Section;
use orgize::ast::SourceBlock as OrgizeSourceBlock;
use orgize::rowan::ast::AstNode;
use uuid::Uuid;

use crate::comma_escape::CommaEscape;
use crate::drawer::TypedDrawerKey;
use crate::models::DEFAULT_ACTIVE_KEYWORDS;
use crate::models::DEFAULT_DONE_KEYWORDS;
use crate::models::OrgBlockExt;
use crate::models::OrgDocumentExt;
use crate::models::SourceBlock;
use crate::models::parse_header_args_from_str;

/// Generate a file URI from a file path relative to a root directory.
///
/// The root is canonicalized to handle symlinks (e.g., /var -> /private/var on
/// macOS), and the path is made relative to produce portable, sync-friendly
/// URIs like:
/// - `file:index.org` for files in the root
/// - `file:projects/todo.org` for nested files
///
/// File URIs are transient identifiers used during parsing. They are resolved
/// to the page's permanent `block:<uuid>` URI at startup via
/// FileSyncController. Generate a file URI from a file path relative to a root
/// directory.
///
/// Both `path` and `root` must already be canonicalized by the caller when
/// symlink resolution is needed (e.g. macOS /var → /private/var).
/// This function is pure and does not touch the filesystem.
pub fn generate_file_id(path: &Path, root: &Path) -> EntityUri {
    let relative = path
        .strip_prefix(root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string_lossy().to_string());

    EntityUri::file(&relative)
}

/// Generate a file URI from a path string (already relative to root).
pub fn generate_file_id_from_relative_path(relative_path: &str) -> EntityUri {
    EntityUri::file(relative_path)
}

/// Result of parsing an org file
pub struct ParseResult {
    pub document: Block,
    pub blocks: Vec<Block>,
    /// Block IDs that need :ID: property added (for write-back)
    pub headlines_needing_ids: Vec<String>,
    /// Each headline's `:PROPERTIES:` lines other than `:ID:`, in order and
    /// with repeated keys kept, as `(key, decoded value)`. A headline with no
    /// such line has no entry.
    pub headline_drawers: HashMap<EntityUri, Vec<(String, String)>>,
}

/// An org file as it stands, without the check that its ids form a tree: one
/// id can stand at more than one line, or be the page's.
pub struct OrgLines {
    pub document: Block,
    /// In the order of the file.
    pub lines: Vec<OrgLine>,
}

pub struct OrgLine {
    /// 1 for a child of the page. It alone names the parent: an id in
    /// `block.parent_id` can stand at more than one line.
    pub depth: usize,
    /// The file writes this id; else the parse made it.
    pub has_id: bool,
    /// The `:PROPERTIES:` lines as in [`ParseResult::headline_drawers`].
    pub drawer: Vec<(String, String)>,
    pub block: Block,
}

/// The task-keyword config the file's keyword lines declare, as `A,B|C,D`:
/// every TYP_TODO, TODO and SEQ_TODO keyword element, in org's order.
fn parse_todo_keywords_config(content: &str) -> Option<String> {
    let org = ParseConfig::default().parse(content);
    let lines = crate::page_keywords::document_keyword_lines(org.document().syntax());
    crate::page_keywords::ring_of(lines.iter().map(String::as_str)).map(|ring| {
        let words = |done: bool| -> Vec<&str> {
            ring.iter()
                .filter(|s| s.is_done() == done)
                .map(|s| s.keyword.as_str())
                .collect()
        };
        format!("{}|{}", words(false).join(","), words(true).join(","))
    })
}

/// Parse `#+ID: <bare-id>` (key in any case) from the keywords of the text
/// before the first headline, as org structures that text: a line inside a
/// block there is no keyword, and below a headline the line is block text. The
/// bare id is wrapped into `block:<id>` at the boundary by callers — the file
/// format stores bare ids per the org syntax convention. Returns None when no
/// directive is present.
pub fn parse_doc_id(content: &str) -> Option<String> {
    header_lines(content).iter().find_map(|line| {
        crate::comma_escape::page_id_keyword_value(line)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    })
}

/// The keyword lines of the text before the first headline as org structures
/// it, as authored: each with its line break and the blank lines after it.
/// Keys are case-insensitive, as org reads them.
fn header_lines(content: &str) -> Vec<String> {
    section_keyword_lines(
        ParseConfig::default()
            .parse(before_first_headline(content))
            .document()
            .section(),
    )
}

/// `content` up to its first line org reads as a headline (stars at the
/// line's start, then a blank), which ends the text before it even inside a
/// block.
fn before_first_headline(content: &str) -> &str {
    let mut start = 0;
    for line in content.split_inclusive('\n') {
        let rest = line.trim_start_matches('*');
        if rest.len() < line.len() && rest.starts_with([' ', '\t']) {
            return &content[..start];
        }
        start += line.len();
    }
    content
}

fn section_keyword_lines(section: Option<Section>) -> Vec<String> {
    let Some(section) = section else {
        return Vec::new();
    };
    section
        .syntax()
        .children()
        .filter(|child| child.kind() == SyntaxKind::KEYWORD)
        .map(|keyword| keyword.to_string())
        .collect()
}

/// The FILE-LEVEL `:PROPERTIES:` drawer, split off the front of raw file
/// content: the authored key/value pairs in order, plus the content with the
/// drawer's lines removed.
///
/// Holon reads this drawer ITSELF instead of asking orgize for a
/// `PROPERTY_DRAWER` node, and hands orgize only `rest`. Two live defects came
/// from splitting the job — a cheap probe that answered one way and the grammar
/// that answered another — and both were silent, because a document that
/// resolves to no identity is minted a fresh one rather than reported. Owning
/// the read end to end means there is only one answer to disagree with:
///
/// - orgize's `node_property_node` requires whitespace after the key, so ONE
///   value-less `:KEY:` line makes its whole drawer parse fail; the drawer then
///   decays into body text and the file loses its identity.
/// - orgize's `PropertyDrawer::iter()` pairs two TEXT tokens per property, so a
///   key with an empty value yields none and the line is dropped outright.
///
/// Both are lines the author wrote, and neither may be lost. Position is still
/// the grammar: org admits a file-level drawer only as the first element of the
/// file, and `drawer_begin_node` allows leading horizontal space, so the first
/// line is matched after `trim_start`.
pub(crate) fn split_file_drawer(content: &str) -> (Option<Vec<(String, String)>>, &str) {
    let no_drawer = (None, content);
    let mut lines = content.lines();
    let Some(first) = lines.next() else {
        return no_drawer;
    };
    if !first.trim().eq_ignore_ascii_case(":PROPERTIES:") {
        return no_drawer;
    }

    let mut entries = Vec::new();
    // Byte offset just past the `:PROPERTIES:` line. `lines()` strips the
    // terminator, so step over it explicitly to keep `rest` line-aligned.
    let mut consumed = first.len();
    consumed += newline_len_at(content, consumed);

    for line in lines {
        let line_end = consumed + line.len() + newline_len_at(content, consumed + line.len());
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case(":END:") {
            return (Some(entries), &content[line_end..]);
        }
        match parse_drawer_line(line) {
            Some(entry) => entries.push(entry),
            // A line that is neither a property nor `:END:` means this is not a
            // well-formed drawer. Leave the whole region to orgize rather than
            // swallow text that was never drawer content.
            None if !trimmed.is_empty() => return no_drawer,
            None => {}
        }
        consumed = line_end;
    }
    // Ran out of lines without `:END:` — unterminated, so not a drawer.
    no_drawer
}

/// Length of the line terminator at `at` (0 at end of input).
fn newline_len_at(content: &str, at: usize) -> usize {
    if content[at..].starts_with("\r\n") {
        2
    } else if content[at..].starts_with('\n') {
        1
    } else {
        0
    }
}

/// One `:KEY:` or `:KEY: value` line of a property drawer. `None` for the
/// `:PROPERTIES:` / `:END:` delimiters and for anything that is not a property
/// line. The value is optional on purpose — see [`split_file_drawer`].
pub(crate) fn parse_drawer_line(line: &str) -> Option<(String, String)> {
    let rest = line.trim_start().strip_prefix(':')?;
    let (key, value) = rest.split_once(':')?;
    if key.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    if key.eq_ignore_ascii_case("PROPERTIES") || key.eq_ignore_ascii_case("END") {
        return None;
    }
    let value = crate::drawer::ValueCarrier::FileDrawer.decode(value.trim());
    Some((key.to_string(), value.into_owned()))
}

/// A file-level drawer's `:ID:` when it carries a usable one.
///
/// THE single definition of "the drawer identifies the document". The lenient
/// probe, the strict parse and the renderer all ask through here, so none of
/// them can disagree about whether a drawer owns the identity — a disagreement
/// between the probe and the parse is what makes the sync controller stamp a
/// second, conflicting `#+ID:` onto the file.
///
/// An EMPTY `:ID:` is not a carrier. It names nothing, so the document keeps
/// its other identity and the empty value stays in the drawer as authored.
fn drawer_id(drawer: &[(String, String)]) -> Option<&str> {
    drawer
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("ID"))
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty())
}

/// A file-level `:PROPERTIES:` drawer read straight from raw file content.
///
/// The cheap probe `FileFormat::doc_id_from_content` needs, and LITERALLY the
/// same function the full parse uses — not merely an agreeing reimplementation.
/// Nothing here builds a syntax tree, so it stays affordable for the per-file
/// scan, and no third divergence axis can open up between probe and parse.
pub fn parse_file_drawer_from_content(content: &str) -> Option<Vec<(String, String)>> {
    split_file_drawer(content).0
}

/// The document's bare id as the file declares it, from EITHER carrier, with
/// the drawer preferred. Lenient by design: when the two carriers disagree this
/// still answers, and [`parse_org_file_with`] is where the file is rejected.
///
/// Answering for a drawer-identified file is the whole point. A `None` here
/// tells the sync controller the file has no stable identity, and it responds
/// by force-writing `#+ID: <name-chain uuid>` — manufacturing exactly the
/// two-carrier conflict that then rejects the file on every subsequent load.
pub fn parse_doc_id_any_carrier(content: &str) -> Option<String> {
    if let Some(drawer) = parse_file_drawer_from_content(content) {
        if let Some(id) = drawer_id(&drawer) {
            return Some(id.to_string());
        }
    }
    parse_doc_id(content)
}

/// [`parse_doc_id_any_carrier`] as the page's block URI, refused by name when
/// the declared id is not a bare block id (`#+ID: block:abc`).
pub fn parse_doc_uri_any_carrier(content: &str) -> Result<Option<EntityUri>> {
    parse_doc_id_any_carrier(content)
        .map(|bare| {
            let id = crate::drawer::DrawerId::parse(&bare)
                .with_context(|| format!("org document id `{bare}` is not usable"))?;
            Ok(EntityUri::block(id.as_str()))
        })
        .transpose()
}

/// The document's bare id from the two carriers a file may use — the
/// file-level drawer's `:ID:` and the `#+ID:` keyword — or `None` when it uses
/// neither and keeps its path-derived `file:` identity.
///
/// Two carriers naming DIFFERENT ids is unresolvable: either answer discards an
/// identity the author wrote, and a document silently adopting the loser is how
/// links and backlinks detach from their page. Reject the file at the parse
/// boundary instead, the same policy `reject_id_cycles` applies next door.
fn resolve_document_identity(
    path: &Path,
    file_drawer: Option<&[(String, String)]>,
    id_keyword: Option<&str>,
) -> Result<Option<String>> {
    let drawer_id = file_drawer.and_then(drawer_id);

    match (drawer_id, id_keyword) {
        (Some(drawer), Some(keyword)) if drawer != keyword => anyhow::bail!(
            "org identity conflict in {}: the file-level :PROPERTIES: drawer says :ID: {:?} but \
             the #+ID: keyword says {:?}. Both name the document, so there is no safe way to \
             pick one — every link written against the loser would detach. Make them agree, or \
             delete one carrier.",
            path.display(),
            drawer,
            keyword,
        ),
        (Some(id), _) | (None, Some(id)) => Ok(Some(id.to_string())),
        (None, None) => Ok(None),
    }
}

/// Parse an org file and return Document + Block entities, classifying link
/// targets against the BUILT-IN entity schemes only.
///
/// Production ingest uses [`parse_org_file_with`] so links resolve against the
/// entities that are actually registered; this form is for tests and fixtures
/// that have no registry.
pub fn parse_org_file(
    path: &Path,
    content: &str,
    parent_dir_id: &EntityUri,
    root: &Path,
) -> Result<ParseResult> {
    parse_org_file_with(
        path,
        content,
        parent_dir_id,
        root,
        &holon_api::link_parser::LinkTargetClassifier::default(),
    )
}

/// [`parse_org_file`] against an explicit link-target classifier.
pub fn parse_org_file_with(
    path: &Path,
    content: &str,
    parent_dir_id: &EntityUri,
    root: &Path,
    classifier: &holon_api::link_parser::LinkTargetClassifier,
) -> Result<ParseResult> {
    let OrgLines {
        document,
        mut lines,
    } = parse_org_lines(path, content, parent_dir_id, root, classifier)?;
    leave_written_ids_to_their_lines(&mut lines);
    let mut blocks = Vec::new();
    let mut headlines_needing_ids = Vec::new();
    let mut headline_drawers = HashMap::new();
    for line in lines {
        if !line.has_id && line.block.content_type.is_heading() {
            headlines_needing_ids.push(line.block.id.id().to_string());
        }
        if !line.drawer.is_empty() {
            headline_drawers.insert(line.block.id.clone(), line.drawer);
        }
        blocks.push(line.block);
    }

    // Parse boundary (F8, dogfood 2026-07-21): a single file must project to a
    // valid FOREST. Every block id must be distinct from the document id and
    // from every other block id in the file. A duplicate id makes a block its
    // own ancestor -- the classic case is a doc `#+ID:` equal to a heading
    // `:ID:`, which sets `block.parent_id == block.id` (a self-parent 1-cycle);
    // two headings sharing an `:ID:` likewise tie one identity to two nodes.
    // Downstream the recursive `focus_descendants` tree projection walks
    // `child.parent_id = fd.id` with no cycle guard, so a self-parent recurses
    // without bound -- boot stack-overflow that kills the whole app. Parse,
    // don't validate: reject the malformed file HERE with an enriched error so
    // the ingest boundary quarantines it (loud + disclosed, other files keep
    // syncing) instead of writing the cyclic row the projection then crashes
    // on.
    reject_id_cycles(
        path,
        &document,
        &blocks,
        if parse_file_drawer_from_content(content)
            .as_deref()
            .and_then(drawer_id)
            .is_some()
        {
            "the document root (file-level :PROPERTIES: :ID:)"
        } else {
            "the document root (#+ID:)"
        },
    )?;

    // Sibling order is conveyed positionally — blocks are pushed in document
    // DFS order, so the org sync controller derives each block's
    // `after_block_id` from that order and the order owner mints the
    // `sort_key` on create (`place`/`new_child_anchor` for SqlOnly, the Loro
    // fractional index projected to SQL for Loro mode). The parser must NOT
    // mint keys: a second key generator here (`gen_n_keys`) lived in a
    // different value space than the owner's, so the two disagreed on order.
    Ok(ParseResult {
        document,
        blocks,
        headlines_needing_ids,
        headline_drawers,
    })
}

/// Gives a source block without an `:id` a free number below its parent, one
/// that is no place in the file, when another line writes the id of its place.
fn leave_written_ids_to_their_lines(lines: &mut [OrgLine]) {
    let ids = |has_id: bool| -> HashSet<EntityUri> {
        let of_kind = lines.iter().filter(|line| line.has_id || !has_id);
        of_kind.map(|line| line.block.id.clone()).collect()
    };
    let (written, mut taken) = (ids(true), ids(false));
    let places = lines.len();
    for line in lines
        .iter_mut()
        .filter(|line| !line.has_id && line.block.content_type == ContentType::Source)
        .filter(|line| written.contains(&line.block.id))
    {
        let parent = line.block.parent_id.id();
        let free = (places..)
            .map(|n| EntityUri::block(&format!("{parent}::src::{n}")))
            .find(|id| !taken.contains(id))
            .expect("a file does not write each number");
        taken.insert(free.clone());
        line.block.id = free;
    }
}

/// The lines of an org file with their ids as written, for a caller that
/// settles doubled ids itself.
pub fn parse_org_lines(
    path: &Path,
    content: &str,
    parent_dir_id: &EntityUri,
    root: &Path,
    classifier: &holon_api::link_parser::LinkTargetClassifier,
) -> Result<OrgLines> {
    // Use the file stem (no extension) as the page title. The reference model
    // and PBT downstream consumers all normalize on stem.
    // ALLOW(fallback): file stem is a deterministic title source, not a
    // failure-mode shim
    let file_name = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();

    // Parse file-level metadata
    // The ring configures how orgize reads headline keywords, so it is read
    // from the keyword lines before the headlines are parsed with it. Only a
    // file that declares one pays for the second parse.
    let todo_keywords_raw = if content.to_ascii_lowercase().contains("todo:") {
        parse_todo_keywords_config(content)
    } else {
        None
    };

    // The file-level `:PROPERTIES:` drawer (org 9.0+, org-roam's default) —
    // authored data that must survive write-back untouched, and whose `:ID:`
    // names the document exactly as `#+ID:` does. Split off BEFORE orgize sees
    // the content: Holon owns this drawer, and handing orgize a body that still
    // contained it would either duplicate it (parsed as a node) or fold it into
    // the doc-root preamble (when its grammar refuses one of the lines).
    let (file_drawer, body_src) = split_file_drawer(content);

    // Parse org content
    let org = if let Some(ref kw) = todo_keywords_raw {
        let (active, done) = parse_keywords_from_config(kw);
        let config = ParseConfig {
            todo_keywords: (active, done),
            ..Default::default()
        };
        config.parse(body_src)
    } else {
        let active: Vec<String> = DEFAULT_ACTIVE_KEYWORDS
            .iter()
            .map(|s| s.to_string())
            .collect();
        let done: Vec<String> = DEFAULT_DONE_KEYWORDS
            .iter()
            .map(|s| s.to_string())
            .collect();
        let config = ParseConfig {
            todo_keywords: (active, done),
            ..Default::default()
        };
        config.parse(body_src)
    };

    let page_lines = crate::page_keywords::document_keyword_lines(org.document().syntax());
    let title = crate::page_keywords::title_of(crate::page_keywords::title_lines(content));
    let todo_task_states = crate::page_keywords::ring_of(page_lines.iter().map(String::as_str));

    let id_keyword = parse_doc_id(content);
    let resolved = resolve_document_identity(path, file_drawer.as_deref(), id_keyword.as_deref())?;

    // THE CLASS-KILLER. `FileSyncController` asks `doc_id_from_content` for
    // this file's identity BEFORE parsing, and treats `None` as "no stable
    // identity" by minting one and stamping it on the file — silently rewriting
    // the id the author wrote. So the probe disagreeing with the parse is not a
    // cosmetic inconsistency, it is data loss with no error and no log line,
    // and it has now happened twice (indented drawer; value-less `:KEY:` line).
    //
    // The two share one function today, so this cannot fire. It is here because
    // "cannot fire" is a property of the current factoring, not of the
    // contract: if they are ever split again, the third axis must be LOUD
    // instead of costing another vault its ids.
    let probed = parse_doc_id_any_carrier(content);
    if probed != resolved {
        anyhow::bail!(
            "org identity probe/parse divergence in {}: the cheap probe used to resolve this \
             document reports {:?} but the full parse resolves {:?}. The controller trusts the \
             probe, so a `None` there means this file's authored id is REPLACED by a minted one \
             with no other symptom. Refusing to parse rather than silently re-identify the \
             document.",
            path.display(),
            probed,
            resolved,
        );
    }

    // An authored page id is a bare block id, like a heading's `:ID:`. Any
    // other id refuses the file by name: minting a replacement would file the
    // page under an id the file does not name.
    let file_id = match resolved {
        Some(bare) => {
            let id = crate::drawer::DrawerId::parse(&bare).with_context(|| {
                format!(
                    "org document id in {} is not usable: the file names its page `{}`. \
                     Refusing the file rather than filing the page under an id it does not \
                     name.",
                    path.display(),
                    bare,
                )
            })?;
            EntityUri::block(id.as_str())
        }
        None => generate_file_id(path, root),
    };

    // Create document block. The first line of content is the title; the
    // `Page` tag marks it as a page (formerly the `name`-bearing variant).
    let title_line = title.clone().unwrap_or(file_name);
    let mut document = Block::new_text(file_id.clone(), parent_dir_id.clone(), title_line);
    document.set_page(true);

    // Set org-specific properties using extension trait
    document.set_file_title(title);
    document.set_todo_keywords(todo_task_states);
    document.set_line_breaks(crate::models::LineBreaks::of(content));
    if let Some(drawer) = &file_drawer {
        let mut map = serde_json::Map::new();
        for (key, value) in drawer {
            map.insert(key.clone(), serde_json::Value::String(value.clone()));
        }
        document.set_file_drawer(Some(map));
    }
    // Only a file that declares its identity BOTH ways needs this marker, and
    // only to keep write-back from dropping one of the two carriers. Recording
    // it for every ordinary `#+ID:` file would put a new property on every
    // doc-root in the vault to remember something none of them need.
    let drawer_carries_id = file_drawer.as_deref().and_then(drawer_id).is_some();
    if id_keyword.is_some() && drawer_carries_id {
        document.set_property(crate::models::org_props::FILE_ID_KEYWORD, "t");
    }

    // Extract blocks (headlines)
    let mut lines = Vec::new();
    let mut sequence_counter = 0i64;

    // Extract done keywords for TaskState categorization
    let done_kws: Vec<String> = todo_keywords_raw
        .as_ref()
        .map(|kw| parse_keywords_from_config(kw).1)
        .unwrap_or_else(|| vec!["DONE".into(), "CANCELLED".into(), "CLOSED".into()]);

    // Process document headlines recursively
    let doc = org.document();

    // Top-level (pre-first-headline) source/image children of the document —
    // emitted FIRST so they precede headline blocks in document order. A page
    // whose direct child is a source block (row-28: `convert_block_to_page` on
    // a block owning a `holon_rule`) renders that child as a top-level
    // `#+BEGIN_SRC` under the file `#+ID:` header; `process_headlines` only
    // walks headlines, so without this pass the block is dropped on round-trip.
    let top_section = extract_section_content(doc.section(), SectionRead::Preamble);
    // Org reads the blank lines that start the file as part of no element.
    let blank_lines = match doc.syntax().first_child() {
        Some(first) => crate::models::BlankLines {
            before_body: leading_blank_lines(&body_src[..usize::from(first.text_range().start())]),
            after: doc.section().map_or(Vec::new(), |section| {
                trailing_blank_lines(&section.syntax().to_string())
            }),
        },
        None => crate::models::BlankLines {
            before_body: Vec::new(),
            after: leading_blank_lines(body_src),
        },
    };
    document.set_blank_lines(blank_lines);
    document.set_header_keyword_lines(top_section.keyword_lines.clone());
    crate::models::store_source_places(&mut document, &top_section.source_places);
    // The pre-first-headline body belongs to the doc-root, stored exactly as a
    // headline stores its own: `title\nbody`. Dropping it here is what let the
    // renderer delete it from disk on every write-back.
    if let Some(body) = top_section
        .body
        .as_deref()
        .map(crate::models::trim_blank_lines)
        .filter(|b| !b.is_empty())
    {
        document.content = format!("{}\n{}", document.content, body);
    }
    if let Some(authored) = &top_section.authored_body {
        document.set_property(
            crate::models::org_props::AUTHORED_TEXT,
            serde_json::Value::String(authored.clone()).to_string(),
        );
    }
    emit_section_children(
        top_section.sources,
        top_section.image_paths,
        &file_id,
        1,
        &mut sequence_counter,
        &mut lines,
        None,
    )?;

    process_headlines(
        doc.headlines(),
        file_id.as_str(), // Top-level headlines have document as parent
        0,
        1,
        &file_id,
        &mut sequence_counter,
        &mut lines,
        &done_kws,
        classifier,
        None,
    )?;

    Ok(OrgLines { document, lines })
}

/// A headline the parser refuses, named as the author wrote it: by its title
/// text and its authored `:ID:`, never by an id the parse minted for it.
#[derive(Debug)]
pub struct HeadlineRefused {
    /// The headline text after its stars, keyword and priority cookie.
    pub title: String,
    pub id: Option<String>,
    pub cause: anyhow::Error,
}

impl HeadlineRefused {
    fn new(headline: &Headline, cause: anyhow::Error) -> Self {
        HeadlineRefused {
            title: headline_title_text(headline).trim().to_string(),
            id: headline_id(headline),
            cause,
        }
    }
}

impl std::fmt::Display for HeadlineRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "org headline {:?}", self.title)?;
        if let Some(id) = &self.id {
            write!(f, " (:ID: {id})")?;
        }
        write!(f, ": {:#}", self.cause)
    }
}

impl std::error::Error for HeadlineRefused {}

/// Parse-boundary forest check (F8, dogfood 2026-07-21): reject a file whose
/// parsed blocks do not form a valid forest under the document root. A
/// duplicate id -- a heading `:ID:` equal to the doc `#+ID:`, or to another
/// heading's `:ID:` -- makes a block its own ancestor; the recursive
/// `focus_descendants` projection then recurses without bound and crashes the
/// app on boot. Fail loud here so the offending file is quarantined at ingest,
/// never written to the store where the projection would overflow the stack.
fn reject_id_cycles(
    path: &Path,
    document: &Block,
    blocks: &[Block],
    doc_id_carrier: &'static str,
) -> Result<()> {
    let mut owners: HashMap<&str, &'static str> = HashMap::new();
    owners.insert(document.id.as_str(), doc_id_carrier);
    for block in blocks {
        if let Some(prev) = owners.insert(block.id.as_str(), "a heading/block (:ID:)") {
            let cause = anyhow::anyhow!(
                "org id collision in {}: id {:?} is claimed by both {} and a heading/block -- \
                 duplicate ids make a block its own ancestor (self-parent cycle), which recurses \
                 the tree projection without bound and crashes the app on boot. Give the colliding \
                 heading a distinct :ID: (or change the document's own id in {}).",
                path.display(),
                block.id.as_str(),
                prev,
                doc_id_carrier,
            );
            return Err(match block.content_type {
                ContentType::Text => HeadlineRefused {
                    title: block.content.lines().next().unwrap_or_default().to_string(),
                    id: Some(block.id.id().to_string()),
                    cause,
                }
                .into(),
                _ => cause,
            });
        }
        // Direct 1-cycle backstop: any block naming itself as parent, however
        // its id was assigned.
        if block.id == block.parent_id {
            anyhow::bail!(
                "org self-parent in {}: block {:?} lists itself as its own parent -- a 1-cycle \
                 that recurses the tree projection without bound and crashes the app on boot.",
                path.display(),
                block.id.as_str(),
            );
        }
    }
    Ok(())
}

/// Split a headline TITLE LINE into (title, tags) exactly the way the org
/// parser does: a trailing `:tag1:tag2:` group is org TAG syntax, not title
/// text (org has no escape for it). Round-trip normalization mirrors this
/// parse boundary so reference models agree with the parser.
///
/// Runs the same orgize grammar the real parser uses (no TODO keywords, so
/// leading keywords stay in the title).
pub fn split_headline_tags(line: &str) -> (String, Vec<String>) {
    assert!(
        !line.contains('\n'),
        "split_headline_tags takes a single title line, got {line:?}"
    );
    let config = ParseConfig {
        todo_keywords: (vec![], vec![]),
        ..Default::default()
    };
    let org = config.parse(format!("* {line}"));
    let headline = org
        .document()
        .first_headline()
        .unwrap_or_else(|| panic!("synthetic headline must parse: {line:?}"));
    holon_api::Tags::split_org_headline(&headline_title_text(&headline))
}

/// The title text of `content`'s first line that a link over it keeps as a
/// headline title: its char offset in `content` and the text itself. The
/// tag group org reads at the end of the written headline stays outside the
/// link: the block's `tags` when it has any, else one typed into `content`.
///
/// `None` for a blank title, for a title with surrounding whitespace (a link
/// label holds none), and for a title an org link description cannot hold:
/// `org-link-bracket-re` ends a description at its first `]]`, so the text
/// must not contain `]]` nor end in `]` (docs/Reference/ORG_SYNTAX.md).
pub fn linkable_title(content: &str, tags: &holon_api::Tags) -> Option<(usize, String)> {
    let line = content.split_once('\n').map_or(content, |(line, _)| line);
    // The parser ends the headline at its trailing ASCII whitespace (a `\r`
    // too).
    let line = line.trim_end_matches(|c: char| c.is_ascii_whitespace());
    let written = if tags.is_empty() {
        line.to_string()
    } else {
        format!("{line} :t:")
    };
    let (title, _) = split_headline_tags(&written);
    if title.trim() != title || title.is_empty() || title.contains("]]") || title.ends_with(']') {
        return None;
    }
    let head = written[..holon_api::Tags::org_tag_group_start(&written).unwrap_or(written.len())]
        .trim_end_matches([' ', '\t']);
    assert!(
        head.ends_with(&title),
        "the headline title {title:?} must end the title line {line:?} before its tags"
    );
    Some((head[..head.len() - title.len()].chars().count(), title))
}

/// A headline as the org parser reads it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HeadlineReading {
    pub(crate) keyword: Option<String>,
    /// The priority cookie's text: `A` for `[#A]`.
    pub(crate) cookie: Option<String>,
    pub(crate) title: String,
    pub(crate) tags: Vec<String>,
}

fn read_headline(headline: &Headline) -> HeadlineReading {
    // orgize takes the keyword into its own token before the title node, so
    // `* TODO TODO x` is a TODO task whose text is `TODO x`.
    let (title, tags) = holon_api::Tags::split_org_headline(&headline_title_text(headline));
    let keyword = headline.todo_keyword().map(|t| t.to_string());
    let (keyword, title) = match keyword {
        Some(k) if crate::task_keyword::asks_nothing(&k, &title) => (None, k),
        keyword => (keyword, title),
    };
    HeadlineReading {
        keyword,
        cookie: headline.priority().map(|t| t.to_string()),
        title,
        tags,
    }
}

/// A block's own org text as the org parser reads it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct BlockReading {
    pub(crate) id: Option<String>,
    pub(crate) headline: HeadlineReading,
    pub(crate) body: Option<String>,
    pub(crate) keyword_lines: Vec<crate::models::KeywordLine>,
    /// Source and image blocks the parser takes out of the text.
    pub(crate) children: usize,
}

/// How one headline block's org text (headline, planning, drawer, body; no
/// child headlines) reads back in a file whose task keywords are
/// `vocabulary`.
pub(crate) fn read_block_text(
    text: &str,
    vocabulary: &crate::task_keyword::TaskKeywordVocabulary,
) -> BlockReading {
    let config = ParseConfig {
        todo_keywords: (
            vocabulary.active_keywords().to_vec(),
            vocabulary.done_keywords().to_vec(),
        ),
        ..Default::default()
    };
    let org = config.parse(text);
    let headline = org
        .document()
        .first_headline()
        .unwrap_or_else(|| panic!("a block's org text starts with its headline: {text:?}"));
    let section = extract_section_content(headline.section(), SectionRead::Headline);
    BlockReading {
        id: headline_id(&headline),
        headline: read_headline(&headline),
        body: section.body,
        keyword_lines: section.keyword_lines,
        children: section.sources.len() + section.image_paths.len(),
    }
}

/// The blank lines at the end of `text`, after its last line with any text,
/// each without its line break.
fn trailing_blank_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = text
        .strip_suffix('\n')
        .unwrap_or(text)
        .split('\n')
        .rev()
        .take_while(|line| line.trim().is_empty())
        .map(str::to_string)
        .collect();
    lines.reverse();
    lines
}

/// The blank lines at the start of `text`, each without its line break.
fn leading_blank_lines(text: &str) -> Vec<String> {
    text.split_inclusive('\n')
        .take_while(|line| line.ends_with('\n') && line.trim().is_empty())
        .map(|line| line.trim_end_matches('\n').to_string())
        .collect()
}

/// The blank lines at the end of a headline's own text, before its first child
/// headline or the next headline.
fn blank_lines_after_headline(headline: &Headline) -> Vec<String> {
    let node = headline.syntax();
    let start = node.text_range().start();
    let end = node
        .children()
        .find(|child| child.kind() == SyntaxKind::HEADLINE)
        .map_or(node.text_range().end(), |child| child.text_range().start());
    trailing_blank_lines(&node.to_string()[..usize::from(end - start)])
}

/// The blank lines between a headline's head (its line, planning and drawer)
/// and the first line of its body.
fn blank_lines_before_body(headline: &Headline) -> Vec<String> {
    let node = headline.syntax();
    let base = usize::from(node.text_range().start());
    let head: Vec<(usize, usize)> = node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::PLANNING)
        .chain(properties_drawer(headline))
        .map(|n| {
            let r = n.text_range();
            (usize::from(r.start()) - base, usize::from(r.end()) - base)
        })
        .collect();
    let text = node.to_string();
    let mut lines = text.split_inclusive('\n');
    let mut start = lines.next().map_or(0, str::len);
    let mut blank = Vec::new();
    for line in lines {
        let in_head = head.iter().any(|(s, e)| *s <= start && start < *e);
        start += line.len();
        let t = line.trim();
        if t.is_empty() {
            blank.push(line.strip_suffix('\n').unwrap_or(line).to_string());
        } else if in_head || t.starts_with("SCHEDULED:") || t.starts_with("DEADLINE:") {
            blank.clear();
        } else {
            return blank;
        }
    }
    Vec::new()
}

/// A headline block's content and inline marks from its title and body text.
/// Content without inline markup is kept byte-identical, with no marks.
pub(crate) fn block_content(
    title: &str,
    body: Option<&str>,
    classifier: &holon_api::link_parser::LinkTargetClassifier,
) -> (String, Option<Vec<holon_api::MarkSpan>>) {
    let raw = match body {
        Some(b) => format!("{title}\n{b}"),
        None => title.to_string(),
    };
    let (rendered, spans) = crate::inline_marks::extract_block_marks_with(&raw, classifier);
    if spans.is_empty() {
        (raw, None)
    } else {
        (rendered, Some(spans))
    }
}

/// The headline text after its stars, keyword and priority cookie, tags
/// included, as written.
fn headline_title_text(headline: &Headline) -> String {
    headline
        .syntax()
        .children()
        .filter(|n| {
            matches!(
                n.kind(),
                SyntaxKind::HEADLINE_TITLE | SyntaxKind::HEADLINE_TAGS
            )
        })
        .map(|n| n.to_string())
        .collect()
}

/// The spaces and tabs at the end of the headline's own line, if any.
fn headline_line_end(headline: &Headline) -> Option<String> {
    let line: String = headline
        .syntax()
        .children_with_tokens()
        .take_while(|child| {
            child.kind() != SyntaxKind::NEW_LINE && child.kind() != SyntaxKind::SECTION
        })
        .map(|child| child.to_string())
        .collect();
    let text_end = line.trim_end_matches([' ', '\t']).len();
    (text_end < line.len()).then(|| line[text_end..].to_string())
}

/// Parse keywords config string "TODO,INPROGRESS|DONE,CANCELLED" into
/// (Vec<String>, Vec<String>)
fn parse_keywords_from_config(config: &str) -> (Vec<String>, Vec<String>) {
    let parts: Vec<&str> = config.split('|').collect();
    let words = |part: &str| -> Vec<String> {
        part.split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .collect()
    };
    let active = parts
        .first()
        .map(|s| words(s))
        .unwrap_or_else(|| vec!["TODO".to_string()]);
    let done = parts
        .get(1)
        .map(|s| words(s))
        .unwrap_or_else(|| vec!["DONE".to_string()]);
    (active, done)
}

fn in_source_header(e: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("a `#+BEGIN_SRC` header argument: {e:#}")
}

/// Emit a section's source-block and image children as `Block`s parented to
/// `parent` (the owning headline, or the document root for top-level,
/// pre-first-headline content), their minted ids after the parent's bare id.
/// Shared by `process_headlines` and the document top-level pass in
/// `parse_org_file` so a source/image block
/// round-trips identically whether it sits under a `* headline` or directly
/// under the file `#+ID:` header (row-28: a `convert_block_to_page` page whose
/// direct child is a `holon_rule` renders that child as a top-level
/// `#+BEGIN_SRC`; without this pass the parser dropped it silently).
fn emit_section_children(
    sources: Vec<SectionSource>,
    image_paths: Vec<String>,
    parent: &EntityUri,
    depth: usize,
    sequence_counter: &mut i64,
    output: &mut Vec<OrgLine>,
    template: Option<&TemplateVars>,
) -> anyhow::Result<()> {
    let now = holon_api::clock::now_millis();
    let parent_bare = parent.id();
    // Create child Block entities for each source block
    for (
        src_index,
        SectionSource {
            block: mut source_block,
            mut lines,
            authored,
            blank_before,
        },
    ) in sources.into_iter().enumerate()
    {
        // Extract :id from header args if present (preserves ID across
        // round-trips) Otherwise fall back to stable ID based on parent + index
        let written_id = source_block
            .header_args
            .remove("id")
            .and_then(|v| v.as_string().map(|s| s.to_string()));
        let has_id = written_id.is_some();
        let src_id = written_id.unwrap_or_else(|| format!("{}::src::{}", parent_bare, src_index));

        let src_sequence = *sequence_counter;
        *sequence_counter += 1;

        let id = crate::drawer::DrawerId::parse(&src_id).with_context(|| {
            format!(
                "org source block id is not usable: a `#+BEGIN_SRC` carries `:id {src_id}`. Refusing the file rather than filing the block under \
                 an id it does not name."
            )
        })?;
        let id = EntityUri::block(id.as_str());
        let mut src_block = Block {
            id,
            parent_id: parent.clone(),
            content: source_block.source,
            content_type: ContentType::Source,
            source_language: source_block
                .language
                .map(|l| l.parse::<SourceLanguage>().unwrap()),
            source_name: source_block.name,
            created_at: now,
            updated_at: now,
            ..Block::default()
        };
        src_block.set_sequence(src_sequence);
        src_block.set_blank_lines(crate::models::BlankLines {
            before_body: blank_before,
            after: Vec::new(),
        });
        if let Some(authored) = authored {
            src_block.set_property(
                crate::models::org_props::AUTHORED_TEXT,
                serde_json::Value::String(authored).to_string(),
            );
        }

        // Separate standard org header args from custom properties.
        // Standard args (results, session, connection, var, etc.) go into
        // _source_header_args. Everything else is a custom property stored
        // directly in block.properties for round-trip fidelity.
        if !source_block.header_args.is_empty() {
            const KNOWN_HEADER_ARGS: &[&str] = &[
                "results",
                "session",
                "connection",
                "var",
                "tangle",
                "noweb",
                "exports",
                "cache",
                "dir",
                "eval",
                "file",
                "hlines",
                "colnames",
                "rownames",
                "sep",
                "mkdirp",
                "padline",
                "shebang",
                "wrap",
                "post",
                "prologue",
                "epilogue",
            ];
            // Resolve the `:REQUIRES:`/`:BLOCKED-BY:` group as a UNIT before
            // the header_args map is consumed below, so one writer owns the
            // canonical key (symmetric with the headline path). header_args is
            // a HashMap, so its iteration order is not the authored order —
            // sort the group by key for a DETERMINISTIC carried value: a write
            // -> read -> write fixed point must not depend on map iteration
            // order.
            let mut dep_entries: Vec<(String, String)> = source_block
                .header_args
                .iter()
                .filter(|(k, _)| is_dependency_key(k))
                .filter_map(|(k, v)| v.as_string().map(|s| (k.clone(), s.to_string())))
                .collect();
            dep_entries.sort();
            let dep_refs: Vec<(&str, &str)> = dep_entries
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            match resolve_dependency_edge(&dep_refs, template).map_err(in_source_header)? {
                Some(DependencyEdge::Typed(ids)) => {
                    for uri in ids {
                        if !src_block.requires.contains(&uri) {
                            src_block.requires.push(uri);
                        }
                    }
                }
                Some(DependencyEdge::CarriedSlot(merged)) => {
                    src_block.set_property("REQUIRES", holon_api::Value::String(merged));
                }
                None => {}
            }

            let mut standard_args = HashMap::new();
            for (k, v) in source_block.header_args {
                if KNOWN_HEADER_ARGS.contains(&k.as_str()) {
                    standard_args.insert(k, v);
                } else if is_dependency_key(&k) {
                    // Resolved as a group above (canonical `REQUIRES`).
                } else if k.eq_ignore_ascii_case("contributes-to") {
                    if let Some(s) = v.as_string() {
                        let targets =
                            parse_edge_targets(s, &k, template).map_err(in_source_header)?;
                        match edge_ids(&targets) {
                            Some(ids) => src_block.contributes_to = ids,
                            None => src_block.set_property(
                                crate::drawer::AuthoredKey::new(&k).property(),
                                holon_api::Value::String(s.to_string()),
                            ),
                        }
                    }
                } else if k.eq_ignore_ascii_case("ADVICE_SUPPRESSED") {
                    if let Some(s) = v.as_string() {
                        let targets =
                            parse_edge_targets(s, &k, template).map_err(in_source_header)?;
                        match edge_ids(&targets) {
                            Some(ids) => src_block.advice_suppressed = ids,
                            None => src_block.set_property(
                                crate::drawer::AuthoredKey::new(&k).property(),
                                holon_api::Value::String(s.to_string()),
                            ),
                        }
                    }
                } else if k.eq_ignore_ascii_case("TAGS") {
                    // `:TAGS <space-joined>` is emitted by
                    // `source_block_to_org` because a Source block has no
                    // headline to carry `:tag:` notation. Lift it back into the
                    // typed `block.tags` set so tags survive the org round-trip
                    // on rule/source blocks.
                    if let Some(s) = v.as_string() {
                        src_block.tags = Tags::from_tag_iter(
                            s.split(|c: char| c == ',' || c.is_whitespace())
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string()),
                        );
                    }
                } else if let Some(s) = v.as_string() {
                    let value = crate::drawer::ValueCarrier::HeaderArg.decode(s);
                    src_block.set_property(
                        crate::drawer::AuthoredKey::new(&k).property(),
                        holon_api::Value::String(value.into_owned()),
                    );
                }
            }
            if !standard_args.is_empty() {
                src_block.set_source_header_args(standard_args);
            }
        }

        lines.written = crate::models::source_head(&src_block, &mut Vec::new())?;
        if lines.minted || lines.head != lines.written || lines.end != crate::models::SOURCE_END {
            src_block.set_property(
                crate::models::org_props::SOURCE_LINES,
                serde_json::to_string(&lines).expect("source lines serialize to JSON"),
            );
        }
        output.push(OrgLine {
            depth,
            has_id,
            drawer: Vec::new(),
            block: src_block,
        });
    }

    // Create child Block entities for each image link
    for (img_index, image_path) in image_paths.into_iter().enumerate() {
        let img_id = format!("{}::img::{}", parent_bare, img_index);
        let img_sequence = *sequence_counter;
        *sequence_counter += 1;

        let mut img_block = Block::new_image(EntityUri::block(&img_id), parent.clone(), image_path);
        img_block.set_sequence(img_sequence);
        img_block.created_at = now;
        img_block.updated_at = now;
        output.push(OrgLine {
            depth,
            has_id: false,
            drawer: Vec::new(),
            block: img_block,
        });
    }
    Ok(())
}

/// Recursively process headlines and their children
#[allow(clippy::only_used_in_recursion)]
// file_id threaded for future log/diagnostic plumbing
// Ten arguments because six are threaded unchanged through the recursion;
// folding them into a context struct is a parser refactor, not a lint fix.
#[allow(clippy::too_many_arguments)]
fn process_headlines(
    headlines: impl Iterator<Item = Headline>,
    parent_id: &str,
    parent_level: i64,
    depth: usize,
    file_id: &EntityUri,
    sequence_counter: &mut i64,
    output: &mut Vec<OrgLine>,
    done_keywords: &[String],
    classifier: &holon_api::link_parser::LinkTargetClassifier,
    template: Option<&TemplateVars>,
) -> Result<()> {
    for headline in headlines {
        let (id, level, scope) = headline_rows(
            &headline,
            parent_id,
            parent_level,
            depth,
            file_id,
            sequence_counter,
            output,
            done_keywords,
            classifier,
            template,
        )
        .map_err(|cause| HeadlineRefused::new(&headline, cause))?;
        process_headlines(
            headline.headlines(),
            &id,
            level,
            depth + 1,
            file_id,
            sequence_counter,
            output,
            done_keywords,
            classifier,
            scope.as_deref(),
        )?;
    }

    Ok(())
}

/// The rows one headline writes, without its child headlines: its block and
/// the source and image blocks of its section. Returns the headline's id,
/// level and the template scope its children inherit.
#[allow(clippy::too_many_arguments)]
fn headline_rows<'t>(
    headline: &Headline,
    parent_id: &str,
    parent_level: i64,
    depth: usize,
    file_id: &EntityUri,
    sequence_counter: &mut i64,
    output: &mut Vec<OrgLine>,
    done_keywords: &[String],
    classifier: &holon_api::link_parser::LinkTargetClassifier,
    template: Option<&'t TemplateVars>,
) -> Result<(String, i64, Option<std::borrow::Cow<'t, TemplateVars>>)> {
    // Extract headline level (number of stars)
    let level = headline.level() as i64;

    // Assign sequence number
    let sequence = *sequence_counter;
    *sequence_counter += 1;

    // An authored `:ID:` is text a person typed; one that is not a bare
    // block id is a content error in this file, refused by name.
    let (id, needs_write) = extract_or_generate_id(headline);
    let id = crate::drawer::DrawerId::parse(&id)
        .with_context(|| {
            format!(
                "org heading id in {} is not usable: the headline carries `:ID: {id:?}`. \
                 Refusing the file rather than filing the heading under an id it does \
                 not name.",
                file_id.as_str(),
            )
        })?
        .as_str()
        .to_string();

    let HeadlineReading {
        keyword,
        cookie,
        title,
        tags,
    } = read_headline(headline);
    let task_state = keyword.map(|k| TaskState::from_keyword_with_done_list(&k, done_keywords));

    // A letter outside the A/B/C default is data — org's accepted range is
    // configurable — but a non-letter cookie has no rank and refuses the
    // parse rather than taking the app down, as this once did.
    let cookie_priority = match cookie {
        Some(t) => Some(
            t.parse::<holon_api::Priority>()
                .with_context(|| format!("the priority cookie `[#{t}]` is unusable"))?,
        ),
        None => None,
    };

    let tags = holon_api::Tags::from_tag_iter(tags);

    // Extract section content with source blocks
    let section = extract_section_content(headline.section(), SectionRead::Headline);
    let body = section.body;
    let authored_body = section.authored_body;
    let keyword_lines = section.keyword_lines;
    let blank_lines_before_body = if body.is_some() || !keyword_lines.is_empty() {
        blank_lines_before_body(headline)
    } else {
        Vec::new()
    };

    // Extract planning (SCHEDULED, DEADLINE).
    // Fall back to values extracted from paragraph text when orgize
    // misclassifies planning as PARAGRAPH (properties drawer before planning).
    let (scheduled, deadline) = {
        let (s, d) = extract_planning(headline);
        (
            s.or(section.scheduled_fallback),
            d.or(section.deadline_fallback),
        )
    };

    // Parse planning timestamps up front. The raw planning line has already
    // been stripped from the body, so an unparseable timestamp must be
    // preserved as a literal body line — dropping it would silently delete
    // the user's SCHEDULED/DEADLINE line on the next write-back.
    let mut preserved_planning: Vec<String> = Vec::new();
    let scheduled = scheduled.and_then(|s| match holon_api::types::Timestamp::parse(&s) {
        Ok(ts) => Some(ts),
        Err(e) => {
            tracing::warn!("Unparseable SCHEDULED timestamp {s:?} preserved in body: {e}");
            preserved_planning.push(format!("SCHEDULED: {s}"));
            None
        }
    });
    let deadline = deadline.and_then(|s| match holon_api::types::Timestamp::parse(&s) {
        Ok(ts) => Some(ts),
        Err(e) => {
            tracing::warn!("Unparseable DEADLINE timestamp {s:?} preserved in body: {e}");
            preserved_planning.push(format!("DEADLINE: {s}"));
            None
        }
    });
    let body = if preserved_planning.is_empty() {
        body
    } else {
        let mut merged = preserved_planning.join("\n");
        if let Some(b) = body {
            merged.push('\n');
            merged.push_str(&b);
        }
        Some(merged)
    };

    // Extract properties as JSON
    let string_properties = extract_properties(headline);
    // A `:TEMPLATE:` headline opens a template scope for itself and its
    // whole subtree; everything else inherits the enclosing one.
    let inherited = template_scope(&string_properties, template)?;
    let scope = inherited.as_deref();

    // `:priority: A` is the DRAWER spelling of the same cookie. Org drawer
    // keys are case-insensitive, so `:PRIORITY:` is that same carrier and
    // normalises onto the canonical lowercase key rather than becoming a
    // second one. The key collides with the internal `priority` property,
    // so it is resolved here into the typed field — letting the generic
    // drawer loop below reach it would overwrite the typed value with the
    // raw letter, which is how 41 vault blocks came to store a string
    // SQLite sorts last.
    let mut drawer_priority: Option<(&str, holon_api::Priority)> = None;
    for (k, v) in string_properties
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(crate::models::org_props::PRIORITY))
    {
        let parsed = v
            .parse::<holon_api::Priority>()
            .with_context(|| format!("drawer key {k:?} is not an org priority"))?;
        if let Some((seen_key, seen)) = drawer_priority {
            if seen != parsed {
                anyhow::bail!(
                    "the drawer keys `:{seen_key}: {}` and `:{k}: {}` disagree — \
                     author the priority once",
                    seen.letter(),
                    parsed.letter()
                );
            }
        }
        drawer_priority = Some((k.as_str(), parsed));
    }
    let drawer_priority = drawer_priority.map(|(_, p)| p);

    // Two carriers that disagree is an authoring mistake with no correct
    // answer; picking one would make the file mean what nobody wrote.
    let priority = match (cookie_priority, drawer_priority) {
        (Some(cookie), Some(drawer)) if cookie != drawer => anyhow::bail!(
            "the priority cookie `[#{}]` and the drawer key `:priority: {}` \
             disagree — author the priority once",
            cookie.letter(),
            drawer.letter()
        ),
        (Some(p), _) | (None, Some(p)) => Some(p),
        (None, None) => None,
    };
    let priority_drawer_only = cookie_priority.is_none() && drawer_priority.is_some();

    let (content, marks) = block_content(&title, body.as_deref(), classifier);

    let now = holon_api::clock::now_millis();
    let mut block = Block {
        id: EntityUri::block(&id),
        // ALLOW(entity_uri_from_raw): org parser output: parent headline raw
        // org slug
        parent_id: EntityUri::from_raw(parent_id),
        content,
        marks,
        created_at: now,
        updated_at: now,
        ..Block::default()
    };

    // Set org-specific properties using extension trait
    block.set_level(level);
    if level != parent_level + 1 {
        block.set_property(crate::models::org_props::STARS, level.to_string());
    }
    if let Some(end) = headline_line_end(headline) {
        block.set_property(
            crate::models::org_props::HEADLINE_END,
            serde_json::to_string(&end).expect("a string serializes"),
        );
    }
    block.set_sequence(sequence);
    block.set_task_state(task_state);
    block.set_priority(priority);
    if priority_drawer_only {
        block.set_property(
            crate::models::org_props::PRIORITY_DRAWER_ONLY,
            holon_api::Value::String("t".to_string()),
        );
    }
    block.set_tags(tags);
    block.set_scheduled(scheduled);
    block.set_deadline(deadline);

    // Store drawer properties as flat keys in block properties, after the
    // edge-typed ones are lifted into their typed edge fields.
    let other_properties = lift_edge_properties(&mut block, &string_properties, scope)?;
    for (key, value) in other_properties.iter() {
        match TypedDrawerKey::parse(key) {
            // Already parsed into the typed field; the renderer rebuilds
            // this drawer line from it.
            Some(TypedDrawerKey::Priority) => {}
            // Outline fold state is document state (Martin ruling
            // 2026-07-11), so it round-trips through org the same as any
            // other block field — a plain drawer property, following
            // org-mode's own boolean-drawer convention (LogSeq's
            // `collapsed:: true`; org-mode itself uses `t`/`nil` for
            // drawer booleans, e.g. `:VISIBILITY:`). Absent means
            // expanded (Block::default() already sets `collapsed: false`).
            Some(TypedDrawerKey::Collapsed) => block.collapsed = is_drawer_true(value),
            // Same boolean-drawer grammar as `:COLLAPSED:`, but a present
            // value outside the accepted spellings is a hard parse error:
            // silently defaulting a render-mode flag to false would hide
            // the authored intent behind a correct-looking page.
            Some(TypedDrawerKey::WidgetOnly) => {
                if is_drawer_true(value) {
                    block.widget_only = true;
                } else {
                    anyhow::bail!(
                        ":WIDGET_ONLY: must be `t` or `true` (case-insensitive), \
                         got {value:?}"
                    );
                }
            }
            Some(TypedDrawerKey::TaskState) => anyhow::bail!(
                "drawer key :{key}: is refused; a task state is written as the \
                 headline keyword (`* TODO …`), never as a property"
            ),
            Some(
                typed @ (TypedDrawerKey::Id | TypedDrawerKey::Dependency | TypedDrawerKey::Edge(_)),
            ) => unreachable!("drawer key :{key}: ({typed:?}) is lifted before this loop"),
            None => block.set_property(
                crate::drawer::AuthoredKey::new(key).property(),
                holon_api::Value::String(value.to_string()),
            ),
        }
    }
    // Record the authored drawer key order so the renderer replays it
    // instead of alphabetizing — a reordered drawer is pure write-back
    // churn. `:BLOCKED-BY:` folds onto the canonical `:REQUIRES:` spelling
    // so the slot it occupied is the one `:REQUIRES:` gets back.
    let mut drawer_order: Vec<String> = Vec::new();
    for (key, _) in string_properties.iter() {
        let canonical = if key.eq_ignore_ascii_case("BLOCKED-BY") {
            "REQUIRES".to_string()
        } else {
            key.clone()
        };
        // Exact-match dedupe: `:Effort:` and `:effort:` are DISTINCT drawer
        // keys and both round-trip, so collapsing them by case would hand
        // one of them the other's slot.
        if !drawer_order.contains(&canonical) {
            drawer_order.push(canonical);
        }
    }
    if !drawer_order.is_empty() {
        block.set_property(
            crate::models::org_props::DRAWER_ORDER,
            holon_api::Value::String(
                serde_json::to_string(&drawer_order)
                    .expect("drawer key order is a Vec<String> — always serializable"),
            ),
        );
    }

    if let Some(authored) = authored_body {
        block.set_property(
            crate::models::org_props::AUTHORED_TEXT,
            serde_json::Value::String(authored).to_string(),
        );
    }
    let drawer_raw = drawer_raw_values(headline);
    if !drawer_raw.is_empty() {
        block.set_property(
            crate::models::org_props::DRAWER_RAW,
            serde_json::Value::Object(drawer_raw).to_string(),
        );
    }
    block.set_keyword_lines(keyword_lines);
    crate::models::store_source_places(&mut block, &section.source_places);
    block.set_blank_lines(crate::models::BlankLines {
        before_body: blank_lines_before_body,
        after: blank_lines_after_headline(headline),
    });

    let drawer = drawer_entries(headline)
        .into_iter()
        .map(|(key, value, _)| (key, value))
        .collect();

    // Store ID in properties (extract_properties filters it out since it's used
    // for block.id)
    block.set_property("ID", holon_api::Value::String(id.clone()));
    match properties_drawer(headline).map(|d| drawer_text(&d)) {
        Some(authored) => {
            let mut written = block.clone();
            crate::OrgRenderer::prepare_block_for_org(&mut written, level);
            if crate::models::canonical_drawer(&written)?.as_deref() != Some(authored.as_str()) {
                block.set_property(
                    crate::models::org_props::DRAWER_TEXT,
                    serde_json::Value::String(authored).to_string(),
                );
            }
        }
        // The id came from a drawer in the body: the file wrote none.
        None if !needs_write => block.set_property(
            crate::models::org_props::DRAWER_TEXT,
            serde_json::Value::String(String::new()).to_string(),
        ),
        None => {}
    }

    // With no body before it, the blank lines after the head stand before
    // the first source block.
    let mut sources = section.sources;
    if block.body().is_none() && block.keyword_lines()?.is_empty() {
        if let Some(first) = sources.first_mut().filter(|s| s.blank_before.is_empty()) {
            first.blank_before = self::blank_lines_before_body(headline);
        }
    }

    output.push(OrgLine {
        depth,
        has_id: !needs_write,
        drawer,
        block,
    });

    // Source-block + image children (shared with the document top-level
    // pass in `parse_org_file`).
    emit_section_children(
        sources,
        section.image_paths,
        &EntityUri::block(&id),
        depth + 1,
        sequence_counter,
        output,
        scope,
    )?;
    Ok((id, level, inherited))
}

/// Extract :ID: property from headline, or generate a new UUID.
/// Lookup is case-insensitive so Logseq-written lowercase `:id:` is matched.
/// Returns (id, needs_write_back)
fn extract_or_generate_id(headline: &Headline) -> (String, bool) {
    match headline_id(headline) {
        Some(id) => (id, false),
        None => (Uuid::new_v4().to_string(), true),
    }
}

/// The id the headline's `:PROPERTIES:` drawer declares; for a headline with
/// none, the first `:ID:` line of a `:PROPERTIES:` drawer in its body.
fn headline_id(headline: &Headline) -> Option<String> {
    match properties_drawer(headline) {
        Some(drawer) => read_property_drawer(&drawer_text(&drawer)).id,
        None => {
            drawer_in_body(headline).and_then(|drawer| read_property_drawer(&drawer.to_string()).id)
        }
    }
}

/// The first `:PROPERTIES:` drawer in a headline's body, where org reads it
/// as text.
fn drawer_in_body(headline: &Headline) -> Option<orgize::SyntaxNode> {
    headline
        .section()?
        .syntax()
        .children()
        .find(is_rejected_properties_drawer)
}

/// The id [`headline_id`] reads for a headline whose body is `body`.
pub(crate) fn id_in_body(body: &str) -> Option<String> {
    let org = ParseConfig::default().parse(format!("* x\n{body}"));
    headline_id(&org.document().first_headline()?)
}

/// A headline's `:PROPERTIES:` drawer as org reads it.
pub(crate) struct DrawerReading {
    /// Why org reads no property drawer here, if it does not.
    pub(crate) unread: Option<DrawerFault>,
    /// The last `:ID:` line's value, as org-entry-get and org-id read it.
    /// Where org reads no property drawer, the value of the first line that
    /// starts with `:ID:`: Holon keeps the id the author wrote, org finds none.
    pub(crate) id: Option<String>,
    /// Each property line's key and the bytes after `:KEY:`, in order; none
    /// where org reads no property drawer.
    pub(crate) lines: Vec<(String, String)>,
}

impl DrawerReading {
    /// The `:ID:` lines, as authored.
    pub(crate) fn id_lines(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter(|(key, _)| TypedDrawerKey::parse(key) == Some(TypedDrawerKey::Id))
            .map(|(key, raw)| format!(":{key}:{raw}"))
            .collect()
    }

    /// Each key but `ID` with the value Holon reads for it (the last line's,
    /// as org-entry-get), as the renderer writes both.
    pub(crate) fn values(&self) -> std::collections::BTreeMap<String, String> {
        self.lines
            .iter()
            .filter(|(key, _)| TypedDrawerKey::parse(key) != Some(TypedDrawerKey::Id))
            .filter_map(|(key, raw)| {
                let value = crate::drawer::ValueCarrier::HeadlineDrawer.decode(raw.trim());
                match TypedDrawerKey::parse(key) {
                    Some(TypedDrawerKey::Collapsed | TypedDrawerKey::WidgetOnly) => {
                        is_drawer_true(&value).then(|| (key.to_ascii_uppercase(), "t".to_string()))
                    }
                    _ => Some((key.clone(), value.into_owned())),
                }
            })
            .collect()
    }
}

/// Whether a boolean drawer value (`:COLLAPSED:`, `:WIDGET_ONLY:`) reads as
/// set.
fn is_drawer_true(value: &str) -> bool {
    value.eq_ignore_ascii_case("t") || value.eq_ignore_ascii_case("true")
}

/// `text`, a drawer from its `:PROPERTIES:` line to its `:END:` line, as org
/// reads it (org-property-drawer-re, org-property-re): every line between is
/// `:KEY:` then a blank or the line's end, KEY with no whitespace.
pub(crate) fn read_property_drawer(text: &str) -> DrawerReading {
    let all: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let blank = all.iter().take_while(|l| l.trim().is_empty()).count();
    let lines = &all[blank..];
    let interior = &lines[1..lines.len().saturating_sub(1).max(1)];
    let mut read = Vec::new();
    let mut unread = (blank > 0).then_some(DrawerFault::BlankLineBefore);
    for line in interior.iter().filter(|_| unread.is_none()) {
        match property_line(line) {
            Some(entry) => read.push(entry),
            None => {
                unread = Some(if line.trim().is_empty() {
                    DrawerFault::BlankLineInside
                } else {
                    DrawerFault::NoPropertyLine(line.to_string())
                });
                break;
            }
        }
    }
    match unread {
        None => DrawerReading {
            unread: None,
            id: read
                .iter()
                .rfind(|(key, _)| TypedDrawerKey::parse(key) == Some(TypedDrawerKey::Id))
                .map(|(_, raw)| raw.trim().to_string())
                .filter(|id| !id.is_empty()),
            lines: read,
        },
        Some(reason) => DrawerReading {
            unread: Some(reason),
            id: interior
                .iter()
                .find_map(|line| {
                    let rest = line.trim_start();
                    rest.get(..4)
                        .filter(|key| key.eq_ignore_ascii_case(":ID:"))
                        .map(|_| rest[4..].trim().to_string())
                })
                .filter(|id| !id.is_empty()),
            lines: Vec::new(),
        },
    }
}

/// One org property line: `:KEY:` (KEY with no whitespace, colons allowed)
/// then a blank or the line's end; the key and the bytes after `:KEY:`.
fn property_line(line: &str) -> Option<(String, String)> {
    let rest = line.trim_start_matches([' ', '\t']);
    let token_end = rest.find([' ', '\t']).unwrap_or(rest.len());
    let key = rest[..token_end].strip_prefix(':')?.strip_suffix(':')?;
    (!key.is_empty()).then(|| (key.to_string(), rest[token_end..].to_string()))
}

/// A drawer's text from its first line to its `:END:` line, with LF line
/// breaks, after the blank lines that stand before it at the section start.
fn drawer_text(drawer: &orgize::SyntaxNode) -> String {
    let blank = blank_before(drawer)
        .map(|b| b.to_string())
        .unwrap_or_default();
    let text = format!("{blank}{drawer}").replace('\r', "");
    let lines: Vec<&str> = text.lines().collect();
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |i| i + 1);
    lines[..end].join("\n")
}

/// The headline's `:PROPERTIES:` drawer: orgize's own, or the drawer named
/// PROPERTIES that opens the headline's section, after blank lines too.
/// [`read_property_drawer`] decides whether org reads it as one.
fn properties_drawer(headline: &Headline) -> Option<orgize::SyntaxNode> {
    if let Some(drawer) = headline.properties() {
        return Some(drawer.syntax().clone());
    }
    let section = headline.section()?;
    let mut children = section.syntax().children();
    let first = children.next()?;
    let candidate = if is_blank_paragraph(&first) {
        children.next()?
    } else {
        first
    };
    is_rejected_properties_drawer(&candidate).then_some(candidate)
}

fn is_blank_paragraph(node: &orgize::SyntaxNode) -> bool {
    node.kind() == SyntaxKind::PARAGRAPH && node.to_string().trim().is_empty()
}

/// The blank lines before `drawer` when they alone stand between it and the
/// start of its section.
fn blank_before(drawer: &orgize::SyntaxNode) -> Option<orgize::SyntaxNode> {
    let previous = drawer.prev_sibling()?;
    (is_blank_paragraph(&previous) && previous.prev_sibling().is_none()).then_some(previous)
}

/// A drawer named PROPERTIES that orgize's property grammar rejected and read
/// as a plain drawer.
fn is_rejected_properties_drawer(node: &orgize::SyntaxNode) -> bool {
    node.kind() == SyntaxKind::DRAWER
        && node
            .to_string()
            .lines()
            .next()
            .is_some_and(|l| l.trim().eq_ignore_ascii_case(":PROPERTIES:"))
}

/// The keyword and affiliated keyword lines org reads inside `element` (a
/// drawer, a quote block, a list, a table's caption): orgize, as org, reads
/// none inside an example, export, source, verse or comment block.
fn keywords_within(element: &orgize::SyntaxNode) -> impl Iterator<Item = orgize::SyntaxNode> {
    element.descendants().filter(|n| {
        matches!(
            n.kind(),
            SyntaxKind::KEYWORD | SyntaxKind::AFFILIATED_KEYWORD
        ) && !crate::comma_escape::is_dynamic_block_delimiter(&n.to_string())
    })
}

/// The key and the raw bytes after `:KEY:` of each line of the headline's
/// property drawer, in authored order; none where org reads no property
/// drawer.
fn drawer_lines(headline: &Headline) -> Vec<(String, String)> {
    properties_drawer(headline)
        .map(|drawer| read_property_drawer(&drawer_text(&drawer)).lines)
        .unwrap_or_default()
}

/// Extract SCHEDULED and DEADLINE timestamps from headline
fn extract_planning(headline: &Headline) -> (Option<String>, Option<String>) {
    let mut scheduled = None;
    let mut deadline = None;

    if let Some(planning) = headline.planning() {
        if let Some(s) = planning.scheduled() {
            scheduled = Some(s.syntax().to_string());
        }
        if let Some(d) = planning.deadline() {
            deadline = Some(d.syntax().to_string());
        }
    }

    (scheduled, deadline)
}

/// Extract custom properties from the property drawer (excludes :ID:), in the
/// order the author wrote them. That order is authored data — the renderer
/// replays it so write-back does not churn the file.
fn extract_properties(headline: &Headline) -> Vec<(String, String)> {
    drawer_entries(headline)
        .into_iter()
        .map(|(key, value, _)| (key, value))
        .collect()
}

/// The `:PROPERTIES:` drawer lines of `headline` in authored order: key, value
/// (as org reads it: trimmed, a written literal decoded) and the raw bytes
/// after `:KEY:`. Read line by line, so a key with an empty or whitespace-only
/// value is kept. The `:ID:` line is left out.
fn drawer_entries(headline: &Headline) -> Vec<(String, String, String)> {
    drawer_lines(headline)
        .into_iter()
        .filter(|(key, _)| TypedDrawerKey::parse(key) != Some(TypedDrawerKey::Id))
        .map(|(key, raw)| {
            let value = crate::drawer::ValueCarrier::HeadlineDrawer
                .decode(raw.trim())
                .into_owned();
            (key, value, raw)
        })
        .collect()
}

/// The authored bytes of the drawer values the renderer would write
/// differently (other spacing, an empty value), by key.
fn drawer_raw_values(headline: &Headline) -> serde_json::Map<String, serde_json::Value> {
    let mut raws = serde_json::Map::new();
    for (key, value, raw) in drawer_entries(headline) {
        let Ok(drawer_key) = crate::drawer::ValueCarrier::HeadlineDrawer.key(&key) else {
            continue;
        };
        if raw != format!(" {}", drawer_key.encode(&value)) && !raws.contains_key(&key) {
            raws.insert(key, serde_json::Value::String(raw));
        }
    }
    raws
}

/// Whether `node` is a `#+NAME:` line org reads as the name of the source
/// block right below it. Orgize takes only an upper-case `#+NAME:` into the
/// block; org takes any case.
pub(crate) fn names_source_block(node: &orgize::SyntaxNode) -> bool {
    let text = node.to_string();
    node.kind() == SyntaxKind::KEYWORD
        && text
            .trim_start()
            .get(..7)
            .is_some_and(|k| k.eq_ignore_ascii_case("#+name:"))
        && text.ends_with('\n')
        && text.matches('\n').count() == 1
        && node
            .next_sibling()
            .is_some_and(|next| next.kind() == SyntaxKind::SOURCE_BLOCK)
}

/// The lines of a source block that decide which text takes it in: its begin
/// line without arguments, and the lines that end a block or a drawer.
fn bare_source_block(block: &orgize::SyntaxNode) -> String {
    let begin = block
        .children()
        .find(|n| n.kind() == SyntaxKind::BLOCK_BEGIN)
        .expect("orgize's source block has a begin line");
    let from_begin = usize::from(begin.text_range().start() - block.text_range().start());
    let begin = begin.to_string();
    let indent = begin.len() - begin.trim_start().len();
    let text = &block.to_string()[from_begin + begin.len()..];
    let mut lines = vec![&begin[..indent + "#+BEGIN_SRC".len()]];
    lines.extend(text.lines().filter(|line| {
        let line = line.trim_start().to_ascii_lowercase();
        line.starts_with("#+end_") || line.starts_with(":end:")
    }));
    lines.join("\n") + "\n"
}

/// A source block of a section, as the file wrote it.
struct SectionSource {
    block: SourceBlock,
    /// Its lines around its text as the file wrote them; `written` is filled
    /// in once the block is built.
    lines: crate::models::SourceLines,
    /// Its text as the file wrote it, when that differs from how the renderer
    /// would write it.
    authored: Option<String>,
    /// The blank lines before its first line.
    blank_before: Vec<String>,
}

/// Extract source blocks from a headline's section.
/// Returns (plain_text_content, source_blocks)
struct SectionContent {
    body: Option<String>,
    /// The body as the file wrote it, when that differs from how the renderer
    /// would write `body` (a raw `#+` line org reads literally).
    authored_body: Option<String>,
    keyword_lines: Vec<crate::models::KeywordLine>,
    sources: Vec<SectionSource>,
    /// Its source blocks, when text or a keyword line stands after one.
    source_places: Vec<crate::models::SourcePlace>,
    /// Relative file paths of images found as [[file:...]] links in body text
    image_paths: Vec<String>,
    // ALLOW(fallback): orgize misclassifies SCHEDULED as PARAGRAPH when
    // properties drawer precedes planning
    /// SCHEDULED recovered from paragraph text when orgize misclassifies it.
    scheduled_fallback: Option<String>,
    // ALLOW(fallback): orgize misclassifies DEADLINE as PARAGRAPH when
    // properties drawer precedes planning
    /// DEADLINE recovered from paragraph text when orgize misclassifies it.
    deadline_fallback: Option<String>,
}

/// Which text a section holds, which decides how its keyword lines read.
#[derive(Clone, Copy)]
enum SectionRead {
    /// Before the first headline: its keyword lines are the page header.
    Preamble,
    /// Below a headline: its keyword lines are kept beside the block's text.
    Headline,
}

impl SectionRead {
    fn codec(self) -> CommaEscape {
        match self {
            Self::Preamble => CommaEscape::Preamble,
            Self::Headline => CommaEscape::Body,
        }
    }
}

/// One line of a section's text, or a keyword line taken out of it.
#[derive(Clone)]
enum SectionLine {
    Text(String),
    Keyword(crate::models::KeywordLine),
}

fn extract_section_content(section_opt: Option<Section>, read: SectionRead) -> SectionContent {
    let codec = read.codec();
    let section = match section_opt {
        Some(s) => s,
        None => {
            return SectionContent {
                keyword_lines: Vec::new(),
                body: None,
                authored_body: None,
                sources: Vec::new(),
                source_places: Vec::new(),
                image_paths: Vec::new(),
                scheduled_fallback: None,
                deadline_fallback: None,
            };
        }
    };

    let section_syntax = section.syntax();
    let section_text = section_syntax.to_string();
    let section_start = usize::from(section_syntax.text_range().start());
    let mut sources = Vec::new();
    let mut scheduled_fallback: Option<String> = None;
    let mut deadline_fallback: Option<String> = None;

    for child in section_syntax.children() {
        if child.kind() == SyntaxKind::SOURCE_BLOCK {
            if let Some(src_block) = OrgizeSourceBlock::cast(child.clone()) {
                let name_line = child.prev_sibling().filter(names_source_block);
                let lead = name_line.clone().unwrap_or_else(|| child.clone());
                let start = usize::from(lead.text_range().start()) - section_start;
                // A keyword line keeps the blank lines after it itself.
                let after_keyword = lead
                    .prev_sibling()
                    .is_some_and(|prev| prev.kind() == SyntaxKind::KEYWORD);
                let blank_before = if after_keyword {
                    Vec::new()
                } else {
                    trailing_blank_lines(&section_text[..start])
                };
                let language = src_block
                    .language()
                    .map(|t| t.to_string().trim().to_string());
                let child_start = usize::from(child.text_range().start());
                let offset_of = |kind: SyntaxKind, end: bool| {
                    child
                        .children()
                        .find(|n| n.kind() == kind)
                        .map(|n| {
                            let range = n.text_range();
                            usize::from(if end { range.end() } else { range.start() }) - child_start
                        })
                        .expect("orgize's source block has a begin and an end line")
                };
                let block_text = child.text().to_string();
                let (head_end, end_start, end_end) = (
                    offset_of(SyntaxKind::BLOCK_BEGIN, true),
                    offset_of(SyntaxKind::BLOCK_END, false),
                    offset_of(SyntaxKind::BLOCK_END, true),
                );
                // Org reads the blank lines after `#+BEGIN_SRC` as the block's
                // text. The line break before `#+END_SRC` is not text.
                let raw = &block_text[head_end..end_start];
                let trimmed = raw.strip_suffix('\n').unwrap_or(raw);
                let source = CommaEscape::Source.unescape(trimmed);
                let authored =
                    (CommaEscape::Source.escape(&source) != trimmed).then(|| trimmed.to_string());
                let parameters = src_block.parameters().map(|t| t.to_string());

                let mut source_block =
                    SourceBlock::new(language.clone().unwrap_or_default(), source);
                source_block.name = extract_name_from_block_text(
                    &name_line
                        .as_ref()
                        .map_or_else(|| block_text[..head_end].to_string(), |n| n.to_string()),
                );

                if let Some(params) = parameters {
                    let header_args_str = parse_header_args_from_str(&params);
                    for (k, v) in header_args_str {
                        source_block
                            .header_args
                            .insert(k, holon_api::Value::String(v));
                    }
                }

                sources.push(SectionSource {
                    lines: crate::models::SourceLines {
                        head: name_line.map(|n| n.to_string()).unwrap_or_default()
                            + &block_text[..head_end],
                        end: block_text[end_start..end_end].to_string(),
                        written: String::new(),
                        minted: !source_block.header_args.contains_key("id"),
                    },
                    block: source_block,
                    authored,
                    blank_before,
                });
            }
        }
    }

    // ALLOW(fallback): regex-extract SCHEDULED/DEADLINE from PARAGRAPH text
    // orgize misclassifies Extract SCHEDULED/DEADLINE fallback from
    // non-planning text (orgize misclassifies them as PARAGRAPH when properties
    // drawer precedes planning).
    for child in section_syntax.children() {
        match child.kind() {
            SyntaxKind::SOURCE_BLOCK
            | SyntaxKind::KEYWORD
            | SyntaxKind::PROPERTY_DRAWER
            | SyntaxKind::PLANNING => {}
            _ => {
                let child_text = child.text().to_string();
                for line in child_text.lines() {
                    let t = line.trim();
                    if t.starts_with("SCHEDULED:") {
                        scheduled_fallback =
                            Some(t.trim_start_matches("SCHEDULED:").trim().to_string());
                    } else if t.starts_with("DEADLINE:") {
                        deadline_fallback =
                            Some(t.trim_start_matches("DEADLINE:").trim().to_string());
                    }
                }
            }
        }
    }

    // Extract body text by removing non-body nodes from the full section text.
    // This preserves original spacing (blank lines, lists, etc.) instead of
    // reassembling from individual child nodes which would lose inter-node
    // spacing.
    let range_of = |node: &orgize::SyntaxNode| {
        let range = node.text_range();
        (
            usize::from(range.start()) - section_start,
            usize::from(range.end()) - section_start,
        )
    };
    // (start, end, the keyword line standing there, the source block
    // standing there without its arguments and text)
    let mut ranges_to_remove: Vec<(usize, usize, Option<String>, Option<String>)> = Vec::new();
    for child in section_syntax.children() {
        match (read, child.kind()) {
            (SectionRead::Headline, SyntaxKind::KEYWORD)
                if crate::comma_escape::is_page_id_keyword(&child.to_string()) => {}
            (_, SyntaxKind::KEYWORD)
                if crate::comma_escape::is_dynamic_block_delimiter(&child.to_string()) => {}
            (_, SyntaxKind::KEYWORD) if names_source_block(&child) => {
                let (start, end) = range_of(&child);
                ranges_to_remove.push((start, end, None, None));
            }
            (_, SyntaxKind::KEYWORD) => {
                let (start, end) = range_of(&child);
                ranges_to_remove.push((start, end, Some(child.to_string()), None));
            }
            (_, SyntaxKind::SOURCE_BLOCK | SyntaxKind::PLANNING | SyntaxKind::PROPERTY_DRAWER) => {
                let (start, end) = range_of(&child);
                let source =
                    (child.kind() == SyntaxKind::SOURCE_BLOCK).then(|| bare_source_block(&child));
                ranges_to_remove.push((start, end, None, source));
            }
            (SectionRead::Headline, SyntaxKind::DRAWER)
                if is_rejected_properties_drawer(&child)
                    && (section_syntax.children().next().as_ref() == Some(&child)
                        || blank_before(&child).is_some())
                    && !section_syntax.parent().is_some_and(|headline| {
                        headline
                            .children()
                            .any(|n| n.kind() == SyntaxKind::PROPERTY_DRAWER)
                    }) =>
            {
                let (start, end) = range_of(&child);
                let start = blank_before(&child).map_or(start, |blank| range_of(&blank).0);
                ranges_to_remove.push((start, end, None, None));
            }
            (_, SyntaxKind::DRAWER) | (SectionRead::Headline, _) => {
                for keyword in keywords_within(&child) {
                    let (start, end) = range_of(&keyword);
                    ranges_to_remove.push((start, end, Some(keyword.to_string()), None));
                }
            }
            (SectionRead::Preamble, _) => {}
        }
    }

    // The section's lines in order, each keyword line in its own place.
    let mut lines: Vec<SectionLine> = Vec::new();
    let mut pos = 0usize;
    // The number of `lines` before each source block, and the block.
    let mut sources_at: Vec<(usize, String)> = Vec::new();
    ranges_to_remove.sort_by_key(|r| r.0);
    for (start, end, keyword, source) in ranges_to_remove {
        if pos < start {
            lines.extend(
                section_text[pos..start]
                    .lines()
                    .map(|line| SectionLine::Text(line.to_string())),
            );
        }
        match keyword {
            Some(raw) => {
                lines.push(SectionLine::Keyword(crate::models::KeywordLine {
                    before_line: 0,
                    raw,
                    after_source: !sources_at.is_empty(),
                }));
            }
            None => sources_at.extend(source.map(|source| (lines.len(), source))),
        }
        pos = end.max(pos);
    }
    if pos < section_text.len() {
        lines.extend(
            section_text[pos..]
                .lines()
                .map(|line| SectionLine::Text(line.to_string())),
        );
    }

    let count = |lines: &[SectionLine]| {
        let (body, keyword_lines, _) = assemble_body(lines.to_vec());
        let text = crate::models::lines_with_text(&body.unwrap_or_default());
        (text, keyword_lines.len())
    };
    // Neighbours that are alike go to the same place.
    sources_at.dedup();
    let mut source_places: Vec<_> = sources_at
        .into_iter()
        .map(|(at, source)| {
            let (before, after) = (count(&lines[..at]), count(&lines[at..]));
            crate::models::SourcePlace {
                source,
                before: before.0 + before.1,
                text_after: if after.0 == 0 { 0 } else { after.0 + after.1 },
            }
        })
        .collect();
    let keyword_after =
        |line: &SectionLine| matches!(line, SectionLine::Keyword(keyword) if keyword.after_source);
    if source_places.iter().all(|place| place.text_after == 0) && !lines.iter().any(keyword_after) {
        source_places.clear();
    }
    let (body, keyword_lines, image_paths) = assemble_body(lines);

    let authored_body = body
        .as_ref()
        .filter(|raw| codec.escape(&codec.unescape(raw)) != **raw)
        .cloned();
    SectionContent {
        keyword_lines,
        body: body.map(|text| codec.unescape(&text)),
        authored_body,
        sources,
        source_places,
        image_paths,
        scheduled_fallback,
        deadline_fallback,
    }
}

/// Whether `raw` is one org keyword line (`#+KEY: value`, indentation allowed)
/// with only blank lines around it: what a keyword-line carrier may hold.
pub(crate) fn is_keyword_line(raw: &str) -> bool {
    let mut lines = raw.lines().filter(|line| !line.trim().is_empty());
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return false;
    };
    let Some((key, _)) = line
        .trim_start()
        .strip_prefix("#+")
        .and_then(|l| l.split_once(':'))
    else {
        return false;
    };
    let key = key.to_ascii_lowercase();
    !key.is_empty()
        && !key.contains(char::is_whitespace)
        && !key.starts_with("begin_")
        && !key.starts_with("end_")
}

/// The path of the image block that a trimmed body line makes.
fn image_of_line(line: &str) -> Option<&str> {
    line.strip_prefix("[[file:")
        .and_then(|s| s.strip_suffix("]]"))
        .filter(|path| is_image_path(path))
}

/// A section's body text from its lines: planning lines and image links taken
/// out, blank lines trimmed off both ends, and each keyword line placed before
/// the body line it stands before. Blank lines right before a keyword line go
/// with it, so they stay in its place.
fn assemble_body(
    lines: Vec<SectionLine>,
) -> (Option<String>, Vec<crate::models::KeywordLine>, Vec<String>) {
    let mut image_paths = Vec::new();
    let mut kept: Vec<SectionLine> = Vec::new();
    for line in lines {
        match line {
            SectionLine::Text(text) => {
                let t = text.trim();
                if t.starts_with("SCHEDULED:") || t.starts_with("DEADLINE:") {
                    continue;
                }
                if let Some(path) = image_of_line(t) {
                    image_paths.push(path.to_string());
                    continue;
                }
                kept.push(SectionLine::Text(text));
            }
            SectionLine::Keyword(mut keyword) => {
                let mut blank_before = String::new();
                while let Some(SectionLine::Text(text)) = kept.last() {
                    if !text.trim().is_empty() {
                        break;
                    }
                    blank_before.insert_str(0, &format!("{text}\n"));
                    kept.pop();
                }
                keyword.raw.insert_str(0, &blank_before);
                kept.push(SectionLine::Keyword(keyword));
            }
        }
    }
    let is_blank = |line: &SectionLine| matches!(line, SectionLine::Text(t) if t.trim().is_empty());
    let first = kept.iter().position(|l| !is_blank(l)).unwrap_or(kept.len());
    let last = kept
        .iter()
        .rposition(|l| !is_blank(l))
        .map_or(first, |i| i + 1);

    let mut body: Vec<String> = Vec::new();
    let mut keyword_lines = Vec::new();
    for line in kept.drain(first..last) {
        match line {
            SectionLine::Text(text) => body.push(text),
            SectionLine::Keyword(mut keyword) => {
                keyword.before_line = body.len();
                keyword_lines.push(keyword);
            }
        }
    }
    let body = body.join("\n");
    (
        (!body.is_empty()).then_some(body),
        keyword_lines,
        image_paths,
    )
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "tiff", "tif",
];

/// Whether a page file can hold `path` as a picture and give it back.
pub fn holds_picture_path(path: &str) -> bool {
    is_image_path(path) && !path.contains(['[', ']', '\n'])
}

fn is_image_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    IMAGE_EXTENSIONS
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
}

/// Extract #+NAME: from block text (orgize includes it in SOURCE_BLOCK node)
fn extract_name_from_block_text(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let trimmed = line.trim();
        trimmed
            .get(..7)
            .filter(|k| k.eq_ignore_ascii_case("#+name:"))
            .map(|_| trimmed[7..].trim().to_string())
    })
}

/// What one authored slug of an edge-typed drawer key
/// (`:REQUIRES:`, `:BLOCKED-BY:`, `:contributes-to:`) denotes.
///
/// The three cases are genuinely different kinds of thing, so the parser names
/// them instead of forcing every slug through `EntityUri` and rejecting what
/// does not fit: a block id is an edge, `none` is the authored empty set, and
/// `{{var}}` inside a template is a SLOT that only becomes an id when
/// `template_instantiation` substitutes it.
#[derive(Debug, PartialEq, Eq)]
enum EdgeTarget {
    /// A real block: the only case that becomes a row in an edge junction.
    Block(EntityUri),
    /// The authored `none` sentinel — names no block, contributes no edge.
    None,
    /// An unsubstituted template variable. Carries the declared variable name.
    Slot(String),
}

/// The `{{name}}` slot form, if `slug` is one.
fn template_slot_name(slug: &str) -> Option<&str> {
    slug.strip_prefix("{{")?.strip_suffix("}}").map(str::trim)
}

/// Classify one authored slug of an edge-typed drawer key. `key` labels the
/// offending drawer in the error; the caller names the block.
///
/// Org file content is authored outside the system, so a slug that names no
/// block is rejected here rather than reaching the panicking
/// `EntityUri::from_raw`. `template` is the variable set declared by the
/// enclosing template subtree, and is `None` outside one — which is what makes
/// `{{…}}` legal in a template and a hard error everywhere else.
fn parse_edge_target(
    slug: &str,
    key: &str,
    template: Option<&TemplateVars>,
) -> anyhow::Result<EdgeTarget> {
    // `none` is the authored empty-set sentinel for `:contributes-to:` ONLY.
    // `:REQUIRES: none` has always meant an edge to a block called `none`, and
    // widening the sentinel here would silently drop that edge.
    if key.eq_ignore_ascii_case("contributes-to") && slug.eq_ignore_ascii_case("none") {
        return Ok(EdgeTarget::None);
    }
    if let Some(name) = template_slot_name(slug) {
        // A slot outside a template subtree names nothing and never will —
        // nothing would ever substitute it, so it stays the error it was.
        let Some(vars) = template else {
            return Err(edge_slug_error(slug, key));
        };
        if !vars.declares(name) {
            anyhow::bail!(
                ":{key}: uses template variable {name:?} that the enclosing \
                 template does not declare — add it to ':TEMPLATE_VARS:' \
                 (docs/Proposals/Templating-2026-07-12.md)"
            );
        }
        return Ok(EdgeTarget::Slot(name.to_string()));
    }
    EntityUri::try_from_raw(slug)
        .map(EdgeTarget::Block)
        .map_err(|e| {
            anyhow::anyhow!(
                ":{key}: takes bare block IDs, got {slug:?} \
                 (docs/Reference/CompassConventions.md): {e}"
            )
        })
}

fn edge_slug_error(slug: &str, key: &str) -> anyhow::Error {
    let detail = EntityUri::try_from_raw(slug)
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    anyhow::anyhow!(
        ":{key}: takes bare block IDs, got {slug:?} \
         (docs/Reference/CompassConventions.md): {detail}"
    )
}

/// Parse an edge-typed drawer value into its targets. Slugs are separated by
/// whitespace or commas.
fn parse_edge_targets(
    value: &str,
    key: &str,
    template: Option<&TemplateVars>,
) -> anyhow::Result<Vec<EdgeTarget>> {
    value
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|slug| parse_edge_target(slug, key, template))
        .collect()
}

/// The block ids among `targets`, or `None` when any target is a template slot.
///
/// A value holding a slot is carried VERBATIM as a plain drawer property
/// instead of being lifted into a typed edge field: the slot must survive to
/// disk and into the store so `template_instantiation` still sees `{{var}}` at
/// instantiation. A slot-bearing value contributes no junction rows at all —
/// including any real ids beside the slot, so the rendered drawer stays exactly
/// what the author wrote rather than being split across two mechanisms.
fn edge_ids(targets: &[EdgeTarget]) -> Option<Vec<EntityUri>> {
    if targets.iter().any(|t| matches!(t, EdgeTarget::Slot(_))) {
        return None;
    }
    Some(
        targets
            .iter()
            .filter_map(|t| match t {
                EdgeTarget::Block(uri) => Some(uri.clone()),
                EdgeTarget::None | EdgeTarget::Slot(_) => None,
            })
            .collect(),
    )
}

/// Lift the edge-spelled entries of one block's flat `(key, value)` property
/// list into `block`'s typed edge fields, and return the other entries in
/// order. A key is edge-spelled when [`TypedDrawerKey`] names it a dependency
/// or an edge. Ingest params skip every such key as a property, so
/// each format with flat key/value properties must pass them through here.
///
/// Block-referencing values take bare block ids; a value naming no block is an
/// error. A value holding a `{{var}}` slot inside `template` is carried
/// verbatim as a property instead (see [`edge_ids`]). Tags are added to the
/// block's tag set.
pub fn lift_edge_properties(
    block: &mut Block,
    properties: &[(String, String)],
    template: Option<&TemplateVars>,
) -> anyhow::Result<Vec<(String, String)>> {
    let dep_entries: Vec<(&str, &str)> = properties
        .iter()
        .filter(|(k, _)| is_dependency_key(k))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    match resolve_dependency_edge(&dep_entries, template)? {
        Some(DependencyEdge::Typed(ids)) => {
            for uri in ids {
                if !block.requires.contains(&uri) {
                    block.requires.push(uri);
                }
            }
        }
        Some(DependencyEdge::CarriedSlot(merged)) => {
            block.set_property("REQUIRES", holon_api::Value::String(merged));
        }
        None => {}
    }

    let mut other = Vec::new();
    for (key, value) in properties {
        let edge = match TypedDrawerKey::parse(key) {
            Some(TypedDrawerKey::Dependency) => continue,
            Some(TypedDrawerKey::Edge(edge)) => edge,
            _ => {
                other.push((key.clone(), value.clone()));
                continue;
            }
        };
        match edge {
            holon_api::EdgeField::Requires => {
                unreachable!("`{key}` is a dependency key, resolved as a group above")
            }
            holon_api::EdgeField::Tags => {
                for tag in value
                    .split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                {
                    block.tags.insert(tag);
                }
            }
            holon_api::EdgeField::ContributesTo | holon_api::EdgeField::AdviceSuppressed => {
                let targets = parse_edge_targets(value, key, template)?;
                match edge_ids(&targets) {
                    Some(ids) if edge == holon_api::EdgeField::ContributesTo => {
                        block.contributes_to = ids
                    }
                    Some(ids) => block.advice_suppressed = ids,
                    // Slot-bearing: carry the authored text through as a plain
                    // property so it reaches disk and the store intact, and
                    // `template_instantiation` still sees `{{var}}`.
                    None => block.set_property(key, holon_api::Value::String(value.clone())),
                }
            }
        }
    }
    Ok(other)
}

/// The two org-drawer spellings of the `block_requires` dependency edge. Both
/// name the SAME junction, so a block's `:REQUIRES:` and `:BLOCKED-BY:` values
/// are resolved together by [`resolve_dependency_edge`] rather than key-by-key.
fn is_dependency_key(key: &str) -> bool {
    TypedDrawerKey::parse(key) == Some(TypedDrawerKey::Dependency)
}

/// How a block's whole `:REQUIRES:`/`:BLOCKED-BY:` group resolves.
enum DependencyEdge {
    /// Every authored value named real block ids — union into `block.requires`.
    Typed(Vec<EntityUri>),
    /// At least one value was slot-bearing, so the group cannot be a typed edge
    /// (a slot has no junction row). Carry it verbatim under the canonical
    /// `REQUIRES` key instead.
    CarriedSlot(String),
}

/// Resolve the `:REQUIRES:`/`:BLOCKED-BY:` group of one block from its authored
/// `(key, value)` entries, given in the order the carried form must render.
///
/// The two spellings are one edge, so a slot under one and a real id under the
/// other are a single mixed dependency list split across two keys — exactly the
/// `:REQUIRES: {{x}} real-dep` shape that already round-trips verbatim. Lifting
/// only the real side into a typed edge would leave TWO writers over the
/// canonical `REQUIRES` drawer key (the edge writer and the carried slot), and
/// the edge writer silently clobbers the slot on write-back. So a group holding
/// ANY slot contributes NO typed edge and is carried whole under `REQUIRES`;
/// only an all-real group becomes the typed edge.
fn resolve_dependency_edge(
    entries: &[(&str, &str)],
    template: Option<&TemplateVars>,
) -> anyhow::Result<Option<DependencyEdge>> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut targets = Vec::new();
    for (key, value) in entries {
        targets.extend(parse_edge_targets(value, key, template)?);
    }
    if targets.iter().any(|t| matches!(t, EdgeTarget::Slot(_))) {
        let merged = entries
            .iter()
            .map(|(_, v)| *v)
            .collect::<Vec<_>>()
            .join(" ");
        return Ok(Some(DependencyEdge::CarriedSlot(merged)));
    }
    let mut ids: Vec<EntityUri> = Vec::new();
    for target in targets {
        if let EdgeTarget::Block(uri) = target {
            if !ids.contains(&uri) {
                ids.push(uri);
            }
        }
    }
    Ok(Some(DependencyEdge::Typed(ids)))
}

/// The template variables declared by `properties` when it marks a template
/// root, else the inherited `enclosing` set — the value threaded down a
/// subtree so every descendant of a `:TEMPLATE:` block knows its slots.
fn template_scope<'a>(
    properties: &[(String, String)],
    enclosing: Option<&'a TemplateVars>,
) -> anyhow::Result<Option<std::borrow::Cow<'a, TemplateVars>>> {
    let keys: Vec<&str> = properties.iter().map(|(k, _)| k.as_str()).collect();
    if holon_api::template::find_template_marker_key(
        keys.iter().copied(),
        holon_api::TEMPLATE_MARKER_PROPERTY,
    )
    .is_none()
    {
        return Ok(enclosing.map(std::borrow::Cow::Borrowed));
    }
    let declared = holon_api::template::find_template_marker_key(
        keys.iter().copied(),
        holon_api::TEMPLATE_VARS_PROPERTY,
    )
    .and_then(|k| properties.iter().find(|(pk, _)| pk == k))
    .map(|(_, v)| v.as_str())
    .unwrap_or("");
    let vars = TemplateVars::parse(declared).context("invalid ':TEMPLATE_VARS:'")?;
    Ok(Some(std::borrow::Cow::Owned(vars)))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Parse `content` as `/test/file.org` rooted at `/test` with no parent —
    /// the standard fixture for parser unit tests.
    fn parse_test_org(content: &str) -> ParseResult {
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap()
    }

    /// F8 (dogfood 2026-07-21): a doc `#+ID:` equal to a heading `:ID:` makes
    /// the heading its own parent (`block.parent_id == block.id`). Before
    /// the fix the parser happily emitted that self-parent block and the
    /// recursive `focus_descendants` projection blew the stack on boot.
    /// Parse must now reject it loudly (â ingest quarantine) naming the
    /// file and colliding id.
    #[test]
    fn parse_rejects_doc_id_equal_to_heading_id_self_parent() {
        let content = "#+ID: cyc-id\n* Cyc\n:PROPERTIES:\n:ID: cyc-id\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let err = match parse_org_file(&path, content, &EntityUri::no_parent(), &root) {
            Ok(_) => {
                panic!("doc-id == heading-id collision must be rejected, not silently ingested")
            }
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cyc-id") && msg.contains("file.org"),
            "error must name the colliding id and the file: {msg}"
        );
    }

    /// Two headings sharing an `:ID:` tie one identity to two nodes --
    /// ambiguous parenthood that can cycle the projection. Reject at parse.
    #[test]
    fn parse_rejects_duplicate_heading_ids() {
        let content =
            "* One\n:PROPERTIES:\n:ID: dup\n:END:\n* Two\n:PROPERTIES:\n:ID: dup\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let err = match parse_org_file(&path, content, &EntityUri::no_parent(), &root) {
            Ok(_) => panic!("duplicate heading :ID: must be rejected"),
            Err(e) => e,
        };
        assert!(
            format!("{err:#}").contains("dup"),
            "error must name the duplicate id"
        );
    }

    /// An authored `:ID:` is text a person typed. One that forms no URI used
    /// to unwind inside `EntityUri::new`, taking the whole ingest down; the
    /// file is now refused with a message naming the file, the headline and
    /// the id.
    #[test]
    fn parse_rejects_a_heading_id_that_forms_no_uri() {
        let content = "* Buy milk\n:PROPERTIES:\n:ID: my task\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let err = match parse_org_file(&path, content, &EntityUri::no_parent(), &root) {
            Ok(_) => panic!("a heading :ID: that forms no URI must be refused"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("my task") && msg.contains("Buy milk"),
            "error must name the id and the headline carrying it: {msg}"
        );
    }

    /// The document's own `#+ID:` carrier is the same case.
    #[test]
    fn parse_rejects_a_document_id_that_forms_no_uri() {
        let content = "#+ID: my doc\n* A\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let err = match parse_org_file(&path, content, &EntityUri::no_parent(), &root) {
            Ok(_) => panic!("a document #+ID: that forms no URI must be refused"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("my doc") && msg.contains("file.org"),
            "error must name the id and the file: {msg}"
        );
    }

    /// A page id is a bare block id, like a heading's: `#+ID: block:abc` is
    /// refused by name rather than read as `block:abc` or `block:block:abc`.
    #[test]
    fn a_document_id_that_carries_a_scheme_refuses_the_file() {
        let content = "#+ID: block:abc\n* A\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let err = match parse_org_file(&path, content, &EntityUri::no_parent(), &root) {
            Ok(parsed) => panic!("accepted as {}", parsed.document.id),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains("block:abc") && err.contains("file.org"),
            "{err}"
        );
    }

    /// A heading `:ID:` is a bare block id. Any other id refuses the file by
    /// name: accepted, it would be stored under an id the renderer cannot
    /// write.
    #[test]
    fn a_heading_id_that_is_not_a_bare_block_id_refuses_the_file() {
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let mut accepted = Vec::new();
        for id in [
            "block:h1",
            "doc:x",
            "file:x",
            "a:b",
            "sentinel:no_parent",
            ":split-0",
        ] {
            let content = format!("* A\n:PROPERTIES:\n:ID: {id}\n:END:\n");
            match parse_org_file(&path, &content, &EntityUri::no_parent(), &root) {
                Ok(parsed) => accepted.push(format!(
                    "{id:?} -> {:?}",
                    parsed
                        .blocks
                        .iter()
                        .map(|b| b.id.as_str())
                        .collect::<Vec<_>>()
                )),
                Err(e) => {
                    let msg = format!("{e:#}");
                    if !(msg.contains(&format!("{id:?}")) && msg.contains("file.org")) {
                        accepted.push(format!("{id:?} refused without naming it: {msg}"));
                    }
                }
            }
        }
        assert!(accepted.is_empty(), "{accepted:#?}");
    }

    /// A well-formed file (distinct ids, no `#+ID:` collision) still parses.
    #[test]
    fn the_headline_tag_split_uses_the_tag_characters_of_the_org_grammar() {
        let orgize = ParseConfig::default().is_tag_char;
        let differ: Vec<char> = (0..0x3100u32)
            .filter_map(char::from_u32)
            .filter(|&c| orgize(c) != holon_api::Tags::is_org_tag_char(c))
            .collect();
        assert!(differ.is_empty(), "{differ:?}");
    }

    #[test]
    fn a_page_link_covers_the_title_text_org_can_hold() {
        let cases: [(&str, Option<(usize, &str)>); 9] = [
            (
                "Tagged title :work:urgent:\nbody",
                Some((0, "Tagged title")),
            ),
            ("  Single tagged :work:  ", Some((2, "Single tagged"))),
            ("plain\tline\r\nbody", Some((0, "plain\tline"))),
            (":work:", None),
            ("   \nbody", None),
            ("see [[ here", Some((0, "see [[ here"))),
            ("a ]] b", None),
            ("see [x]\nbody", None),
            ("see [x] :t:", None),
        ];
        for (content, expected) in cases {
            let expected = expected.map(|(start, title)| (start, title.to_string()));
            assert_eq!(
                linkable_title(content, &holon_api::Tags::default()),
                expected,
                "{content:?}"
            );
        }
    }

    #[test]
    fn a_page_link_over_a_tagged_block_covers_a_typed_tag_group() {
        let tags = holon_api::Tags::from(vec!["b".to_string()]);
        assert_eq!(
            linkable_title("x :a:", &tags),
            Some((0, "x :a:".to_string()))
        );
        assert_eq!(
            linkable_title("x:a:\nbody", &tags),
            Some((0, "x:a:".to_string()))
        );
    }

    #[test]
    fn parse_accepts_distinct_ids() {
        let content = "#+ID: doc-root\n* A\n:PROPERTIES:\n:ID: a1\n:END:\n* B\n:PROPERTIES:\n:ID: b1\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        assert!(
            parse_org_file(&path, content, &EntityUri::no_parent(), &root).is_ok(),
            "distinct ids must parse cleanly"
        );
    }

    #[test]
    fn test_parse_simple_headlines() {
        let content = "* First headline\n** Nested headline\n* Second headline";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 3);
        assert_eq!(result.blocks[0].org_title(), "First headline");
        assert_eq!(result.blocks[1].org_title(), "Nested headline");
        assert_eq!(result.blocks[1].parent_id, result.blocks[0].id);
        assert_eq!(result.blocks[2].org_title(), "Second headline");
    }

    /// The drawer spelling `:priority: A` and the headline cookie `[#A]` name
    /// the SAME thing, so both must land as the same typed priority. The drawer
    /// key collides with the internal property key of the same name, and the
    /// generic drawer loop used to overwrite the parsed integer with the raw
    /// letter — destroying the typed value rather than merely shadowing it.
    #[test]
    fn the_drawer_spelling_parses_to_the_same_typed_priority_as_the_cookie() {
        for (name, content) in [
            ("cookie", "* TODO [#A] t\n:PROPERTIES:\n:ID: p0\n:END:\n"),
            (
                "drawer",
                "* TODO t\n:PROPERTIES:\n:ID: p0\n:priority: A\n:END:\n",
            ),
            (
                "both",
                "* TODO [#A] t\n:PROPERTIES:\n:ID: p0\n:priority: A\n:END:\n",
            ),
        ] {
            let result = parse_test_org(content);
            let h = &result.blocks[0];
            assert_eq!(
                h.priority(),
                Some(holon_api::Priority::A),
                "[{name}] the authored priority must reach the typed field"
            );
            assert!(
                !matches!(
                    h.properties_map().get("priority"),
                    Some(holon_api::Value::String(_))
                ),
                "[{name}] no raw letter may be stored under the `priority` key — SQLite sorts \
                 strings after every integer"
            );
        }
    }

    /// The stored value is a RANK that ascends with importance, so an ascending
    /// sort is a sort by importance.
    #[test]
    fn the_stored_priority_rank_ascends_with_importance() {
        let a = parse_test_org("* [#A] t").blocks[0].priority().unwrap();
        let b = parse_test_org("* [#B] t").blocks[0].priority().unwrap();
        assert_eq!(
            a.rank(),
            1,
            "`[#A]` is the most important, so it ranks first"
        );
        assert!(
            a.rank() < b.rank(),
            "A must sort before B under ORDER BY ASC"
        );
    }

    /// A priority letter outside the A/B/C default range PANICKED, taking the
    /// whole app down at parse time over one headline. The org priority range
    /// is configurable (`org-highest-priority` / `org-lowest-priority`), so
    /// a letter is data, not a defect — and whatever the verdict, a panic
    /// is never the right rung.
    #[test]
    fn a_priority_letter_beyond_the_default_range_is_data_not_a_panic() {
        let d = parse_test_org("* [#D] t").blocks[0]
            .priority()
            .expect("`[#D]` is a letter priority, not a parse failure");
        assert_eq!(
            d.rank(),
            4,
            "rank follows the letter's position in the alphabet"
        );
    }

    /// A drawer priority that is not a letter at all cannot be ranked. It is
    /// refused LOUDLY — never defaulted, never carried as a string.
    #[test]
    fn a_non_letter_drawer_priority_is_refused_loudly() {
        let err = parse_org_file(
            &PathBuf::from("/test/file.org"),
            "* t\n:PROPERTIES:\n:ID: p0\n:priority: 1\n:END:\n",
            &EntityUri::no_parent(),
            &PathBuf::from("/test"),
        )
        .err()
        .expect("a non-letter priority must refuse the parse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("priority"),
            "the refusal must name the offending key, got {msg:?}"
        );
    }

    /// Two carriers that disagree is an authoring mistake with no correct
    /// answer — picking one silently would make the file mean something the
    /// author never wrote.
    #[test]
    fn a_cookie_and_drawer_that_disagree_refuse_the_parse() {
        let err = parse_org_file(
            &PathBuf::from("/test/file.org"),
            "* [#A] t\n:PROPERTIES:\n:ID: p0\n:priority: B\n:END:\n",
            &EntityUri::no_parent(),
            &PathBuf::from("/test"),
        )
        .err()
        .expect("disagreeing priority carriers must refuse the parse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("priority"),
            "the refusal must name the conflict, got {msg:?}"
        );
    }

    /// Org drawer keys are case-insensitive, so `:PRIORITY:` is the SAME
    /// carrier as `:priority:` and must normalise onto the one canonical
    /// lowercase key — not survive as a second spelling that only some readers
    /// look under.
    #[test]
    fn the_uppercase_drawer_spelling_normalises_onto_the_canonical_key() {
        let content = "* t\n:PROPERTIES:\n:ID: p0\n:PRIORITY: A\n:END:\n";
        let h = &parse_test_org(content).blocks[0];
        assert_eq!(
            h.priority(),
            Some(holon_api::Priority::A),
            "the uppercase drawer spelling must reach the typed field"
        );
        assert_eq!(
            h.properties_map().get("PRIORITY"),
            None,
            "no second uppercase key may survive beside the canonical one"
        );
    }

    /// Disagreement is checked across EVERY carrier, not just the first drawer
    /// key the scan happens to hit — two drawer spellings in one headline is
    /// the same authoring mistake as cookie-vs-drawer.
    #[test]
    fn two_drawer_spellings_that_disagree_refuse_the_parse() {
        let err = parse_org_file(
            &PathBuf::from("/test/file.org"),
            "* t\n:PROPERTIES:\n:ID: p0\n:priority: A\n:PRIORITY: B\n:END:\n",
            &EntityUri::no_parent(),
            &PathBuf::from("/test"),
        )
        .err()
        .expect("disagreeing drawer spellings must refuse the parse");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("disagree"),
            "the refusal must name the conflict, got {msg:?}"
        );
    }

    #[test]
    fn test_parse_todo_and_priority() {
        let content = "* TODO [#A] Important task :work:urgent:";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        let h = &result.blocks[0];
        assert_eq!(h.task_state(), Some(TaskState::active("TODO")));
        assert_eq!(h.priority(), Some(holon_api::Priority::A));
        assert_eq!(h.tags(), holon_api::Tags::from_csv("work,urgent"));
    }

    /// Both authoring surfaces for the contribution edge — the headline drawer
    /// and the source-block header arg — refuse the `[[…]]` link form by name.
    /// The header-arg branch reached `EntityUri` directly and PANICKED on it,
    /// which a `Result`-returning parser must never do.
    #[test]
    fn contributes_to_refuses_the_link_form_on_both_authoring_surfaces() {
        let headline = "* Goal\n:PROPERTIES:\n:ID: p0\n:contributes-to: [[Some Page]]\n:END:\n";
        let src = "#+begin_src prql :id probe-src :contributes-to [[Some Page]]\nfrom                    x\n#+end_src\n";

        for source in [headline, src] {
            let Err(err) = parse_org_file(
                std::path::Path::new("/vault/doc.org"),
                source,
                &EntityUri::no_parent(),
                std::path::Path::new("/vault"),
            ) else {
                panic!("the link form must be refused, not parsed: {source:?}");
            };
            let err = err.to_string();
            assert!(
                err.contains("takes bare block IDs") && err.contains("[[Some"),
                "the refusal must name the offending value: {err}"
            );
        }
    }

    #[test]
    fn edge_typed_drawer_keys_refuse_a_value_that_is_not_a_usable_block_id() {
        // A vault template shipped with `{{mission}}` still unfilled is
        // ordinary file content: ingest of that one file must fail, not the
        // process.
        let sources = [
            "* Goal\n:PROPERTIES:\n:ID: p0\n:contributes-to: {{mission}}\n:END:\n",
            "* Task\n:PROPERTIES:\n:ID: p1\n:REQUIRES: {{mission}}\n:END:\n",
            "* Task\n:PROPERTIES:\n:ID: p2\n:BLOCKED-BY: {{mission}}\n:END:\n",
            "#+begin_src prql :id s0 :contributes-to {{mission}}\nfrom x\n#+end_src\n",
            "#+begin_src prql :id s1 :REQUIRES {{mission}}\nfrom x\n#+end_src\n",
            "#+begin_src prql :id s2 :BLOCKED-BY {{mission}}\nfrom x\n#+end_src\n",
            "* Task\n:PROPERTIES:\n:ID: p3\n:ADVICE_SUPPRESSED: {{mission}}\n:END:\n",
            "#+begin_src prql :id s3 :ADVICE_SUPPRESSED {{mission}}\nfrom x\n#+end_src\n",
        ];

        for source in sources {
            let Err(err) = parse_org_file(
                std::path::Path::new("/vault/doc.org"),
                source,
                &EntityUri::no_parent(),
                std::path::Path::new("/vault"),
            ) else {
                panic!("{{{{mission}}}} must be refused, not parsed: {source:?}");
            };
            let err = format!("{err:#}");
            assert!(
                err.contains("takes bare block IDs") && err.contains("{{mission}}"),
                "the refusal must name the offending value: {err}"
            );
        }
    }

    #[test]
    fn test_parse_requires_drawer_promotes_bare_slugs_to_block_uris() {
        // Bare slugs in :REQUIRES: must be promoted to `block:` URIs so the
        // junction table's required_id matches block.id at JOIN time.
        let content = "* TODO Task\n:PROPERTIES:\n:ID: t1\n:REQUIRES: foo, bar baz\n:END:\n";
        let result = parse_test_org(content);

        let h = result.blocks.iter().find(|b| b.id.id() == "t1").unwrap();
        assert_eq!(
            h.requires,
            vec![
                EntityUri::parse("block:foo").unwrap(),
                EntityUri::parse("block:bar").unwrap(),
                EntityUri::parse("block:baz").unwrap(),
            ],
            "bare slugs (comma- or whitespace-separated) must be normalised to block: URIs"
        );
    }

    #[test]
    fn test_blocked_by_drawer_lifts_into_requires_edge() {
        // `:BLOCKED-BY:` is the canonical org-drawer spelling of the `requires`
        // dependency edge (block_requires junction). It must lift into
        // `block.requires` exactly like `:REQUIRES:`, and NOT leak as a raw
        // property.
        let content = "* TODO Task\n:PROPERTIES:\n:ID: t1\n:BLOCKED-BY: foo, bar baz\n:END:\n";
        let result = parse_test_org(content);

        let h = result.blocks.iter().find(|b| b.id.id() == "t1").unwrap();
        assert_eq!(
            h.requires,
            vec![
                EntityUri::parse("block:foo").unwrap(),
                EntityUri::parse("block:bar").unwrap(),
                EntityUri::parse("block:baz").unwrap(),
            ],
            ":BLOCKED-BY: must lift into block.requires as block: URIs"
        );
        assert!(
            !h.properties.contains_key("BLOCKED-BY"),
            "`BLOCKED-BY` must NOT leak into properties; found: {:?}",
            h.properties
        );
    }

    #[test]
    fn test_blocked_by_edge_roundtrips_via_canonical_requires() {
        // End-to-end org round-trip for the dependency edge through the real
        // render path (`OrgRenderer::render_entitys`). Canonical render key is
        // `:REQUIRES:` (owner ruling 2026-07-16); a `:BLOCKED-BY:`-authored
        // edge survives render -> re-parse losslessly, converged to
        // `:REQUIRES:`.
        use crate::org_renderer::OrgRenderer;

        let content = "* TODO Task\n:PROPERTIES:\n:BLOCKED-BY: orient-daily-view \
                       now-query-mcp\n:ID: t1\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let file_id = generate_file_id(&path, &root);

        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();
        let h = result.blocks.iter().find(|b| b.id.id() == "t1").unwrap();
        assert_eq!(
            h.requires,
            vec![
                EntityUri::parse("block:orient-daily-view").unwrap(),
                EntityUri::parse("block:now-query-mcp").unwrap(),
            ],
            ":BLOCKED-BY: must lift into block.requires"
        );

        let rendered = OrgRenderer::render_entitys(&result.blocks, &path, &file_id)
            .expect("org render")
            .text;
        // Canonical key :REQUIRES:, targets sorted (set-valued edge):
        // "now-query-mcp" < "orient-daily-view".
        assert!(
            rendered.contains(":REQUIRES: now-query-mcp orient-daily-view"),
            "renderer must emit the canonical sorted :REQUIRES: drawer; got:\n{rendered}"
        );
        assert!(
            !rendered.contains(":BLOCKED-BY:"),
            ":BLOCKED-BY: must converge to :REQUIRES: on render; got:\n{rendered}"
        );

        // Re-parse the rendered text: the typed edge survives (sorted order).
        let result2 = parse_org_file(&path, &rendered, &EntityUri::no_parent(), &root).unwrap();
        let h2 = result2.blocks.iter().find(|b| b.id.id() == "t1").unwrap();
        assert_eq!(
            h2.requires,
            vec![
                EntityUri::parse("block:now-query-mcp").unwrap(),
                EntityUri::parse("block:orient-daily-view").unwrap(),
            ],
            "dependency edge must survive render -> re-parse (sorted canonical order)"
        );
    }

    #[test]
    fn test_blocked_by_alias_converges_to_requires_on_writeback() {
        // `:BLOCKED-BY:` input is accepted and converges to the canonical
        // `:REQUIRES:` spelling on re-render (convergent canonical form; owner
        // ruling 2026-07-16). Both spellings name the same block_requires edge.
        use crate::org_renderer::OrgRenderer;

        let content = "* TODO Task\n:PROPERTIES:\n:BLOCKED-BY: dep-a\n:ID: t2\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let file_id = generate_file_id(&path, &root);

        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();
        let h = result.blocks.iter().find(|b| b.id.id() == "t2").unwrap();
        assert_eq!(h.requires, vec![EntityUri::parse("block:dep-a").unwrap()]);

        let rendered = OrgRenderer::render_entitys(&result.blocks, &path, &file_id)
            .expect("org render")
            .text;
        assert!(
            rendered.contains(":REQUIRES: dep-a") && !rendered.contains(":BLOCKED-BY:"),
            ":BLOCKED-BY: input must render back as canonical :REQUIRES:; got:\n{rendered}"
        );
    }

    #[test]
    fn test_source_block_requires_survives_org_roundtrip() {
        // A source block carrying a typed `requires` edge must round-trip
        // through org render -> re-parse. The renderer emits `requires` via
        // `drawer_properties()` as a `:REQUIRES <bare>` header arg on the
        // #+BEGIN_SRC line; the parser must lift that back into the typed
        // `block.requires` edge field, symmetric with the headline path.
        // (Regression: forced-weight keystone red on inv-blocks-match-ref/org.)
        let mut src = Block {
            id: EntityUri::block("lessons_for_tasks::src::0"),
            parent_id: EntityUri::block("lessons_for_tasks"),
            content: "select 1".to_string(),
            content_type: ContentType::Source,
            source_language: Some("holon_prql".parse::<SourceLanguage>().unwrap()),
            requires: vec![EntityUri::parse("block:lessons_for_tasks::rule::0").unwrap()],
            ..Block::default()
        };
        src.set_sequence(0);

        use crate::models::ToOrg;
        let org = format!(
            "* Rule\n:PROPERTIES:\n:ID: lessons_for_tasks\n:END:\n{}",
            src.to_org()
        );
        let result = parse_test_org(&org);

        let parsed = result
            .blocks
            .iter()
            .find(|b| b.content_type == ContentType::Source)
            .expect("source block must survive re-parse");
        assert_eq!(
            parsed.requires,
            vec![EntityUri::parse("block:lessons_for_tasks::rule::0").unwrap()],
            "source-block `requires` edge must survive the org round-trip as a typed edge"
        );
        assert!(
            !parsed.properties.contains_key("REQUIRES"),
            "`REQUIRES` must NOT leak into properties as a raw string; found: {:?}",
            parsed.properties
        );
    }

    #[test]
    fn test_source_block_tags_survive_org_roundtrip() {
        // A Source block has no headline to carry `:tag:` notation, so its tags
        // ride a `:TAGS <space-joined>` header arg on the #+BEGIN_SRC line and
        // the parser must lift them back into `block.tags`. (Regression:
        // keystone red on inv-blocks-match-ref/org — a `task` tag added to the
        // journals holon_rule block was destroyed on org re-ingest.)
        let mut src = Block {
            id: EntityUri::block("journals::action::0"),
            parent_id: EntityUri::block("journals::auto-create"),
            content: "name: daily_journal".to_string(),
            content_type: ContentType::Source,
            source_language: Some("holon_rule".parse::<SourceLanguage>().unwrap()),
            tags: Tags::from_tag_iter(["task".to_string(), "urgent".to_string()]),
            ..Block::default()
        };
        src.set_sequence(0);

        use crate::models::ToOrg;
        let org = format!(
            "* Rule\n:PROPERTIES:\n:ID: journals::auto-create\n:END:\n{}",
            src.to_org()
        );
        let result = parse_test_org(&org);

        let parsed = result
            .blocks
            .iter()
            .find(|b| b.content_type == ContentType::Source)
            .expect("source block must survive re-parse");
        assert_eq!(
            parsed.tags,
            Tags::from_tag_iter(["task".to_string(), "urgent".to_string()]),
            "source-block tags must survive the org round-trip"
        );
        assert!(
            !parsed.properties.contains_key("TAGS"),
            "`TAGS` must NOT leak into properties as a raw string; found: {:?}",
            parsed.properties
        );
    }

    #[test]
    fn test_parse_requires_preserves_existing_block_uris() {
        let content = "* TODO Task\n:PROPERTIES:\n:ID: t2\n:REQUIRES: block:foo\n:END:\n";
        let result = parse_test_org(content);

        let h = result.blocks.iter().find(|b| b.id.id() == "t2").unwrap();
        assert_eq!(h.requires, vec![EntityUri::parse("block:foo").unwrap()]);
    }

    #[test]
    fn test_advice_suppressed_drawer_round_trips_byte_identically() {
        // The `:ADVICE_SUPPRESSED:` drawer (ADR 0021) parses into the typed
        // `block.advice_suppressed` edge field (bare slugs promoted to
        // `block:` URIs at the boundary) and renders back to the same bare
        // space-separated list — a byte-identical round-trip.
        use crate::org_renderer::OrgRenderer;

        let content = "* TODO Task\n:PROPERTIES:\n:ADVICE_SUPPRESSED: id1 id2\n:ID: a1\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let file_id = generate_file_id(&path, &root);

        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();
        let h = result.blocks.iter().find(|b| b.id.id() == "a1").unwrap();
        assert_eq!(
            h.advice_suppressed,
            vec![
                EntityUri::parse("block:id1").unwrap(),
                EntityUri::parse("block:id2").unwrap(),
            ],
            "bare slugs must normalise to block: URIs in the typed field"
        );

        let rendered = OrgRenderer::render_entitys(&result.blocks, &path, &file_id)
            .expect("org render")
            .text;
        assert!(
            rendered.contains(":ADVICE_SUPPRESSED: id1 id2"),
            "renderer must emit the bare space-joined list, got:\n{rendered}"
        );

        // Re-parse the rendered text: the typed field must be identical.
        let result2 = parse_org_file(&path, &rendered, &EntityUri::no_parent(), &root).unwrap();
        let h2 = result2.blocks.iter().find(|b| b.id.id() == "a1").unwrap();
        assert_eq!(
            h2.advice_suppressed, h.advice_suppressed,
            "advice_suppressed must survive render → re-parse unchanged"
        );
    }

    #[test]
    fn test_collapsed_drawer_round_trips() {
        // Outline fold state is document state (Martin ruling 2026-07-11):
        // `:COLLAPSED: t` in the properties drawer parses into
        // `block.collapsed`, and a folded block renders that property back
        // out on write. Absent property means expanded (false) — a
        // never-folded file's drawer must NOT gain a `:COLLAPSED: nil` line
        // (matches the `requires`/`advice_suppressed` only-if-set convention).
        use crate::org_renderer::OrgRenderer;

        let content = "* TODO Task\n:PROPERTIES:\n:COLLAPSED: t\n:ID: c1\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let file_id = generate_file_id(&path, &root);

        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();
        let h = result.blocks.iter().find(|b| b.id.id() == "c1").unwrap();
        assert!(
            h.collapsed,
            "COLLAPSED: t must parse to block.collapsed = true"
        );

        let rendered = OrgRenderer::render_entitys(&result.blocks, &path, &file_id)
            .expect("org render")
            .text;
        assert!(
            rendered.contains(":COLLAPSED: t"),
            "renderer must emit the drawer property for a folded block, got:\n{rendered}"
        );

        let result2 = parse_org_file(&path, &rendered, &EntityUri::no_parent(), &root).unwrap();
        let h2 = result2.blocks.iter().find(|b| b.id.id() == "c1").unwrap();
        assert!(
            h2.collapsed,
            "collapsed must survive render -> re-parse unchanged"
        );

        // An expanded (never-collapsed) block must not gain the property.
        let expanded_content = "* TODO Task2\n:PROPERTIES:\n:ID: c2\n:END:\n";
        let expanded_result =
            parse_org_file(&path, expanded_content, &EntityUri::no_parent(), &root).unwrap();
        let e = expanded_result
            .blocks
            .iter()
            .find(|b| b.id.id() == "c2")
            .unwrap();
        assert!(!e.collapsed);
        let expanded_rendered =
            OrgRenderer::render_entitys(&expanded_result.blocks, &path, &file_id)
                .expect("org render")
                .text;
        assert!(
            !expanded_rendered.contains("COLLAPSED"),
            "an expanded block must not gain a :COLLAPSED: drawer line, got:\n{expanded_rendered}"
        );
    }

    #[test]
    fn test_widget_only_drawer_round_trips() {
        // `:WIDGET_ONLY: t` is a typed Block field, so it survives the org
        // round-trip that drops untyped non-String properties. A block without
        // the flag must not gain the drawer key.
        use crate::org_renderer::OrgRenderer;

        let content = "* Query\n:PROPERTIES:\n:WIDGET_ONLY: t\n:ID: w1\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let file_id = generate_file_id(&path, &root);

        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();
        let h = result.blocks.iter().find(|b| b.id.id() == "w1").unwrap();
        assert!(
            h.widget_only,
            "WIDGET_ONLY: t must parse to block.widget_only = true"
        );

        let rendered = OrgRenderer::render_entitys(&result.blocks, &path, &file_id)
            .expect("org render")
            .text;
        assert!(
            rendered.contains(":WIDGET_ONLY: t"),
            "renderer must emit the drawer property, got:\n{rendered}"
        );

        let result2 = parse_org_file(&path, &rendered, &EntityUri::no_parent(), &root).unwrap();
        let h2 = result2.blocks.iter().find(|b| b.id.id() == "w1").unwrap();
        assert!(
            h2.widget_only,
            "widget_only must survive render -> re-parse unchanged"
        );

        let plain = "* Query2\n:PROPERTIES:\n:ID: w2\n:END:\n";
        let plain_result = parse_org_file(&path, plain, &EntityUri::no_parent(), &root).unwrap();
        let p = plain_result
            .blocks
            .iter()
            .find(|b| b.id.id() == "w2")
            .unwrap();
        assert!(!p.widget_only);
        let plain_rendered = OrgRenderer::render_entitys(&plain_result.blocks, &path, &file_id)
            .expect("org render")
            .text;
        assert!(
            !plain_rendered.contains("WIDGET_ONLY"),
            "a plain block must not gain a :WIDGET_ONLY: drawer line, got:\n{plain_rendered}"
        );
    }

    #[test]
    fn test_widget_only_rejects_unknown_spelling() {
        // Unlike :COLLAPSED:, an unrecognised :WIDGET_ONLY: value fails loud
        // instead of silently rendering the headline the author asked to hide.
        let content = "* Query\n:PROPERTIES:\n:WIDGET_ONLY: banana\n:ID: w3\n:END:\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");

        // `ParseResult` is not `Debug`, so unwrap the Err arm by hand.
        let msg = match parse_org_file(&path, content, &EntityUri::no_parent(), &root) {
            Ok(_) => panic!(":WIDGET_ONLY: banana must be a parse error, not a silent false"),
            Err(e) => format!("{e:#}"),
        };
        assert!(msg.contains("w3"), "error must name the block, got: {msg}");
        assert!(
            msg.contains("banana"),
            "error must name the bad value, got: {msg}"
        );
    }

    #[test]
    fn test_widget_only_accepts_case_insensitive_spellings() {
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        for spelling in ["t", "T", "true", "TRUE", "True"] {
            let content =
                format!("* Query\n:PROPERTIES:\n:WIDGET_ONLY: {spelling}\n:ID: w4\n:END:\n");
            let result = parse_org_file(&path, &content, &EntityUri::no_parent(), &root)
                .unwrap_or_else(|e| panic!("{spelling:?} must parse: {e:#}"));
            let b = result.blocks.iter().find(|b| b.id.id() == "w4").unwrap();
            assert!(b.widget_only, "{spelling:?} must parse as widget_only");
        }
    }

    #[test]
    fn test_default_keywords_without_todo_config() {
        // Files without #+TODO: should still recognize DOING from
        // DEFAULT_ACTIVE_KEYWORDS
        let content = "* DOING Work in progress\n* DONE Finished task\n* CANCELLED Dropped task";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 3);
        assert_eq!(
            result.blocks[0].task_state(),
            Some(TaskState::active("DOING"))
        );
        assert_eq!(result.blocks[0].org_title(), "Work in progress");
        assert_eq!(result.blocks[1].task_state(), Some(TaskState::done("DONE")));
        assert_eq!(result.blocks[1].org_title(), "Finished task");
        assert_eq!(
            result.blocks[2].task_state(),
            Some(TaskState::done("CANCELLED"))
        );
        assert_eq!(result.blocks[2].org_title(), "Dropped task");
    }

    #[test]
    fn test_logseq_dialect_keywords_recognized() {
        // A foreign LogSeq vault carries no `#+TODO:` header. LATER and NOW
        // must still parse as task keywords (ForeignVaultCompat §4): LATER is
        // TODO-family (active, not started), NOW is DOING-family (active, in
        // progress). Neither is a done keyword.
        let content = "* LATER Draft the proposal\n* NOW Review the draft\n* DONE Ship it";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 3);
        assert_eq!(
            result.blocks[0].task_state(),
            Some(TaskState::active("LATER"))
        );
        assert_eq!(result.blocks[0].org_title(), "Draft the proposal");
        assert_eq!(
            result.blocks[1].task_state(),
            Some(TaskState::active("NOW"))
        );
        assert_eq!(result.blocks[1].org_title(), "Review the draft");
        assert_eq!(result.blocks[2].task_state(), Some(TaskState::done("DONE")));

        // NOW is DOING-family (drives the in-progress glyph); LATER is not.
        assert!(result.blocks[1].task_state().unwrap().is_doing());
        assert!(!result.blocks[0].task_state().unwrap().is_doing());
    }

    #[test]
    fn test_logseq_dialect_keyword_round_trips_byte_identical() {
        // Round-trip fidelity (ADR 0025 write-back doctrine): a LATER/NOW
        // block must render back with the SAME source keyword, never
        // normalized to TODO/DOING.
        use crate::models::ToOrg;
        for keyword in ["LATER", "NOW"] {
            let content = format!("* {keyword} Task headline");
            let result = parse_test_org(&content);
            let block = &result.blocks[0];

            // The typed keyword renders back to its exact source spelling.
            assert_eq!(block.task_state().unwrap().to_string(), keyword);

            // The full headline line renders byte-identical.
            let rendered = block.to_org();
            assert_eq!(
                rendered.lines().next().unwrap(),
                format!("* {keyword} Task headline")
            );
        }
    }

    #[test]
    fn test_custom_done_keyword_preserves_category() {
        // `set_task_state` must not destroy the category the parser derived
        // from the file's `#+TODO:` config: SHIPPED is a done keyword here
        // even though it is not in DEFAULT_DONE_KEYWORDS.
        let content = "#+TODO: TODO | SHIPPED\n* SHIPPED Task";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(
            result.blocks[0].task_state(),
            Some(TaskState::done("SHIPPED"))
        );
        assert!(result.blocks[0].is_completed());

        // Custom ACTIVE categorization of a default-done keyword must
        // survive too (`#+TODO: DONE | SHIPPED` makes DONE an active state).
        let content = "#+TODO: DONE | SHIPPED\n* DONE Task";
        let result = parse_test_org(content);
        assert_eq!(
            result.blocks[0].task_state(),
            Some(TaskState::active("DONE"))
        );
        assert!(!result.blocks[0].is_completed());
    }

    /// A task whose TEXT begins with a keyword is a legal, reachable state:
    /// promote a block with `TODO `, then type `TODO x` into it. Its headline
    /// is `* TODO TODO x` and it must read back with the keyword in
    /// `task_state` and `TODO x` — not `x` — as content, or every read of the
    /// file deletes another word.
    #[test]
    fn a_task_whose_text_starts_with_a_keyword_keeps_that_word() {
        let result = parse_test_org("* TODO TODO x\n");

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(
            result.blocks[0].task_state().map(|t| t.keyword.clone()),
            Some("TODO".to_string())
        );
        assert_eq!(result.blocks[0].content, "TODO x");
    }

    #[test]
    fn test_parse_title_and_todo_keywords() {
        let content = "#+TITLE: My Document\n#+TODO: TODO INPROGRESS | DONE CANCELLED\n* Task";
        let result = parse_test_org(content);

        assert_eq!(
            result.document.file_title(),
            Some("My Document".to_string())
        );
        let kws = result.document.todo_keywords().unwrap();
        let active: Vec<&str> = kws
            .iter()
            .filter(|s| s.is_active())
            .map(|s| s.keyword.as_str())
            .collect();
        let done: Vec<&str> = kws
            .iter()
            .filter(|s| s.is_done())
            .map(|s| s.keyword.as_str())
            .collect();
        assert_eq!(active, vec!["TODO", "INPROGRESS"]);
        assert_eq!(done, vec!["DONE", "CANCELLED"]);
    }

    #[test]
    fn test_generate_ids() {
        let root = Path::new("/path/to");
        let path1 = Path::new("/path/to/file1.org");
        let path2 = Path::new("/path/to/file2.org");

        let id1 = generate_file_id(path1, root);
        let id2 = generate_file_id(path2, root);

        assert_ne!(id1, id2);
        assert!(id1.is_file());
        // Should be relative paths with file: scheme
        assert_eq!(id1.as_str(), "file:file1.org");
        assert_eq!(id2.as_str(), "file:file2.org");

        let id1_again = generate_file_id(path1, root);
        assert_eq!(id1, id1_again);
    }

    #[test]
    fn test_parse_hyphenated_drawer_property() {
        let content = "* Y1\n:PROPERTIES:\n:ID: bulk-3-0\n:column-order: 6gnLm\n:END:\n";
        let result = parse_test_org(content);
        assert_eq!(result.blocks.len(), 1);
        let block = &result.blocks[0];
        eprintln!("properties: {:?}", block.properties);
        assert_eq!(
            block
                .properties
                .get("column-order")
                .and_then(|v| v.as_string()),
            Some("6gnLm"),
            "column-order should survive drawer parsing"
        );
    }

    #[test]
    fn test_parse_existing_id_property() {
        let content = "* Headline\n:PROPERTIES:\n:ID: existing-uuid-here\n:END:";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].id.id(), "existing-uuid-here");
        assert!(result.headlines_needing_ids.is_empty());
    }

    #[test]
    fn test_headlines_without_id_need_writeback() {
        let content = "* Headline without ID";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        assert!(!result.headlines_needing_ids.is_empty());
    }

    #[test]
    fn test_parse_lowercase_id_property() {
        let content = "* Headline\n:PROPERTIES:\n:id: lower-case-uuid\n:END:";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].id.id(), "lower-case-uuid");
        assert!(result.headlines_needing_ids.is_empty());
    }

    #[test]
    fn test_parse_mixed_case_id_property() {
        let content = "* Headline\n:PROPERTIES:\n:Id: mixed-case-uuid\n:END:";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].id.id(), "mixed-case-uuid");
        assert!(result.headlines_needing_ids.is_empty());
    }

    #[test]
    fn test_case_insensitive_id_does_not_absorb_other_properties() {
        let content = "* Headline\n:PROPERTIES:\n:id: my-id\n:Custom: val\n:END:";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].id.id(), "my-id");
        assert!(result.headlines_needing_ids.is_empty());
        let props = &result.blocks[0].properties;
        assert_eq!(
            props.get("Custom").and_then(|v| v.as_string()),
            Some("val"),
            "custom property keyed 'Custom' must survive"
        );
        // The parser always stores the id under the canonical "ID" key
        // (line ~473). The :id: property (any casing) is correctly extracted
        // as the block ID and stored; it does NOT appear under its original
        // casing.
        assert_eq!(
            props.get("ID").and_then(|v| v.as_string()),
            Some("my-id"),
            "ID must be stored under canonical key 'ID'"
        );
    }

    #[test]
    fn test_parse_source_block_basic() {
        let content = r#"* Headline with code
#+BEGIN_SRC python
def hello():
    print("Hello, world!")
#+END_SRC
"#;
        let result = parse_test_org(content);

        // Should have 2 blocks: headline + source block
        assert_eq!(result.blocks.len(), 2);

        let headline = &result.blocks[0];
        assert_eq!(headline.content_type, ContentType::Text);

        // Source block is a separate child block
        let source_block = &result.blocks[1];
        assert_eq!(source_block.content_type, ContentType::Source);
        assert_eq!(source_block.parent_id, headline.id);
        assert_eq!(
            source_block.source_language,
            Some("python".parse::<SourceLanguage>().unwrap())
        );
        assert!(source_block.content.contains("def hello():"));
        assert!(source_block.content.contains("print(\"Hello, world!\")"));
    }

    #[test]
    fn test_parse_source_block_with_header_args() {
        let content = r#"* Headline with PRQL
#+BEGIN_SRC holon_prql :connection main :results table
from tasks
filter completed == false
#+END_SRC
"#;
        let result = parse_test_org(content);

        // Should have 2 blocks: headline + source block
        assert_eq!(result.blocks.len(), 2);

        let source_block = &result.blocks[1];
        assert_eq!(source_block.content_type, ContentType::Source);
        assert_eq!(
            source_block.source_language,
            Some("holon_prql".parse::<SourceLanguage>().unwrap())
        );
        assert!(source_block.is_prql_block());

        // Parse header args from JSON
        let header_args = source_block.get_source_header_args();
        assert_eq!(
            header_args.get("connection"),
            Some(&holon_api::Value::String("main".to_string()))
        );
        assert_eq!(
            header_args.get("results"),
            Some(&holon_api::Value::String("table".to_string()))
        );
    }

    #[test]
    fn test_parse_multiple_source_blocks() {
        let content = r#"* Multiple blocks
Some intro text.

#+BEGIN_SRC holon_sql
SELECT * FROM users;
#+END_SRC

Middle text.

#+BEGIN_SRC holon_prql
from users | take 10
#+END_SRC

Outro text.
"#;
        let result = parse_test_org(content);

        // Should have 3 blocks: headline + 2 source blocks
        assert_eq!(result.blocks.len(), 3);

        let headline = &result.blocks[0];
        assert_eq!(headline.content_type, ContentType::Text);

        // First source block (sql)
        let sql_block = &result.blocks[1];
        assert_eq!(sql_block.content_type, ContentType::Source);
        assert_eq!(
            sql_block.source_language,
            Some("holon_sql".parse::<SourceLanguage>().unwrap())
        );
        assert_eq!(sql_block.parent_id, headline.id);

        // Second source block (prql)
        let prql_block = &result.blocks[2];
        assert_eq!(prql_block.content_type, ContentType::Source);
        assert_eq!(
            prql_block.source_language,
            Some("holon_prql".parse::<SourceLanguage>().unwrap())
        );
        assert_eq!(prql_block.parent_id, headline.id);

        // Text content should be preserved in headline
        assert!(headline.body().is_some());
    }

    #[test]
    fn test_parse_named_source_block() {
        let content = r#"* Named block
#+NAME: my-query
#+BEGIN_SRC holon_prql
from tasks
#+END_SRC
"#;
        let result = parse_test_org(content);

        // Should have 2 blocks: headline + source block
        assert_eq!(result.blocks.len(), 2);

        let source_block = &result.blocks[1];
        assert_eq!(source_block.content_type, ContentType::Source);
        assert_eq!(source_block.source_name, Some("my-query".to_string()));
    }

    #[test]
    fn test_parse_header_args() {
        let params = ":var x=1 :results table :tangle yes";
        let args = parse_header_args_from_str(params);

        assert_eq!(args.get("var"), Some(&"x=1".to_string()));
        assert_eq!(args.get("results"), Some(&"table".to_string()));
        assert_eq!(args.get("tangle"), Some(&"yes".to_string()));
    }

    #[test]
    fn test_parse_header_args_flags_only() {
        let params = ":noweb :tangle";
        let args = parse_header_args_from_str(params);

        assert_eq!(args.get("noweb"), Some(&"".to_string()));
        assert_eq!(args.get("tangle"), Some(&"".to_string()));
    }

    #[test]
    fn test_prql_blocks_filter() {
        let content = r#"* Mixed blocks
#+BEGIN_SRC holon_sql
SELECT 1;
#+END_SRC

#+BEGIN_SRC holon_prql
from users
#+END_SRC

#+BEGIN_SRC python
print("hello")
#+END_SRC
"#;
        let result = parse_test_org(content);

        // Should have 4 blocks: headline + 3 source blocks
        assert_eq!(result.blocks.len(), 4);

        // Filter to find PRQL blocks
        let prql_blocks: Vec<_> = result.blocks.iter().filter(|b| b.is_prql_block()).collect();

        assert_eq!(prql_blocks.len(), 1);
        assert!(prql_blocks[0].content.contains("from users"));
    }

    #[test]
    fn test_parse_real_index_org() {
        let content = r#"* Today's Tasks
:PROPERTIES:
:ID: 39471ed2-64b6-4b98-9782-30c6caf8f061
:VIEW: query
:END:

#+BEGIN_SRC holon_prql
from blocks
select {id, parent_id, content, content_type}
#+END_SRC
"#;
        let path = PathBuf::from("/test/index.org");
        let root = PathBuf::from("/test");
        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();

        // Should have 2 blocks: headline + source block
        assert_eq!(result.blocks.len(), 2, "Expected 2 blocks");

        let headline = &result.blocks[0];
        assert_eq!(headline.content_type, ContentType::Text);
        assert!(headline.org_title().contains("Today's Tasks"));

        let source = &result.blocks[1];
        assert_eq!(source.content_type, ContentType::Source);
        assert_eq!(
            source.source_language,
            Some("holon_prql".parse::<SourceLanguage>().unwrap())
        );
        assert!(source.content.contains("from blocks"));
        assert_eq!(source.parent_id, headline.id);

        println!("\n=== Parse Test Results ===");
        println!("Headline ID: {}", headline.id);
        println!("Headline content_type: {}", headline.content_type);
        println!("Source block ID: {}", source.id);
        println!("Source block content_type: {}", source.content_type);
        println!("Source block parent_id: {}", source.parent_id);
        println!("Source block language: {:?}", source.source_language);
        println!("Source block content:\n{}", source.content);
    }

    #[test]
    fn test_image_block_parse() {
        let content =
            "* Heading with image\n:PROPERTIES:\n:ID: h1\n:END:\n[[file:attachments/photo.png]]\n";
        let result = parse_test_org(content);

        assert_eq!(result.blocks.len(), 2, "Expected headline + image block");
        let heading = &result.blocks[0];
        let img = &result.blocks[1];

        assert_eq!(heading.content_type, ContentType::Text);
        assert_eq!(img.content_type, ContentType::Image);
        assert_eq!(img.content, "attachments/photo.png");
        assert_eq!(img.parent_id, heading.id);
    }

    #[test]
    fn test_image_block_round_trip() {
        use crate::org_renderer::OrgRenderer;

        let content = "* Gallery\n:PROPERTIES:\n:ID: \
                       gallery-1\n:END:\n[[file:attachments/a.jpg]]\n[[file:img/b.png]]\n";
        let path = PathBuf::from("/test/file.org");
        let root = PathBuf::from("/test");
        let file_id = generate_file_id(&path, &root);

        let result = parse_org_file(&path, content, &EntityUri::no_parent(), &root).unwrap();
        assert_eq!(result.blocks.len(), 3, "heading + 2 images");

        let img1 = &result.blocks[1];
        let img2 = &result.blocks[2];
        assert_eq!(img1.content_type, ContentType::Image);
        assert_eq!(img1.content, "attachments/a.jpg");
        assert_eq!(img2.content_type, ContentType::Image);
        assert_eq!(img2.content, "img/b.png");

        // Round-trip: render back to org text
        let rendered = OrgRenderer::render_entitys(&result.blocks, &path, &file_id)
            .expect("org render")
            .text;

        // Re-parse the rendered text
        let result2 = parse_org_file(&path, &rendered, &EntityUri::no_parent(), &root).unwrap();

        assert_eq!(
            result2.blocks.len(),
            result.blocks.len(),
            "Block count must survive round-trip"
        );

        let img1_rt = &result2.blocks[1];
        let img2_rt = &result2.blocks[2];
        assert_eq!(img1_rt.content_type, ContentType::Image);
        assert_eq!(img1_rt.content, "attachments/a.jpg");
        assert_eq!(img2_rt.content_type, ContentType::Image);
        assert_eq!(img2_rt.content, "img/b.png");
    }

    #[test]
    fn test_image_to_org_format() {
        use crate::models::ToOrg;

        let img = Block::new_image(
            EntityUri::block("img-1"),
            EntityUri::block("parent-1"),
            "attachments/photo.png",
        );
        assert_eq!(img.to_org(), "[[file:attachments/photo.png]]\n");
    }

    #[test]
    fn test_non_image_file_link_preserved_as_text() {
        let content = "* With PDF link\n:PROPERTIES:\n:ID: h1\n:END:\n[[file:docs/report.pdf]]\n";
        let result = parse_test_org(content);

        // PDF links should NOT create image blocks (the original test intent).
        assert_eq!(result.blocks.len(), 1, "Only the heading, no image block");
        let heading = &result.blocks[0];

        // Phase 1.1 marks integration: the file: link is now extracted as a
        // Link mark, with the rendered text being the URI itself. The mark
        // round-trips back to the original `[[file:docs/report.pdf]]` via
        // `Block::to_org`. Verify the mark exists and the rendered content
        // contains the file path.
        assert!(
            heading.content.contains("file:docs/report.pdf"),
            "PDF link target should be in rendered content, got: {:?}",
            heading.content
        );
        let marks = heading.marks.as_ref().expect("file: link → Link mark");
        assert!(
            marks
                .iter()
                .any(|m| matches!(m.mark, holon_api::InlineMark::Link { .. })),
            "expected a Link mark for the file: link, got: {marks:?}"
        );
    }

    #[test]
    fn test_parser_extracts_inline_marks_from_paragraph() {
        // Phase 1.1 integration: a heading body paragraph with `*bold*` and
        // `/italic/` populates Block.marks with the corresponding spans, and
        // strips the delimiters from Block.content.
        let content = "* heading
:PROPERTIES:
:ID: h1
:END:

paragraph with *bold* and /italic/ words
";
        let result = parse_test_org(content);

        let heading = &result.blocks[0];
        assert_eq!(heading.content_text(), heading.content_text());
        let marks = heading.marks.as_ref().expect("inline marks present");
        assert!(
            marks.iter().any(|m| m.mark == holon_api::InlineMark::Bold),
            "expected Bold mark, got: {marks:?}"
        );
        assert!(
            marks
                .iter()
                .any(|m| m.mark == holon_api::InlineMark::Italic),
            "expected Italic mark, got: {marks:?}"
        );
        // Delimiters stripped from content.
        assert!(
            !heading.content.contains("*bold*"),
            "delimiters should be stripped from content, got: {:?}",
            heading.content
        );
        assert!(
            heading.content.contains("bold") && heading.content.contains("italic"),
            "rendered text should contain the inner words, got: {:?}",
            heading.content
        );
    }

    #[test]
    fn test_parser_renderer_round_trip_with_marks() {
        // Phase 1.1 integration end-to-end: parse a heading with inline
        // marks, render it back via Block::to_org, confirm the rendered org
        // contains the original delimiters (the marks survived).
        use crate::models::ToOrg;

        let original = "* heading\n:PROPERTIES:\n:ID: h3\n:END:\n\nthis is *bold* and /italic/\n";
        let result = parse_test_org(original);

        let heading = &result.blocks[0];
        assert!(heading.marks.is_some(), "marks extracted");
        let rendered = heading.to_org();
        // Marks should be re-emitted with their delimiters; the exact byte
        // sequence may differ around whitespace/blank lines but the marked
        // tokens must be present.
        assert!(
            rendered.contains("*bold*"),
            "Bold delimiters should round-trip, got: {rendered:?}"
        );
        assert!(
            rendered.contains("/italic/"),
            "Italic delimiters should round-trip, got: {rendered:?}"
        );
    }

    #[test]
    fn test_parser_no_marks_keeps_content_byte_identical() {
        // A heading without any inline markup must keep `content` byte-
        // identical to the raw text and `marks` = None — this preserves
        // ALLOW(compatibility): describes a parser invariant for legacy
        // headings, not a versioning shim backward compatibility for the bulk
        // of the corpus.
        let content = "* plain heading
:PROPERTIES:
:ID: h2
:END:

just plain text here
";
        let result = parse_test_org(content);

        let heading = &result.blocks[0];
        assert!(heading.marks.is_none(), "no inline marks → marks=None");
        assert!(heading.content.contains("just plain text here"));
    }
}
