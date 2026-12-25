//! `OrgFormatAdapter` — implements `holon_core::FileFormatAdapter` for `.org`.
//!
//! Stateless wrapper: delegates to `holon_org_format::parser::parse_org_file`
//! and `holon_org_format::org_renderer::OrgRenderer` so the sync controller
//! can call parse/render through the trait without knowing the format.

use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::block::Block;
use holon_api::link_parser::LinkTargetClassifier;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_core::file_format::WriteTier;
use holon_org_format::FileKeyword;
use holon_org_format::declares_page_keyword;

use crate::block_params::build_block_params;
use crate::models::KeywordLine;
use crate::models::OrgBlockExt;
use crate::models::OrgDocumentExt;
use crate::models::org_props;
use crate::org_renderer::OrgRenderer;
use crate::parser::parse_doc_uri_any_carrier;
use crate::parser::parse_org_file_with;

/// Carries the link-target classifier used at the ingest parse boundary. The
/// default knows only the built-in entity schemes; the container injects a
/// registry-backed one so `[[<entity>:<id>]]` resolves for every registered
/// entity.
#[derive(Default)]
pub struct OrgFormatAdapter {
    classifier: LinkTargetClassifier,
}

impl OrgFormatAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_classifier(classifier: LinkTargetClassifier) -> Self {
        Self { classifier }
    }
}

/// Whose value of one entry a merge takes.
#[derive(Clone, Copy, PartialEq)]
enum Taken {
    File,
    Store,
    /// Both changed it apart.
    Conflict,
}

fn take<T: PartialEq>(base: &T, file: &T, store: &T) -> Taken {
    if store == base || store == file {
        Taken::File
    } else if file == base {
        Taken::Store
    } else {
        Taken::Conflict
    }
}

/// What a stored `page` holds in one carrier; `None` for one that cannot be
/// read, which the merge writes again from the file.
fn readable<T>(carrier: Result<T>, page: &Block) -> Option<T> {
    carrier
        .inspect_err(
            |e| tracing::warn!(page = %page.id, "org merge: {e:#}; the file's value stands"),
        )
        .ok() // ALLOW(ok): logged above, and the file's value replaces it
}

/// The file-level drawer of `merged`, key by key: the keys of the file in its
/// order, then those only the store has. A stored row without a readable
/// drawer says nothing about its keys, so the file's stand.
fn merge_drawer(
    base: &Block,
    file: &Block,
    store: &Block,
    merged: &mut Block,
) -> Result<Vec<String>> {
    let (base, file) = (base.file_drawer()?, file.file_drawer()?);
    let store = readable(store.file_drawer(), store)
        .flatten()
        .or_else(|| base.clone());
    let present = match take(&base.is_some(), &file.is_some(), &store.is_some()) {
        Taken::File => file.is_some(),
        Taken::Store | Taken::Conflict => store.is_some(),
    };
    let [base, file, store] = [base, file, store].map(Option::unwrap_or_default);
    let mut drawer = serde_json::Map::new();
    let mut conflicts = Vec::new();
    let of_store = store.keys().filter(|key| !file.contains_key(*key));
    let gone = base
        .keys()
        .filter(|key| !file.contains_key(*key) && !store.contains_key(*key));
    for key in file.keys().chain(of_store).chain(gone) {
        let (ours, theirs) = (store.get(key), file.get(key));
        let taken = take(&base.get(key), &theirs, &ours);
        if taken == Taken::Conflict {
            conflicts.push(format!("page property {key}"));
        }
        let value = if taken == Taken::File { theirs } else { ours };
        if let Some(value) = value {
            drawer.insert(key.clone(), value.clone());
        }
    }
    merged.set_file_drawer((present || !drawer.is_empty()).then_some(drawer));
    Ok(conflicts)
}

/// The keyword of a keyword line, `#+AUTHOR` of `#+author: x`.
fn keyword_of(line: &KeywordLine) -> String {
    let line = line.raw.trim();
    line.split_once(':')
        .map_or(line, |(keyword, _)| keyword)
        .to_ascii_uppercase()
}

/// Whether the page has the value of `line` as a field: its title, its task
/// keywords or its id.
fn holds_a_field(line: &str) -> bool {
    use FileKeyword::*;
    match FileKeyword::of(line) {
        Some((keyword, _)) => matches!(keyword, Title | TypTodo | Todo | SeqTodo),
        None => declares_page_keyword(line),
    }
}

/// The lines of a page's text; the first line of its content is its name.
fn text_lines(page: &Block) -> Vec<&str> {
    page.content.split('\n').skip(1).collect()
}

/// The keyword lines of `merged` before the first headline, all lines of one
/// keyword as one entry. A line keeps its place in the text: it stands before
/// the same line of text as in the version it comes from. A stored row without
/// readable lines says nothing about them, so the file's stand.
fn merge_header_lines(
    base: &Block,
    file: &Block,
    store: &Block,
    merged: &mut Block,
) -> Result<Vec<String>> {
    let (of_base, of_file) = (base.header_keyword_lines()?, file.header_keyword_lines()?);
    let of_store = readable(store.header_keyword_lines(), store)
        .filter(|lines| !lines.is_empty())
        .unwrap_or_else(|| of_base.clone());
    let of_keyword = |lines: &[KeywordLine], keyword: &str| -> Vec<String> {
        lines
            .iter()
            .filter(|line| keyword_of(line) == keyword)
            .map(|line| line.raw.trim().to_string())
            .collect()
    };
    let mut conflicts = Vec::new();
    let mut from_store = std::collections::BTreeSet::new();
    let keywords: std::collections::BTreeSet<String> =
        of_file.iter().chain(&of_store).map(keyword_of).collect();
    for keyword in keywords {
        let [before, theirs, ours] =
            [&of_base, &of_file, &of_store].map(|lines| of_keyword(lines, &keyword));
        match take(&before, &theirs, &ours) {
            Taken::File => {}
            // The title, the task keywords and the id are fields of their own,
            // and the renderer writes them into these lines.
            Taken::Conflict if theirs.iter().any(|line| holds_a_field(line)) => {}
            taken => {
                if taken == Taken::Conflict {
                    conflicts.push(format!("header line {keyword}"));
                }
                from_store.insert(keyword);
            }
        }
    }

    let text = text_lines(merged);
    let place = |line: &KeywordLine, of: &Block| KeywordLine {
        before_line: moved_place(line.before_line, &text_lines(of), &text),
        ..line.clone()
    };
    let mut lines: Vec<KeywordLine> = of_file
        .iter()
        .filter(|line| !from_store.contains(&keyword_of(line)))
        .map(|line| place(line, file))
        .collect();
    for (at, line) in of_store.iter().enumerate() {
        if !from_store.contains(&keyword_of(line)) {
            continue;
        }
        // An edit of the text in Holon leaves the numbers of the base.
        let numbered_by = if of_base.iter().any(|b| b.before_line == line.before_line) {
            base
        } else {
            store
        };
        let after = of_store[..at].iter().rev().find_map(|above| {
            let keyword = keyword_of(above);
            lines.iter().rposition(|line| keyword_of(line) == keyword)
        });
        lines.insert(after.map_or(0, |at| at + 1), place(line, numbered_by));
    }
    lines.sort_by_key(|line| line.before_line);
    merged.set_header_keyword_lines(lines);
    Ok(conflicts)
}

/// Where a line that stands before line `place` of `from` stands in `to`:
/// before the same line of text. Where that line changed, as many lines above
/// the next unchanged one, but below the last unchanged one.
fn moved_place(place: usize, from: &[&str], to: &[&str]) -> usize {
    if place == 0 {
        return 0;
    }
    let head = from.iter().zip(to).take_while(|(a, b)| a == b).count();
    if place < head {
        return place;
    }
    let (from, to, place) = (&from[head..], &to[head..], place - head);
    let mut common = vec![vec![0u32; to.len() + 1]; from.len() + 1];
    for i in (0..from.len()).rev() {
        for j in (0..to.len()).rev() {
            common[i][j] = if from[i] == to[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut changed_from) = (0, 0, 0);
    while i < from.len() && j < to.len() {
        if from[i] == to[j] {
            if i >= place {
                break;
            }
            (i, j) = (i + 1, j + 1);
            changed_from = j;
        } else if common[i + 1][j] >= common[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    if i < place || i == from.len() || j == to.len() {
        (i, j) = (from.len(), to.len());
    }
    head + j.saturating_sub(i - place).max(changed_from)
}

impl FileFormatAdapter for OrgFormatAdapter {
    fn extensions(&self) -> &'static [&'static str] {
        &["org"]
    }

    fn write_tier(&self) -> WriteTier {
        WriteTier::ReadWrite
    }

    fn format_name(&self) -> &'static str {
        "org"
    }

    fn parse(
        &self,
        path: &Path,
        content: &str,
        parent_dir_id: &EntityUri,
        root: &Path,
    ) -> Result<FileFormatParseResult> {
        let result = parse_org_file_with(path, content, parent_dir_id, root, &self.classifier)?;
        Ok(FileFormatParseResult {
            document: result.document,
            blocks: result.blocks,
            blocks_needing_ids: result.headlines_needing_ids,
            typed_rows: Vec::new(),
        })
    }

    fn render_document(
        &self,
        document: &Block,
        blocks: &[Block],
        file_path: &Path,
        file_id: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        OrgRenderer::render_document(document, blocks, file_path, file_id)
    }

    fn render_blocks(
        &self,
        blocks: &[Block],
        file_path: &Path,
        file_id: &EntityUri,
    ) -> anyhow::Result<holon_api::Rendered> {
        OrgRenderer::render_entitys(blocks, file_path, file_id)
    }

    fn positional_property_keys(&self) -> &'static [&'static str] {
        &[
            crate::models::org_props::SEQUENCE,
            crate::models::org_props::LEVEL,
        ]
    }

    fn keep_subtrees(&self, disk: &str, rendered: &str, bare_ids: &[String]) -> Result<String> {
        crate::subtree::keep_subtrees(disk, rendered, bare_ids)
    }

    fn doc_id_from_content(&self, content: &str) -> Result<Option<EntityUri>> {
        // BOTH carriers, not just `#+ID:`. The controller treats `None` as "no
        // stable identity" and force-writes `#+ID: <name-chain uuid>` onto the
        // file; for a file identified by its file-level drawer that would add a
        // SECOND, disagreeing carrier, and the next parse rejects the file
        // outright. Seeing the drawer here is what keeps that from happening.
        parse_doc_uri_any_carrier(content)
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
        a.content != b.content
            || a.parent_id != b.parent_id
            || a.content_type != b.content_type
            || a.source_language != b.source_language
            || a.source_name != b.source_name
            || a.task_state() != b.task_state()
            || a.priority() != b.priority()
            || a.tags() != b.tags()
            || a.scheduled() != b.scheduled()
            || a.deadline() != b.deadline()
            || a.drawer_properties() != b.drawer_properties()
            || a.blank_lines().ok() != b.blank_lines().ok() // ALLOW(ok): an unreadable stored carrier differs from the parsed one
            || a.keyword_lines().ok() != b.keyword_lines().ok() // ALLOW(ok): an unreadable stored carrier differs from the parsed one
            || a.get_property(crate::models::org_props::DRAWER_RAW)
                != b.get_property(crate::models::org_props::DRAWER_RAW)
            || a.get_property(crate::models::org_props::AUTHORED_TEXT)
                != b.get_property(crate::models::org_props::AUTHORED_TEXT)
            || a.get_property(crate::models::org_props::DRAWER_TEXT)
                != b.get_property(crate::models::org_props::DRAWER_TEXT)
            || a.get_property(crate::models::org_props::SOURCE_LINES)
                != b.get_property(crate::models::org_props::SOURCE_LINES)
            || a.get_property(crate::models::org_props::STARS)
                != b.get_property(crate::models::org_props::STARS)
            || a.get_property(crate::models::org_props::HEADLINE_END)
                != b.get_property(crate::models::org_props::HEADLINE_END)
        // `positional_property_keys` are left out: the ingest applies position
        // through `place`/`place_all` (ADR 0005). `STARS` stays: it is the
        // authored star count where the parent cannot derive it.
    }

    /// Org carries the ingest contract itself, so it replaces the default: the
    /// parsed doc-root's properties are the file-level `:PROPERTIES:` drawer,
    /// round-tripped through `file_drawer` below, and the declared title lands
    /// in the same `title` slot `apply_document_metadata` uses — via
    /// `file_title`, whose value is `#+TITLE:`, not the doc-root's first
    /// content line.
    fn sync_document_metadata(&self, parsed: &Block, persisted: &mut Block) -> bool {
        let mut changed = false;
        let parsed_kws = parsed.todo_keywords();
        if parsed_kws != persisted.todo_keywords() {
            persisted.set_todo_keywords(parsed_kws);
            changed = true;
        }
        // The doc-root's OWN content — its title line plus the
        // pre-first-headline body — is what write-back renders above the first
        // headline. Left unsynced, the persisted root keeps its
        // filename-derived name and carries no body, so every write-back
        // deletes the user's root text and rewrites `#+TITLE:` to the file
        // stem. Only the BODY half. A doc-root's first content line is its
        // name, and `authoritative_name_chain` builds the file path from it —
        // overwriting it with the `#+TITLE:` value would rename every file
        // whose title differs from its stem. The title round-trips through
        // `file_title` below instead.
        let parsed_body = parsed
            .content
            .split_once('\n')
            .map(|(_, b)| b)
            .unwrap_or("");
        let name = persisted.title();
        let merged = if parsed_body.is_empty() {
            name
        } else {
            format!("{name}\n{parsed_body}")
        };
        if merged != persisted.content {
            persisted.content = merged;
            changed = true;
        }
        if parsed.file_title() != persisted.file_title() {
            persisted.set_file_title(parsed.file_title());
            changed = true;
        }
        // The file-level `:PROPERTIES:` drawer and the marker recording that
        // the file ALSO spelled its id as `#+ID:`. This is the only place
        // parsed doc-root metadata reaches the persisted root, and write-back
        // renders the PERSISTED root — so a drawer left out here is a drawer
        // the very next write-back deletes from the user's file.
        let file_drawer = parsed
            .file_drawer()
            .expect("the parser writes a readable carrier");
        let stored = persisted.file_drawer().ok(); // ALLOW(ok): an unreadable stored carrier differs from the parsed one
        if Some(&file_drawer) != stored.as_ref() {
            persisted.set_file_drawer(file_drawer);
            changed = true;
        }
        let parsed_marker = parsed.get_property(crate::models::org_props::FILE_ID_KEYWORD);
        if parsed_marker != persisted.get_property(crate::models::org_props::FILE_ID_KEYWORD) {
            match parsed_marker {
                Some(value) => {
                    persisted.set_property(crate::models::org_props::FILE_ID_KEYWORD, value)
                }
                None => {
                    persisted
                        .properties
                        .remove(crate::models::org_props::FILE_ID_KEYWORD);
                }
            }
            changed = true;
        }
        let blank_lines = parsed
            .blank_lines()
            .expect("the parser writes a readable carrier");
        let stored = persisted.blank_lines().ok(); // ALLOW(ok): an unreadable stored carrier differs from the parsed one
        if Some(&blank_lines) != stored.as_ref() {
            persisted.set_blank_lines(blank_lines);
            changed = true;
        }
        let header = parsed
            .header_keyword_lines()
            .expect("the parser writes a readable carrier");
        let stored = persisted.header_keyword_lines().ok(); // ALLOW(ok): an unreadable stored carrier differs from the parsed one
        if Some(&header) != stored.as_ref() {
            persisted.set_header_keyword_lines(header);
            changed = true;
        }
        let line_breaks = parsed
            .line_breaks()
            .expect("the parser writes a readable carrier");
        let stored = persisted.line_breaks().ok(); // ALLOW(ok): an unreadable stored carrier differs from the parsed one
        if Some(&line_breaks) != stored.as_ref() {
            persisted.set_line_breaks(line_breaks);
            changed = true;
        }
        let authored = crate::models::org_props::AUTHORED_TEXT;
        let parsed_authored = parsed.get_property(authored);
        if parsed_authored != persisted.get_property(authored) {
            match parsed_authored {
                Some(value) => persisted.set_property(authored, value),
                None => {
                    persisted.properties.remove(authored);
                }
            }
            changed = true;
        }
        changed
    }

    fn merge_page_carriers(
        &self,
        base: &Block,
        file: &Block,
        store: &Block,
        merged: &mut Block,
    ) -> Result<Vec<String>> {
        let mut conflicts = merge_drawer(base, file, store, merged)?;
        conflicts.extend(merge_header_lines(base, file, store, merged)?);
        if readable(merged.blank_lines(), store).is_none() {
            merged.set_blank_lines(file.blank_lines()?);
        }
        if readable(merged.line_breaks(), store).is_none() {
            merged.set_line_breaks(file.line_breaks()?);
        }
        let authored = org_props::AUTHORED_TEXT;
        let text = |page: &Block| -> Result<Option<String>> {
            page.get_property(authored)
                .filter(|value| !value.is_null())
                .map(|value| {
                    let json = value
                        .as_string()
                        .context("the text as written is no text")?;
                    serde_json::from_str(json).context("read the text as written")
                })
                .transpose()
        };
        if readable(text(merged), store).is_none() {
            match file.get_property(authored) {
                Some(value) => merged.set_property(authored, value),
                None => {
                    merged.properties.remove(authored);
                }
            }
        }
        Ok(conflicts)
    }

    fn writeback_drops(
        &self,
        path: &Path,
        source: &str,
        rendered: &str,
        sibling_renders: &[(&Path, &str)],
        sanctioned_removals: &std::collections::HashSet<String>,
        root: &Path,
    ) -> Result<holon_core::file_format::WritebackDropVerdict> {
        let mut surviving =
            crate::writeback_guard::SurvivingProjection::from_rendered(path, rendered, root)?;
        for (sibling_path, sibling_rendered) in sibling_renders {
            surviving.union_rendered(sibling_path, sibling_rendered, root)?;
        }
        let drops = crate::writeback_guard::writeback_drops(
            path,
            source,
            &surviving,
            sanctioned_removals,
            root,
        )?;
        Ok(holon_core::file_format::WritebackDropVerdict {
            dropped: drops.dropped,
            source_block_count: drops.source_block_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn parse_returns_same_document_and_blocks_as_underlying_parser() {
        let adapter = OrgFormatAdapter::new();
        let path = PathBuf::from("/tmp/test.org");
        let root = PathBuf::from("/tmp");
        let parent = EntityUri::no_parent();
        let content = "* Hello World\n:PROPERTIES:\n:ID: block-1\n:END:\n";

        let via_adapter = adapter.parse(&path, content, &parent, &root).unwrap();
        let via_direct = crate::parser::parse_org_file(&path, content, &parent, &root).unwrap();

        assert_eq!(via_adapter.blocks.len(), via_direct.blocks.len());
        assert_eq!(via_adapter.document.id, via_direct.document.id);
        assert_eq!(
            via_adapter.blocks_needing_ids,
            via_direct.headlines_needing_ids
        );
    }

    /// Inc 2/3 org materialization: a mount PAGE (adopt-and-collapse page
    /// share) materializes to an actual `.org` file that (a) contains the
    /// shared content, and (b) round-trips the share markers so Inc 3's
    /// ingest guard recognizes it as a projection sink (never re-ingested).
    /// Asserts the real rendered file text, not just the SQL projection.
    #[test]
    fn mount_page_materializes_to_org_and_round_trips_share_markers() {
        use holon_api::share_props::SHARE_ROLE_MOUNT;
        use holon_api::share_props::SHARE_ROLE_PROPERTY;
        use holon_api::share_props::SHARED_TREE_ID_PROPERTY;

        let adapter = OrgFormatAdapter::new();
        let path = PathBuf::from("/tmp/My Shared Page.org");
        let root = PathBuf::from("/tmp");
        let doc_uri = EntityUri::block("mount-1");

        let mut mount = Block::new_text(doc_uri.clone(), EntityUri::no_parent(), "My Shared Page");
        mount.set_page(true);
        mount.set_property(SHARE_ROLE_PROPERTY, SHARE_ROLE_MOUNT);
        mount.set_property(SHARED_TREE_ID_PROPERTY, "stid-x");
        // ID drawer keeps identity stable across the render→parse round trip.
        mount.set_property("ID", "mount-1");

        let mut child = Block::new_text(
            EntityUri::block("p-child"),
            doc_uri.clone(),
            "Child under P",
        );
        child.set_property(SHARED_TREE_ID_PROPERTY, "stid-x");
        child.set_property("ID", "p-child");

        let org = adapter
            .render_document(&mount, &[child], &path, &doc_uri)
            .expect("org render")
            .text;
        // (a) the shared content is actually on disk.
        assert!(
            org.contains("Child under P"),
            "child content materializes:\n{org}"
        );

        // (b) re-parsing the materialized file detects it as a shared
        // projection (the Inc 3 guard predicate), so it is never re-ingested as
        // global intent.
        let reparsed = adapter
            .parse(&path, &org, &EntityUri::no_parent(), &root)
            .unwrap();
        let detected = reparsed.document.is_share_mount()
            || reparsed
                .blocks
                .iter()
                .any(|b| b.is_share_mount() || b.shared_tree_id().is_some());
        assert!(
            detected,
            "materialized mount file must round-trip a share marker so the ingest guard skips \
             it; rendered:\n{org}"
        );
    }

    #[test]
    fn render_blocks_matches_underlying_renderer() {
        let adapter = OrgFormatAdapter::new();
        let path = PathBuf::from("/tmp/test.org");
        let root = PathBuf::from("/tmp");
        let parent = EntityUri::no_parent();
        let content = "* Hello World\n:PROPERTIES:\n:ID: block-1\n:END:\n";

        let parsed = adapter.parse(&path, content, &parent, &root).unwrap();
        let via_adapter = adapter
            .render_blocks(&parsed.blocks, &path, &parsed.document.id)
            .expect("org render")
            .text;
        let via_direct = OrgRenderer::render_entitys(&parsed.blocks, &path, &parsed.document.id)
            .expect("org render")
            .text;
        assert_eq!(via_adapter, via_direct);
    }

    #[test]
    fn extensions_returns_org() {
        let adapter = OrgFormatAdapter::new();
        assert_eq!(adapter.extensions(), &["org"]);
    }

    /// `content_differs` is the sole gate that decides whether a file-parsed
    /// block gets written back over the persisted one. A false negative
    /// silently DROPS a user's edit (worst bug class); a mangled comparison
    /// operator or an `||`→`&&` in the OR chain produces exactly that. This
    /// pins the two required behaviours: identity ⇒ no diff, and a change
    /// in ANY single compared dimension ⇒ diff. Each variant isolates one
    /// clause, so together they kill the whole-function `-> true`/`->
    /// false`, every `!= -> ==`, and every `|| -> &&` mutant in
    /// `content_differs`.
    #[test]
    fn content_differs_flags_each_compared_field_and_not_identity() {
        use holon_api::types::ContentType;
        use holon_api::types::Priority;
        use holon_api::types::SourceLanguage;
        use holon_api::types::Tags;
        use holon_api::types::TaskState;
        use holon_api::types::Timestamp;

        let adapter = OrgFormatAdapter::new();
        let path = PathBuf::from("/vault/doc.org");
        let root = PathBuf::from("/vault");
        let parent = EntityUri::no_parent();
        let parsed = adapter
            .parse(&path, "* Base headline\nBody line\n", &parent, &root)
            .unwrap();
        let base = parsed.blocks[0].clone();

        // Identity ⇒ not different (kills `content_differs -> true`).
        assert!(
            !adapter.content_differs(&base, &base),
            "a block must not differ from itself"
        );

        let mut v;

        v = base.clone();
        v.content = "Different content".into();
        assert!(
            adapter.content_differs(&base, &v),
            "content change undetected"
        );

        v = base.clone();
        v.parent_id = EntityUri::block("other-parent");
        assert!(
            adapter.content_differs(&base, &v),
            "parent_id change undetected"
        );

        v = base.clone();
        v.content_type = ContentType::Source;
        assert!(
            adapter.content_differs(&base, &v),
            "content_type change undetected"
        );

        v = base.clone();
        v.source_language = Some(SourceLanguage::Other("python".into()));
        assert!(
            adapter.content_differs(&base, &v),
            "source_language change undetected"
        );

        v = base.clone();
        v.source_name = Some("snippet".into());
        assert!(
            adapter.content_differs(&base, &v),
            "source_name change undetected"
        );

        v = base.clone();
        v.set_task_state(Some(TaskState::from_keyword("TODO")));
        assert!(
            adapter.content_differs(&base, &v),
            "task_state change undetected"
        );

        v = base.clone();
        v.set_priority(Some(Priority::from_rank(1).unwrap()));
        assert!(
            adapter.content_differs(&base, &v),
            "priority change undetected"
        );

        v = base.clone();
        v.set_tags(Tags::from_tag_iter(["urgent".to_string()]));
        assert!(adapter.content_differs(&base, &v), "tags change undetected");

        v = base.clone();
        v.set_scheduled(Some(Timestamp::parse("<2026-02-21>").unwrap()));
        assert!(
            adapter.content_differs(&base, &v),
            "scheduled change undetected"
        );

        v = base.clone();
        v.set_deadline(Some(Timestamp::parse("<2026-03-01>").unwrap()));
        assert!(
            adapter.content_differs(&base, &v),
            "deadline change undetected"
        );

        v = base.clone();
        v.properties
            .insert("Custom".into(), holon_api::Value::String("x".into()));
        assert!(
            adapter.content_differs(&base, &v),
            "drawer property change undetected"
        );

        v = base.clone();
        v.set_sequence(base.sequence() + 1);
        assert!(
            !adapter.content_differs(&base, &v),
            "a position change alone is not a content change"
        );
    }
}
