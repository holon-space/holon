//! Dense org projection: the agent-facing round-trip representation.
//!
//! A dense projection is ordinary org text with ONE difference from the
//! canonical form: a headline's `:PROPERTIES:/:ID:/:END:` scaffolding is
//! compressed to a single trailing token `{#<alias>}` on the headline line,
//! where `<alias>` is a short per-query handle standing in for the block's bare
//! UUID. Bare UUIDs are ~45% of the tokens in a canonical projection, so the
//! alias is the biggest token lever (ruling: Martin, 2026-07-23 — org
//! container, NOT TOON).
//!
//! This is **projection-only**: on-disk org files keep the official drawer
//! syntax unchanged. The alias table is assigned per query and is meaningless
//! outside the projection/patch cycle it was minted for.
//!
//! There is exactly ONE org syntax implementation: [`render_dense`] shares the
//! canonical renderer's tree walk and headline builder (only the identity
//! emission point differs), and [`parse_dense`] reuses
//! [`crate::parse_org_file`] and strips the trailing token at the boundary — it
//! does not re-parse org.

use std::collections::HashMap;
use std::collections::HashSet;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::types::ContentType;
use holon_api::types::TaskState;

use crate::OrgDocumentExt;
use crate::drawer::DrawerId;
use crate::models::HeadlineIdentity;
use crate::models::render_document_header;
use crate::models::render_headline_block;
use crate::org_renderer::OrgRenderer;

/// Base62 alphabet for alias encoding. Delimited by `{#…}`, so any length is
/// unambiguous; shortest-fit keeps the token cheap.
const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// A short per-query handle standing in for a block's bare UUID in a dense
/// projection. Base62, projection-only, never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Alias(String);

impl Alias {
    /// Parse a handle from projection text. Rejects anything that is not a
    /// non-empty base62 string — fail loud at the boundary (Parse, Don't
    /// Validate) rather than silently accept a malformed token.
    pub fn parse(raw: &str) -> Result<Alias> {
        if raw.is_empty() {
            bail!("dense alias is empty");
        }
        if !raw.bytes().all(|b| BASE62.contains(&b)) {
            bail!("dense alias {raw:?} contains non-base62 characters");
        }
        Ok(Alias(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Alias {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Encode a zero-based index as a minimal base62 string (`0`, `1`, …, `z`,
/// `10`, …). Deterministic and collision-free per index.
fn encode_base62(mut n: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(BASE62[n % 62]);
        n /= 62;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("base62 alphabet is ASCII")
}

/// Bidirectional block-id ⇄ alias table for ONE projection/patch cycle.
///
/// Aliases are assigned deterministically by projection order (first block →
/// `0`, …), so the same block set always yields the same handles. The table is
/// captured at projection time and re-supplied to the patch step to resolve
/// edited handles back to block ids.
#[derive(Debug, Clone, Default)]
pub struct AliasTable {
    to_id: HashMap<Alias, EntityUri>,
    to_alias: HashMap<String, Alias>,
}

impl AliasTable {
    /// Assign minimal base62 aliases to `ids` in iteration order. Duplicate ids
    /// reuse their first alias.
    pub fn assign<I: IntoIterator<Item = EntityUri>>(ids: I) -> AliasTable {
        let mut table = AliasTable::default();
        for id in ids {
            if table.to_alias.contains_key(id.as_str()) {
                continue;
            }
            let alias = Alias(encode_base62(table.to_alias.len()));
            table.to_id.insert(alias.clone(), id.clone());
            table.to_alias.insert(id.as_str().to_string(), alias);
        }
        table
    }

    /// Reconstruct a table from explicit (alias, id) pairs (e.g. rehydrating a
    /// persisted projection handle). Fails loud on a duplicate alias.
    pub fn from_pairs<I: IntoIterator<Item = (Alias, EntityUri)>>(pairs: I) -> Result<AliasTable> {
        let mut table = AliasTable::default();
        for (alias, id) in pairs {
            if table.to_id.contains_key(&alias) {
                bail!("duplicate alias {alias} while rebuilding alias table");
            }
            table
                .to_alias
                .insert(id.as_str().to_string(), alias.clone());
            table.to_id.insert(alias, id);
        }
        Ok(table)
    }

    pub fn alias_of(&self, id: &EntityUri) -> Option<&Alias> {
        self.to_alias.get(id.as_str())
    }

    pub fn id_of(&self, alias: &Alias) -> Option<&EntityUri> {
        self.to_id.get(alias)
    }

    pub fn len(&self) -> usize {
        self.to_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.to_id.is_empty()
    }

    /// Iterate (alias, id) pairs — for persisting a projection handle.
    pub fn pairs(&self) -> impl Iterator<Item = (&Alias, &EntityUri)> {
        self.to_id.iter()
    }
}

/// Render a single headline block in dense token form. Source/Image blocks keep
/// their canonical form (the token compression targets headline `:ID:`
/// drawers). Fails loud if the block is missing from `alias_table` — a
/// projected block MUST have an alias.
pub(crate) fn to_org_dense(
    block: &Block,
    alias_table: &AliasTable,
    gap_ids: &HashSet<String>,
) -> String {
    if matches!(block.content_type, ContentType::Source | ContentType::Image) {
        return crate::models::ToOrg::to_org(block);
    }
    let alias = alias_table.alias_of(&block.id).unwrap_or_else(|| {
        panic!(
            "dense render: block {} has no alias in the projection table — every projected block \
             must be aliased",
            block.id.as_str()
        )
    });
    let gap = gap_ids.contains(block.id.as_str());
    // A projection for reading, not a file: a key it cannot show is logged by
    // the renderer and reaches no disk.
    render_headline_block(
        block,
        HeadlineIdentity::DenseToken {
            alias: alias.as_str(),
            gap,
        },
        &mut Vec::new(),
    )
}

/// Render a projected block forest as a dense org document: header
/// (`#+TITLE`/`#+TODO`) + headlines, with `:ID:` drawers compressed to trailing
/// `{#alias}` tokens.
///
/// `blocks` arrive in authoritative tree order (parent before children),
/// exactly as [`OrgRenderer::render_entitys`] expects. `alias_table` must cover
/// every headline block in `blocks`. `gap_ids` are block ids to flag with the
/// elided-ancestor marker (`{#alias^}`) — blocks rendered under a parent that
/// is not their true parent.
pub fn render_dense(
    doc_block: &Block,
    blocks: &[Block],
    file_id: &EntityUri,
    alias_table: &AliasTable,
    gap_ids: &HashSet<String>,
) -> anyhow::Result<String> {
    let mut result = render_document_header(doc_block, &mut Vec::new())?;
    if !result.is_empty() && !result.ends_with('\n') {
        result.push('\n');
    }
    result.push_str(&OrgRenderer::render_entitys_dense(
        blocks,
        file_id,
        alias_table,
        gap_ids,
    ));
    while matches!(
        result.chars().last(),
        Some('\n') | Some(' ') | Some('\t') | Some('\r')
    ) {
        result.pop();
    }
    result.push('\n');
    Ok(result)
}

/// One block in a parsed dense projection.
#[derive(Debug, Clone)]
pub struct DenseBlock {
    /// The parsed block, with the trailing `{#alias}` token stripped from its
    /// title. Its `id`/`parent_id` are parser-minted placeholders (dense text
    /// carries no real ids) — identity comes from [`Self::alias`].
    pub block: Block,
    /// The `{#alias}` handle, or `None` for a NEW block (no token present).
    pub alias: Option<Alias>,
    /// Whether the token carried the elided-ancestor gap marker (`{#alias^}`).
    /// Display-only: a patch treats it as noise — its presence/absence carries
    /// no semantic weight (moves are detected by relative position, not this).
    pub gap: bool,
    /// Parser-minted placeholder id for THIS row — used to reconstruct the
    /// parent→child tree among parsed rows (including NEW blocks).
    pub parse_id: EntityUri,
    /// Placeholder id of the parent row, or `None` when this row's parent is
    /// the projection anchor (a projection root), not another parsed row.
    pub parent_parse_id: Option<EntityUri>,
    /// The row's `:PROPERTIES:` lines other than `:ID:`, as
    /// [`crate::ParseResult::headline_drawers`] reads them.
    pub drawer: Vec<(String, String)>,
    /// The id of the row's `:ID:` line, when it has one.
    pub authored_id: Option<DrawerId>,
    /// The drawer lines' key order as the parser read it.
    pub drawer_order: ParsedCarrier,
    /// The keyword lines of the row's text as the parser read them.
    pub keyword_lines: ParsedCarrier,
}

/// A parser carrier of a row, as the org parser read it from dense text: an
/// agent's edit writes it with the row's fields. Only [`parse_dense`] makes
/// one, and only for [`ParsedCarrier::KEYS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCarrier {
    key: &'static str,
    /// `None` when the row's text gives none.
    value: Option<String>,
}

impl ParsedCarrier {
    pub const KEYS: [&'static str; 2] = [
        crate::models::org_props::DRAWER_ORDER,
        crate::models::org_props::KEYWORD_LINES,
    ];

    fn read(block: &Block, key: &'static str) -> Result<Self> {
        let value = block
            .get_property(key)
            .map(|v| {
                v.as_string()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow!("the drawer key `{key}` holds {v:?}, not a string"))
            })
            .transpose()?;
        Ok(Self { key, value })
    }

    pub fn key(&self) -> &'static str {
        self.key
    }

    pub fn value(&self) -> Option<&str> {
        self.value.as_deref()
    }
}

/// The parser carriers a store holds for a row; a new row holds none.
#[derive(Debug, Clone, Default)]
pub struct KeptCarriers(Vec<(&'static str, holon_api::Value)>);

impl KeptCarriers {
    pub fn of(stored: &Block) -> Self {
        Self(
            crate::models::org_props::PARSER_CARRIERS
                .iter()
                .filter_map(|key| stored.get_property(key).map(|value| (*key, value)))
                .collect(),
        )
    }
}

impl DenseBlock {
    /// This row's block as stored ([`Self::as_stored`]), rendered by
    /// [`render_dense`] under the text's `#+TODO:` keywords and parsed back.
    pub fn rendered_back(
        &self,
        todo_keywords: Option<&[TaskState]>,
        kept: &KeptCarriers,
        written: &[ParsedCarrier],
    ) -> Result<DenseBlock> {
        let text = self.rendered(todo_keywords, kept, written)?;
        let mut rows = parse_dense(&text)?.blocks;
        if rows.is_empty() {
            bail!("org reads this row, rendered, back as no row:\n{text}");
        }
        Ok(rows.swap_remove(0))
    }

    /// The lines of [`Self::rendered_back`]'s text, in the form [`row_lines`]
    /// gives.
    pub fn rendered_lines(
        &self,
        todo_keywords: Option<&[TaskState]>,
        kept: &KeptCarriers,
        written: &[ParsedCarrier],
    ) -> Result<Vec<String>> {
        row_lines(&self.rendered(todo_keywords, kept, written)?)
    }

    /// The keyword lines org reads for this row, as stored, from its org file.
    pub fn file_keyword_lines(
        &self,
        kept: &KeptCarriers,
        written: &[ParsedCarrier],
    ) -> Result<Vec<crate::models::KeywordLine>> {
        let file_id = EntityUri::block("dense-row-anchor");
        let path = std::path::Path::new("dense_row.org");
        let block = self.as_stored(&file_id, kept, written);
        let text = OrgRenderer::render_entitys(std::slice::from_ref(&block), path, &file_id)?.text;
        let parsed = crate::parse_org_file(path, &text, &file_id, std::path::Path::new(""))?;
        let back = parsed
            .blocks
            .iter()
            .find(|b| b.id == block.id)
            .ok_or_else(|| anyhow!("org reads this row, rendered, back without its id:\n{text}"))?;
        Ok(crate::models::OrgBlockExt::keyword_lines(back)?)
    }

    /// The block a store holds for this row: its parser carriers replaced by
    /// `kept`, then `written` applied.
    fn as_stored(
        &self,
        file_id: &EntityUri,
        kept: &KeptCarriers,
        written: &[ParsedCarrier],
    ) -> Block {
        let mut block = self.block.clone();
        block.parent_id = file_id.clone();
        block
            .properties
            .retain(|key, _| !crate::models::org_props::PARSER_CARRIERS.contains(&key.as_str()));
        for (key, value) in &kept.0 {
            block.set_property(*key, value.clone());
        }
        for carrier in written {
            match carrier.value() {
                Some(value) => block.set_property(carrier.key(), value.to_string()),
                None => {
                    block.properties.remove(carrier.key());
                }
            }
        }
        block
    }

    fn rendered(
        &self,
        todo_keywords: Option<&[TaskState]>,
        kept: &KeptCarriers,
        written: &[ParsedCarrier],
    ) -> Result<String> {
        let file_id = EntityUri::block("dense-row-anchor");
        let block = self.as_stored(&file_id, kept, written);
        let alias = self
            .alias
            .clone()
            .unwrap_or_else(|| Alias(encode_base62(0)));
        let table = AliasTable::from_pairs([(alias, block.id.clone())])?;
        let mut doc = Block::new_text(
            file_id.clone(),
            EntityUri::block("dense-projection-anchor"),
            "Row".to_string(),
        );
        doc.set_page(true);
        doc.set_todo_keywords(todo_keywords.map(<[TaskState]>::to_vec));
        render_dense(&doc, &[block], &file_id, &table, &HashSet::new())
    }
}

/// Each row of a dense text as it spells it, from its headline line to the
/// next one.
pub fn dense_rows(text: &str) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    for line in text.lines() {
        match rows.last_mut() {
            Some(row) if !crate::comma_escape::is_headline(line) => {
                row.push('\n');
                row.push_str(line);
            }
            _ if crate::comma_escape::is_headline(line) => rows.push(line.to_string()),
            _ => {}
        }
    }
    rows
}

/// The `{#alias}` token ending the headline of `row` before its tag group,
/// if it has one.
pub fn row_alias(row: &str) -> Result<Option<Alias>> {
    let headline = row.lines().next().unwrap_or_default();
    title_alias(headline.trim_start_matches('*'))
}

/// The `{#alias}` token ending `title`, a headline's text after its stars,
/// before or after its tag group.
fn title_alias(title: &str) -> Result<Option<Alias>> {
    let (untagged, _) = crate::parser::split_headline_tags(title);
    Ok(split_trailing_token(&untagged)?.1.map(|(alias, _)| alias))
}

/// The words of the first row of `text`, line by line, as the row spells
/// them: the headline without its stars and `{#alias}` token, then every line
/// up to the next headline. Whitespace and the order of the tag group are not
/// compared (runs collapse, blank lines drop, tags sort and repeat once), nor
/// are an `:ID:` drawer line and a drawer left empty, which name the row rather
/// than hold its text.
pub fn row_lines(text: &str) -> Result<Vec<String>> {
    let mut lines = text
        .lines()
        .skip_while(|line| !crate::comma_escape::is_headline(line));
    let Some(headline) = lines.next() else {
        bail!("no row in {text:?}");
    };
    let (title, _) = split_trailing_token(headline.trim_start_matches('*'))?;
    let words = |line: &str| line.split_whitespace().collect::<Vec<_>>().join(" ");
    let (title, mut tags) = crate::parser::split_headline_tags(&title);
    tags.sort();
    tags.dedup();
    let mut row = vec![if tags.is_empty() {
        words(&title)
    } else {
        format!("{} :{}:", words(&title), tags.join(":"))
    }];
    for line in lines.take_while(|line| !crate::comma_escape::is_headline(line)) {
        let line = words(line);
        let id_line = line
            .get(..4)
            .is_some_and(|key| key.eq_ignore_ascii_case(":ID:"));
        if line.is_empty() || id_line {
            continue;
        }
        if line.eq_ignore_ascii_case(":END:")
            && row
                .last()
                .is_some_and(|last| last.eq_ignore_ascii_case(":PROPERTIES:"))
        {
            row.pop();
            continue;
        }
        row.push(line);
    }
    Ok(row)
}

/// Result of parsing a dense projection back into typed blocks.
#[derive(Debug, Clone)]
pub struct DenseParse {
    /// Blocks in document order.
    pub blocks: Vec<DenseBlock>,
    /// The keywords the text's `#+TODO:` lines declare, `None` when it has
    /// none (org's defaults apply).
    pub todo_keywords: Option<Vec<TaskState>>,
}

/// Split a trailing `{#<alias>}` or `{#<alias>^}` token off a headline title's
/// first line. Returns `(clean_title_first_line, Some((alias, gap)))` when
/// present, else `(unchanged, None)`. `gap` is the trailing `^` elided-ancestor
/// marker. Only a token that is the very last non-space run and matches the
/// grammar is treated as a token.
fn split_trailing_token(first_line: &str) -> Result<(String, Option<(Alias, bool)>)> {
    let trimmed = first_line.trim_end();
    let Some(open) = trimmed.rfind("{#") else {
        return Ok((first_line.to_string(), None));
    };
    if !trimmed.ends_with('}') {
        return Ok((first_line.to_string(), None));
    }
    let mut inner = &trimmed[open + 2..trimmed.len() - 1];
    let gap = inner.ends_with('^');
    if gap {
        inner = &inner[..inner.len() - 1];
    }
    // Guard against a false positive where `{#…}` is not a clean token (empty
    // or a non-base62 char) — leave the title untouched.
    if inner.is_empty() || !inner.bytes().all(|b| BASE62.contains(&b)) {
        return Ok((first_line.to_string(), None));
    }
    let alias = Alias::parse(inner)?;
    let clean = trimmed[..open].trim_end().to_string();
    Ok((clean, Some((alias, gap))))
}

/// `marks` of a text from which the `cut` characters after its first `kept`
/// were removed. A span over removed characters shrinks by them; one that held
/// only removed characters is gone.
fn marks_after_cut(
    marks: Vec<holon_api::MarkSpan>,
    kept: usize,
    cut: usize,
) -> Vec<holon_api::MarkSpan> {
    let at = |offset: usize| offset - offset.saturating_sub(kept).min(cut);
    marks
        .into_iter()
        .filter_map(|mut span| {
            (span.start, span.end) = (at(span.start), at(span.end));
            (span.start < span.end).then_some(span)
        })
        .collect()
}

/// A headline the org parser refused, named by its row: `row {#alias}`, or
/// `new row "title"` for a row with no alias.
fn refused_by_row(e: anyhow::Error) -> anyhow::Error {
    let refused = match e.downcast::<crate::parser::HeadlineRefused>() {
        Ok(refused) => refused,
        Err(e) => return e,
    };
    let label = match title_alias(&refused.title) {
        Ok(Some(alias)) => format!("row {{#{alias}}}"),
        Ok(None) => format!(
            "new row {:?}",
            crate::parser::split_headline_tags(&refused.title).0
        ),
        Err(e) => return e.context(refused),
    };
    anyhow::anyhow!("{label}: {:#}", refused.cause)
}

/// Parse a dense projection back into typed blocks, reusing the canonical org
/// parser. The trailing `{#alias}` token is stripped from each headline at the
/// boundary and recorded as [`DenseBlock::alias`]. Fails loud on malformed
/// input (no `.ok()` swallowing).
pub fn parse_dense(text: &str) -> Result<DenseParse> {
    parse_dense_with(
        text,
        &holon_api::link_parser::LinkTargetClassifier::default(),
    )
}

/// [`parse_dense`] against a specific link classifier.
///
/// `dense_patch` is a WRITE boundary for agent-authored text, so it must use
/// the registry-backed classifier the org and UI boundaries use — with the
/// default, every `[[<entity>:<id>]]` an agent writes degrades to an
/// unknown-scheme link and its `block_links` row is silently lost.
pub fn parse_dense_with(
    text: &str,
    classifier: &holon_api::link_parser::LinkTargetClassifier,
) -> Result<DenseParse> {
    let path = std::path::Path::new("dense_projection.org");
    let root = std::path::Path::new("");
    let parent_dir_id = EntityUri::block("dense-projection-anchor");
    let parsed = crate::parse_org_file_with(path, text, &parent_dir_id, root, classifier)
        .map_err(refused_by_row)?;
    let doc_id = parsed.document.id.clone();
    let todo_keywords = parsed.document.todo_keywords();
    let mut drawers = parsed.headline_drawers;
    let minted: HashSet<String> = parsed.headlines_needing_ids.into_iter().collect();

    let mut blocks = Vec::with_capacity(parsed.blocks.len());
    for mut block in parsed.blocks {
        let parse_id = block.id.clone();
        let parent_parse_id = if block.parent_id == doc_id {
            None
        } else {
            Some(block.parent_id.clone())
        };

        // Strip the trailing token from the title's first line, preserving any
        // body lines. Source/Image blocks never carry a token.
        let (alias, gap) = {
            let content = block.content.clone();
            let mut lines = content.lines();
            let first = lines.next().unwrap_or("");
            let (clean_first, token) = split_trailing_token(first)?;
            if token.is_some() {
                // The renderer writes the tag group BEFORE the token, so the
                // org parser saw it mid-line and kept it as title text.
                let (clean_first, tags) = crate::parser::split_headline_tags(&clean_first);
                for tag in tags {
                    block.tags.insert(tag);
                }
                let rest: Vec<&str> = lines.collect();
                if let Some(marks) = block.marks.take() {
                    let kept = clean_first.chars().count();
                    let cut = first.chars().count() - kept;
                    block.marks = Some(marks_after_cut(marks, kept, cut));
                }
                block.content = if rest.is_empty() {
                    clean_first
                } else {
                    format!("{}\n{}", clean_first, rest.join("\n"))
                };
            }
            match token {
                Some((alias, gap)) => (Some(alias), gap),
                None => (None, false),
            }
        };

        let named = |e: anyhow::Error| match &alias {
            Some(alias) => anyhow!("row {{#{alias}}}: {e:#}"),
            None => anyhow!(
                "new row {:?}: {e:#}",
                crate::models::OrgBlockExt::org_title(&block)
            ),
        };
        let authored_id = (block.content_type == ContentType::Text
            && !minted.contains(block.id.id()))
        .then(|| {
            DrawerId::parse(block.id.id()).map_err(|e| {
                anyhow!(
                    "the row id {:?} cannot be carried by org: {e}",
                    block.id.id()
                )
            })
        })
        .transpose()
        .map_err(named)?;
        let drawer_order =
            ParsedCarrier::read(&block, crate::models::org_props::DRAWER_ORDER).map_err(named)?;
        let keyword_lines =
            ParsedCarrier::read(&block, crate::models::org_props::KEYWORD_LINES).map_err(named)?;
        blocks.push(DenseBlock {
            drawer: drawers.remove(&block.id).unwrap_or_default(),
            authored_id,
            drawer_order,
            keyword_lines,
            block,
            alias,
            gap,
            parse_id,
            parent_parse_id,
        });
    }

    Ok(DenseParse {
        blocks,
        todo_keywords,
    })
}
