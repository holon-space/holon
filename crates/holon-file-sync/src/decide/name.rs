//! The name of a file and the title of its page follow each other.

use super::Facts;
use super::StorePage;
use super::folder::folder_of;
use super::folder::joined;
use super::folder::right_folder;
use super::folder::same_folder;
use super::folder::with_title;
use super::folder::without_ending;
use super::shown;
use super::store_page;
use super::take::known_text;
use super::write::shows_base;
use crate::file_port::DiskSeen;
use crate::format::Format;
use crate::format::Parsed;
use crate::lines;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Held;
use crate::record::NewId;
use crate::record::Refusal;
use crate::record::Row;
use crate::record::Wait;
use crate::store_port::StoreDoc;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::TextHash;

pub(super) enum NameCase {
    Stays,
    /// This path is read first.
    Read(FileKey),
    Move(FileKey),
    /// The file waits until this path is free. `None`: a free path helps
    /// nothing.
    Refused(Cause, Option<FileKey>),
}

fn name(file: &FileKey) -> &str {
    let path = file.as_str();
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The name of the file without its folder and its ending.
pub(super) fn stem(file: &FileKey) -> &str {
    let name = name(file);
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// The key of the name that a file of this title gets. `None`: it gives none.
fn title_key(format: &dyn Format, title: &str) -> Option<String> {
    // ALLOW(ok): a title that gives no file name has no key
    let file = format.page_file(&[title]).ok()?;
    let name = FileKey::parse(name(&file)).expect("the last part of a path is one");
    Some(format.collision_key(&name))
}

pub(super) fn same_name(format: &dyn Format, one: &str, other: &str) -> bool {
    one == other || title_key(format, one).is_some_and(|key| title_key(format, other) == Some(key))
}

/// The path for this title: folder and ending are those of the file.
fn path_for(format: &dyn Format, file: &FileKey, title: &str) -> Option<FileKey> {
    // ALLOW(ok): a title that gives no file name leaves the file its old one
    let new = format.page_file(&[title]).ok()?;
    let stem = |name: &str| {
        name.rsplit_once('.')
            .map_or(name, |(stem, _)| stem)
            .to_string()
    };
    let ending = &name(file)[stem(name(file)).len()..];
    let folder = &file.as_str()[..file.as_str().len() - name(file).len()];
    let path = format!("{folder}{}{ending}", stem(name(&new)));
    Some(FileKey::parse(&path).expect("a name in the folder of a file"))
}

/// The refusal of the name that the page of this file gives it. The disk
/// refuses texts too: a refused text is not the one of the last sync.
pub(crate) fn refused_name(record: &FileRecord) -> Option<&Refusal> {
    record.refusal.as_ref().filter(|r| match r.cause {
        Cause::PathTaken { .. } => true,
        Cause::DiskRefuses(_) => planted_faults::fault!(
            "holon-file-sync::a-name-that-the-disk-refuses-is-forgotten-with-the-next-write",
            r.page.is_some() && r.page == known_text(&record.base).map(|text| TextHash::of(&text)),
            false
        ),
        _ => false,
    })
}

/// What the title of the store asks of the path of the file, while the file
/// shows the last sync.
pub(super) fn name_case(facts: &Facts<'_>) -> NameCase {
    let (StorePage::Here { doc, blocks, .. }, Some(record)) =
        (store_page(facts.view), facts.record)
    else {
        return NameCase::Stays;
    };
    let shows = matches!(facts.disk, DiskSeen::Text(s) if shows_base(facts, s));
    if !shows || *doc != StoreDoc::Global || facts.view.older_than_known {
        return NameCase::Stays;
    }
    let base = known_text(&record.base).expect("the file shows the last sync");
    let at = record.base_file.as_ref().unwrap_or(&record.file);
    let Ok(base) = facts.format.parse(at, &base) else {
        return NameCase::Stays;
    };
    let title = blocks[0].block.title();
    let waits = refused_name(record).is_some();
    // Holon moved the page, or the file of the page above it has a new path. A
    // file that a person put into the folder of a page below its own takes no
    // page along: the folder would move into itself. A page above without a
    // file can have the title of this page, so its folder is `own`: that move
    // ends.
    let own = without_ending(&record.file);
    let into_itself = |now: &&str| {
        planted_faults::fault!(
            "holon-file-sync::a-folder-follows-a-file-inside-it",
            std::iter::successors(
                Some(planted_faults::fault!(
                    "holon-file-sync::a-page-stays-beside-an-empty-page-of-its-title-above-it",
                    folder_of(now),
                    *now
                )),
                |at| { (!at.is_empty()).then(|| folder_of(at)) }
            )
            .any(|at| same_folder(facts.format, at, own)),
            false
        )
    };
    let folder = facts.folder.filter(|now| !into_itself(now)).filter(|now| {
        (record.folder.as_ref()).is_some_and(|last| {
            planted_faults::fault!(
                "holon-file-sync::a-file-does-not-follow-the-page-above-its-page",
                right_folder(facts.format, now, &title, last).is_none(),
                false
            )
        })
    });
    let same_title = !waits
        && planted_faults::fault!(
            "holon-file-sync::a-title-in-another-spelling-gives-the-file-a-new-name",
            same_name(facts.format, &title, &base.blocks[0].block.title()),
            title == base.blocks[0].block.title()
        );
    let named = match same_title {
        true => Some(record.file.clone()),
        // A title that gives no name leaves the old one, also in another
        // folder.
        false => path_for(facts.format, &record.file, &title)
            .or_else(|| folder.map(|_| record.file.clone())),
    };
    let Some(named) = named else {
        return NameCase::Stays;
    };
    let to = folder.map_or(named.clone(), |folder| {
        let folder = with_title(facts.format, folder, &title).unwrap_or(folder.to_string());
        FileKey::parse(&joined(&folder, name(&named))).expect("the name of a file in a folder")
    });
    let key = |file: &FileKey| facts.format.collision_key(file);
    if planted_faults::fault!(
        "holon-file-sync::a-title-in-another-spelling-gives-the-file-a-new-name",
        key(&to) == key(&record.file),
        to == record.file
    ) || planted_faults::fault!(
        "holon-file-sync::a-new-title-leaves-the-name-of-the-file",
        false,
        true
    ) {
        return NameCase::Stays;
    }
    let Some(there) = facts.others.get(&to) else {
        return NameCase::Read(to);
    };
    if let Some((cause, free)) = facts.name_refused {
        return NameCase::Refused(cause.clone(), free.clone());
    }
    match &there.now {
        DiskSeen::Gone(_) => NameCase::Move(to),
        DiskSeen::FolderNotPresent => NameCase::Stays,
        now => {
            let named = shown(now)
                // ALLOW(ok): the path is taken, also by a text that is no page
                .and_then(|s| facts.format.parse(&to, &s.text).ok())
                .and_then(|parsed| parsed.page);
            let by = named.unwrap_or_else(|| lines::page_of_file(&to));
            NameCase::Refused(Cause::PathTaken { by }, Some(to))
        }
    }
}

/// The refusal beside a text that was written or stands in the file, and the
/// `waits` of its record with the one for its name. `text`: the last sync, see
/// [`refused_name`]. The file can keep a line that the page has no more.
pub(super) fn name_refusal(
    facts: &Facts<'_>,
    text: &str,
    mut waits: Vec<Wait>,
) -> (Option<Refusal>, Vec<Wait>) {
    waits.retain(|wait| !matches!(wait.row, Row::FreePath(_)));
    let NameCase::Refused(cause, free) = name_case(facts) else {
        return (None, waits);
    };
    waits.extend(free.map(|path| Wait {
        row: Row::FreePath(path),
        held: Held::Nothing,
    }));
    let refusal = Refusal {
        cause,
        saw: None,
        names: Default::default(),
        page: planted_faults::fault!(
            "holon-file-sync::a-refused-name-is-forgotten-beside-a-line-that-the-file-keeps",
            Some(TextHash::of(text)),
            facts.record.and_then(|r| super::page_hash(facts, &r.file))
        ),
    };
    (Some(refusal), waits)
}

/// The record at its new path. The base keeps its text, so a write of a
/// changed text is still owed. `now`: the file at the new path, which is a new
/// file on a disk without a swap.
pub(super) fn moved(
    record: &FileRecord,
    to: &FileKey,
    now: Option<&DiskSeen>,
    format: &dyn Format,
) -> FileRecord {
    let base = known_text(&record.base).expect("only a file with a last sync moves");
    let seen = planted_faults::fault!(
        "holon-file-sync::a-moved-file-keeps-the-stamp-of-its-old-path",
        now.and_then(shown).filter(|now| now.text == base),
        None
    );
    let stamp = seen.map(|now| now.stamp);
    let at = record.base_file.as_ref().unwrap_or(&record.file);
    let ids = |file| {
        let parsed = format.parse(file, &base).expect("name_case parsed it");
        parsed.blocks.into_iter().map(|b| b.block.id)
    };
    let places: Vec<_> = ids(at).zip(ids(to)).collect();
    let new_ids = record.new_ids.iter().map(|new| {
        let place = places.iter().find(|(old, _)| *old == new.place);
        NewId {
            place: planted_faults::fault!(
                "holon-file-sync::a-moved-file-keeps-the-places-of-its-old-path",
                place.map_or(&new.place, |(_, place)| place),
                &new.place
            )
            .clone(),
            ..new.clone()
        }
    });
    let mut waits = record.waits.clone();
    waits.retain(|wait| !matches!(wait.row, Row::FreePath(_)));
    FileRecord {
        file: to.clone(),
        base: match stamp {
            Some(_) => Base::Known { text: base, stamp },
            None => record.base.clone(),
        },
        base_young: seen.map_or(record.base_young, |now| now.young),
        base_file: None,
        new_ids: new_ids.collect(),
        refusal: None,
        waits,
        ..record.clone()
    }
}

/// A person and Holon gave the file of this take-in two new names, and its
/// title stands in the text: the name of the person gives way.
pub(super) fn outside_name_gives_way(file: &FileKey, parsed: &Parsed, facts: &Facts<'_>) -> bool {
    let (StorePage::Here { doc, blocks, .. }, Some(record)) =
        (store_page(facts.view), facts.record)
    else {
        return false;
    };
    let Some(old) = record
        .base_file
        .as_ref()
        .filter(|old| name(old) != name(file))
    else {
        return false;
    };
    let last_sync = known_text(&record.base).or_else(|| {
        planted_faults::fault!(
            "holon-file-sync::a-refused-file-that-gets-its-page-takes-the-title-of-holon-away",
            facts.older_than.and_then(|older| known_text(&older.base)),
            None
        )
    });
    // ALLOW(ok): a last sync that does not parse shows no older title
    let base = last_sync.and_then(|text| facts.format.parse(old, &text).ok());
    let title = blocks[0].block.title();
    *doc == StoreDoc::Global
        && base.is_some_and(|base| {
            let base = base.blocks[0].block.title();
            base == parsed.blocks[0].block.title() && !same_name(facts.format, &title, &base)
        })
        && !path_for(facts.format, file, &title)
            .is_none_or(|to| facts.format.collision_key(&to) == facts.format.collision_key(file))
}

/// The person made this copy of the old file of a line, and changed no title in
/// it: the name of a copy is no title.
pub(super) fn copy_has_no_title(file: &FileKey, parsed: &Parsed, facts: &Facts<'_>) -> bool {
    let text = (facts.older_than).and_then(|last| known_text(&last.base));
    // ALLOW(ok): without a title to compare, the one of the copy counts
    let last = text.and_then(|text| facts.format.parse(file, &text).ok());
    facts.line_of.is_some()
        && facts.record.is_some_and(|r| r.base_file.is_none())
        && last.is_some_and(|last| last.blocks[0].block.title() == parsed.blocks[0].block.title())
}

/// The titles of a renamed file, when its path gives them.
pub(super) struct PathTitles {
    /// False without a last sync of the page: nobody knows which side gave its
    /// name last.
    known: bool,
    /// The record has the text of the last sync.
    has_base: bool,
    base: String,
    file: String,
    store: String,
}

impl PathTitles {
    /// `None`: the file has its old name, or its title stands in the text.
    pub(super) fn of(
        file: &FileKey,
        parsed: &Parsed,
        text: &str,
        facts: &Facts<'_>,
    ) -> Option<Self> {
        let StorePage::Here { doc, blocks, .. } = store_page(facts.view) else {
            return None;
        };
        let store = blocks[0].block.title();
        // Holon gave no title after the last sync of a page that became a line.
        let of_row = || {
            let row = facts.no_file.filter(|row| row.page == blocks[0].block.id)?;
            // ALLOW(ok): without the last text nobody knows who gave the title
            let last = facts
                .format
                .parse(&row.base_file, &known_text(&row.base)?)
                .ok()?;
            Some(same_name(
                facts.format,
                &store,
                &last.blocks[0].block.title(),
            ))
        };
        let known = facts.record.is_some()
            || planted_faults::fault!(
                "holon-file-sync::a-renamed-file-of-a-page-that-became-a-line-tells-its-old-title",
                of_row() == Some(true),
                false
            );
        // The store has its title from a file whose take-in has no saved end.
        let of_file = planted_faults::fault!(
            "holon-file-sync::a-title-that-a-take-in-without-an-end-brought-counts-as-typed-in-holon",
            *doc == StoreDoc::Global
                && (facts.written.iter())
                    .any(|b| b.block.id == blocks[0].block.id && b.block.title() == store),
            false
        );
        let old = match facts.record {
            Some(record) if of_file => record.base_file.as_ref().unwrap_or(file).clone(),
            Some(record) => record.base_file.clone()?,
            None => planted_faults::fault!(
                "holon-file-sync::a-file-without-a-record-goes-back-to-the-title-of-its-page",
                path_for(facts.format, file, &store),
                None
            )?,
        };
        // A file in the folder that the title x/n gives shows only the n.
        let gives = |above| with_title(facts.format, above, &store);
        let lies_in = |own: String| same_folder(facts.format, &own, folder_of(file.as_str()));
        let folder = planted_faults::fault!(
            "holon-file-sync::a-new-name-takes-the-place-of-the-folder-in-a-title",
            (store.rsplit_once('/')).filter(|_| facts.folder.and_then(gives).is_some_and(lies_in)),
            None
        )
        .map_or("", |(folder, _)| folder);
        // ALLOW(ok): the same text gave `parsed`; only the old path can be of
        // another format
        let base = facts.format.parse(&old, text).ok()?.blocks[0].block.title();
        let base = joined(folder, &base);
        let file = joined(folder, &parsed.blocks[0].block.title());
        let has_base = facts.record.is_some_and(|r| known_text(&r.base).is_some());
        // No text of the last sync tells that Holon gave this title later.
        if known && !has_base && !same_name(facts.format, &store, &base) {
            return None;
        }
        let base = if of_file { store.clone() } else { base };
        (base != file).then_some(Self {
            known,
            has_base,
            base,
            file,
            store,
        })
    }

    /// The title of the store as this name of a file stands for it.
    fn same_as_store<'a>(&'a self, title: &'a str, format: &dyn Format) -> &'a str {
        if planted_faults::fault!(
            "holon-file-sync::a-name-takes-the-place-of-a-title-that-no-path-can-hold",
            same_name(format, title, &self.store),
            false
        ) {
            &self.store
        } else {
            title
        }
    }

    pub(super) fn file_title(&self, shared: bool, format: &dyn Format) -> &str {
        if shared {
            return self.base_title(format);
        }
        self.same_as_store(&self.file, format)
    }

    pub(super) fn base_title(&self, format: &dyn Format) -> &str {
        self.same_as_store(&self.base, format)
    }

    /// The title that goes from the page of Holon, when no file shows it.
    pub(super) fn lost_title(&self, format: &dyn Format) -> Option<&str> {
        let store = &self.store;
        let untold = planted_faults::fault!(
            "holon-file-sync::a-file-without-a-record-takes-the-title-without-a-note",
            !self.known,
            false
        );
        ((untold || *store != self.base && same_name(format, store, &self.base))
            && !same_name(format, store, &self.file))
        .then_some(store)
    }

    /// The page as `line`, with the title that goes with a note and so needs no
    /// kept copy.
    pub(super) fn told_page(&self, line: &StoredBlock) -> Option<Vec<StoredBlock>> {
        (!self.has_base).then(|| {
            let mut page = vec![line.clone()];
            set_title(&mut page, &self.store);
            page
        })
    }

    pub(super) fn store_title(&self) -> &str {
        &self.store
    }
}

pub(super) fn set_title(blocks: &mut [StoredBlock], title: &str) {
    let content = &mut blocks[0].block.content;
    let end = content.find('\n').unwrap_or(content.len());
    content.replace_range(..end, title);
}
