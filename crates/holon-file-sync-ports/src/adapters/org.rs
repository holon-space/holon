//! The org format behind the port of the core.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;

use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::Rendered;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::link_parser::LinkTargetClassifier;
use holon_file_sync::format::Follows;
use holon_file_sync::format::Format;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::format::Parsed;
use holon_file_sync::record::NewId;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;
use holon_filesystem::VaultPath;
use holon_org_format::DrawerId;
use holon_org_format::OrgRenderer;
use holon_org_format::forget_minted_id;
use holon_org_format::org_props;
use holon_org_format::parse_org_lines;

/// The parser and the renderer take full paths and use only the part below
/// this one.
const VAULT: &str = "/vault";

/// Raise it with each change of what the parser reads or the renderer writes.
const VERSION: &str = "org-1";

/// The pages that Holon ships, each as `render` writes it.
pub type ShippedPages = Arc<RwLock<BTreeMap<PageId, Arc<str>>>>;

#[derive(Default)]
pub struct OrgFormat {
    shipped: ShippedPages,
}

impl OrgFormat {
    pub fn new(shipped: ShippedPages) -> Self {
        Self { shipped }
    }
}

pub(crate) fn is_org(file: &FileKey) -> bool {
    Path::new(file.as_str())
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("org"))
}

/// The title of the page of a file.
pub(super) fn name_of_file(file: &FileKey) -> &str {
    Path::new(file.as_str())
        .file_stem()
        .and_then(|name| name.to_str())
        .expect("a page file has a name before its extension")
}

fn full_path(file: &FileKey) -> PathBuf {
    Path::new(VAULT).join(file.as_str())
}

pub(super) fn reason(error: impl std::fmt::Display) -> Reason {
    Reason(format!("{error:#}"))
}

fn refuse_other(file: &FileKey) -> Result<(), Reason> {
    if is_org(file) {
        Ok(())
    } else {
        Err(Reason(format!("{} is no org file", file.as_str())))
    }
}

/// The block without what tells only its place, its id or the moment of the
/// parse.
pub(super) fn without_position(mut block: Block) -> Block {
    for key in [org_props::LEVEL, org_props::SEQUENCE, "ID"] {
        block.properties.remove(key);
    }
    block.created_at = 0;
    block.updated_at = 0;
    block
}

/// Sorts the header values of a source line by name, when `name` is their
/// property. The parser gives them in an order of chance, and the core compares
/// them as one text.
pub(crate) fn sort_source_values(name: &str, value: &mut Value) {
    if name == "_source_header_args"
        && let Value::String(json) = value
        && let Ok(values) = serde_json::from_str::<BTreeMap<String, Value>>(json)
    {
        *json = serde_json::to_string(&values).expect("values are JSON");
    }
}

/// The name without the blanks at its ends. As it is, when no file could have
/// that name: a person can have such a folder.
fn cut_name(name: &str) -> &str {
    match name.trim() {
        cut if cut.is_empty() || cut.starts_with('.') => name,
        cut => cut,
    }
}

fn short_hash(text: &str) -> String {
    hex::encode(&TextHash::of(text).0[..6])
}

/// The id that a line of the text names, as written.
fn id_of_line(line: &str) -> Option<&str> {
    let line = line.trim();
    // Keeps the offsets.
    let lower = line.to_ascii_lowercase();
    if let Some(key) = ["#+id:", ":id:"].iter().find(|key| lower.starts_with(*key)) {
        return Some(line[key.len()..].trim());
    }
    if !lower.starts_with("#+begin_src") {
        return None;
    }
    let mut words = line.split_whitespace();
    words.find(|word| *word == ":id")?;
    words.next()
}

impl OrgFormat {
    /// The text, and the id that the version before gave to each code block
    /// that has none in it: that version writes each other id into the text. An
    /// image never shows its id, so its place does not tell it.
    pub(crate) fn parse_with_older_ids(
        &self,
        file: &FileKey,
        text: &str,
    ) -> Result<(Parsed, Vec<NewId>), Reason> {
        refuse_other(file)?;
        let read = parse_org_lines(
            &full_path(file),
            text,
            &EntityUri::no_parent(),
            Path::new(VAULT),
            &LinkTargetClassifier::default(),
        )
        .map_err(reason)?;
        let mut page = read.document;
        let page_id = page.id.clone();
        let mut without_id = BTreeSet::new();
        let mut older_ids = Vec::new();
        if page_id.is_file() {
            without_id.insert(page_id.clone());
        }
        // The first line of the page text is its name, which comes from the
        // path. The declared title is the property `title`.
        let name = name_of_file(file);
        let named = match page.content.split_once('\n') {
            Some((_, text)) => format!("{name}\n{text}"),
            None => name.to_string(),
        };
        page.content = planted_faults::fault!(
            "holon-file-sync-ports::page-has-its-declared-title-as-name",
            named,
            page.content
        );
        let tag = short_hash(file.as_str());
        // The last block seen at each depth.
        let mut parents = vec![page_id.clone()];
        let mut last_child: BTreeMap<EntityUri, EntityUri> = BTreeMap::new();
        let mut seconds = BTreeMap::new();
        let mut written = BTreeSet::from([page_id.clone()]);
        let mut blocks = vec![StoredBlock {
            block: without_position(page),
            place: Place {
                parent: EntityUri::no_parent(),
                after: None,
            },
        }];
        for (n, line) in read.lines.into_iter().enumerate() {
            let mut block = line.block;
            if !line.has_id || !written.insert(block.id.clone()) {
                let id = EntityUri::block(&format!("f{tag}-{n}-{}", short_hash(&block.content)));
                let in_text = std::mem::replace(&mut block.id, id.clone());
                if line.has_id {
                    seconds.insert(id, in_text);
                } else {
                    if block.content_type == ContentType::Source {
                        older_ids.push(NewId {
                            place: id.clone(),
                            id: in_text,
                            text: TextHash::of(&block.content),
                        });
                    }
                    without_id.insert(id);
                }
            }
            parents.truncate(line.depth);
            let parent = parents[line.depth - 1].clone();
            parents.push(block.id.clone());
            // It names the id of the parent, which each parse makes anew.
            if block.content_type == ContentType::Source
                && without_id.contains(&block.id)
                && without_id.contains(&parent)
                && parent != page_id
            {
                forget_minted_id(&mut block);
            }
            planted_faults::fault!(
                "holon-file-sync-ports::a-code-block-without-an-id-forgets-its-first-line",
                (),
                if without_id.contains(&block.id) {
                    block.properties.remove(org_props::SOURCE_LINES);
                }
            );
            planted_faults::fault!(
                "holon-file-sync-ports::a-code-block-takes-the-first-line-of-the-one-before",
                (),
                if block.properties.contains_key(org_props::SOURCE_LINES) {
                    let mut before = blocks.iter().rev().map(|b| &b.block.properties);
                    if let Some(lines) = before.find_map(|p| p.get(org_props::SOURCE_LINES)) {
                        block.set_property(org_props::SOURCE_LINES, lines.clone());
                    }
                }
            );
            block.parent_id = parent.clone();
            planted_faults::fault!(
                "holon-file-sync-ports::source-values-in-an-order-of-chance",
                for (name, value) in &mut block.properties {
                    sort_source_values(name, value);
                },
                ()
            );
            let after = last_child.insert(parent.clone(), block.id.clone());
            blocks.push(StoredBlock {
                block: without_position(block),
                place: Place { parent, after },
            });
        }
        let parsed = Parsed {
            page: (!page_id.is_file()).then_some(page_id),
            blocks,
            without_id,
            seconds,
        };
        Ok((parsed, older_ids))
    }
}

impl Format for OrgFormat {
    fn version(&self) -> FormatVersion {
        FormatVersion(VERSION.into())
    }

    fn writes(&self, file: &FileKey) -> bool {
        is_org(file)
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        self.parse_with_older_ids(file, text)
            .map(|(parsed, _)| parsed)
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        refuse_other(file)?;
        let (page, lines) = blocks
            .split_first()
            .ok_or_else(|| Reason("render without a page".into()))?;
        let lines: Vec<Block> = lines.iter().map(|l| l.block.clone()).collect();
        OrgRenderer::render_document(&page.block, &lines, &full_path(file), &page.block.id)
            .map_err(reason)
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        text.lines()
            .filter_map(id_of_line)
            // ALLOW(ok), ALLOW(filter_map_ok): the parser refuses a file with such an id, so no
            // line has it
            .filter_map(|id| DrawerId::parse(id).ok())
            .map(|id| EntityUri::block(id.as_str()))
            .collect()
    }

    fn follows(&self, _: &FileKey, text: &str) -> Follows {
        Follows {
            rows: false,
            images: text.lines().any(|l| l.trim_start().starts_with("[[file:")),
        }
    }

    fn is_layout(&self, property: &str) -> bool {
        org_props::PARSER_CARRIERS.contains(&property)
    }

    fn without_page_id(&self, page: &PageId, property: &str, value: &Value) -> Option<Value> {
        match property {
            // It only tells where the header lines stand.
            org_props::HEADER_PLACES => None,
            org_props::HEADER_LINES => {
                let lines = value.as_string().map(serde_json::from_str::<Vec<String>>);
                // Nobody can say what a damaged value holds.
                let Some(Ok(mut lines)) = lines else {
                    return Some(value.clone());
                };
                lines.retain(|line| {
                    planted_faults::fault!(
                        "holon-file-sync-ports::each-header-line-counts-as-the-page-id",
                        !self.ids_in(line).contains(page),
                        false
                    )
                });
                (!lines.is_empty())
                    .then(|| Value::String(serde_json::to_string(&lines).expect("texts are JSON")))
            }
            _ => Some(value.clone()),
        }
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        let vault = Path::new(VAULT);
        // A person who types a title stops behind a blank.
        let titles: Vec<String> = titles.iter().map(|t| cut_name(t).to_string()).collect();
        let path = VaultPath::page_file_from_name_chain(vault, &titles).map_err(reason)?;
        let path = path.into_path_buf();
        let inside = path
            .strip_prefix(vault)
            .expect("the path is inside the vault")
            .to_str()
            .expect("titles are texts");
        if inside.split('/').any(|part| part.starts_with('.')) {
            return Err(Reason(format!(
                "no listing shows {inside}: a name in it begins with a dot"
            )));
        }
        FileKey::parse(inside).map_err(reason)
    }

    /// A person can put blanks at the ends of a name on the disk, and
    /// `page_file` gives none.
    fn collision_key(&self, file: &FileKey) -> String {
        let path = file.as_str().trim_end();
        let ending = Path::new(path).extension().map_or(0, |end| end.len() + 1);
        let (names, ending) = path.split_at(path.len() - ending);
        let names: Vec<&str> = names.split('/').map(cut_name).collect();
        holon_api::caseless_fold(&format!("{}{ending}", names.join("/")))
    }

    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        let shipped = self.shipped.read().expect("no panic holds it");
        shipped.get(page).cloned()
    }
}
