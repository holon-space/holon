//! What the core needs from a file format and from the text merge. All of it is
//! pure: the same input gives the same result.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::BlockWriteField;
use holon_api::Rendered;
use holon_api::Value;

use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;

/// The version of parser and renderer. Another version reads the same file in
/// another way, so a file at rest is compared again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatVersion(pub String);

/// The page of a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    /// The page id that the text names.
    pub page: Option<PageId>,
    /// The page first, then every line in the order of the file, each with its
    /// place. Properties that only tell the position are left out.
    pub blocks: Vec<StoredBlock>,
    /// The blocks that have no id in the text. Their id in `blocks` is made
    /// from the place in the file and is good for this value only.
    pub without_id: BTreeSet<LineId>,
    /// The lines whose written id stands at an earlier line or is the id of the
    /// page: their id in `blocks`, and the id in the text. None of them is in
    /// `without_id`.
    pub seconds: BTreeMap<LineId, LineId>,
}

/// What follows from the text of a file and is no line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Follows {
    /// The file declares rows of a typed table.
    pub rows: bool,
    pub images: bool,
}

pub trait Format: Send + Sync {
    fn version(&self) -> FormatVersion;

    /// False for a format that Holon only reads.
    fn writes(&self, file: &FileKey) -> bool;

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason>;

    /// The whole text of the file. `blocks` as in [`Parsed`], each with its id.
    /// The losses name each value that the text does not hold.
    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason>;

    /// Each id that stands anywhere in the text, which can be damaged. Can name
    /// an id that is no line.
    fn ids_in(&self, text: &str) -> BTreeSet<LineId>;

    fn follows(&self, file: &FileKey, text: &str) -> Follows;

    /// True for a property that only `parse` writes. Those of one line describe
    /// the form of one text together; none is a value that the user sets.
    fn is_layout(&self, property: &str) -> bool;

    /// Holon only reads this file, and its format makes this id from the path
    /// of the file: no person made the line.
    fn gives_id(&self, _: &FileKey, _: &LineId) -> bool {
        false
    }

    /// What a property of a page says besides the id of the page. `None`:
    /// nothing.
    fn without_page_id(&self, _: &PageId, _: &str, value: &Value) -> Option<Value> {
        Some(value.clone())
    }

    /// The path of the file of a page: the titles of the pages above it from
    /// the top, then its own. `Err` also for a name that begins with a dot: no
    /// listing shows its file.
    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason>;

    /// Two paths that are the same file on some disk have the same key.
    fn collision_key(&self, file: &FileKey) -> String;

    /// The page as Holon ships it. A page that still looks like this has no
    /// file.
    fn shipped(&self, page: &PageId) -> Option<Arc<str>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeEnd {
    Merged(String),
    /// The edits are too large, and nothing was merged.
    TooLarge,
}

pub trait Merge: Send + Sync {
    /// Called only when both sides differ from `base` and from each other.
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd;
}

/// No `.`, `:` or space, and no `+` at the end: a property drawer of an org
/// file and a JSON path can hold the name.
const OUTSIDE: &str = "outside-name-";

/// The name in Holon of a property that a file calls `name`. A name that Holon
/// keeps for itself gets a prefix. A format that is only read calls this; org
/// has its own escape, which its files bring back.
pub fn outside_name(name: &str) -> Cow<'_, str> {
    let free = matches!(
        BlockWriteField::parse(name),
        Ok(BlockWriteField::Property(_))
    ) && !name.starts_with('_')
        && !name.starts_with(OUTSIDE);
    if free {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("{OUTSIDE}{name}"))
    }
}

/// The name in the file of a property that Holon calls `name`: the inverse of
/// [`outside_name`].
pub fn written_name(name: &str) -> &str {
    name.strip_prefix(OUTSIDE).unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use holon_api::BlockWriteField;
    use proptest::prelude::*;

    use super::OUTSIDE;
    use super::outside_name;
    use super::written_name;

    const KEPT: [&str; 22] = [
        "",
        "id",
        "parent_id",
        "sort_key",
        "depth",
        "created_at",
        "updated_at",
        "properties",
        "content",
        "content_type",
        "source_language",
        "source_name",
        "marks",
        "collapsed",
        "widget_only",
        "block_type",
        "tags",
        "task_state",
        "_order_rekeys",
        // ALLOW(routing_payload_key): a name that a person typed in a file
        "_routing_x",
        "_expected_x",
        "_x",
    ];

    /// The way back also proves that two names never get one result.
    fn check(name: &str) {
        let inside = outside_name(name);
        assert_eq!(written_name(&inside), name);
        assert!(
            matches!(
                BlockWriteField::parse(&inside),
                Ok(BlockWriteField::Property(_))
            ),
            "{name:?} becomes {inside:?}, which is no property"
        );
        assert!(!inside.starts_with('_'), "{name:?} becomes {inside:?}");
    }

    #[test]
    fn each_kept_name_comes_back() {
        for name in KEPT {
            for prefixes in 0..=3 {
                let name = format!("{}{name}", OUTSIDE.repeat(prefixes));
                assert_ne!(outside_name(&name), name);
                check(&name);
            }
        }
    }

    #[test]
    fn a_free_name_stays() {
        for name in ["Effort", "due", "my.name", "a b", "é"] {
            assert_eq!(outside_name(name), name);
        }
    }

    proptest! {
        #[test]
        fn each_name_comes_back(
            prefixes in 0..4_usize,
            name in prop_oneof![any::<String>(), "[_a-z.:+ -]{0,12}"],
        ) {
            check(&format!("{}{name}", OUTSIDE.repeat(prefixes)));
        }
    }
}
