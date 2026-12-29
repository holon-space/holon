//! All file kinds of a vault as one format of the core: org is read and
//! written, each other kind is only read, by its plugin.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::EntityUri;
use holon_api::Rendered;
use holon_api::Value;
use holon_api::block::Block;
use holon_core::FormatRegistry;
use holon_core::file_format::apply_document_metadata;
use holon_file_sync::format::Follows;
use holon_file_sync::format::Format;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::format::Parsed;
use holon_file_sync::format::outside_name;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;

use super::org::OrgFormat;
use super::org::is_org;
use super::org::name_of_file;
use super::org::reason;
use super::org::without_position;

/// A plugin lists the pictures beside a file. No folder is here, so the result
/// comes from the text alone. The rows, which name a picture, are read by
/// [`super::follow::Follow`] at the real path.
const NO_FOLDER: &str = "/holon-parses-without-a-folder";

/// Raise it with each change of what a bundled plugin reads.
const PLUGINS_VERSION: &str = "plugins-1";

type LastTexts = Vec<(String, Result<Parsed, Reason>)>;

pub struct VaultFormat {
    org: OrgFormat,
    formats: Arc<FormatRegistry>,
    /// The last two texts of each file that a plugin read, and what came out,
    /// the newest first.
    last: Mutex<HashMap<FileKey, LastTexts>>,
}

impl VaultFormat {
    pub fn new(org: OrgFormat, formats: Arc<FormatRegistry>) -> Self {
        Self {
            org,
            formats,
            last: Mutex::default(),
        }
    }

    /// The file is gone.
    pub fn forget(&self, file: &FileKey) {
        self.last.lock().unwrap().remove(file);
    }

    /// A plugin is slow, and the core asks for one text many times. At a change
    /// it asks for the old and the new text in turns.
    fn read_once(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        let same = |old: &str| {
            planted_faults::fault!(
                "holon-file-sync-ports::old-plugin-result-for-a-new-text",
                old == text,
                true
            )
        };
        let last = self.last.lock().unwrap();
        let mut texts = last.get(file).into_iter().flatten();
        let known = texts.find(|(old, _)| same(old)).cloned();
        drop(last);
        if let Some((_, result)) = known {
            return result;
        }
        let result = self.read(file, text).map_err(reason);
        let kept =
            planted_faults::fault!("holon-file-sync-ports::plugin-results-are-not-kept", 2, 0);
        let mut last = self.last.lock().unwrap();
        let texts = last.entry(file.clone()).or_default();
        texts.insert(0, (text.to_string(), result.clone()));
        texts.truncate(kept);
        result
    }

    /// The lines have the ids that the plugin makes from the path and the
    /// place in the file. The text names no page.
    fn read(&self, file: &FileKey, text: &str) -> anyhow::Result<Parsed> {
        let root = Path::new(NO_FOLDER);
        let path = root.join(file.as_str());
        let read =
            self.formats
                .require(&path)?
                .parse(&path, text, &EntityUri::no_parent(), root)?;
        let id = read.document.id.clone();
        let mut page = Block::new_text(
            id.clone(),
            EntityUri::no_parent(),
            name_of_file(file).to_string(),
        );
        page.set_page(true);
        // Nobody writes the file, so a header name that Holon keeps for itself
        // needs no way back: its value stands under another name.
        let mut document = read.document;
        document.properties = std::mem::take(&mut document.properties)
            .into_iter()
            .map(|(name, value)| (outside_name(&name).into_owned(), value))
            .collect();
        apply_document_metadata(&document, &mut page);
        let mut blocks = vec![StoredBlock {
            block: without_position(page),
            place: Place {
                parent: EntityUri::no_parent(),
                after: None,
            },
        }];
        let mut after = None;
        for block in read.blocks {
            assert_eq!(block.parent_id, id, "a plugin nests no line");
            let last = after.replace(block.id.clone());
            blocks.push(StoredBlock {
                block: without_position(block),
                place: Place {
                    parent: id.clone(),
                    after: planted_faults::fault!(
                        "holon-file-sync-ports::recipe-steps-have-no-order",
                        last,
                        None
                    ),
                },
            });
        }
        Ok(Parsed {
            page: None,
            blocks,
            without_id: BTreeSet::from([id]),
            seconds: Default::default(),
        })
    }
}

impl Format for VaultFormat {
    fn version(&self) -> FormatVersion {
        FormatVersion(format!("{} {PLUGINS_VERSION}", self.org.version().0))
    }

    fn writes(&self, file: &FileKey) -> bool {
        self.org.writes(file)
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        if is_org(file) {
            self.org.parse(file, text)
        } else {
            self.read_once(file, text)
        }
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        self.org.render(file, blocks)
    }

    /// The text of a file that is only read holds no id.
    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        self.org.ids_in(text)
    }

    fn follows(&self, file: &FileKey, text: &str) -> Follows {
        if is_org(file) {
            self.org.follows(file, text)
        } else {
            Follows {
                rows: true,
                images: false,
            }
        }
    }

    fn is_layout(&self, property: &str) -> bool {
        self.org.is_layout(property)
    }

    fn without_page_id(&self, page: &PageId, property: &str, value: &Value) -> Option<Value> {
        self.org.without_page_id(page, property, value)
    }

    fn gives_id(&self, file: &FileKey, line: &LineId) -> bool {
        let segments = Vec::from_iter(file.as_str().split('/'));
        let path = EntityUri::from_segments::<_, &str>("block", &segments, &[]);
        !self.writes(file) && line.as_str().starts_with(&format!("{path}::"))
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        self.org.page_file(titles)
    }

    fn collision_key(&self, file: &FileKey) -> String {
        self.org.collision_key(file)
    }

    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        self.org.shipped(page)
    }
}
