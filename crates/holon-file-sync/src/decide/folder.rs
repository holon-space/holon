//! A path is a chain of titles: the file `a/b.org` has the page b below the
//! page a.

use std::collections::BTreeMap;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_api::Rendered;
use holon_api::Value;
use holon_api::block::Block;

use super::Act;
use super::Facts;
use super::Plan;
use super::StorePage;
use super::store_page;
use super::words::TITLE;
use crate::format::Format;
use crate::lines;
use crate::record::FileRecord;
use crate::record::LineNote;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;
use crate::store_port::PageBelow;
use crate::store_port::PageView;
use crate::store_port::Place;
use crate::store_port::StoreChange;
use crate::store_port::StoreDoc;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::PageId;
use crate::types::Reason;

/// Where a new page of a folder comes.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderPage {
    pub place: Place,
    /// The pages that are missing on the way, from the top.
    pub creates: Vec<StoredBlock>,
    /// The folder that the page above gives by its file or its titles.
    pub folder: String,
    /// The pages that stand only for the folder that the page leaves, the
    /// deepest first, each with the pages below it. The last one can have more
    /// than the one that leaves: then it stays, and a job that takes another
    /// one away at the same time must see this one leave.
    pub left: Vec<(Vec<StoredBlock>, Vec<PageBelow>)>,
}

/// The folder of a path; empty for the one of the vault.
pub(crate) fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

pub(crate) fn without_ending(file: &FileKey) -> &str {
    let path = file.as_str();
    let name = path.len() - path.rsplit('/').next().expect("a path has a name").len();
    path[name..]
        .rfind('.')
        .map_or(path, |dot| &path[..name + dot])
}

/// `folder` is `other` or lies in it.
pub(crate) fn is_inside(folder: &str, other: &str) -> bool {
    let rest = folder.strip_prefix(other);
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub(crate) fn joined(folder: &str, name: &str) -> String {
    match folder {
        "" => name.to_string(),
        folder => format!("{folder}/{name}"),
    }
}

pub(crate) fn same_folder(format: &dyn Format, one: &str, other: &str) -> bool {
    let key = |folder| {
        let file = FileKey::parse(&joined(folder, "x")).expect("a name in a folder");
        format.collision_key(&file)
    };
    one == other || key(one) == key(other)
}

/// The file of the title x/n goes into a folder x, which is no page.
pub(super) fn with_title(format: &dyn Format, folder: &str, title: &str) -> Option<String> {
    // ALLOW(ok): a title that gives no file name gives no folder
    let file = format.page_file(&[title]).ok()?;
    Some(folder_of(&joined(folder, file.as_str())).to_string())
}

/// `folder` as the one that the pages above give, or as [`with_title`]. `None`:
/// a file of this title does not belong there.
pub(super) fn right_folder(
    format: &dyn Format,
    above: &str,
    title: &str,
    folder: &str,
) -> Option<String> {
    if same_folder(format, above, folder) {
        return Some(above.to_string());
    }
    planted_faults::fault!(
        "holon-file-sync::the-folder-in-a-title-is-one-of-a-person",
        with_title(format, above, title).filter(|own| same_folder(format, own, folder)),
        None
    )
}

/// The path of the file that the page of this folder has.
pub(crate) fn file_of_folder(format: &dyn Format, folder: &str) -> FileKey {
    let file = format
        .page_file(&["x"])
        .expect("a plain title gives a name");
    let ending = &file.as_str()[without_ending(&file).len()..];
    FileKey::parse(&format!("{folder}{ending}")).expect("the name of a folder is one of a file")
}

/// The folder for the files of the pages below the last page of `above`. It
/// follows the file of that page, so a page does not move before the page above
/// it. `None`: a title gives no name.
#[expect(
    clippy::manual_try_fold,
    reason = "a page with a file starts the path anew, also below a page without a name"
)]
pub(crate) fn folder_below(
    format: &dyn Format,
    above: &[Block],
    homes: &BTreeMap<PageId, Arc<FileRecord>>,
) -> Option<String> {
    let pages = above.iter().filter(|block| block.is_page());
    pages.fold(Some(String::new()), |folder, page| {
        match homes.get(&page.id).filter(|r| !r.only_refused()) {
            Some(record) => Some(without_ending(&record.file).to_string()),
            None => {
                // ALLOW(ok): `path_of_page` meets the same title and refuses it
                // with the reason
                let file = format.page_file(&[&page.title()]).ok()?;
                Some(joined(&folder?, without_ending(&file)))
            }
        }
    })
}

/// The path of a page without a file.
pub(crate) fn path_of_page(
    format: &dyn Format,
    folder: Option<&str>,
    above: &[Block],
    blocks: &[StoredBlock],
) -> Result<FileKey, Reason> {
    let title = blocks[0].block.title();
    let Some(folder) = folder else {
        let titles: Vec<String> = (above.iter().filter(|b| b.is_page()))
            .map(|b| b.title())
            .chain([title])
            .collect();
        return format.page_file(&titles.iter().map(String::as_str).collect::<Vec<_>>());
    };
    let file = format.page_file(&[&title])?;
    FileKey::parse(&joined(folder, file.as_str())).map_err(|e| Reason(e.to_string()))
}

/// The place behind all that stands directly below `parent`.
pub(crate) fn last_below(parent: &PageId, blocks: &[StoredBlock], below: &[PageBelow]) -> Place {
    let children = || {
        let pages = below.iter().map(|p| (&p.page, &p.place));
        (blocks.iter().map(|b| (&b.block.id, &b.place)).chain(pages))
            .filter(|(_, place)| place.parent == *parent)
    };
    let after = children()
        .map(|(id, _)| id)
        .find(|id| children().all(|(_, place)| place.after.as_ref() != Some(id)));
    Place {
        parent: parent.clone(),
        after: after.cloned(),
    }
}

/// The page that a file with the text of `text` would give, without its lines.
pub(crate) fn bare_page(
    format: &dyn Format,
    file: &FileKey,
    text: &str,
    id: PageId,
) -> Result<StoredBlock, Reason> {
    let mut page = format.parse(file, text)?.blocks.swap_remove(0);
    page.block.id = id;
    Ok(page)
}

/// The page of a folder without a file. Not each format reads a title from the
/// path.
pub(crate) fn empty_page(
    format: &dyn Format,
    file: &FileKey,
    id: PageId,
) -> Result<StoredBlock, Reason> {
    let mut page = bare_page(format, file, "", id)?;
    let path = without_ending(file);
    page.block.content = path
        .rsplit('/')
        .next()
        .expect("a path has a name")
        .to_string();
    Ok(page)
}

impl FolderPage {
    pub(crate) fn root() -> Self {
        Self {
            place: Place {
                parent: EntityUri::no_parent(),
                after: None,
            },
            creates: Vec::new(),
            folder: String::new(),
            left: Vec::new(),
        }
    }

    /// `page` is made below the one that was the last on the way.
    pub(crate) fn push(
        &mut self,
        mut page: StoredBlock,
        format: &dyn Format,
    ) -> Result<(), Reason> {
        let below = Place {
            parent: page.block.id.clone(),
            after: None,
        };
        page.place = std::mem::replace(&mut self.place, below);
        let name = format.page_file(&[&page.block.title()])?;
        self.folder = joined(&self.folder, without_ending(&name));
        self.creates.push(page);
        Ok(())
    }

    fn is_left(&self, change: &mut StoreChange) {
        for (blocks, pages) in &self.left {
            if pages.len()
                == planted_faults::fault!(
                    "holon-file-sync::the-page-of-an-empty-folder-stays",
                    1,
                    0
                )
            {
                (change.writes).push(BlockWrite::Delete(blocks[0].block.id.clone()));
            }
            change.expects.push((
                StoreDoc::Global,
                Expect::Subtree {
                    blocks: blocks.clone(),
                    pages: pages.clone(),
                },
            ));
        }
    }
}

/// The page has the id that this folder gives, and its file would hold nothing.
pub(crate) fn stands_for(format: &dyn Format, folder: &str, blocks: &[StoredBlock]) -> bool {
    let file = file_of_folder(format, folder);
    lines::page_of_file(&file) == blocks[0].block.id && holds_nothing(format, &file, blocks)
}

/// Also no value that no file shows.
fn holds_nothing(format: &dyn Format, file: &FileKey, blocks: &[StoredBlock]) -> bool {
    beside_empty(format, file, blocks).is_some_and(|[page, empty]| {
        planted_faults::fault!(
            "holon-file-sync::a-page-of-a-folder-goes-with-its-hidden-value",
            page == empty,
            page.text == empty.text
        )
    })
}

/// The page and an empty one of the same id, as the file would show them. A
/// declared title that the path gives too is nothing more.
/// `None`: the page has lines, or no file can show it.
fn beside_empty(
    format: &dyn Format,
    file: &FileKey,
    blocks: &[StoredBlock],
) -> Option<[Rendered; 2]> {
    let [page] = blocks else {
        return None;
    };
    // ALLOW(ok): without an empty page at this path there is nothing to compare
    let mut empty = empty_page(format, file, page.block.id.clone()).ok()?;
    let title = Value::String(empty.block.title());
    if planted_faults::fault!(
        "holon-file-sync::a-declared-title-is-more-than-the-name-of-a-folder",
        page.block.properties.get(TITLE) == Some(&title),
        false
    ) {
        empty.block.properties.insert(TITLE.to_string(), title);
    }
    Some([
        // ALLOW(ok): a page that no file can show holds more than an empty one
        format.render(file, blocks).ok()?,
        // ALLOW(ok): an empty page that no file can show is equal to none
        format.render(file, &[empty]).ok()?,
    ])
}

/// The page needs no file: it stands only for its folder, and the files below
/// it give it again with the same id. Or it has no text, and a file below it
/// lies where the program before this rule left it: an old vault is opened
/// without a write.
pub(crate) fn is_only_a_folder(
    format: &dyn Format,
    page: &PageView,
    homes: &BTreeMap<PageId, Arc<FileRecord>>,
) -> bool {
    let PageView::Loaded {
        above,
        blocks,
        below,
        ..
    } = page
    else {
        return false;
    };
    if below.is_empty() || blocks.len() > 1 {
        return false;
    }
    let folder = folder_below(format, above, homes);
    let Ok(file) = path_of_page(format, folder.as_deref(), above, blocks) else {
        return false;
    };
    let own = without_ending(&file);
    let inside = |folder: &str| is_inside(folder, own);
    let is_old = |record: &FileRecord| match &record.folder {
        None => below.iter().any(|page| page.page == record.page),
        Some(folder) => inside(folder) && !inside(folder_of(record.file.as_str())),
    };
    stands_for(format, own, blocks)
        || planted_faults::fault!(
            "holon-file-sync::an-old-vault-gets-the-files-of-its-folders",
            homes.values().any(|record| is_old(record)),
            false
        ) && beside_empty(format, &file, blocks)
            .is_some_and(|[page, empty]| page.text == empty.text)
}

/// The page goes with its file, and so does the page of a folder that is empty
/// then. `false`: the facts lack that page.
pub(super) fn leave(page: &PageId, plan: &mut Plan, facts: &Facts<'_>) -> bool {
    let (Act::Store(change), StorePage::Here { above, below, .. }) =
        (&mut plan.act, store_page(facts.view))
    else {
        return true;
    };
    let goes = change.writes.contains(&BlockWrite::Delete(page.clone()));
    // The pages below it come below the page of the folder.
    if !goes || !below.is_empty() || !above.iter().any(|block| block.is_page()) {
        return true;
    }
    let Some(there) = facts.folder_page else {
        return false;
    };
    there.is_left(change);
    true
}

/// The page of a new file, of one that a person put into another folder, or of
/// a line that is a page again, comes below the page of that folder. `false`:
/// the facts lack that page.
pub(super) fn follow(file: &FileKey, page: &PageId, plan: &mut Plan, facts: &Facts<'_>) -> bool {
    if plan.marks.base.is_none() {
        return true;
    }
    let last = facts.record.and_then(|r| r.folder.as_deref());
    let own = folder_of(file.as_str());
    let same = |folder: &str| same_folder(facts.format, folder, own);
    let old = facts.record.and_then(|r| r.base_file.as_ref());
    let went = old.is_some_and(|old| !same(folder_of(old.as_str())));
    let here = match store_page(facts.view) {
        StorePage::Here {
            doc: StoreDoc::Global,
            above,
            blocks,
            ..
        } if facts.line_of.is_none() => Some((above, &blocks[0])),
        _ => None,
    };
    let is_new = matches!(&plan.act, Act::Store(change) if change.doc == StoreDoc::Global
        && change.writes.iter().any(|w| matches!(w, BlockWrite::Create { block, .. } if block.block.id == *page)));
    let is_again = planted_faults::fault!(
        "holon-file-sync::a-line-that-is-a-page-again-comes-to-the-top",
        facts.line_of.is_some(),
        false
    ) && matches!(&plan.act, Act::Store(change) if change.writes.iter().any(|w| matches!(w, BlockWrite::Move { block, .. } if block == page)));
    let lies_right = |folder: &str| {
        here.zip(facts.folder).is_some_and(|((_, page), now)| {
            right_folder(facts.format, now, &page.block.title(), folder).is_some()
        })
    };
    if !is_new && !is_again && !(went && here.is_some() && !lies_right(own)) {
        return true;
    }
    let Some(there) = facts.folder_page else {
        return false;
    };
    plan.marks.folder = Some(there.folder.clone());
    let parent_now = here.map(|(above, _)| {
        let page = above.iter().rev().find(|block| block.is_page());
        page.map_or_else(EntityUri::no_parent, |page| page.id.clone())
    });
    if parent_now.as_ref() == Some(&there.place.parent) {
        return true;
    }
    if let Act::Nothing = plan.act {
        plan.act = Act::Store(StoreChange {
            doc: StoreDoc::Global,
            expects: Vec::new(),
            writes: Vec::new(),
        });
    }
    let Act::Store(change) = &mut plan.act else {
        unreachable!("a take-in changes no file")
    };
    match here {
        Some((_, StoredBlock { block, place })) => {
            change.expects.push((
                StoreDoc::Global,
                Expect::Place {
                    block: page.clone(),
                    place: place.clone(),
                },
            ));
            // The text can take the last line of the page above.
            let first = planted_faults::fault!(
                "holon-file-sync::a-page-goes-to-its-folder-behind-its-text",
                0,
                change.writes.len()
            );
            let to = BlockWrite::Move {
                block: page.clone(),
                place: there.place.clone(),
            };
            change.writes.insert(first, to);
            // Holon moved the page too, and the file wins.
            if let (Some(last), Some(now)) = (last, facts.folder)
                && !lies_right(last)
            {
                plan.notes.push(LineNote::OldTitle {
                    page: page.clone(),
                    title: joined(now, &block.title()),
                });
            }
            there.is_left(change);
        }
        None => {
            for write in &mut change.writes {
                match write {
                    BlockWrite::Create { block, .. } if block.block.id == *page => {
                        block.place = there.place.clone();
                        block.block.parent_id = there.place.parent.clone();
                    }
                    BlockWrite::Move { block, place } if *block == *page => {
                        let line = match store_page(facts.view) {
                            StorePage::Here { blocks, .. } => &blocks[0].place,
                            _ => unreachable!("the store has a line that is a page again"),
                        };
                        // The last place below the page can be behind the line
                        // itself.
                        *place = match line.parent == there.place.parent {
                            true => line.clone(),
                            false => there.place.clone(),
                        };
                    }
                    _ => {}
                }
            }
        }
    }
    for folder in &there.creates {
        let id = folder.block.id.clone();
        change.expects.push((StoreDoc::Global, Expect::Absent(id)));
    }
    let creates = there.creates.iter();
    let creates = creates.map(|folder| lines::create(folder, &folder.place, facts.now));
    change.writes.splice(..0, creates);
    true
}
