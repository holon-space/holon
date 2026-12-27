//! What it means that a line is in more than one file, or came from another
//! one. The job of the file that gets a line makes the store change of the
//! move; the file that loses the line only waits. So both read orders end the
//! same way.

#[cfg(test)]
pub(crate) mod property;
#[cfg(test)]
pub(crate) mod tests;

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;

use crate::lines::Side;
use crate::lines::fields;
use crate::lines::in_store_order;
use crate::record::Hidden;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::Overruled;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::PageView;
use crate::store_port::Place;
use crate::store_port::StoreChange;
use crate::store_port::StoreDoc;
use crate::store_port::StoreVersion;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::TextHash;

/// For how long a pasted line can still become a move, by a cut of the line
/// that it came from.
pub(crate) const COPY_WAITS: Duration = Duration::from_secs(30);

pub(crate) type Marks = BTreeMap<LineId, LineMark>;

/// What the store of now says about the last sync of another file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SyncNow<'a> {
    InStore,
    PerhapsLost,
    /// Nobody asked the store about this version yet.
    NotAsked(&'a StoreVersion),
}

/// Another file that names a line of the job.
pub(crate) struct Holder<'a> {
    pub file: &'a FileKey,
    pub page: &'a PageId,
    pub now: HolderNow<'a>,
    /// [`last_sync`]. Empty when there is none, as for each text here.
    pub base: Side<'a>,
    /// As [`Between::whole_base`].
    pub whole_base: &'a [StoredBlock],
    /// The text of its open write.
    pub open: Side<'a>,
    /// The lines that this write took out of the text that the file shows.
    pub taken_out: &'a BTreeSet<LineId>,
    /// See [`crate::job::Given::silent`].
    pub silent: bool,
    pub marks: &'a Marks,
    pub sync: SyncNow<'a>,
    /// A stopped take-in can have put a later text of this file than `base`
    /// into the store.
    pub in_doubt: bool,
    /// `base` is a save of the user, and no write of Holon came after it.
    pub by_user: bool,
}

pub(crate) enum HolderNow<'a> {
    Text(Side<'a>),
    /// It cannot be read, or its text is refused. The lines that this text or
    /// its last record names.
    Unread(&'a BTreeSet<LineId>),
}

/// The text that a slot had when it came off.
pub(crate) struct SlotText<'a> {
    pub text: Side<'a>,
    /// See [`crate::record::SlotRow::copies`].
    pub copies: &'a BTreeSet<LineId>,
    /// The lines that the save in this slot lacked, near to the text of the
    /// job.
    pub cut: &'a BTreeSet<LineId>,
}

/// The file of the job and all that names its lines, at one moment.
pub(crate) struct Between<'a> {
    pub file: &'a FileKey,
    pub page: &'a PageId,
    pub text: Side<'a>,
    /// [`last_sync`].
    pub base: Side<'a>,
    /// These lines of `base` lived on another page when the page went with its
    /// file. A file that comes back did not have them still.
    pub moved_off: &'a [StoredBlock],
    /// The text of the open write of this file, when the file had it. Else
    /// empty.
    pub open: Side<'a>,
    pub marks: &'a Marks,
    /// The last sync with the lines of [`LineMark::Copy`], which `base` lacks.
    pub whole_base: &'a [StoredBlock],
    /// As [`Holder::in_doubt`].
    pub in_doubt: bool,
    /// A take-in of this file can have put its lines into the store, and no
    /// record was saved after it.
    pub stopped: bool,
    /// As [`Holder::by_user`].
    pub by_user: bool,
    pub holders: &'a [Holder<'a>],
    /// [`Holder::without_file`] of each other page that has none.
    pub rows: &'a [Holder<'a>],
    /// The old texts of the slots that name a line of the job, the one that
    /// came off first at the front.
    pub slots: &'a [SlotText<'a>],
    /// With the page of each line that lives on another page.
    pub view: &'a StoreView,
    /// See [`crate::job::Given`].
    pub hidden: &'a BTreeMap<LineId, Hidden>,
    /// See [`crate::job::Unsure::written`].
    pub written: &'a [StoredBlock],
    /// The time awake since the marks were made.
    pub waited: Duration,
    /// As [`crate::lines::Rules::stays`]: such a line waits for no file.
    pub stays: &'a dyn Fn(&LineId) -> bool,
    /// The user cut the line from the file of this page and saved over a write
    /// of Holon, so only that write shows it there.
    pub cut_under_write: &'a dyn Fn(&LineId, &PageId) -> bool,
    /// A line of the page in the store as this file would show it. `None` when
    /// the file cannot show the page.
    pub shown_store: &'a dyn Fn(&LineId) -> Option<StoredBlock>,
    /// See `Format::is_layout`.
    pub is_layout: &'a dyn Fn(&str) -> bool,
}

impl Between<'_> {
    /// Neither this file nor its last sync has the line, and no other file has
    /// it as its own.
    pub fn nobody_has(&self, id: &LineId) -> bool {
        !self.text.has(id)
            && !self.base.has(id)
            && !self.marks.contains_key(id)
            && !self.shown_elsewhere(id)
            && !self.holders.iter().any(|h| h.synced(id).is_some())
    }

    /// The record says that the line left with a cut, and no file shows it.
    pub fn left_for_nowhere(&self, id: &LineId) -> bool {
        !self.text.has(id)
            && self.marks.get(id) == Some(&LineMark::Copy)
            && !self.shown_elsewhere(id)
    }

    fn shown_elsewhere(&self, id: &LineId) -> bool {
        (self.holders.iter()).any(|h| h.shows(id) || h.names_unread(id))
    }

    /// The file shows the line as at its last sync, so the user typed nothing.
    pub fn untyped(&self, line: &StoredBlock) -> bool {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-nobody-typed-has-the-note-of-an-old-text",
            synced(&self.base, self.marks, &line.block.id)
                .is_some_and(|was| fields(&was.block) == fields(&line.block)),
            false
        )
    }

    /// The user cut this very text of the line from the file of `page`, and
    /// only the write of Holon that they saved over still shows the line there.
    pub fn cut_as(&self, line: &StoredBlock, page: &PageId) -> bool {
        let id = &line.block.id;
        let same = |was: &&StoredBlock| fields(&was.block) == fields(&line.block);
        (self.cut_under_write)(id, page)
            && (self.slots.iter()).any(|old| {
                planted_faults::fault!(
                    "holon-file-sync::a-text-of-any-older-slot-counts-as-the-one-that-was-cut",
                    old.cut.contains(id),
                    true
                ) && old.text.by_id.get(id).is_some_and(same)
            })
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "lives only while one file is decided"
)]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Fate<'a> {
    /// No other file has a say: the rules of one file decide, against this line
    /// of the last sync.
    OwnFile { base: Option<&'a StoredBlock> },
    /// The user moved it here.
    MovedHere,
    /// Another file shows the original.
    CopyWaits {
        left: Duration,
        /// The line in that file when it was pasted here, when that is known.
        original: Option<&'a StoredBlock>,
    },
    /// These files name the line and cannot be read.
    WaitsForUnread { on: BTreeSet<&'a FileKey> },
    /// It lives on another page. What this file changed in it is an edit there.
    HolonMoved,
    /// The user moved it here, and the page of the file stands below it: it
    /// keeps its place in the store.
    PageBelowIt,
    /// It is gone from this file, and one of `on` can still have it, or a line
    /// above or below it.
    NotDeleted {
        on: BTreeSet<&'a FileKey>,
        was: StoredBlock,
        /// The store has another text than `was`, and nobody knows which one is
        /// older: the text of the last sync goes to a kept copy.
        in_doubt: bool,
    },
    /// The user deleted it here, and Holon had moved it.
    PutBack,
    /// The copy becomes a line of its own.
    OwnLine { id: LineId },
    /// The original is gone, or Holon moved it onto this page.
    CopyIsLine,
}

impl Fate<'_> {
    /// The mark in the new record of this file.
    /// `old`: the one in the record until now.
    pub fn mark(&self, old: Option<&LineMark>) -> Option<LineMark> {
        let waits = |was: Option<&StoredBlock>, left| {
            Some(LineMark::Waits {
                was: was.map(in_mark),
                left,
                with_file: was.is_some()
                    && planted_faults::fault!(
                        "holon-file-sync::a-take-in-forgets-that-a-line-went-with-its-file",
                        went_with_file(old),
                        false
                    ),
                original: None,
            })
        };
        match self {
            Fate::CopyWaits { left, original } => Some(LineMark::Waits {
                was: None,
                left: Some(*left),
                with_file: false,
                original: planted_faults::fault!(
                    "holon-file-sync::a-waiting-copy-forgets-what-its-line-was-when-it-was-pasted",
                    original.map(in_mark),
                    None
                ),
            }),
            Fate::WaitsForUnread { .. } => waits(None, None),
            Fate::NotDeleted { was, .. } => waits(Some(was), None),
            Fate::OwnFile { .. }
            | Fate::OwnLine { .. }
            | Fate::MovedHere
            | Fate::HolonMoved
            | Fate::PageBelowIt
            | Fate::PutBack
            | Fate::CopyIsLine => None,
        }
    }
}

/// The line of the last sync: a line that waits is in no base any more, and
/// the text of a copy is no base of its line.
/// The parser reads the clock, and a record must be the same for the same text.
pub(crate) fn in_mark(was: &StoredBlock) -> Box<StoredBlock> {
    let mut was = was.clone();
    (was.block.created_at, was.block.updated_at) = planted_faults::fault!(
        "holon-file-sync::a-mark-has-the-time-of-the-parser",
        (0, 0),
        (was.block.created_at, was.block.updated_at)
    );
    Box::new(was)
}

/// The pasted copies that wait in a file with these marks.
pub(crate) fn waiting_copies(marks: &Marks) -> BTreeSet<LineId> {
    planted_faults::fault!(
        "holon-file-sync::a-copy-that-waited-in-another-file-is-an-old-text-of-its-line",
        (marks.iter())
            .filter(|(_, mark)| {
                matches!(mark, LineMark::CutCopy | LineMark::Waits { was: None, .. })
            })
            .map(|(id, _)| id.clone())
            .collect(),
        BTreeSet::new()
    )
}

fn went_with_file(mark: Option<&LineMark>) -> bool {
    matches!(
        mark,
        Some(LineMark::Waits {
            with_file: true,
            ..
        })
    )
}

fn synced<'a>(base: &Side<'a>, marks: &'a Marks, id: &LineId) -> Option<&'a StoredBlock> {
    match marks.get(id) {
        Some(LineMark::Waits { was: Some(was), .. }) => Some(was),
        Some(LineMark::Copy | LineMark::CutCopy | LineMark::Waits { was: None, .. }) => None,
        Some(LineMark::ReadOnly | LineMark::NotOut) | None => base.by_id.get(id).copied(),
    }
}

/// See [`LineMark::CutCopy`]; `None` also when the user changed or moved it
/// since then.
pub(crate) fn cut_copy<'a>(
    base: &Side<'a>,
    marks: &Marks,
    text: &Side<'_>,
    id: &LineId,
) -> Option<&'a StoredBlock> {
    let was = *(base.by_id.get(id)).filter(|_| marks.get(id) == Some(&LineMark::CutCopy))?;
    let now = text.by_id.get(id)?;
    planted_faults::fault!(
        "holon-file-sync::a-cut-copy-goes-although-the-user-edited-it-again",
        now.place == was.place && fields(&now.block) == fields(&was.block),
        true
    )
    .then_some(was)
}

/// Another take-in moved the line off this file. A stopped take-in of an older
/// text of the file can have put it on the page of the file again, at the place
/// that it had. At another place a user of Holon put it there.
fn back_in_doubt(whole_base: &[StoredBlock], marks: &Marks, held: &StoredBlock) -> bool {
    let id = &held.block.id;
    planted_faults::fault!(
        "holon-file-sync::a-moved-line-that-a-stopped-take-in-brought-back-is-one-of-holon",
        marks.get(id) == Some(&LineMark::Copy),
        false
    ) && planted_faults::fault!(
        "holon-file-sync::a-line-that-holon-moves-to-its-old-page-is-one-of-a-stopped-take-in",
        (whole_base.iter()).any(|was| was.block.id == *id && was.place == held.place),
        true
    )
}

impl<'a> Holder<'a> {
    /// The row of a page without a file: a last sync, and no text. `file` is
    /// only a name.
    pub fn without_file(
        file: &'a FileKey,
        page: &'a PageId,
        base: &'a [StoredBlock],
        marks: &'a Marks,
    ) -> Self {
        Self {
            file,
            page,
            now: HolderNow::Text(Side::new(&[])),
            base: Side::new(base),
            whole_base: &[],
            open: Side::new(&[]),
            taken_out: const { &BTreeSet::new() },
            silent: false,
            marks,
            // Its last sync is no old text of a pasted line.
            sync: SyncNow::InStore,
            in_doubt: false,
            by_user: false,
        }
    }

    pub(crate) fn synced(&self, id: &LineId) -> Option<&'a StoredBlock> {
        synced(&self.base, self.marks, id)
    }

    pub(crate) fn shows(&self, id: &LineId) -> bool {
        matches!(&self.now, HolderNow::Text(text)
            if text.has(id) && cut_copy(&self.base, self.marks, text, id).is_none())
    }

    pub(crate) fn names_unread(&self, id: &LineId) -> bool {
        matches!(self.now, HolderNow::Unread(names) if names.contains(id))
    }

    /// The user can have put the line here. The old text of a file that a write
    /// still owes says nothing new.
    pub(crate) fn has_new(&self, id: &LineId) -> bool {
        self.names_unread(id) || self.shows(id) && self.synced(id).is_none()
    }

    /// It has the line as a pasted copy that waits.
    pub fn waits_for(&self, id: &LineId) -> bool {
        matches!(self.marks.get(id), Some(LineMark::Waits { was: None, .. }))
            && (self.shows(id) || self.names_unread(id))
    }

    /// Its text lacks a line of its last sync.
    pub(crate) fn has_cut(&self, id: &LineId) -> bool {
        matches!(&self.now, HolderNow::Text(text) if !text.has(id)) && self.synced(id).is_some()
    }

    /// It shows the line, and not as a pasted copy.
    fn has_original(&self, id: &LineId, page: Option<&PageId>) -> bool {
        self.shows(id) && (self.synced(id).is_some() || page == Some(self.page))
    }

    /// It shows the line with a text that no take-in saw.
    fn has_edited(&self, id: &LineId) -> bool {
        match (&self.now, self.synced(id)) {
            (HolderNow::Text(text), Some(was)) => {
                (text.by_id.get(id)).is_some_and(|now| fields(&now.block) != fields(&was.block))
            }
            _ => false,
        }
    }

    pub(crate) fn all_taken_in(&self) -> bool {
        match &self.now {
            HolderNow::Text(text) => planted_faults::fault!(
                "holon-file-sync::a-text-of-the-last-sync-is-another-one-when-the-clock-went-on",
                text.reads_as(&self.base),
                text.order == self.base.order
            ),
            HolderNow::Unread(_) => false,
        }
    }
}

/// The marks of the first record of a page whose file went with its record: a
/// line that a paste waits for stays out of the new file. There it would look
/// like the original of the paste, and stand twice. `base` and `marks`: those
/// of the record that ended. Another line was in no file of the page.
pub(crate) fn gone_to_pastes(
    blocks: &[StoredBlock],
    base: &Side<'_>,
    marks: &Marks,
    holders: &[Holder<'_>],
) -> Marks {
    (blocks[1..].iter())
        .filter(|line| {
            planted_faults::fault!(
                "holon-file-sync::a-page-without-a-record-writes-a-line-that-a-paste-waits-for",
                holders.iter().any(|h| h.waits_for(&line.block.id)),
                false
            )
        })
        .filter_map(|line| {
            let was = synced(base, marks, &line.block.id)?;
            let was = planted_faults::fault!(
                "holon-file-sync::a-line-that-a-paste-waits-for-has-the-text-of-holon-as-its-last-sync",
                was,
                line
            );
            let mark = LineMark::Waits {
                was: Some(in_mark(was)),
                left: None,
                with_file: true,
                original: None,
            };
            Some((line.block.id.clone(), mark))
        })
        .collect()
}

enum Lives<'a> {
    On(&'a PageId, &'a StoredBlock),
    Deleted,
    /// Not in the store without a proof, or at a place that nobody can use.
    Unknown,
}

fn loaded(view: &StoreView) -> impl Iterator<Item = (&[StoredBlock], &[PageBelow])> {
    view.pages.iter().filter_map(|page| match page {
        PageView::Loaded { blocks, below, .. } => Some((blocks.as_slice(), below.as_slice())),
        PageView::NotLoaded
        | PageView::OrderNotKnown
        | PageView::Damaged { .. }
        | PageView::Absent => None,
    })
}

/// A page stands on itself: another file can still show it as the line that it
/// was.
pub(crate) fn places(view: &StoreView) -> BTreeMap<&LineId, (&PageId, &StoredBlock)> {
    loaded(view)
        .flat_map(|(blocks, _)| {
            let page = &blocks[0].block.id;
            let lines = planted_faults::fault!(
                "holon-file-sync::a-line-that-is-a-page-now-lives-on-no-page",
                blocks,
                &blocks[1..]
            );
            lines.iter().map(move |b| (&b.block.id, (page, b)))
        })
        .collect()
}

/// The line as a file had it before the user cut it there. After a stop between
/// the change of the store and the record it says that nobody edited the paste.
fn before_the_cut<'a>(holders: &[Holder<'a>], id: &LineId) -> Option<&'a StoredBlock> {
    let original = || {
        holders
            .iter()
            .find(|h| h.has_cut(id))
            .and_then(|h| h.synced(id))
    };
    planted_faults::fault!(
        "holon-file-sync::a-line-in-a-new-document-forgets-what-it-was-before-the-cut",
        original(),
        None
    )
}

/// The store holds `page` in another document than the page of the file. No
/// change covers both, so a line goes there by a deletion and a new line. A
/// page that the store does not hold will be in the global document.
fn in_another_document(view: &StoreView, page: &PageId) -> bool {
    let own = match view.pages.first() {
        Some(PageView::Loaded { doc, .. }) => doc,
        _ => &StoreDoc::Global,
    };
    view.pages.iter().any(|seen| {
        matches!(seen, PageView::Loaded { doc, blocks, .. }
            if blocks[0].block.id == *page && doc != own)
    })
}

fn lives<'a>(
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    view: &StoreView,
    id: &LineId,
) -> Lives<'a> {
    if let Some((page, block)) = places.get(id) {
        return Lives::On(page, block);
    }
    match view.lines.get(id) {
        Some(LineNow::Deleted) => Lives::Deleted,
        Some(LineNow::Here(_) | LineNow::Elsewhere { .. }) => {
            panic!("the store view has {id} and not its page")
        }
        Some(LineNow::NotHeld | LineNow::NotReachable(_) | LineNow::NotLoaded) | None => {
            Lives::Unknown
        }
    }
}

/// The ids for a copy of the line, the first one first. From its file and its
/// parent: a second try after a stop finds the same id, also when a line came
/// in above, and so does a device that reads a later text of the copy. A line
/// of the file that has the id already is an earlier copy.
pub(crate) fn own_ids(
    file: &FileKey,
    text: &Side<'_>,
    line: &StoredBlock,
) -> impl Iterator<Item = LineId> {
    let seed = format!(
        "{}\0{}\0{}\0{}",
        file.as_str(),
        line.block.id,
        line.place.parent,
        planted_faults::fault!(
            "holon-file-sync::a-copy-that-a-device-reads-one-save-later-is-another-line",
            "",
            line.block.content.as_str()
        )
    );
    (0..)
        .map(move |n| {
            let hash = blake3::hash(format!("{seed}\0{n}").as_bytes()).to_hex();
            EntityUri::block(&format!("copy-{}", &hash[..32]))
        })
        .filter(|id| !text.has(id))
}

pub(crate) fn is_held(now: &LineNow) -> bool {
    match now {
        LineNow::Here(_) | LineNow::Elsewhere { .. } | LineNow::NotReachable(_) => true,
        LineNow::Deleted | LineNow::NotHeld | LineNow::NotLoaded => false,
    }
}

/// The first id that no earlier copy has. A line with the id on `page` that
/// `base` does not have is this copy: a take-in stopped before its record.
/// `hidden` has each line that was deleted.
pub(crate) fn own_id(
    file: &FileKey,
    page: &PageId,
    text: &Side<'_>,
    base: &Side<'_>,
    (view, hidden): (&StoreView, &BTreeMap<LineId, Hidden>),
    line: &StoredBlock,
) -> LineId {
    let on_page = |id: &LineId| {
        (loaded(view)).any(|(blocks, _)| {
            blocks[0].block.id == *page && blocks[1..].iter().any(|b| b.block.id == *id)
        })
    };
    let earlier = |id: &LineId| {
        let now = (view.lines.get(id)).unwrap_or_else(|| {
            panic!(
                "the store was not asked for {id}, a copy in {}",
                file.as_str()
            )
        });
        match is_held(now) {
            true => planted_faults::fault!(
                "holon-file-sync::a-copy-that-a-stopped-take-in-made-is-made-a-second-time",
                planted_faults::fault!(
                    "holon-file-sync::a-copy-gets-the-id-of-one-that-the-person-just-deleted",
                    base.has(id),
                    false
                ) || !on_page(id),
                true
            ),
            false => planted_faults::fault!(
                "holon-file-sync::a-second-copy-of-a-line-has-the-id-of-a-deleted-one",
                hidden.contains_key(id),
                false
            ),
        }
    };
    own_ids(file, text, line)
        .find(|id| {
            !planted_faults::fault!(
                "holon-file-sync::a-second-copy-of-a-line-has-the-id-of-the-first-one",
                earlier(id),
                false
            )
        })
        .expect("a store has an end")
}

/// What each line means that is new, marked or missing in the file, or that
/// lives on another page. A line without an entry is a line of this file alone.
pub(crate) fn fates<'a>(b: &Between<'a>) -> BTreeMap<LineId, Fate<'a>> {
    let places = places(b.view);
    let mut out = BTreeMap::new();
    // The last sync is from before the open write, so it lacks the lines that
    // the write put into the file.
    let written = planted_faults::fault!(
        "holon-file-sync::a-line-that-only-the-open-write-names-is-not-looked-for",
        Some(&b.open),
        None
    );
    let ids: BTreeSet<&LineId> = (b.text.lines().chain(b.base.lines()))
        .chain(written.into_iter().flat_map(|open| open.lines()))
        .map(|l| &l.block.id)
        .chain(b.marks.keys())
        .collect();
    for id in ids {
        let lives = lives(&places, b.view, id);
        let fate = match b.text.by_id.get(id) {
            Some(line) => shown(b, line, &lives, &places),
            None => missing(b, id, &lives),
        };
        if let Some(fate) = fate {
            out.insert(id.clone(), fate);
        }
    }
    for up in above_page(b.view, b.page) {
        if let Some(fate) = out.get_mut(&up.id)
            && *fate == Fate::MovedHere
            && planted_faults::fault!(
                "holon-file-sync::a-line-goes-to-a-page-that-stands-below-it",
                true,
                false
            )
        {
            *fate = Fate::PageBelowIt;
        }
    }
    for (id, fate) in &mut out {
        if let Some((page, _)) = places.get(id)
            && *fate == Fate::MovedHere
            && planted_faults::fault!(
                "holon-file-sync::a-pasted-line-moves-out-of-another-document",
                in_another_document(b.view, page),
                false
            )
        {
            *fate = waits_for_the_cut(b, b.text.by_id[id]);
        }
    }
    for id in made_pages(b, &places, &out) {
        out.insert(id, Fate::PageBelowIt);
    }
    edited_copies(b, &places, &mut out);
    wait_together(b, &places, &mut out);
    one_note(b, &places, &mut out);
    out
}

/// The old page deletes the line first: one id in two documents would stop the
/// projection of the store.
fn waits_for_the_cut<'a>(b: &Between<'a>, line: &StoredBlock) -> Fate<'a> {
    let (left, original) = match b.marks.get(&line.block.id) {
        Some(LineMark::Waits {
            left: Some(left),
            original,
            ..
        }) => (left.saturating_sub(b.waited), original.as_deref()),
        _ => (COPY_WAITS, before_the_cut(b.holders, &line.block.id)),
    };
    // A copy beside a line that the user cut would lose what only that one has.
    let is_cut = planted_faults::fault!(
        "holon-file-sync::a-pasted-line-becomes-its-own-one-after-the-wait-although-its-line-was-cut",
        b.holders.iter().any(|h| h.has_cut(&line.block.id)),
        false
    );
    if left.is_zero() && !is_cut {
        let id = own_id(b.file, b.page, &b.text, &b.base, (b.view, b.hidden), line);
        return Fate::OwnLine { id };
    }
    Fate::CopyWaits { left, original }
}

/// No take-in read this paste before. One that was read waits for its original,
/// and the page to which Holon moves the line has it.
fn first_read(marks: &Marks, id: &LineId) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-paste-that-waits-takes-its-line-off-the-page-of-holon",
        !marks.contains_key(id),
        true
    )
}

/// The user cut the line from its old file and pasted it into this one, and
/// Holon moved it to this page or made it this page. So the file of the page is
/// not its original.
fn cut_as_a_line(b: &Between<'_>, id: &LineId, page: &PageId) -> bool {
    let cut = |h: &Holder<'_>| {
        matches!(&h.now, HolderNow::Text(text) if !text.order.is_empty() && !text.has(id))
            && h.synced(id).is_some()
            && !h.taken_out.contains(id)
    };
    planted_faults::fault!(
        "holon-file-sync::the-new-file-of-a-page-is-the-original-of-its-line-that-was-cut",
        b.text.has(id)
            && synced(&b.base, b.marks, id).is_none()
            && first_read(b.marks, id)
            && b.holders.iter().any(|h| h.page != page && cut(h)),
        false
    )
}

/// The pasted lines that Holon made a page, which had no file before the cut,
/// each with what stands below it on both sides: both sides moved it, and
/// Holon's place stands.
fn made_pages<'a>(
    b: &Between<'a>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    fates: &BTreeMap<LineId, Fate<'a>>,
) -> Vec<LineId> {
    let comes = |id: &LineId| fates.get(id) == Some(&Fate::MovedHere);
    let made = |id: &LineId| {
        let had_a_file = planted_faults::fault!(
            "holon-file-sync::a-page-whose-file-went-stands-over-a-file-that-shows-its-line",
            b.rows.iter().any(|row| row.page == id),
            false
        );
        let no_file = b.holders.iter().all(|h| h.page != id) || cut_as_a_line(b, id, id);
        comes(id) && places[id].0 == id && no_file && !had_a_file
    };
    let stays = |id: &&LineId| {
        let up = std::iter::successors(Some(*id), |id| b.text.parent(id));
        comes(id) && up.filter(|up| made(up)).any(|up| up == places[*id].0)
    };
    planted_faults::fault!(
        "holon-file-sync::a-page-that-holon-just-made-is-a-line-again-by-a-paste",
        fates.keys().filter(stays).cloned().collect(),
        Vec::new()
    )
}

/// The user cut the line from its file, and no other file has the original.
fn cut_by_the_user(holders: &[Holder<'_>], id: &LineId) -> bool {
    let lost = |h: &Holder<'_>| {
        matches!(&h.now, HolderNow::Text(text) if !text.has(id)) && h.synced(id).is_some()
    };
    holders.iter().any(lost) && !holders.iter().any(|h| h.has_original(id, None))
}

/// The line lives on `page` again, and only a write of Holon took it out of the
/// file of that page.
fn only_holon_took_it_out(holders: &[Holder<'_>], id: &LineId, page: &PageId) -> bool {
    (holders.iter()).any(|h| h.page == page && h.taken_out.contains(id))
        && !cut_by_the_user(holders, id)
}

/// The user did not cut the line of which a slot of another page has a copy.
/// `page`: where it lives, `None`: on the page of the slot by now.
pub(crate) fn original_stands(holders: &[Holder<'_>], id: &LineId, page: Option<&PageId>) -> bool {
    match page {
        Some(home) => {
            (holders.iter()).any(|h| h.has_original(id, page) || h.names_unread(id))
                || planted_faults::fault!(
                    "holon-file-sync::a-line-that-holon-took-out-of-its-file-counts-as-cut-for-a-slot",
                    only_holon_took_it_out(holders, id, home),
                    false
                )
        }
        None => !cut_by_the_user(holders, id),
    }
}

/// Holon moved the original onto the page of its copy, and the text of the copy
/// is no text that the line ever had: both stand, if the user did not cut the
/// original from its file.
/// Also when the copy is untouched and the old file shows an edit: that edit is
/// one of the original.
fn edited_copies<'a>(
    b: &Between<'a>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    fates: &mut BTreeMap<LineId, Fate<'a>>,
) {
    let mut pastes = BTreeSet::new();
    for (id, fate) in fates.iter_mut() {
        let Some((_, held)) = places.get(id).filter(|(page, _)| *page == b.page) else {
            continue;
        };
        let unread = *fate == Fate::OwnFile { base: None };
        if !unread && *fate != Fate::CopyIsLine || b.open.has(id) {
            continue;
        }
        let line = b.text.by_id[id];
        let own_id = own_id(b.file, b.page, &b.text, &b.base, (b.view, b.hidden), line);
        // The store has it from a take-in that stopped before the record.
        let made = places.get(&own_id).is_some_and(|(on, _)| *on == b.page) && !b.base.has(&own_id);
        if planted_faults::fault!(
            "holon-file-sync::an-edit-in-the-old-file-goes-over-the-untouched-paste-of-its-line",
            unread && made
                || fields(&line.block) == fields(&held.block)
                    && b.holders.iter().any(|h| h.has_edited(id)),
            false
        ) {
            *fate = Fate::OwnLine { id: own_id };
            pastes.insert(id.clone());
        }
    }
    // The lines below such a paste that nobody changed stay with the original.
    for (id, fate) in fates.iter_mut() {
        let mut above = std::iter::successors(b.text.parent(id), |up| b.text.parent(up));
        if *fate == (Fate::OwnFile { base: None })
            && places.get(id).is_some_and(|(page, _)| *page == b.page)
            && planted_faults::fault!(
                "holon-file-sync::a-line-below-an-untouched-paste-goes-with-the-paste",
                above.any(|up| pastes.contains(up)),
                false
            )
        {
            *fate = Fate::CopyIsLine;
        }
    }
    // Not Holon but a stopped take-in of this file put the paste here, so its
    // edit is one of the line.
    for (id, fate) in fates.iter_mut() {
        let Some((_, held)) = places.get(id).filter(|(page, _)| *page == b.page) else {
            continue;
        };
        let was =
            (b.base.by_id.get(id).copied()).filter(|was| fields(&was.block) == fields(&held.block));
        if let Some(was) = was
            && *fate == Fate::CopyIsLine
            && fields(&b.text.by_id[id].block) != fields(&held.block)
            && planted_faults::fault!(
                "holon-file-sync::an-edit-of-a-paste-that-a-stopped-take-in-made-the-line-stands-beside-it",
                b.stopped && b.holders.iter().all(|h| h.synced(id).is_none()),
                false
            )
        {
            *fate = Fate::OwnFile { base: Some(was) };
        }
    }
    let copied = LazyCell::new(|| copied(b));
    for (id, fate) in fates.iter_mut() {
        let Some((_, held)) = places.get(id).filter(|(page, _)| *page == b.page) else {
            continue;
        };
        if *fate != Fate::CopyIsLine {
            continue;
        }
        let line = b.text.by_id[id];
        let edited = || {
            fields(&line.block) != fields(&held.block)
                && !copied.sync_is_lost(held)
                && !matches!(
                    pasted(line, Some(held), &copied),
                    Pasted::Same(_) | Pasted::Old(_)
                )
        };
        let own_id = own_id(b.file, b.page, &b.text, &b.base, (b.view, b.hidden), line);
        // The store has it from a take-in that stopped before the record.
        let made = places.get(&own_id).is_some_and(|(on, _)| *on == b.page) && !b.base.has(&own_id);
        if planted_faults::fault!(
            "holon-file-sync::an-edited-copy-goes-over-its-line-that-holon-moved-onto-the-page",
            made || edited()
                && planted_faults::fault!(
                    "holon-file-sync::an-edited-copy-of-a-cut-line-that-holon-moved-here-stands-beside-it",
                    !cut_by_the_user(b.holders, id),
                    true
                ),
            false
        ) {
            *fate = Fate::OwnLine { id: own_id };
        }
    }
    // Holon moved the line here before this file was read with the paste. An
    // older store has no newer text than the paste, and a text that no other
    // file had can be older than an edit in one of them.
    for (id, fate) in fates.iter_mut() {
        let Some((_, held)) = places.get(id).filter(|(page, _)| *page == b.page) else {
            continue;
        };
        let Some(line) = b.text.by_id.get(id) else {
            continue;
        };
        let paste = pasted(line, Some(held), &copied);
        if *fate == (Fate::OwnFile { base: None })
            && !b.open.has(id)
            && !b.view.older_than_known
            && planted_faults::fault!(
                "holon-file-sync::a-paste-of-a-line-that-holon-moved-here-first-has-no-old-text",
                planted_faults::fault!(
                    "holon-file-sync::a-text-in-no-known-file-goes-over-a-line-that-holon-moved-here-first",
                    matches!(paste, Pasted::Same(_) | Pasted::Old(_)),
                    paste != Pasted::NoBase
                ),
                false
            )
        {
            *fate = Fate::CopyIsLine;
        }
    }
}

/// The blocks above this page.
pub(crate) fn above_page<'a>(view: &'a StoreView, page: &PageId) -> &'a [Block] {
    (view.pages.iter())
        .find_map(|view| match view {
            PageView::Loaded { above, blocks, .. } if blocks[0].block.id == *page => {
                Some(above.as_slice())
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// A line that Holon moved with the one above it is told with that one.
fn one_note<'a>(
    b: &Between<'a>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    fates: &mut BTreeMap<LineId, Fate<'a>>,
) {
    let went_along = |id: &LineId| {
        let up = &places[id].1.place.parent;
        let was = synced(&b.base, b.marks, id).or(b.base.by_id.get(id).copied());
        let was = was.or(b.open.by_id.get(id).copied());
        let was = was.expect("the file had the line");
        fates.get(up) == Some(&Fate::PutBack) && was.place.parent == *up
    };
    let along: Vec<LineId> = (fates.iter())
        .filter(|(id, fate)| **fate == Fate::PutBack && went_along(id))
        .map(|(id, _)| id.clone())
        .collect();
    if planted_faults::fault!(
        "holon-file-sync::each-line-of-a-deleted-section-that-holon-moved-has-a-note",
        true,
        false
    ) {
        fates.extend(along.into_iter().map(|id| (id, Fate::HolonMoved)));
    }
}

/// The lines above on the same page, the nearest one first.
fn above<'a>(
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    id: &LineId,
) -> impl Iterator<Item = &'a LineId> {
    let line = move |id: &LineId| places.get(id).filter(|(page, _)| *page != id);
    let up = move |id: &LineId| line(id).map(|(_, b)| &b.place.parent);
    std::iter::successors(up(id), move |id| up(id)).filter(move |id| line(id).is_some())
}

/// The fate of a line that the file shows.
fn shown<'a>(
    b: &Between<'a>,
    line: &'a StoredBlock,
    lives: &Lives<'a>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
) -> Option<Fate<'a>> {
    let id = &line.block.id;
    if let Some(was) = cut_copy(&b.base, b.marks, &b.text, id) {
        return Some(match lives {
            Lives::On(page, _) if *page != b.page => Fate::HolonMoved,
            _ => Fate::OwnFile { base: Some(was) },
        });
    }
    let copy = matches!(
        b.marks.get(id),
        Some(LineMark::Copy | LineMark::CutCopy | LineMark::Waits { .. })
    );
    let base = synced(&b.base, b.marks, id);
    let page = match lives {
        Lives::On(page, _) if *page == b.page => {
            return if copy && base.is_none() {
                Some(planted_faults::fault!(
                    "holon-file-sync::a-copy-that-holon-moved-onto-its-page-stays-a-new-line",
                    Fate::CopyIsLine,
                    Fate::OwnFile { base: None }
                ))
            } else {
                // A line that waited and is back again.
                (base.is_none() || copy).then_some(Fate::OwnFile { base })
            };
        }
        Lives::On(page, held) => {
            let as_in_store = || {
                fields(&line.block) == fields(&held.block)
                    && base.is_some_and(|base| fields(&base.block) != fields(&line.block))
                    && (b.holders.iter().any(|h| h.has_original(id, Some(page)))
                        || planted_faults::fault!(
                            "holon-file-sync::a-line-cut-from-its-new-file-and-pasted-over-its-old-text-stays-there",
                            cut_there(b.holders, id, page),
                            false
                        ))
            };
            // Another take-in saw the cut, and that Holon had moved the line.
            let cut_seen = matches!(
                b.marks.get(id),
                Some(LineMark::Waits {
                    was: Some(_),
                    left: Some(_),
                    ..
                })
            );
            let pasted = base.is_none()
                || copy && !cut_seen
                || planted_faults::fault!(
                    "holon-file-sync::a-copy-pasted-over-the-old-text-of-its-line-is-an-edit",
                    as_in_store(),
                    false
                );
            if !pasted {
                return Some(moved_away(b, id, page));
            }
            Some(*page)
        }
        // The deletion can still be lost: the record of the old file has it
        // when the disk has it.
        Lives::Deleted | Lives::Unknown
            if base.is_none()
                && planted_faults::fault!(
                    "holon-file-sync::only-a-view-that-names-two-documents-waits-for-the-save-of-a-cut",
                    b.view.has_shares,
                    b.view.holds.len() > 1
                )
                && planted_faults::fault!(
                    "holon-file-sync::a-line-is-made-in-one-document-before-the-other-one-lost-it",
                    b.holders.iter().any(|h| h.has_cut(id)),
                    false
                ) =>
        {
            let original = before_the_cut(b.holders, id);
            return Some(Fate::CopyWaits {
                left: Duration::ZERO,
                original,
            });
        }
        Lives::Deleted if copy => None,
        // The original can come back with an edit of its file.
        Lives::Deleted | Lives::Unknown
            if planted_faults::fault!(
                "holon-file-sync::a-pasted-line-that-holon-deleted-does-not-wait",
                base.is_none()
                    && (b.holders.iter()).any(|h| h.has_original(id, None) || h.names_unread(id)),
                false
            ) =>
        {
            None
        }
        Lives::Deleted | Lives::Unknown => {
            return (base.is_none() || copy).then_some(Fate::OwnFile { base });
        }
    };
    // Nobody pasted it: a write of Holon brought it, and the store lost the
    // change behind that write. The other file still has the text from before.
    let holon_wrote_it = base.is_none() && !copy && b.open.has(id);
    if planted_faults::fault!(
        "holon-file-sync::a-line-that-an-open-write-brought-is-a-paste-for-an-older-store",
        holon_wrote_it && b.view.older_than_known,
        false
    ) {
        return Some(match page {
            Some(_) => Fate::MovedHere,
            None => Fate::OwnFile { base: None },
        });
    }
    // The user edited the file after that write, and Holon moved the line on.
    if let Some(page) = page
        && planted_faults::fault!(
            "holon-file-sync::a-line-that-an-open-write-brought-is-a-paste-beside-an-edit",
            holon_wrote_it,
            false
        )
    {
        return Some(moved_away(b, id, page));
    }
    let on: BTreeSet<&FileKey> = (b.holders.iter())
        .filter(|h| {
            h.names_unread(id)
                && planted_faults::fault!(
                    "holon-file-sync::a-pasted-line-waits-for-ever-for-a-placeholder",
                    !h.silent,
                    true
                )
        })
        .map(|h| h.file)
        .collect();
    if planted_faults::fault!(
        "holon-file-sync::a-pasted-line-does-not-wait-for-a-file-that-cannot-be-read",
        !on.is_empty(),
        false
    ) {
        return Some(Fate::WaitsForUnread { on });
    }
    // Then a file that shows it still has the text from before Holon moved it.
    let cut = planted_faults::fault!(
        "holon-file-sync::an-old-file-that-holon-has-not-written-yet-has-the-original",
        page.is_some_and(|page| cut_there(b.holders, id, page)),
        false
    ) || page.is_some_and(|page| (b.cut_under_write)(id, page));
    // No news of the original can come from a file that is taken in, and that
    // file may wait for a line of this one.
    let settled = |h: &Holder<'_>| {
        planted_faults::fault!(
            "holon-file-sync::two-copies-of-deleted-lines-wait-for-each-other",
            matches!(lives, Lives::Deleted) && h.synced(id).is_some() && h.all_taken_in(),
            false
        )
    };
    let made = page.filter(|page| cut_as_a_line(b, id, page));
    let mut originals = b.holders.iter().filter(|h| {
        !cut && h.has_original(id, page)
            && made != Some(h.page)
            && !settled(h)
            && planted_faults::fault!(
                "holon-file-sync::only-a-file-with-the-same-parent-counts-as-the-original",
                true,
                matches!(&h.now, HolderNow::Text(t)
                    if t.by_id[id].place.parent == line.place.parent)
            )
    });
    let Some(original) = originals.next() else {
        return Some(match page {
            Some(page)
                if planted_faults::fault!(
                    "holon-file-sync::a-copy-of-a-line-that-holon-took-out-of-its-file-is-a-move",
                    only_holon_took_it_out(b.holders, id, page),
                    false
                ) =>
            {
                Fate::OwnLine {
                    id: own_id(b.file, b.page, &b.text, &b.base, (b.view, b.hidden), line),
                }
            }
            Some(_) => Fate::MovedHere,
            None => planted_faults::fault!(
                "holon-file-sync::a-copy-goes-when-holon-deleted-its-original",
                Fate::CopyIsLine,
                Fate::OwnFile { base: Some(line) }
            ),
        });
    };
    if planted_faults::fault!(
        "holon-file-sync::a-copied-line-moves-at-once",
        false,
        page.is_some()
    ) {
        return Some(Fate::MovedHere);
    }
    let (left, as_pasted) = match b.marks.get(id) {
        Some(LineMark::Waits {
            left: Some(left),
            original,
            ..
        }) => (left.saturating_sub(b.waited), original.as_deref()),
        // The original can have changed since the paste.
        Some(_) => (COPY_WAITS, None),
        None => match &original.now {
            HolderNow::Text(text) => (COPY_WAITS, text.by_id.get(id).copied()),
            HolderNow::Unread(_) => (COPY_WAITS, None),
        },
    };
    let taken_in = std::iter::once(original)
        .chain(originals)
        .all(|h| h.synced(id).is_some() && h.all_taken_in());
    let own = left.is_zero()
        && planted_faults::fault!(
            "holon-file-sync::a-copy-becomes-its-own-line-beside-an-unread-save-of-the-original",
            taken_in,
            true
        );
    // Without its page it is no copy of a line of the store.
    let Some(_) = page else {
        return Some(Fate::CopyWaits {
            left,
            original: as_pasted,
        });
    };
    let own_id = own_id(b.file, b.page, &b.text, &b.base, (b.view, b.hidden), line);
    // The store has it from a take-in that stopped before the record.
    let made = planted_faults::fault!(
        "holon-file-sync::a-copy-that-a-stopped-take-in-made-its-own-line-waits-again",
        places.get(&own_id).is_some_and(|(on, _)| *on == b.page) && !b.base.has(&own_id),
        false
    );
    Some(if own || made {
        Fate::OwnLine { id: own_id }
    } else {
        Fate::CopyWaits {
            left,
            original: as_pasted,
        }
    })
}

/// Holon moved the line off one that `compared` lacks because it went to
/// another file. `compared` has the line further up, as if nobody had moved it.
/// `base`: the text of the last sync with that line. `page`: the page of the
/// store.
pub(crate) fn holon_moved_it_off(
    id: &LineId,
    base: &Side<'_>,
    compared: &Side<'_>,
    marks: &Marks,
    page: &Side<'_>,
) -> bool {
    let was = match marks.get(id) {
        Some(LineMark::Waits { was: Some(was), .. }) => Some(&**was),
        Some(_) => None,
        // The core itself takes a line off one with a mark.
        None => (base.by_id.get(id).copied()).filter(|b| !marks.contains_key(&b.place.parent)),
    };
    let Some(up) = was.map(|was| &was.place.parent) else {
        return false;
    };
    !compared.has(up) && (page.by_id.get(id)).is_some_and(|held| held.place.parent != *up)
}

/// The file of `page`, where the line lives, had it and lacks it now.
pub(crate) fn cut_there(holders: &[Holder<'_>], id: &LineId, page: &PageId) -> bool {
    holders.iter().find(|h| h.page == page).is_some_and(|h| {
        matches!(&h.now, HolderNow::Text(text) if !text.has(id)) && h.synced(id).is_some()
    })
}

/// The user cut the line from the file of `page`, where it lives, and it waits
/// there for the files that show it. These are the ones beside the file of the
/// job. `None`: it does not wait there.
pub(crate) fn cut_line_is_also_in<'a>(
    holders: &[Holder<'a>],
    id: &LineId,
    page: &PageId,
) -> Option<Vec<&'a FileKey>> {
    let (new, third): (Vec<_>, Vec<_>) = holders.iter().partition(|h| h.page == page);
    new.iter()
        .any(|h| {
            matches!(&h.now, HolderNow::Text(text) if !text.has(id))
                && matches!(h.marks.get(id), Some(LineMark::Waits { was: Some(_), .. }))
        })
        .then(|| {
            (third.into_iter())
                .filter(|h| {
                    planted_faults::fault!(
                        "holon-file-sync::two-files-that-owe-a-write-wait-for-each-other",
                        h.has_new(id),
                        h.has_new(id) || h.shows(id)
                    )
                })
                .map(|h| h.file)
                .collect()
        })
}

/// The file has a line of its last sync that lives on `page` now. When the user
/// cut it there and pasted it nowhere, this file has the last one.
fn moved_away<'a>(b: &Between<'a>, id: &LineId, page: &PageId) -> Fate<'a> {
    let pasted = || b.holders.iter().any(|h| h.has_new(id));
    // The record of that file ended, so it is no holder.
    let page_went = planted_faults::fault!(
        "holon-file-sync::a-line-stays-a-page-when-the-record-of-its-file-ended",
        id == page && b.rows.iter().any(|row| row.page == page),
        false
    );
    let last_one = (page_went || cut_there(b.holders, id, page))
        && planted_faults::fault!(
            "holon-file-sync::a-line-goes-back-to-its-old-file-beside-a-paste",
            !pasted(),
            true
        );
    // The store lost the change that brought the line here.
    let place_is_old = b.view.older_than_known && never_came(b, id, page);
    if planted_faults::fault!(
        "holon-file-sync::a-line-cut-from-its-new-file-stays-there-beside-the-old-file",
        last_one,
        false
    ) || planted_faults::fault!(
        "holon-file-sync::a-line-goes-back-to-the-page-that-an-older-store-names",
        place_is_old,
        false
    ) || planted_faults::fault!(
        "holon-file-sync::a-line-apart-from-a-line-that-is-a-page-again-goes-along-with-it",
        stands_apart(b, id, page),
        false
    ) {
        Fate::MovedHere
    } else {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-holon-moved-goes-back-to-its-old-file",
            Fate::HolonMoved,
            Fate::MovedHere
        )
    }
}

/// The store has the line on `page`, and no file of that page had it.
fn never_came(b: &Between<'_>, id: &LineId, page: &PageId) -> bool {
    match file_of(b, page) {
        Some(h @ Holder { now: HolderNow::Text(text), .. }) => {
            !text.has(id) && h.synced(id).is_none()
        }
        // The page lost its path, perhaps to the page of this very job, and
        // nobody read its file at the new one.
        at_no_path => planted_faults::fault!(
            "holon-file-sync::a-line-goes-to-the-page-of-an-older-store-whose-file-nobody-read",
            at_no_path.is_none_or(|h| {
                // The file of this job names its own lines, not those of the page.
                let is_own = planted_faults::fault!(
                    "holon-file-sync::the-new-text-at-the-old-path-of-a-page-names-lines-of-the-page",
                    h.file == b.file,
                    false
                );
                (is_own || !h.names_unread(id)) && h.synced(id).is_none()
            }),
            false
        ),
    }
}

/// The lines of the last sync that go to another page, by that page, when
/// nobody knows if Holon moved them or if the store lost the move to this file.
pub(crate) fn moves_in_doubt(
    b: &Between<'_>,
    fates: &BTreeMap<LineId, Fate<'_>>,
) -> BTreeMap<PageId, BTreeSet<LineId>> {
    let mut out: BTreeMap<PageId, BTreeSet<LineId>> = BTreeMap::new();
    for (id, fate) in fates {
        if let Some(LineNow::Elsewhere { page, .. }) = b.view.lines.get(id)
            && *fate == Fate::HolonMoved
            && b.text.has(id)
            && synced(&b.base, b.marks, id).is_some()
            && planted_faults::fault!(
                "holon-file-sync::a-line-that-holon-moved-into-a-file-is-told-as-one-in-doubt",
                never_came(b, id, page),
                true
            )
        {
            out.entry(page.clone()).or_default().insert(id.clone());
        }
    }
    out
}

/// A line of this file is a page again with its old file, and took along what
/// stood below it. This file shows the line apart from it, so the user moved
/// it.
fn stands_apart(b: &Between<'_>, id: &LineId, page: &PageId) -> bool {
    let up = |id: &LineId| {
        let mut lines = b.whole_base.iter().skip(1);
        lines
            .find(|line| line.block.id == *id)
            .map(|line| &line.place.parent)
    };
    // A write of Holon can have put it into the file of the page already.
    let by_holon = |h: &Holder<'_>| h.shows(id) && h.synced(id).is_some() && !h.by_user;
    b.marks.get(page) == Some(&LineMark::Copy)
        && !b.text.has(page)
        && std::iter::successors(up(id), |id| up(id)).any(|above| above == page)
        && (b.holders.iter())
            .all(|h| !h.names_unread(id) && (!h.shows(id) || *h.page == *page && by_holon(h)))
}

/// The fate of a line that the file does not show.
fn missing<'a>(b: &Between<'a>, id: &LineId, lives: &Lives<'a>) -> Option<Fate<'a>> {
    let Lives::On(page, in_store) = lives else {
        return None;
    };
    if *page == b.page {
        // The line left the other page, so the text here is its base now.
        // Alone the file can be the save of an old buffer, so the line stays.
        let written = planted_faults::fault!(
            "holon-file-sync::a-line-cut-after-a-stopped-write-counts-as-never-there",
            (b.open.by_id.get(id).copied()).filter(|_| b.holders.iter().any(|h| h.shows(id))),
            None
        );
        let was = synced(&b.base, b.marks, id)
            .or(planted_faults::fault!(
                "holon-file-sync::a-line-that-was-a-copy-once-cannot-be-deleted",
                b.base.by_id.get(id).copied(),
                None
            ))
            .or(written);
        let on: BTreeSet<&FileKey> = b
            .holders
            .iter()
            .filter(|h| {
                h.shows(id)
                    && planted_faults::fault!(
                        "holon-file-sync::a-cut-line-stays-for-a-paste-in-another-document",
                        !in_another_document(b.view, h.page),
                        true
                    )
                    || planted_faults::fault!(
                        "holon-file-sync::a-cut-line-goes-while-a-file-that-names-it-cannot-be-read",
                        h.names_unread(id),
                        false
                    )
            })
            .map(|h| h.file)
            .collect();
        let back = !on.is_empty() && b.in_doubt && back_in_doubt(b.whole_base, b.marks, in_store);
        let was = was.or(back.then_some(*in_store))?;
        if (b.stays)(id) {
            return Some(Fate::OwnFile { base: Some(was) });
        }
        let held = planted_faults::fault!(
            "holon-file-sync::a-cut-line-goes-while-another-file-has-it",
            !on.is_empty(),
            false
        );
        return Some(if held {
            let (was, in_doubt) = before_copy(b, was, in_store);
            Fate::NotDeleted { on, was, in_doubt }
        } else if planted_faults::fault!(
            "holon-file-sync::a-line-that-went-with-its-file-goes-when-its-paste-is-cut",
            went_with_file(b.marks.get(id)),
            false
        ) {
            // Only the store has it, as a line that Holon made.
            return None;
        } else {
            Fate::OwnFile { base: Some(was) }
        });
    }
    if synced(&b.base, b.marks, id).is_none() {
        // A stop took the move of Holon out of the store after its write.
        let page_shows = |h: &Holder<'_>| h.page == *page && h.shows(id);
        // Another take-in moved or deleted it, so nothing came back.
        let by_a_user = planted_faults::fault!(
            "holon-file-sync::a-line-that-a-paste-took-from-an-open-write-is-told-as-put-back",
            b.marks.get(id) == Some(&LineMark::Copy),
            false
        );
        if planted_faults::fault!(
            "holon-file-sync::a-line-cut-after-a-write-whose-move-is-lost-has-no-note",
            b.open.has(id) && !by_a_user && b.holders.iter().any(page_shows),
            false
        ) {
            return Some(Fate::PutBack);
        }
        // The copy that waited here was the last one that a file showed.
        let waits = |base: &Side<'_>, marks: &Marks| {
            base.has(id) && matches!(marks.get(id), Some(LineMark::Waits { .. }))
        };
        let last_one = waits(&b.base, b.marks)
            && !b.holders.iter().any(|h| {
                let named = h.shows(id) || h.names_unread(id);
                let had = h.synced(id).is_some() || h.page == *page && h.base.has(id);
                named || had || waits(&h.base, h.marks)
            });
        return planted_faults::fault!(
            "holon-file-sync::the-last-copy-of-a-line-that-holon-moved-is-cut-without-a-note",
            last_one,
            false
        )
        .then_some(Fate::PutBack);
    }
    // On its own page a line is no copy, whatever the mark says. A file that
    // shows it since its last sync has it from Holon.
    // A file of this page at its old path is no other file.
    let others = b.holders.iter().filter(|h| {
        planted_faults::fault!(
            "holon-file-sync::the-old-path-of-a-renamed-file-is-another-file-with-its-lines",
            h.page != b.page,
            true
        )
    });
    let known = others.into_iter().any(|h| {
        let had = h.synced(id).is_some() || (h.page == *page && h.base.has(id));
        h.names_unread(id)
            || if h.shows(id) {
                planted_faults::fault!(
                    "holon-file-sync::a-deleted-line-comes-back-without-a-note-when-its-new-file-has-it",
                    h.synced(id).is_none(),
                    true
                )
            } else {
                had
            }
    });
    // The take-in of the paste needs this last sync.
    let pasted: BTreeSet<&FileKey> = (b.holders.iter())
        .filter(|h| h.page != b.page && h.page != *page && h.shows(id) && h.synced(id).is_none())
        .filter(|h| first_read(h.marks, id))
        .map(|h| h.file)
        .collect();
    if let Some(was) = synced(&b.base, b.marks, id)
        && planted_faults::fault!(
            "holon-file-sync::a-file-forgets-the-cut-line-that-holon-made-a-page",
            !pasted.is_empty(),
            false
        )
    {
        return Some(Fate::NotDeleted {
            on: pasted,
            was: was.clone(),
            in_doubt: false,
        });
    }
    Some(planted_faults::fault!(
        "holon-file-sync::a-line-deleted-here-and-moved-by-holon-stays-without-a-note",
        if known {
            Fate::HolonMoved
        } else {
            Fate::PutBack
        },
        Fate::HolonMoved
    ))
}

/// The line of the last sync that a mark keeps. What the user typed in a copy
/// that waited never came into the store, so an older text of the line is it.
/// When no file has one, it is the text of the copy, in doubt: Holon can have
/// changed the line since.
fn before_copy(b: &Between<'_>, was: &StoredBlock, held: &StoredBlock) -> (StoredBlock, bool) {
    let id = &was.block.id;
    let shown = planted_faults::fault!(
        "holon-file-sync::a-cut-line-is-compared-with-values-that-its-file-cannot-show",
        (b.shown_store)(id),
        None
    );
    // A line that a stopped take-in brought back has no other text than the
    // store.
    let is_held = planted_faults::fault!(
        "holon-file-sync::a-line-that-a-stopped-take-in-brought-back-differs-from-itself",
        fields(&was.block) == fields(&held.block),
        false
    );
    let held = shown.as_ref().unwrap_or(held);
    let in_store = |text: &StoredBlock| fields(&text.block) == fields(&held.block);
    if is_held
        || in_store(was)
        || planted_faults::fault!(
            "holon-file-sync::the-new-text-of-a-copy-that-waited-counts-as-known-to-the-store",
            synced(&b.base, b.marks, id).is_some(),
            true
        )
    {
        // The file that has the line now is compared with this text later.
        if planted_faults::fault!(
            "holon-file-sync::a-cut-line-has-a-sure-last-sync-after-a-stopped-take-in",
            b.in_doubt && !has_all_of(held, was, b.is_layout),
            false
        ) {
            if has_all_of(was, held, b.is_layout) {
                return (at_copy(held, was), false);
            }
            let pasted = |h: &Holder<'_>| match &h.now {
                HolderNow::Text(text) => (text.by_id.get(id))
                    .is_some_and(|line| fields(&line.block) == fields(&was.block)),
                HolderNow::Unread(names) => names.contains(id),
            };
            return (was.clone(), b.holders.iter().any(pasted));
        }
        return (was.clone(), false);
    }
    let mut known = b.holders.iter().filter_map(|h| h.synced(id));
    match (known.clone().find(|text| in_store(text))).or_else(|| known.next()) {
        Some(text) => (at_copy(text, was), false),
        None => planted_faults::fault!(
            "holon-file-sync::the-text-of-the-store-counts-as-the-last-sync-of-a-copy",
            (was.clone(), true),
            (at_copy(held, was), false)
        ),
    }
}

/// The text at the place of the copy.
/// `one` with only the words and the properties that `other` has too.
fn in_both(one: &StoredBlock, other: &StoredBlock) -> StoredBlock {
    let mut out = one.clone();
    let mut left: Vec<&str> = other.block.content.split_whitespace().collect();
    let words = one.block.content.split_whitespace().filter(|word| {
        let at = left.iter().position(|w| w == word);
        at.map(|at| left.swap_remove(at)).is_some()
    });
    out.block.content = words.collect::<Vec<_>>().join(" ");
    let theirs = &other.block.properties;
    (out.block.properties).retain(|key, value| theirs.get(key) == Some(value));
    out
}

pub(crate) fn at_copy(text: &StoredBlock, copy: &StoredBlock) -> StoredBlock {
    let mut out = text.clone();
    out.block.parent_id = copy.block.parent_id.clone();
    out.place = copy.place.clone();
    out
}

/// A deleted line takes the lines below it along, so all missing lines of one
/// section wait while one of them waits.
fn wait_together<'a>(
    b: &Between<'a>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    fates: &mut BTreeMap<LineId, Fate<'a>>,
) {
    if planted_faults::fault!(
        "holon-file-sync::a-cut-parent-goes-while-its-child-waits-for-the-other-file",
        false,
        true
    ) {
        return;
    }
    let gone: Vec<(&LineId, &StoredBlock)> = places
        .iter()
        .filter(|(id, (page, _))| *page == b.page && !b.text.has(id) && !(b.stays)(id))
        .filter_map(|(id, _)| match fates.get(*id) {
            Some(Fate::OwnFile { base: Some(was) }) => Some((*id, *was)),
            _ => None,
        })
        .collect();
    loop {
        let more: Vec<(LineId, Fate<'a>)> = gone
            .iter()
            .filter(|(id, _)| matches!(fates[*id], Fate::OwnFile { .. }))
            .filter_map(|(id, was)| {
                let on: BTreeSet<&FileKey> = fates
                    .iter()
                    .filter(|(other, _)| {
                        above(places, id).any(|up| up == *other)
                            || above(places, other).any(|up| up == *id)
                    })
                    .filter_map(|(_, fate)| match fate {
                        Fate::NotDeleted { on, .. } => Some(on),
                        _ => None,
                    })
                    .flatten()
                    .copied()
                    .collect();
                (!on.is_empty()).then(|| {
                    let (was, in_doubt) = before_copy(b, was, places[id].1);
                    ((*id).clone(), Fate::NotDeleted { on, was, in_doubt })
                })
            })
            .collect();
        if more.is_empty() {
            return;
        }
        fates.extend(more);
    }
}

/// The texts that the user can have copied a line from, the oldest one first.
pub(crate) struct Copied<'a> {
    /// The lines of the last sync of the file itself.
    own: BTreeMap<&'a LineId, &'a StoredBlock>,
    /// The copies that waited, as they were at the last sync, when their line
    /// is on their page now or an old text of their own file has them: nobody
    /// knows if the text is older than the one of the line, when the line has
    /// changed since the paste. With the line at that time, if it is known.
    waited: BTreeMap<&'a LineId, (&'a StoredBlock, Option<&'a StoredBlock>)>,
    others: Vec<BTreeMap<&'a LineId, &'a StoredBlock>>,
    /// The lines that the user cut from the file of their page while an older
    /// file shows them unchanged: that text must not go with an edit.
    still_shown: BTreeSet<&'a LineId>,
    /// The lines that went with the file of their page: an edited paste is no
    /// edit of them, and nobody cut them.
    with_file: BTreeSet<&'a LineId>,
    /// The lines that a file of [`Holder::in_doubt`] lost: nobody knows if the
    /// text of the store came from that file or from Holon.
    in_doubt: Vec<(&'a LineId, &'a StoredBlock)>,
    /// The lines that a file of [`Holder::by_user`] lost, as the user had saved
    /// them there.
    by_user: BTreeMap<&'a LineId, &'a StoredBlock>,
    /// As [`Between::by_user`], for `own`.
    own_by_user: bool,
    /// The lines that a last sync has. Another line of `others` is known only
    /// from a slot: it can be older than an edit in a file that lost the line.
    synced: BTreeSet<&'a LineId>,
    /// The lines whose text in the store came off a file and is in no last sync
    /// of another one: a file can have brought it back, and not the user of
    /// Holon.
    back_from_slot: BTreeSet<&'a LineId>,
    /// The lines of [`LineMark::Copy`], as the file had them at its last sync,
    /// or as it shows them now when that sync lacks them.
    went_from_here: BTreeMap<&'a LineId, &'a StoredBlock>,
    is_layout: &'a dyn Fn(&str) -> bool,
    sync_in_doubt: bool,
    /// The lines that no file with them in its last sync shows now.
    left: BTreeSet<&'a LineId>,
    /// Of the record that gives the last text in `others`.
    syncs: BTreeMap<&'a LineId, SyncNow<'a>>,
}

impl<'a> Copied<'a> {
    fn texts_of(&self, id: &LineId) -> impl DoubleEndedIterator<Item = &'a StoredBlock> + Clone {
        (std::iter::once(&self.own).chain(&self.others)).filter_map(move |t| t.get(id).copied())
    }

    /// The store can have gone back behind the last sync of the line, so an
    /// unchanged line of the file can be newer than the one of the store.
    fn sync_is_lost(&self, store: &StoredBlock) -> bool {
        let newest = self.texts_of(&store.block.id).last();
        planted_faults::fault!(
            "holon-file-sync::a-moved-line-gets-the-old-text-of-a-store-that-lost-its-last-sync",
            (self.sync_in_doubt || self.syncs.get(&store.block.id) == Some(&SyncNow::PerhapsLost))
                && newest.is_some_and(|t| fields(&t.block) != fields(&store.block)),
            false
        )
    }

    /// The store must say if it still has this version: `line` is as at the
    /// last sync of its old file, and the store shows another text.
    pub fn asks(&self, line: &StoredBlock, store: &StoredBlock) -> Option<&'a StoreVersion> {
        let id = &line.block.id;
        let Some(SyncNow::NotAsked(version)) = self.syncs.get(id) else {
            return None;
        };
        let values = |b: &StoredBlock| values_of(&b.block, self.is_layout);
        let newest = values(self.texts_of(id).last()?);
        (!self.sync_in_doubt && newest == values(line) && newest != values(store))
            .then_some(*version)
    }
}

impl Copied<'_> {
    /// `line` is as the last sync of a file whose take-in stopped, and `held`
    /// lacks a word or a value of it: Holon can have deleted that.
    pub fn words_in_doubt(&self, line: &StoredBlock, held: &StoredBlock) -> bool {
        planted_faults::fault!(
            "holon-file-sync::the-last-sync-of-another-file-is-sure-after-a-stopped-take-in",
            (self.in_doubt.iter()).any(|(id, text)| {
                **id == line.block.id && fields(&text.block) == fields(&line.block)
            }),
            false
        ) && !has_all_of(held, line, self.is_layout)
    }
}

/// [`fields`] without the form in which a file wrote them.
pub(crate) fn values_of(
    block: &Block,
    is_layout: &dyn Fn(&str) -> bool,
) -> BTreeMap<String, Value> {
    let mut values = fields(block);
    values.retain(|key, _| !is_layout(key));
    values
}

/// The user changed the line with the text of the store before them: it has
/// each word of the store, and nothing that only an older text has.
fn knows_the_store<'a>(
    line: &StoredBlock,
    store: &StoredBlock,
    mut older: impl Iterator<Item = &'a StoredBlock> + Clone,
    is_layout: &dyn Fn(&str) -> bool,
) -> bool {
    let others = |b: &StoredBlock| {
        let mut values = values_of(&b.block, is_layout);
        values.remove("content");
        values
    };
    let (mine, held) = (others(line), others(store));
    let olds: Vec<_> = older.clone().map(others).collect();
    let values_are_new = (mine.keys().chain(held.keys())).all(|key| {
        mine.get(key) == held.get(key) || olds.iter().all(|old| old.get(key) == held.get(key))
    });
    let count = |b: &StoredBlock, word: &str| crate::lines::count(&b.block.content, word);
    let words = |b: &'a StoredBlock| b.block.content.split_whitespace();
    values_are_new
        && (store.block.content.split_whitespace())
            .all(|word| count(line, word) >= count(store, word))
        && older.all(|old| {
            words(old).all(|word| {
                count(old, word) <= count(store, word) || count(line, word) <= count(store, word)
            })
        })
}

/// The user took words out of the newest text and typed none. What an older
/// text has too can come from that one, but an emptied line lost the words of
/// the newest.
fn only_took_out<'a>(
    line: &StoredBlock,
    newest: &StoredBlock,
    mut texts: impl Iterator<Item = &'a StoredBlock>,
    is_layout: &dyn Fn(&str) -> bool,
) -> bool {
    has_all_of(newest, line, is_layout)
        && (line.block.content.trim().is_empty()
            || planted_faults::fault!(
                "holon-file-sync::a-part-of-an-older-text-of-a-carried-line-is-a-part-of-the-newest",
                texts.all(|old| {
                    has_all_of(old, newest, is_layout) || !has_all_of(old, line, is_layout)
                }),
                true
            ))
}

/// The files that show a line now come last: theirs is the newest text.
pub(crate) fn copied<'a>(b: &Between<'a>) -> Copied<'a> {
    let waits = |id: &LineId| matches!(b.marks.get(id), Some(LineMark::Waits { was: None, .. }));
    // The copy itself, from before a write of its file.
    let own_copy = |old: &Side<'_>, id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-copy-that-waited-over-a-write-of-its-file-is-an-old-text",
            old.order[0].block.id == *b.page && waits(id),
            false
        )
    };
    let slots = b.slots.iter().map(|old| {
        (old.text.lines().map(|l| (&l.block.id, l)))
            .filter(|(id, _)| !own_copy(&old.text, id) && !old.copies.contains(*id))
            .collect()
    });
    let record = |base: &Side<'a>, marks: &'a Marks| {
        (base.lines().map(|l| &l.block.id))
            .chain(marks.keys())
            .filter_map(|id| Some((id, synced(base, marks, id)?)))
            .collect()
    };
    // The last sync of a page without a file does not say if the user cut the
    // line there or copied it.
    let of_rows = planted_faults::fault!(
        "holon-file-sync::the-last-sync-of-a-page-without-a-file-is-an-old-text-of-a-pasted-line",
        &[],
        b.rows
    );
    let records = (b.holders.iter().chain(of_rows)).map(|h| record(&h.base, h.marks));
    let syncs = (b.holders.iter())
        .flat_map(|h| {
            let ids = h.base.lines().map(|l| &l.block.id).chain(h.marks.keys());
            ids.filter(|id| h.synced(id).is_some())
                .map(|id| (id, h.sync))
        })
        .collect();
    let has_left = |id: &LineId| {
        (b.holders.iter().filter(|h| h.synced(id).is_some()))
            .all(|h| matches!(&h.now, HolderNow::Text(now) if !now.by_id.contains_key(id)))
    };
    let left = (b.holders.iter())
        .flat_map(|h| h.base.lines().map(|l| &l.block.id))
        .filter(|id| has_left(id))
        .collect();
    let places = places(b.view);
    let waited = (b.marks.keys())
        .filter(|id| {
            waits(id)
                && (places.get(id).is_some_and(|(page, _)| *page == b.page)
                    || (b.slots.iter()).any(|old| old.text.has(id) && own_copy(&old.text, id)))
        })
        .filter_map(|id| {
            let original = match b.marks.get(id) {
                Some(LineMark::Waits { original, .. }) => original.as_deref(),
                _ => None,
            };
            Some((id, (*b.base.by_id.get(id)?, original)))
        })
        .collect();
    let unchanged = |h: &Holder<'_>, id: &LineId| match (&h.now, h.synced(id)) {
        (HolderNow::Text(text), Some(was)) => {
            (text.by_id.get(id)).is_some_and(|now| fields(&now.block) == fields(&was.block))
        }
        _ => false,
    };
    let still_shown = (b.text.lines().map(|l| &l.block.id))
        .filter(|id| {
            places
                .get(id)
                .is_some_and(|(page, _)| cut_there(b.holders, id, page))
                && b.holders.iter().any(|h| unchanged(h, id))
        })
        .collect();
    let with_file = (b.holders.iter().flat_map(|h| h.marks))
        .filter(|(_, mark)| went_with_file(Some(mark)))
        .map(|(id, _)| id)
        .collect();
    let mut in_doubt: Vec<_> = (b.holders.iter().filter(|h| h.in_doubt))
        .flat_map(|h| {
            let lost = |id: &LineId| matches!(&h.now, HolderNow::Text(text) if !text.has(id));
            let ids = h.base.lines().map(|l| &l.block.id).chain(h.marks.keys());
            ids.filter(move |id| lost(id)).filter_map(|id| {
                let own = || synced(&b.base, b.marks, id);
                let back = (places.get(id)).is_some_and(|(page, held)| {
                    *page == h.page && back_in_doubt(h.whole_base, h.marks, held)
                });
                Some((id, h.synced(id).or_else(|| own().filter(|_| back))?))
            })
        })
        .collect();
    let by_user = (b.holders.iter().filter(|h| h.by_user)).flat_map(|h| {
        (h.base.lines().map(|l| (&l.block.id, l))).filter(|(id, _)| {
            !h.marks.contains_key(id) && matches!(&h.now, HolderNow::Text(text) if !text.has(id))
        })
    });
    let records: Vec<BTreeMap<_, _>> = records.collect();
    let mut synced: BTreeSet<&LineId> = (records.iter()).flat_map(|t| t.keys().copied()).collect();
    let same = |one: &StoredBlock, other: &StoredBlock| fields(&one.block) == fields(&other.block);
    let slots: Vec<BTreeMap<&LineId, &StoredBlock>> = slots.collect();
    let back_from_slot = (b.text.lines().map(|l| &l.block.id))
        .filter(|id| {
            places.get(id).is_some_and(|(_, held)| {
                let has = |texts: &[BTreeMap<&LineId, &StoredBlock>]| {
                    (texts.iter()).any(|t| t.get(id).is_some_and(|text| same(text, held)))
                };
                has(&slots) && !has(&records)
            })
        })
        .collect();
    let by_a_stop = (b.text.lines().map(|l| &l.block.id)).filter(|id| {
        planted_faults::fault!(
            "holon-file-sync::a-stopped-take-in-of-an-older-text-counts-as-an-edit-in-holon",
            from_a_stopped_take_in(b, &places, id),
            false
        )
    });
    in_doubt.extend(
        by_a_stop.flat_map(|id| (records.iter()).filter_map(move |t| Some((id, *t.get(id)?)))),
    );
    let texts: Vec<BTreeMap<_, _>> = planted_faults::fault!(
        "holon-file-sync::a-text-from-before-the-last-write-is-no-base-of-a-pasted-line",
        slots.into_iter().chain(records).collect(),
        records
    );
    let own = planted_faults::fault!(
        "holon-file-sync::the-old-text-of-a-line-that-comes-back-is-an-edit",
        record(&b.base, b.marks),
        BTreeMap::new()
    );
    let newest = |id: &LineId| {
        let texts = std::iter::once(&own).chain(&texts);
        texts.filter_map(|t| t.get(id).copied()).next_back()
    };
    // The store has this text, or Holon typed after it. A store as at the last
    // known text does not have it yet, and one with each word of the paste
    // loses none.
    let mut written: BTreeMap<&LineId, &StoredBlock> = BTreeMap::new();
    for text in b.written {
        let id = &text.block.id;
        let (Some((_, held)), Some(line)) = (places.get(id), b.text.by_id.get(id)) else {
            continue;
        };
        let typed_after = || {
            !newest(id).is_some_and(|last| same(last, held)) && !has_all_of(held, line, b.is_layout)
        };
        let newer = planted_faults::fault!(
            "holon-file-sync::a-word-typed-after-a-take-in-whose-save-waits-hides-that-take-in",
            !written.get(id).is_some_and(|w| same(w, held)) && typed_after(),
            false
        );
        if same(text, held) || newer {
            written.insert(id, text);
        }
    }
    synced.extend(own.keys().chain(written.keys()).copied());
    let by_user = by_user
        .chain(
            (written.iter().map(|(id, text)| (*id, *text)))
                .filter(|(id, _)| !b.holders.iter().any(|h| h.shows(id))),
        )
        .collect();
    // A refused text lacked the line, so the last sync does not have it either.
    // The text of now can only be known as one that the line had here before.
    let without_text = (b.text.lines().map(|line| (&line.block.id, line))).filter(|(id, _)| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-comes-back-to-its-emptied-file-stands-beside-itself",
            b.marks.get(id) == Some(&LineMark::Copy)
                && !b.whole_base.iter().any(|was| was.block.id == **id),
            false
        )
    });
    Copied {
        is_layout: b.is_layout,
        in_doubt,
        by_user,
        sync_in_doubt: b.view.older_than_known,
        syncs,
        left,
        own_by_user: b.by_user && !b.in_doubt,
        synced,
        back_from_slot,
        went_from_here: (b.whole_base.iter())
            .map(|line| (&line.block.id, line))
            .filter(|(id, _)| b.marks.get(id) == Some(&LineMark::Copy))
            .chain(without_text)
            .collect(),
        still_shown,
        with_file,
        waited,
        own,
        others: texts.into_iter().chain([written]).collect(),
    }
}

/// What the user learns about a [`Pasted::Old`] text.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OldText {
    /// [`LineNote::PutBack`] tells it.
    ToldAsPutBack,
    /// The user cut the line before Holon wrote its word: the paste has the
    /// place, the store has the text, and nobody was overruled.
    Joined,
    Noted,
    /// It goes to a kept copy too.
    Kept,
}

pub(crate) fn old_text<'a>(
    b: &Between<'a>,
    fates: &BTreeMap<LineId, Fate<'a>>,
    line: &StoredBlock,
    store: &StoredBlock,
) -> OldText {
    let id = &line.block.id;
    if b.untyped(line) && back_from_its_file(b, fates, &places(b.view), id).is_some() {
        return OldText::ToldAsPutBack;
    }
    if planted_faults::fault!(
        "holon-file-sync::a-line-that-comes-back-from-another-file-loses-its-words",
        !has_all_of(store, line, b.is_layout),
        false
    ) {
        OldText::Kept
    } else if planted_faults::fault!(
        "holon-file-sync::a-line-cut-under-a-write-of-holon-is-told-as-an-old-text",
        (places(b.view).get(id)).is_some_and(|(page, _)| (b.cut_under_write)(id, page)),
        false
    ) {
        OldText::Joined
    } else {
        OldText::Noted
    }
}

/// The texts of this line that a write of Holon took off this page. Empty when
/// its base is of this file too.
fn older_here<'a>(b: &Between<'a>, line: &StoredBlock) -> Vec<&'a StoredBlock> {
    let id = &line.block.id;
    let heard = matches!(
        b.marks.get(id),
        Some(LineMark::Waits { was: Some(was), left: Some(_), .. })
            if values_of(&was.block, b.is_layout) != values_of(&line.block, b.is_layout)
    );
    (b.slots.iter().filter(|_| heard))
        .filter(|old| old.text.order[0].block.id == *b.page && !old.copies.contains(id))
        .filter_map(|old| old.text.by_id.get(id).copied())
        .collect()
}

/// Holon moved this line on, and its base came from another file. The file
/// shows the text that it had before a write of Holon, so nobody edited it
/// here.
pub(crate) fn from_before_a_write(b: &Between<'_>, line: &StoredBlock, held: &StoredBlock) -> bool {
    let values = |of: &StoredBlock| values_of(&of.block, b.is_layout);
    planted_faults::fault!(
        "holon-file-sync::a-text-from-before-a-write-is-an-edit-of-a-line-that-holon-moved-on",
        values(held) != values(line)
            && (older_here(b, line).iter()).any(|old| values(old) == values(line)),
        false
    )
}

/// Holon moved this line on, and its base came from another file: nobody knows
/// if a person took a word of the store out here or never saw it.
pub(crate) fn has_a_base_of_another_file(b: &Between<'_>, id: &LineId) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-word-that-an-edited-older-text-never-had-goes-in-silence",
        matches!(
            b.marks.get(id),
            Some(LineMark::Waits {
                was: Some(_),
                left: Some(_),
                ..
            })
        ),
        false
    )
}

/// The same for each older text in the file that Holon moved the line off: a
/// git switch can have brought it.
pub(crate) fn moved_on(b: &Between<'_>, id: &LineId) -> bool {
    has_a_base_of_another_file(b, id)
        || planted_faults::fault!(
            "holon-file-sync::an-older-text-in-the-old-file-of-a-line-takes-a-word-in-silence",
            !matches!(
                b.marks.get(id),
                Some(LineMark::Waits {
                    was: Some(_),
                    left: Some(_),
                    ..
                })
            ),
            false
        )
}

/// A take-in of another text of its file stopped, and no last sync of that file
/// has this line: it can have put its text into the store.
/// `places`: [`places`] of its view, made once for all lines.
pub(crate) fn from_a_stopped_take_in(
    b: &Between<'_>,
    places: &BTreeMap<&LineId, (&PageId, &StoredBlock)>,
    id: &LineId,
) -> bool {
    places.get(id).is_some_and(|(page, _)| {
        (b.holders.iter())
            .any(|h| h.page == *page && h.in_doubt && h.synced(id).is_none() && !h.shows(id))
    })
}

/// The person cut this line from a file, and Holon had moved it on to `page`.
pub(crate) fn holon_moved_it_before_the_paste(b: &Between<'_>, id: &LineId, page: &PageId) -> bool {
    let mut had = b
        .holders
        .iter()
        .filter(|h| h.synced(id).is_some())
        .peekable();
    planted_faults::fault!(
        "holon-file-sync::a-paste-read-after-a-move-of-holon-takes-a-word-in-silence",
        had.peek().is_some() && had.all(|h| h.page != page),
        false
    )
}

/// `line` has each word and each value of `other`.
pub(crate) fn has_all_of(
    line: &StoredBlock,
    other: &StoredBlock,
    is_layout: &dyn Fn(&str) -> bool,
) -> bool {
    has_all(
        &values_of(&line.block, is_layout),
        &values_of(&other.block, is_layout),
    )
}

/// [`has_all_of`] for the values of two lines.
pub(crate) fn has_all(mine: &BTreeMap<String, Value>, others: &BTreeMap<String, Value>) -> bool {
    let words = |line: &BTreeMap<String, Value>| match line.get("content") {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    };
    let (text, other) = (words(mine), words(others));
    (others.iter()).all(|(key, value)| key == "content" || mine.get(key) == Some(value))
        && (other.split_whitespace())
            .all(|word| crate::lines::count(&text, word) >= crate::lines::count(&other, word))
}

/// How a pasted line and its line in the store came apart.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Pasted<'a> {
    /// The user changed nothing: the values of the store stand.
    Same(&'a StoredBlock),
    /// It is an older text of the line: those of the store stand, with
    /// [`Overruled::OldText`].
    Old(&'a StoredBlock),
    /// Only the user changed it, since this line, or with the change of Holon
    /// before them: those of the file stand.
    Edited(&'a StoredBlock),
    /// Holon changed it too: those of the store stand, and those of the file go
    /// to a kept copy, whose notice tells it.
    BothChanged,
    /// No file showed it, an older file still shows those of the store, the
    /// line went with its file, the store can have lost the last sync, or the
    /// user took words out while Holon typed one that no file showed:
    /// those of the file stand, and those of the store go to a kept copy.
    NoBase,
}

pub(crate) fn pasted<'a>(
    line: &StoredBlock,
    store: Option<&'a StoredBlock>,
    copied: &Copied<'a>,
) -> Pasted<'a> {
    let mut texts = copied.texts_of(&line.block.id);
    let values = |b: &StoredBlock| fields(&b.block);
    let went = (copied.went_from_here.get(&line.block.id).copied())
        .filter(|old| !copied.sync_in_doubt && values(old) == values(line));
    if let (Some(old), Some(held)) = (went, store)
        && values(held) != values(line)
        && has_all_of(held, line, copied.is_layout)
        && texts.clone().all(|text| values(text) != values(line))
        && planted_faults::fault!(
            "holon-file-sync::an-old-text-of-a-line-that-went-to-another-file-is-an-edited-copy",
            true,
            false
        )
    {
        return Pasted::Old(old);
    }
    let Some(newest) = texts.clone().next_back() else {
        // No last sync has the line any more. What it was at the paste says if
        // the user changed anything.
        let nothing_typed = (copied.waited.get(&line.block.id))
            .and_then(|(copy, original)| original.filter(|o| values(o) == values(copy)))
            .filter(|original| values(original) == values(line));
        return planted_faults::fault!(
            "holon-file-sync::an-untouched-paste-whose-line-left-each-last-sync-is-an-edit",
            nothing_typed.map_or(Pasted::NoBase, Pasted::Same),
            Pasted::NoBase
        );
    };
    if store.is_some_and(|store| copied.sync_is_lost(store)) {
        return Pasted::NoBase;
    }
    // Holon writes the id into a line, and that changes its form.
    let as_store = |text: &StoredBlock| {
        let values = |b: &StoredBlock| {
            planted_faults::fault!(
                "holon-file-sync::a-new-form-of-a-line-counts-as-an-edit-in-holon",
                values_of(&b.block, copied.is_layout),
                values(b)
            )
        };
        store.is_none_or(|s| values(s) == values(text))
    };
    if let Some(held) = store.filter(|held| copied.words_in_doubt(line, held)) {
        return if planted_faults::fault!(
            "holon-file-sync::a-paste-goes-over-a-word-of-the-store-after-a-stopped-take-in",
            has_all_of(line, held, copied.is_layout),
            true
        ) {
            Pasted::Edited(held)
        } else {
            Pasted::BothChanged
        };
    }
    let mut saved = planted_faults::fault!(
        "holon-file-sync::a-git-switch-there-and-back-leaves-the-text-of-the-other-branch",
        copied.by_user.get(&line.block.id).copied(),
        None
    );
    if values(newest) == values(line) {
        let lacks = store.is_some_and(|held| !has_all_of(held, line, copied.is_layout));
        let differs = |text: &&StoredBlock| values(text) != values(line);
        let own = (copied.own.get(&line.block.id).copied())
            .filter(|own| lacks && saved.is_none() && differs(own));
        let own = planted_faults::fault!(
            "holon-file-sync::the-newest-text-stands-in-silence-over-another-last-sync-of-its-file",
            own,
            None
        );
        let later = planted_faults::fault!(
            "holon-file-sync::the-newest-text-stands-in-silence-over-a-later-save-of-another-file",
            lacks && saved.as_ref().is_some_and(differs),
            false
        );
        let lacks = planted_faults::fault!(
            "holon-file-sync::a-text-of-a-slot-whose-words-the-store-has-is-told",
            lacks,
            store.is_some_and(|held| values(held) != values(line))
        );
        let only_in_slots = planted_faults::fault!(
            "holon-file-sync::the-last-sync-of-the-old-file-counts-as-a-text-of-a-slot",
            !copied.synced.contains(&line.block.id),
            true
        );
        if planted_faults::fault!(
            "holon-file-sync::a-text-that-only-a-slot-has-stands-in-silence",
            lacks && only_in_slots,
            false
        ) {
            return Pasted::Old(newest);
        }
        if own.is_none() && !later {
            return if planted_faults::fault!(
                "holon-file-sync::a-text-that-a-git-switch-brought-back-stands-in-silence",
                lacks && copied.back_from_slot.contains(&line.block.id),
                false
            ) {
                Pasted::Old(newest)
            } else {
                Pasted::Same(newest)
            };
        }
        saved = saved.or(own.filter(|_| copied.own_by_user));
    }
    if let Some(old) = (texts.clone()).find(|old| values(old) == values(line)) {
        if let (Some(saved), Some(held)) = (saved, store)
            && !has_all_of(held, line, copied.is_layout)
        {
            // Nobody typed in Holon since the user saved that text.
            let later = as_store(saved)
                && planted_faults::fault!(
                    "holon-file-sync::an-old-text-that-comes-back-takes-a-saved-word-away",
                    has_all_of(line, held, copied.is_layout),
                    true
                );
            return if later {
                Pasted::Edited(saved)
            } else {
                planted_faults::fault!(
                    "holon-file-sync::an-old-text-beside-a-newer-word-of-the-store-has-no-kept-copy",
                    Pasted::BothChanged,
                    Pasted::Old(old)
                )
            };
        }
        return planted_faults::fault!(
            "holon-file-sync::an-old-text-pasted-again-has-no-note",
            Pasted::Old(old),
            Pasted::Same(old)
        );
    }
    // The other text can be a later edit of the line in its old file.
    let untouched = (copied.waited.get(&line.block.id)).is_some_and(|(copy, original)| {
        values(copy) == values(line) && !original.is_some_and(as_store)
    });
    if planted_faults::fault!(
        "holon-file-sync::a-copy-that-nobody-changed-goes-over-an-edit-of-its-line",
        untouched,
        false
    ) {
        return Pasted::BothChanged;
    }
    let seen = as_store(newest)
        && store.is_some_and(|store| {
            planted_faults::fault!(
                "holon-file-sync::an-edited-paste-goes-over-a-word-of-holon-that-it-lacks",
                knows_the_store(line, store, texts.clone(), copied.is_layout),
                true
            )
        });
    let took_out = planted_faults::fault!(
        "holon-file-sync::the-words-that-a-person-took-out-of-a-carried-line-come-back",
        copied.synced.contains(&line.block.id)
            && !copied.own.contains_key(&line.block.id)
            && only_took_out(line, newest, texts.clone(), copied.is_layout),
        false
    );
    if took_out
        && planted_faults::fault!(
            "holon-file-sync::a-word-that-no-file-showed-goes-with-the-words-that-a-person-took-out",
            store.is_some_and(|held| !has_all_of(newest, held, copied.is_layout)),
            false
        )
    {
        return Pasted::NoBase;
    }
    // A write of Holon can put the line back after the user cut it.
    if took_out
        && planted_faults::fault!(
            "holon-file-sync::a-person-saw-the-word-of-a-line-that-a-write-put-back-into-its-old-file",
            !copied.left.contains(&line.block.id),
            false
        )
    {
        return Pasted::NoBase;
    }
    if seen
        || took_out
        || planted_faults::fault!(
            "holon-file-sync::an-undo-in-holon-goes-with-a-changed-copy",
            texts.all(as_store),
            texts.any(as_store)
        )
    {
        if planted_faults::fault!(
            "holon-file-sync::a-text-that-an-older-file-still-shows-goes-with-an-edited-paste",
            copied.still_shown.contains(&line.block.id),
            false
        ) || planted_faults::fault!(
            "holon-file-sync::an-edited-paste-goes-over-a-line-that-went-with-its-file",
            copied.with_file.contains(&line.block.id),
            false
        ) {
            Pasted::NoBase
        } else if took_out {
            // An older store can lack a word that stands in the line.
            Pasted::Edited(planted_faults::fault!(
                "holon-file-sync::a-line-without-some-words-is-merged-with-an-older-store",
                store.unwrap_or(newest),
                newest
            ))
        } else {
            Pasted::Edited(newest)
        }
    } else {
        Pasted::BothChanged
    }
}

/// What a take-in writes around the moves of the lines that came to its page.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Around {
    pub expects: Vec<Expect>,
    /// The lines that stay on the old page get off the moved line.
    pub before: Vec<BlockWrite>,
    /// The lines that the user cut and pasted nowhere.
    pub after: Vec<BlockWrite>,
    /// The lines that come to the page below a moved line, without a write.
    pub along: BTreeSet<LineId>,
    pub notes: Vec<LineNote>,
}

/// What becomes of a line of the page that a moved line leaves.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Below {
    /// It keeps its place, below a line that is no part of the move.
    Stays,
    /// It stays on the page, where the moved line stood: another file has it.
    GetsOff,
    Moves,
    /// Holon added or changed it.
    GoesAlong,
    Deleted,
}

/// What is below the lines that move here, line by line.
pub(crate) fn around_moves<'a>(b: &Between<'a>, fates: &BTreeMap<LineId, Fate<'a>>) -> Around {
    let mut out = Around::default();
    let copied = copied(b);
    let mut own_lines = OwnLines::new(b, fates);
    for (blocks, pages) in loaded(b.view) {
        let page = &blocks[0];
        if page.block.id != *b.page {
            if fates.get(&page.block.id) == Some(&Fate::MovedHere) {
                out.expects.push(Expect::Place {
                    block: page.block.id.clone(),
                    place: page.place.clone(),
                });
            }
            leave_page(b, fates, &copied, &mut own_lines, blocks, pages, &mut out);
        }
    }
    out.notes.extend(gone_back(b, fates));
    out.notes.extend(stands_twice(b, fates));
    out
}

/// Such a line of [`gone_back`], at the last sync and in the store.
fn back_from_its_file<'a>(
    b: &Between<'a>,
    fates: &BTreeMap<LineId, Fate<'a>>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    id: &LineId,
) -> Option<(&'a StoredBlock, &'a StoredBlock)> {
    let was = synced(&b.base, b.marks, id)?;
    if planted_faults::fault!(
        "holon-file-sync::a-line-that-comes-back-with-its-page-has-the-note-of-an-old-file",
        b.moved_off.iter().any(|line| line.block.id == *id),
        false
    ) {
        return None;
    }
    let (page, held) = places.get(id)?;
    let back = fates.get(id) == Some(&Fate::MovedHere) && cut_there(b.holders, id, page);
    back.then_some((was, *held))
}

/// The file of the page of a line lost it, and this older file has it still:
/// the move of Holon or the cut of the user is undone. One note for a section.
fn gone_back<'a>(b: &Between<'a>, fates: &BTreeMap<LineId, Fate<'a>>) -> Vec<LineNote> {
    let places = places(b.view);
    let was_here = |id: &LineId| back_from_its_file(b, fates, &places, id);
    (fates.keys())
        .filter_map(|id| was_here(id).map(|(was, held)| (id, was, held)))
        .filter(|(_, was, held)| {
            was.place.parent != held.place.parent || was_here(&was.place.parent).is_none()
        })
        .filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::a-line-that-goes-back-to-its-old-file-has-no-note",
                true,
                false
            )
        })
        .map(|(id, _, held)| LineNote::PutBack {
            line: id.clone(),
            seen: TextHash::of(&held.block.content),
        })
        .collect()
}

/// Holon moved the original to its paste, and no file shows it any more: only
/// the note tells why the page has the line two times.
fn stands_twice(b: &Between<'_>, fates: &BTreeMap<LineId, Fate<'_>>) -> Vec<LineNote> {
    let places = places(b.view);
    (fates.iter())
        .filter(|(id, fate)| {
            matches!(fate, Fate::OwnLine { .. })
                && places.get(id).is_some_and(|(page, _)| *page == b.page)
                && !(b.holders.iter()).any(|h| h.shows(id) || h.names_unread(id))
        })
        .filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::a-line-that-stands-beside-its-paste-has-no-note",
                true,
                false
            )
        })
        .map(|(id, _)| LineNote::Overruled {
            line: id.clone(),
            what: Overruled::Place,
        })
        .collect()
}

/// The lines of the file that no other page has, by their text. Each one can be
/// the paste of one cut line whose id the text does not show.
struct OwnLines<'b, 'a> {
    b: &'b Between<'a>,
    fates: &'b BTreeMap<LineId, Fate<'a>>,
    by_text: BTreeMap<&'a str, Vec<&'a StoredBlock>>,
}

impl<'b, 'a> OwnLines<'b, 'a> {
    fn new(b: &'b Between<'a>, fates: &'b BTreeMap<LineId, Fate<'a>>) -> Self {
        let mut by_text: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for line in b.text.by_id.values().copied() {
            if matches!(
                fates.get(&line.block.id),
                None | Some(Fate::OwnFile { base: None })
            ) {
                let text = line.block.content.as_str();
                by_text.entry(text).or_default().push(line);
            }
        }
        Self { b, fates, by_text }
    }

    /// The user pasted `line` here without its id, in the text that brought
    /// `top`. A line of the last sync can be the paste only if `top` waited.
    fn take_paste(&mut self, line: &StoredBlock, top: &LineId) -> bool {
        let values = |b: &StoredBlock| values_of(&b.block, self.b.is_layout);
        let waited = matches!(
            self.b.marks.get(top),
            Some(LineMark::Waits { was: None, .. })
        );
        let Some(same) = self.by_text.get_mut(line.block.content.as_str()) else {
            return false;
        };
        let wanted = values(line);
        let paste = same.iter().position(|own| {
            (waited || self.fates.contains_key(&own.block.id)) && values(own) == wanted
        });
        paste.map(|at| same.remove(at)).is_some()
    }
}

fn leave_page<'a>(
    b: &Between<'a>,
    fates: &BTreeMap<LineId, Fate<'a>>,
    copied: &Copied<'_>,
    own_lines: &mut OwnLines<'_, 'a>,
    blocks: &[StoredBlock],
    pages: &[PageBelow],
    out: &mut Around,
) {
    let page = &blocks[0].block.id;
    let old: BTreeMap<&LineId, &StoredBlock> = blocks.iter().map(|b| (&b.block.id, b)).collect();
    let mut below = BTreeMap::from([(page, Below::Stays)]);
    let file = file_of(b, page).and_then(|h| match &h.now {
        HolderNow::Text(text) => Some((h, text)),
        HolderNow::Unread(_) => None,
    });
    // The user put it below another line of the file, and Holon did not.
    let taken_off = |line: &StoredBlock| {
        let id = &line.block.id;
        file.is_some_and(|(h, text)| {
            (text.by_id.get(id)).is_some_and(|now| taken_off(now, h.synced(id), line))
        })
    };
    // The user made a new file of the page after its file went. These are the
    // lines of the last sync before that, as far as the new file is read.
    let new_file = file
        .filter(|(_, text)| {
            planted_faults::fault!(
                "holon-file-sync::a-page-without-a-new-file-loses-the-lines-below-a-pasted-one",
                !text.order.is_empty(),
                true
            )
        })
        .and_then(|_| b.rows.iter().find(|row| row.page == page));
    let left_out = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-the-new-file-of-its-page-lacks-goes-along",
            new_file.and_then(|row| row.synced(id)),
            None
        )
    };
    // An old text does not tell that the user kept the line and then deleted
    // the whole file.
    let on_disk = planted_faults::fault!(
        "holon-file-sync::a-line-of-a-page-without-a-file-goes-with-the-cut-above-it",
        file.is_some_and(|(_, text)| !text.order.is_empty()),
        true
    );
    // The page has no file, and the paste lacks the line: what happens to the
    // page happens to it, unless Holon changed it since.
    let row = (b.rows.iter()).find(|row| row.page == page && new_file.is_none());
    // The file went with `top` in it, so nobody cut `top`: the paste is a copy
    // and takes only itself.
    let only_copied = |top: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-holon-changed-goes-along-with-a-copy-of-the-one-above-it",
            row.is_some_and(|row| row.base.has(top) && row.synced(top).is_some()),
            false
        )
    };
    let stays_on_row = |line: &StoredBlock, top: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-of-a-page-without-a-file-goes-along-with-the-one-above-it",
            only_copied(top)
                || row
                    .and_then(|row| row.synced(&line.block.id))
                    .is_some_and(|was| same_line(was, line)),
            false
        )
    };
    let went_with_file = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-went-with-the-file-of-its-page-goes-along-without-a-note",
            row.is_some_and(|row| row.synced(id).is_some()),
            false
        )
    };
    // The last sync of the page that the line stood on before Holon moved it.
    let on_a_row = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-holon-took-off-a-page-without-a-file-goes-along-without-a-note",
            (b.rows.iter()).any(|row| row.page != page && row.synced(id).is_some()),
            false
        )
    };
    // The nearest line that moves, the line itself or one above it.
    let mut moved: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    for line in &blocks[1..] {
        let id = &line.block.id;
        let up = &line.place.parent;
        let held = |moved: &BTreeMap<&LineId, &LineId>| {
            // The old file of a page that is a line now shows all lines of the
            // page, so it does not say that one of them stays.
            let old_file = |h: &Holder<'_>| {
                planted_faults::fault!(
                    "holon-file-sync::the-old-file-of-a-cut-page-keeps-its-new-line-back",
                    moved.contains_key(h.page),
                    false
                )
            };
            b.holders.iter().filter(|h| !old_file(h)).any(|h| {
                h.shows(id)
                    || planted_faults::fault!(
                        "holon-file-sync::a-line-that-an-unread-file-names-goes-with-its-parent",
                        h.names_unread(id),
                        false
                    )
            })
        };
        let now = if fates.get(id) == Some(&Fate::MovedHere) {
            moved.insert(id, id);
            Below::Moves
        } else if !moved.contains_key(up) {
            Below::Stays
        } else {
            let top = moved[up];
            moved.insert(id, top);
            if matches!(below[up], Below::Stays | Below::GetsOff) {
                Below::Stays
            } else if planted_faults::fault!(
                "holon-file-sync::a-child-that-stays-in-the-old-file-goes-with-its-parent",
                held(&moved),
                false
            ) {
                Below::GetsOff
            } else if planted_faults::fault!(
                "holon-file-sync::a-line-that-the-file-shows-goes-with-the-cut",
                !b.text.has(id),
                true
            ) && {
                let is_pasted = own_lines.take_paste(line, top);
                on_disk && was_cut(line, top, copied)
                    || left_out(id).is_some_and(|was| same_line(was, line))
                    || planted_faults::fault!(
                        "holon-file-sync::a-cut-line-that-is-pasted-without-its-id-is-put-back",
                        is_pasted,
                        false
                    )
            } {
                Below::Deleted
            } else if stays_on_row(line, top) {
                Below::GetsOff
            } else {
                Below::GoesAlong
            }
        };
        below.insert(id, now);
    }
    // A line that goes takes all below it along, so it stays when one of these
    // lines lives on with it.
    for p in pages {
        if below[&p.place.parent] == Below::Deleted {
            below.insert(old_id(&old, &p.place.parent), Below::GoesAlong);
        }
    }
    for line in blocks[1..].iter().rev() {
        let up = &line.place.parent;
        if below[&line.block.id] == Below::GoesAlong
            && below[up] == Below::Deleted
            && planted_faults::fault!(
                "holon-file-sync::a-line-that-holon-added-goes-with-the-deleted-line-above-it",
                true,
                false
            )
        {
            below.insert(old_id(&old, up), Below::GoesAlong);
        }
    }

    let page = Side::new(blocks);
    // Few moves need these two, and each reads all lines.
    let user_placed = LazyCell::new(|| replaced(&b.text, &b.base, &page));
    // What is left of a move of Holon when the line that it went below is gone.
    let placed_there: LazyCell<BTreeSet<LineId>, _> = LazyCell::new(|| {
        let Some((h, text)) = file else {
            return BTreeSet::new();
        };
        let leaving: BTreeSet<&LineId> = (below.iter())
            .filter(|(_, now)| !matches!(now, Below::Stays | Below::GetsOff))
            .map(|(id, _)| *id)
            .collect();
        let (base, left) = (without(&h.base, &leaving), without(&page, &leaving));
        replaced(text, &Side::new(&base), &Side::new(&left))
            .into_iter()
            .cloned()
            .collect()
    });
    for line in &blocks[1..] {
        let id = &line.block.id;
        let up = &line.place.parent;
        if below[id] == Below::Moves && !moved.contains_key(up) {
            let blocks = section(blocks, id);
            let pages = pages
                .iter()
                .filter(|p| blocks.iter().any(|b| b.block.id == p.place.parent))
                .cloned()
                .collect();
            out.expects.push(Expect::Subtree { blocks, pages });
        }
        if below[id] == Below::Deleted && below[up] != Below::Deleted {
            out.after.push(BlockWrite::Delete(id.clone()));
        }
        if below[id] == Below::GetsOff && placed_there.contains(id) && !taken_off(line) {
            out.notes.push(LineNote::Overruled {
                line: id.clone(),
                what: Overruled::Place,
            });
        }
        if below[id] == Below::GoesAlong {
            out.along.insert(id.clone());
            if planted_faults::fault!(
                "holon-file-sync::a-line-that-both-sides-placed-has-no-note",
                user_placed.contains(id),
                false
            ) {
                out.notes.push(LineNote::Overruled {
                    line: id.clone(),
                    what: Overruled::Place,
                });
            }
            let deleted = !b.text.has(id)
                && (left_out(id).is_some()
                    || went_with_file(id)
                    || on_a_row(id)
                    || b.holders.iter().any(|h| {
                        let shown = planted_faults::fault!(
                            "holon-file-sync::a-line-that-its-old-file-shows-is-told-as-put-back",
                            h.shows(id),
                            false
                        );
                        h.synced(id).is_some() && !shown
                    }));
            if planted_faults::fault!(
                "holon-file-sync::a-deleted-line-that-goes-along-has-no-note",
                deleted,
                false
            ) {
                out.notes.push(LineNote::PutBack {
                    line: id.clone(),
                    seen: TextHash::of(&line.block.content),
                });
            }
        }
    }
    get_off(blocks, &old, &below, out);
}

fn file_of<'b, 'a>(b: &'b Between<'a>, page: &PageId) -> Option<&'b Holder<'a>> {
    b.holders.iter().find(|h| h.page == page)
}

/// The lines of a page that the user put at another place of the file than the
/// one of its last sync, and Holon at a third one.
fn replaced<'a>(text: &Side<'a>, base: &Side<'a>, page: &Side<'a>) -> BTreeSet<&'a LineId> {
    let by_both = &changed_places(text, base) & &changed_places(base, page);
    &by_both & &changed_places(text, page)
}

/// The lines of both texts that stand at another place in the one than in the
/// other. A neighbour that went to another parent moves no line.
pub(crate) fn changed_places<'a>(one: &Side<'a>, other: &Side<'_>) -> BTreeSet<&'a LineId> {
    let siblings = |id: &LineId| {
        one.has(id) && other.has(id) && one.by_id[id].place.parent == other.by_id[id].place.parent
    };
    let (here, there) = (one.places(&siblings), other.places(&siblings));
    (one.lines().map(|line| &line.block.id))
        .filter(|id| there.get(*id).is_some_and(|place| *place != here[*id]))
        .collect()
}

/// The user put the line below another one than in the last sync, and Holon did
/// not.
pub(crate) fn taken_off(now: &StoredBlock, was: Option<&StoredBlock>, held: &StoredBlock) -> bool {
    was.is_some_and(|was| was.place.parent == held.place.parent)
        && now.place.parent != held.place.parent
}

/// The page without these lines. What stands below them comes off.
pub(crate) fn without(page: &Side<'_>, left_out: &BTreeSet<&LineId>) -> Vec<StoredBlock> {
    // A line of the store can stand behind a page, which `page` does not have.
    if planted_faults::fault!(
        "holon-file-sync::a-line-behind-a-page-is-expected-as-if-the-page-was-not-there",
        left_out.is_empty(),
        false
    ) {
        return page.order.iter().copied().cloned().collect();
    }
    let mut out: Vec<StoredBlock> = page.order.iter().take(1).copied().cloned().collect();
    for line in page.lines().filter(|l| !left_out.contains(&l.block.id)) {
        let mut parent = &line.place.parent;
        while left_out.contains(parent) {
            parent = &page.by_id[parent].place.parent;
        }
        let mut line_out = line.clone();
        line_out.block.parent_id = parent.clone();
        line_out.place.parent = parent.clone();
        out.push(line_out);
    }
    in_store_order(out)
}

fn old_id<'a>(old: &BTreeMap<&'a LineId, &'a StoredBlock>, id: &LineId) -> &'a LineId {
    &old[id].block.id
}

fn same_line(was: &StoredBlock, now: &StoredBlock) -> bool {
    was.place.parent == now.place.parent
        && planted_faults::fault!(
            "holon-file-sync::a-cut-deletes-a-line-with-values-that-the-file-does-not-show",
            fields(&was.block) == fields(&now.block),
            true
        )
}

/// The user cut the line together with `top`: each text that `top` can have
/// been copied from has the line as the store has it.
fn was_cut(line: &StoredBlock, top: &LineId, copied: &Copied<'_>) -> bool {
    let mut texts = copied
        .others
        .iter()
        .filter(|t| t.contains_key(top))
        .peekable();
    let as_store = |text: &BTreeMap<&LineId, &StoredBlock>| {
        (text.get(&line.block.id)).is_some_and(|was| same_line(was, line))
    };
    texts.peek().is_some()
        && planted_faults::fault!(
            "holon-file-sync::a-line-that-went-with-its-file-goes-with-the-cut-above-it",
            !copied.with_file.contains(&line.block.id),
            true
        )
        && planted_faults::fault!(
            "holon-file-sync::a-line-that-one-copied-text-lacks-goes-with-the-cut",
            texts.all(as_store),
            texts.any(as_store)
        )
}

/// `top` and every line below it, in document order.
pub(crate) fn section(blocks: &[StoredBlock], top: &LineId) -> Vec<StoredBlock> {
    let mut within = BTreeSet::from([top]);
    blocks
        .iter()
        .filter(|b| {
            let inside = b.block.id == *top || within.contains(&b.place.parent);
            if inside {
                within.insert(&b.block.id);
            }
            inside
        })
        .cloned()
        .collect()
}

/// [`without`] gives a line behind one that it left out another place. The
/// store compares the place that it has.
pub(crate) fn expect_places_of(view: &StoreView, change: &mut StoreChange) {
    let places = places(view);
    let as_held = |id: &LineId, place: &mut Place| {
        if let Some((_, held)) = places.get(id) {
            *place = held.place.clone();
        }
    };
    for (_, expect) in &mut change.expects {
        match expect {
            Expect::Place { block, place } => as_held(block, place),
            Expect::Subtree { blocks, .. } => {
                for line in blocks {
                    as_held(&line.block.id, &mut line.place);
                }
            }
            Expect::Field { .. } | Expect::Absent(_) => {}
        }
    }
}

/// Each line goes where the moved line stood. [`last_sync`] of its file puts it
/// there too, so a place that the user gave it in the text is still news.
fn get_off(
    blocks: &[StoredBlock],
    old: &BTreeMap<&LineId, &StoredBlock>,
    below: &BTreeMap<&LineId, Below>,
    out: &mut Around,
) {
    let on_page = |id: &LineId| matches!(below[id], Below::Stays | Below::GetsOff);
    let page_end = |parent: &LineId| {
        let mut lines = blocks.iter().rev();
        let last = lines.find(|line| line.place.parent == *parent);
        &last.expect("the moved line stood there").block.id
    };
    let mut last: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    for id in (blocks[1..].iter().map(|b| &b.block.id)).filter(|id| below[id] == Below::GetsOff) {
        let mut top = &old[id].place.parent;
        while !on_page(&old[top].place.parent) {
            top = &old[top].place.parent;
        }
        let (spot, first) = planted_faults::fault!(
            "holon-file-sync::a-line-that-gets-off-goes-behind-the-lines-beside-the-moved-one",
            (top, top),
            (&old[top].place.parent, page_end(&old[top].place.parent))
        );
        let after = last.insert(spot, id).unwrap_or(first);
        out.before.push(BlockWrite::Move {
            block: id.clone(),
            place: Place {
                parent: old[top].place.parent.clone(),
                after: Some(after.clone()),
            },
        });
    }
}

/// The change of a take-in: `arrivals` are the writes for the lines of the
/// file, in its order.
pub(crate) fn store_change(
    view: &StoreView,
    around: Around,
    arrivals: Vec<BlockWrite>,
    mut expects: Vec<Expect>,
) -> StoreChange {
    let writes: Vec<BlockWrite> = planted_faults::fault!(
        "holon-file-sync::the-lines-of-a-cut-go-before-the-others-moved-away",
        [around.before, arrivals, around.after],
        [around.after, around.before, arrivals]
    )
    .into_iter()
    .flatten()
    .collect();
    let mut placed = BTreeSet::new();
    let mut created = BTreeSet::new();
    for write in &writes {
        let id = match write {
            BlockWrite::Create { block, .. } => {
                created.insert(&block.block.id);
                &block.block.id
            }
            BlockWrite::Move { block, .. } | BlockWrite::Delete(block) => block,
            BlockWrite::SetField { .. } => continue,
        };
        assert!(
            placed.insert(id),
            "{id} stands two times in one store change"
        );
    }
    assert_no_ring(view, &writes);
    expects.extend(around.expects);
    let places = places(view);
    for write in &writes {
        let parent = match write {
            BlockWrite::Create { block, .. } => &block.place.parent,
            BlockWrite::Move { place, .. } => &place.parent,
            BlockWrite::SetField { .. } | BlockWrite::Delete(_) => continue,
        };
        if created.contains(parent) {
            continue;
        }
        // The page of the parent counts too, and that hangs on each line above.
        for up in std::iter::once(parent).chain(above(&places, parent)) {
            let Some((_, held)) = places.get(up).filter(|(page, _)| *page != up) else {
                continue;
            };
            let expect = Expect::Place {
                block: up.clone(),
                place: held.place.clone(),
            };
            if planted_faults::fault!(
                "holon-file-sync::a-line-goes-below-a-parent-that-holon-moved-meanwhile",
                !expects.contains(&expect),
                false
            ) {
                expects.push(expect);
            }
        }
    }
    // The user deleted the line on this page. It is on another one when a line
    // above it was moved or became a page.
    let deleted = writes.iter().filter_map(|write| match write {
        BlockWrite::Delete(id) => Some(id),
        _ => None,
    });
    let above_deleted: BTreeSet<&LineId> = deleted.flat_map(|id| above(&places, id)).collect();
    if planted_faults::fault!(
        "holon-file-sync::a-deleted-line-goes-from-the-page-that-holon-made-meanwhile",
        true,
        false
    ) {
        for up in above_deleted {
            let held = places[up].1;
            let on_page = [
                Expect::Place {
                    block: up.clone(),
                    place: held.place.clone(),
                },
                Expect::Field {
                    block: up.clone(),
                    field: BlockWriteField::Tags,
                    value: fields(&held.block).remove(BlockWriteField::Tags.as_str()),
                },
            ];
            for expect in on_page {
                if !expects.contains(&expect) {
                    expects.push(expect);
                }
            }
        }
    }
    StoreChange {
        doc: StoreDoc::Global,
        expects: expects
            .into_iter()
            .map(|expect| (StoreDoc::Global, expect))
            .collect(),
        writes,
    }
}

/// No line stands below itself after the writes.
fn assert_no_ring(view: &StoreView, writes: &[BlockWrite]) {
    let mut parents: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    for page in &view.pages {
        if let PageView::Loaded { above, blocks, .. } = page {
            parents.extend(above.iter().map(|b| (&b.id, &b.parent_id)));
            parents.extend(blocks.iter().map(|b| (&b.block.id, &b.place.parent)));
        }
    }
    let placed = Vec::from_iter(writes.iter().filter_map(|write| match write {
        BlockWrite::Create { block, .. } => Some((&block.block.id, &block.place.parent)),
        BlockWrite::Move { block, place } => Some((block, &place.parent)),
        BlockWrite::SetField { .. } | BlockWrite::Delete(_) => None,
    }));
    parents.extend(placed.iter().copied());
    // What stands above a line of `seen` was walked already.
    let mut seen = BTreeSet::new();
    for (id, _) in placed {
        let mut walk = BTreeSet::new();
        let mut at = id;
        while !seen.contains(at) {
            walk.insert(at);
            let Some(up) = parents.get(at).copied() else {
                break;
            };
            assert!(
                !walk.contains(up),
                "a plan puts {at} below {up}, which stands below {at}"
            );
            at = up;
        }
        seen.extend(walk);
    }
}

/// The page as a write puts it into the file: without the lines that wait, and
/// without those below them that the text does not have. One that the text has
/// comes off the line that waits.
pub(crate) fn without_waiting(
    blocks: &[StoredBlock],
    text: &Side<'_>,
    marks: &Marks,
) -> Vec<StoredBlock> {
    let mut left_out = BTreeSet::new();
    for line in &blocks[1..] {
        let id = &line.block.id;
        let waits = matches!(marks.get(id), Some(LineMark::Waits { was: Some(_), .. }))
            || planted_faults::fault!(
                "holon-file-sync::a-child-is-written-without-its-parent-that-waits",
                left_out.contains(&line.place.parent),
                false
            );
        if waits && !text.has(id) {
            left_out.insert(id);
        }
    }
    without(&Side::new(blocks), &left_out)
}

/// The text of the last sync, for each decision about the user: without the
/// lines whose loss another take-in has carried out already.
pub(crate) fn last_sync(base: &[StoredBlock], marks: &Marks) -> Vec<StoredBlock> {
    let base = Side::new(base);
    let done: BTreeSet<&LineId> = (marks.iter())
        .filter(|(_, mark)| **mark == LineMark::Copy)
        .map(|(id, _)| id)
        .collect();
    planted_faults::fault!(
        "holon-file-sync::a-line-that-the-core-moved-counts-as-moved-by-holon",
        without(&base, &done),
        (base.order.iter())
            .filter(|line| !done.contains(&line.block.id))
            .copied()
            .cloned()
            .collect()
    )
}

/// The last sync as the store had it: a pasted copy that waited, and a line
/// that lives on another page, stood only in the text. The places of the store
/// are compared with this one.
pub(crate) fn in_store(
    base: &Side<'_>,
    marks: &Marks,
    fates: &BTreeMap<LineId, Fate<'_>>,
) -> Vec<StoredBlock> {
    let waited = (marks.iter())
        .filter(|(_, mark)| matches!(mark, LineMark::CutCopy | LineMark::Waits { .. }))
        .map(|(id, _)| id);
    let away = (fates.iter())
        .filter(|(_, fate)| !matches!(fate, Fate::OwnFile { .. }))
        .map(|(id, _)| id);
    let waited: BTreeSet<&LineId> = waited.chain(away).collect();
    planted_faults::fault!(
        "holon-file-sync::a-line-below-a-copy-that-waits-counts-as-moved-by-holon",
        without(base, &waited),
        without(base, &BTreeSet::new())
    )
}

/// Also a line that Holon moved here too, or that is made again.
fn arrived(fates: &BTreeMap<LineId, Fate<'_>>, along: &BTreeSet<LineId>, id: &LineId) -> bool {
    along.contains(id)
        || match fates.get(id) {
            Some(Fate::MovedHere) => true,
            Some(Fate::CopyIsLine | Fate::OwnFile { base: None }) => planted_faults::fault!(
                "holon-file-sync::a-line-that-both-sides-moved-has-a-note-that-it-came-back",
                true,
                false
            ),
            _ => false,
        }
}

/// The cut of the line from another file deletes nothing: the line came here,
/// or it was cut there and stays.
pub(crate) fn cut_is_a_move(
    fates: &BTreeMap<LineId, Fate<'_>>,
    along: &BTreeSet<LineId>,
    id: &LineId,
) -> bool {
    let stays = planted_faults::fault!(
        "holon-file-sync::a-line-cut-and-pasted-below-itself-is-deleted",
        fates.get(id) == Some(&Fate::PageBelowIt),
        false
    );
    arrived(fates, along, id) || stays
}

/// What the records of the other files must know of this take-in, saved
/// together with the record of its file. `holders`: those of `b`, or one of
/// [`Between::rows`]. `along`: [`Around::along`].
pub(crate) fn told_others<'a>(
    b: &Between<'_>,
    holders: &[Holder<'a>],
    fates: &BTreeMap<LineId, Fate<'_>>,
    along: &BTreeSet<LineId>,
) -> BTreeMap<&'a FileKey, Marks> {
    let mut out: BTreeMap<&FileKey, Marks> = BTreeMap::new();
    let arrived = |id: &LineId| arrived(fates, along, id);
    for h in holders {
        let named = (h.base.lines().chain(h.open.lines())).map(|l| &l.block.id);
        for id in named.chain(h.marks.keys()) {
            let cut = !h.shows(id)
                && planted_faults::fault!(
                    "holon-file-sync::a-line-in-a-file-that-cannot-be-read-counts-as-cut-there",
                    !h.names_unread(id),
                    true
                )
                && (h.synced(id).is_some() || h.open.has(id));
            if cut_is_a_move(fates, along, id)
                && planted_faults::fault!(
                    "holon-file-sync::a-cut-is-carried-out-two-times",
                    cut,
                    false
                )
            {
                (out.entry(h.file).or_default()).insert(id.clone(), LineMark::Copy);
            }
        }
    }
    // A line that waits comes up when the line above it goes.
    let places = places(b.view);
    for h in holders {
        for (id, mark) in h.marks {
            let LineMark::Waits {
                was: Some(was),
                left,
                with_file,
                ..
            } = mark
            else {
                continue;
            };
            let still_below =
                (places.get(id)).is_some_and(|(_, held)| held.place.parent == was.place.parent);
            let gone = |up: &LineId| arrived(up).then(|| h.synced(up)).flatten();
            let tops = std::iter::successors(gone(&was.place.parent), |up| gone(&up.place.parent));
            if let Some(top) = tops.last()
                && !arrived(id)
                && planted_faults::fault!(
                    "holon-file-sync::a-line-that-waits-and-that-holon-moved-goes-without-a-note",
                    still_below,
                    true
                )
                && planted_faults::fault!(
                    "holon-file-sync::a-line-that-waits-stays-below-a-line-that-went",
                    true,
                    false
                )
            {
                let mut was = was.clone();
                was.block.parent_id = top.block.parent_id.clone();
                was.place = top.place.clone();
                let mark = LineMark::Waits {
                    was: Some(was),
                    left: *left,
                    with_file: *with_file,
                    original: None,
                };
                (out.entry(h.file).or_default()).insert(id.clone(), mark);
            }
        }
    }
    // The next look at that file does not see any more that Holon moved it.
    for h in holders {
        if !matches!(&h.now, HolderNow::Text(text) if !text.order.is_empty()) {
            continue;
        }
        for line in h.base.lines() {
            let id = &line.block.id;
            // Where a take-in puts it when the lines above it go.
            let lifted_to = || {
                let up = |up: &'_ LineId| h.base.by_id.get(up).map(|l| &l.place.parent);
                std::iter::successors(Some(&line.place.parent), |id| up(id)).find(|id| !arrived(id))
            };
            let holon_moved = !h.marks.contains_key(id)
                && !h.shows(id)
                && !arrived(id)
                && arrived(&line.place.parent)
                && (places.get(id)).is_some_and(|(page, held)| {
                    *page == h.page
                        && held.place.parent != line.place.parent
                        && !planted_faults::fault!(
                            "holon-file-sync::a-line-that-a-stopped-take-in-lifted-counts-as-moved-by-holon",
                            b.stopped && lifted_to() == Some(&held.place.parent),
                            false
                        )
                });
            if planted_faults::fault!(
                "holon-file-sync::nobody-says-that-holon-moved-a-line-off-one-that-went",
                holon_moved,
                false
            ) {
                let mark = LineMark::Waits {
                    was: Some(in_mark(line)),
                    left: None,
                    with_file: false,
                    original: None,
                };
                (out.entry(h.file).or_default()).insert(id.clone(), mark);
            }
        }
    }
    for (id, fate) in fates {
        if *fate != Fate::HolonMoved || b.text.has(id) {
            continue;
        }
        let was = synced(&b.base, b.marks, id);
        // A copy that waited here and was cut: its line has no text here.
        if planted_faults::fault!(
            "holon-file-sync::a-cut-copy-below-another-one-has-a-last-sync",
            was.is_none(),
            false
        ) {
            continue;
        }
        let was = was.expect("the file had the line");
        let page = places[id].0;
        if let Some(h) = holders.iter().find(|h| h.page == page)
            && let Some(LineMark::Waits {
                was: None, left, ..
            }) = h.marks.get(id)
            && planted_faults::fault!(
                "holon-file-sync::a-waiting-copy-forgets-the-text-that-it-was-copied-from",
                true,
                false
            )
        {
            let mark = LineMark::Waits {
                was: Some(in_mark(&at_copy(was, h.base.by_id[id]))),
                left: *left,
                with_file: false,
                original: None,
            };
            out.entry(h.file).or_default().insert(id.clone(), mark);
        }
        // The record of this file forgets the cut now, and the new file of the
        // line would look like the original of the paste.
        let by_a_write = !b.open.order.is_empty() && !b.open.has(id);
        let paste = (holders.iter()).find_map(|h| match &h.now {
            HolderNow::Text(text)
                if h.page != page && h.has_new(id) && !h.base.order.is_empty() =>
            {
                Some((h, text.by_id[id]))
            }
            _ => None,
        });
        // The person pasted it into that file too, so it is no move of Holon.
        let pasted_there = planted_faults::fault!(
            "holon-file-sync::a-second-paste-goes-when-the-first-one-is-the-line-already",
            (b.holders.iter()).any(|h| {
                h.page == page && h.shows(id) && h.synced(id).is_none() && !h.open.has(id)
            }),
            false
        );
        if let Some((h, pasted)) = paste.filter(|_| !by_a_write && !pasted_there)
            && planted_faults::fault!(
                "holon-file-sync::a-paste-does-not-hear-of-the-cut-of-a-line-that-holon-moved",
                true,
                false
            )
        {
            let mark = LineMark::Waits {
                was: Some(in_mark(&at_copy(was, pasted))),
                left: Some(COPY_WAITS),
                with_file: false,
                original: None,
            };
            out.entry(h.file).or_default().insert(id.clone(), mark);
        }
    }
    // The record of this file has such a line next, and forgets the stop. An
    // older store can have lost the cut of a line, and no take-in brought that
    // one.
    let can_be_made = b.in_doubt
        && planted_faults::fault!(
            "holon-file-sync::a-line-of-an-older-store-counts-as-brought-by-a-stopped-take-in",
            !b.view.older_than_known,
            true
        );
    let made =
        (places.iter()).filter(|(id, (page, _))| can_be_made && *page == b.page && !b.text.has(id));
    let made = made.filter(|(id, (_, held))| {
        synced(&b.base, b.marks, id).is_none_or(|was| fields(&was.block) != fields(&held.block))
    });
    for (id, (_, held)) in made {
        for h in holders.iter().filter(|h| h.shows(id)) {
            let HolderNow::Text(text) = &h.now else {
                unreachable!("it shows the line");
            };
            let shown = text.by_id[id];
            if planted_faults::fault!(
                "holon-file-sync::a-file-does-not-hear-that-a-stopped-take-in-made-its-line-older",
                !has_all_of(held, shown, b.is_layout),
                false
            ) {
                // The file shows no hidden value, so nobody took one out of it.
                let was = planted_faults::fault!(
                    "holon-file-sync::a-value-that-no-file-shows-goes-with-the-word-of-a-stopped-take-in",
                    (b.shown_store)(id),
                    None
                );
                // Holon can have typed a word that this file never showed.
                let known = planted_faults::fault!(
                    "holon-file-sync::a-word-typed-in-holon-counts-as-known-to-the-file-of-a-paste-after-a-stop",
                    synced(&b.base, b.marks, id).map(|known| before_copy(b, known, held).0),
                    None
                );
                // Without a last sync nobody knows who typed the difference.
                let was = known.unwrap_or_else(|| {
                    let held = was.as_ref().unwrap_or(held);
                    planted_faults::fault!(
                        "holon-file-sync::a-word-typed-into-a-line-of-a-stopped-take-in-counts-as-known-to-its-paste",
                        in_both(held, shown),
                        held.clone()
                    )
                });
                let mark = LineMark::Waits {
                    was: Some(in_mark(&at_copy(&was, shown))),
                    left: Some(COPY_WAITS),
                    with_file: false,
                    original: None,
                };
                (out.entry(h.file).or_default()).insert((*id).clone(), mark);
            }
        }
    }
    out
}

/// The same for the row of the page itself, while its new file has no record:
/// after a stop the next new file can show the line, and it stays.
pub(crate) fn forgotten_by_own_row<'a>(
    view: &StoreView,
    deleted: &BTreeSet<LineId>,
    row: &Holder<'a>,
) -> BTreeMap<&'a FileKey, BTreeSet<LineId>> {
    planted_faults::fault!(
        "holon-file-sync::a-page-without-a-record-does-not-hear-that-its-new-file-deleted-a-line",
        forgotten(view, deleted, std::slice::from_ref(row)),
        BTreeMap::new()
    )
}

/// A store change that did not come leaves no mark of [`forgotten`]: the next
/// take-in decides anew.
pub(crate) fn marks_of_a_refused_change_go() -> bool {
    planted_faults::fault!(
        "holon-file-sync::the-marks-of-a-refused-store-change-stay",
        true,
        false
    )
}

/// The files whose last sync or open write names a line that this take-in
/// deletes. Each gets [`LineMark::Copy`] for it, saved before the store change:
/// its text says nothing about the line any more. The mark stays when the store
/// refuses the change: without a last sync no file can delete the line. A file
/// in another document that shows the line makes it there and keeps its word.
pub(crate) fn forgotten<'a>(
    view: &StoreView,
    deleted: &BTreeSet<LineId>,
    holders: &[Holder<'a>],
) -> BTreeMap<&'a FileKey, BTreeSet<LineId>> {
    let mut out: BTreeMap<&FileKey, BTreeSet<LineId>> = BTreeMap::new();
    for h in holders {
        for id in deleted {
            if h.shows(id)
                && planted_faults::fault!(
                    "holon-file-sync::a-cut-line-may-not-stand-in-a-file-of-another-document",
                    in_another_document(view, h.page),
                    false
                )
            {
                continue;
            }
            assert!(
                !h.shows(id) && !h.names_unread(id),
                "{id} is deleted, and {} names it",
                h.file.as_str()
            );
            let open = planted_faults::fault!(
                "holon-file-sync::the-open-write-of-another-file-keeps-its-word-about-a-deleted-line",
                h.open.has(id),
                false
            );
            let last_sync = planted_faults::fault!(
                "holon-file-sync::the-last-sync-of-another-file-keeps-its-word-about-a-deleted-line",
                h.synced(id).is_some(),
                false
            );
            if last_sync || open {
                out.entry(h.file).or_default().insert(id.clone());
            }
        }
    }
    out
}
