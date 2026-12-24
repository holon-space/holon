//! What it means that a line is in more than one file, or came from another
//! one. The job of the file that gets a line makes the store change of the
//! move; the file that loses the line only waits. So both read orders end the
//! same way.

#[cfg(test)]
mod property;
#[cfg(test)]
mod tests;

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::EntityUri;

use crate::lines::Side;
use crate::lines::fields;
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
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::TextHash;

/// For how long a pasted line can still become a move, by a cut of the line
/// that it came from.
pub(crate) const COPY_WAITS: Duration = Duration::from_secs(30);

type Marks = BTreeMap<LineId, LineMark>;

/// Another file that names a line of the job.
pub(crate) struct Holder<'a> {
    pub file: &'a FileKey,
    pub page: &'a PageId,
    pub now: HolderNow<'a>,
    /// [`last_sync`]. Empty when there is none, as for each text here.
    pub base: Side<'a>,
    /// The text of its open write.
    pub open: Side<'a>,
    pub marks: &'a Marks,
}

pub(crate) enum HolderNow<'a> {
    Text(Side<'a>),
    /// It cannot be read, or its text is refused. The lines that this text or
    /// its last record names.
    Unread(&'a BTreeSet<LineId>),
}

/// The file of the job and all that names its lines, at one moment.
pub(crate) struct Between<'a> {
    pub file: &'a FileKey,
    pub page: &'a PageId,
    pub text: Side<'a>,
    /// [`last_sync`].
    pub base: Side<'a>,
    pub marks: &'a Marks,
    pub holders: &'a [Holder<'a>],
    /// The old texts of the slots that name a line of the job, the one that
    /// came off first at the front.
    pub slots: &'a [Side<'a>],
    /// With the page of each line that lives on another page.
    pub view: &'a StoreView,
    /// The time awake since the marks were made.
    pub waited: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Fate<'a> {
    /// No other file has a say: the rules of one file decide, against this line
    /// of the last sync.
    OwnFile { base: Option<&'a StoredBlock> },
    /// The user moved it here.
    MovedHere,
    /// Another file shows the original.
    CopyWaits { left: Duration },
    /// These files name the line and cannot be read.
    WaitsForUnread { on: BTreeSet<&'a FileKey> },
    /// It lives on another page. What this file changed in it is an edit there.
    HolonMoved,
    /// It is gone from this file, and one of `on` can still have it, or a line
    /// above or below it.
    NotDeleted {
        on: BTreeSet<&'a FileKey>,
        was: StoredBlock,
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
    pub fn mark(&self) -> Option<LineMark> {
        let waits = |was: Option<&StoredBlock>, left| {
            Some(LineMark::Waits {
                was: was.cloned().map(Box::new),
                left,
            })
        };
        match self {
            Fate::CopyWaits { left } => waits(None, Some(*left)),
            Fate::WaitsForUnread { .. } => waits(None, None),
            Fate::NotDeleted { was, .. } => waits(Some(was), None),
            Fate::OwnLine { .. } => {
                todo!("r2: the write that gives a pasted copy its own id")
            }
            Fate::OwnFile { .. }
            | Fate::MovedHere
            | Fate::HolonMoved
            | Fate::PutBack
            | Fate::CopyIsLine => None,
        }
    }
}

/// The line of the last sync: a line that waits is in no base any more, and
/// the text of a copy is no base of its line.
fn synced<'a>(base: &Side<'a>, marks: &'a Marks, id: &LineId) -> Option<&'a StoredBlock> {
    match marks.get(id) {
        Some(LineMark::Waits { was: Some(was), .. }) => Some(was),
        Some(LineMark::Copy | LineMark::Waits { was: None, .. }) => None,
        Some(LineMark::ReadOnly | LineMark::NotOut) | None => base.by_id.get(id).copied(),
    }
}

impl<'a> Holder<'a> {
    fn synced(&self, id: &LineId) -> Option<&'a StoredBlock> {
        synced(&self.base, self.marks, id)
    }

    fn shows(&self, id: &LineId) -> bool {
        matches!(&self.now, HolderNow::Text(text) if text.has(id))
    }

    fn names_unread(&self, id: &LineId) -> bool {
        matches!(self.now, HolderNow::Unread(names) if names.contains(id))
    }

    /// It shows the line, and not as a pasted copy.
    fn has_original(&self, id: &LineId, page: Option<&PageId>) -> bool {
        self.shows(id) && (self.synced(id).is_some() || page == Some(self.page))
    }

    fn all_taken_in(&self) -> bool {
        match &self.now {
            HolderNow::Text(text) => text.order == self.base.order,
            HolderNow::Unread(_) => false,
        }
    }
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

fn places(view: &StoreView) -> BTreeMap<&LineId, (&PageId, &StoredBlock)> {
    loaded(view)
        .flat_map(|(blocks, _)| {
            let page = &blocks[0].block.id;
            blocks[1..].iter().map(move |b| (&b.block.id, (page, b)))
        })
        .collect()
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

/// From its file, its text and its parent: a second try after a stop finds the
/// same id, also when a line came in above. A line of the file that has the id
/// already is an earlier copy.
fn own_id(file: &FileKey, text: &Side<'_>, line: &StoredBlock) -> LineId {
    let seed = format!(
        "{}\0{}\0{}\0{}",
        file.as_str(),
        line.block.id,
        line.place.parent,
        line.block.content
    );
    (0..)
        .map(|n| {
            let hash = blake3::hash(format!("{seed}\0{n}").as_bytes()).to_hex();
            EntityUri::block(&format!("copy-{}", &hash[..32]))
        })
        .find(|id| !text.has(id))
        .expect("a text has an end")
}

/// What each line means that is new, marked or missing in the file, or that
/// lives on another page. A line without an entry is a line of this file alone.
pub(crate) fn fates<'a>(b: &Between<'a>) -> BTreeMap<LineId, Fate<'a>> {
    let places = places(b.view);
    let mut out = BTreeMap::new();
    let ids: BTreeSet<&LineId> = (b.text.lines().chain(b.base.lines()))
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
    wait_together(b, &places, &mut out);
    one_note(b, &places, &mut out);
    out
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

/// The lines above, the nearest one first.
fn above<'a>(
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
    id: &LineId,
) -> impl Iterator<Item = &'a LineId> {
    let up = |id: &LineId| places.get(id).map(|(_, b)| &b.place.parent);
    std::iter::successors(up(id), move |id| up(id)).filter(|id| places.contains_key(id))
}

/// The fate of a line that the file shows.
fn shown<'a>(
    b: &Between<'a>,
    line: &'a StoredBlock,
    lives: &Lives<'a>,
    places: &BTreeMap<&LineId, (&'a PageId, &'a StoredBlock)>,
) -> Option<Fate<'a>> {
    let id = &line.block.id;
    let copy = matches!(
        b.marks.get(id),
        Some(LineMark::Copy | LineMark::Waits { .. })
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
                            cut_there(b, id, page),
                            false
                        ))
            };
            let pasted = base.is_none()
                || copy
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
    let on: BTreeSet<&FileKey> = (b.holders.iter())
        .filter(|h| h.names_unread(id))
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
        page.is_some_and(|page| cut_there(b, id, page)),
        false
    );
    // No news of the original can come from a file that is taken in, and that
    // file may wait for a line of this one.
    let settled = |h: &Holder<'_>| {
        planted_faults::fault!(
            "holon-file-sync::two-copies-of-deleted-lines-wait-for-each-other",
            matches!(lives, Lives::Deleted) && h.synced(id).is_some() && h.all_taken_in(),
            false
        )
    };
    let mut originals = b.holders.iter().filter(|h| {
        !cut && h.has_original(id, page)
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
    let left = match b.marks.get(id) {
        Some(LineMark::Waits {
            left: Some(left), ..
        }) => left.saturating_sub(b.waited),
        _ => COPY_WAITS,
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
    let own_id = own_id(b.file, &b.text, line);
    // The store has it from a take-in that stopped before the record.
    let made = planted_faults::fault!(
        "holon-file-sync::a-copy-that-a-stopped-take-in-made-its-own-line-waits-again",
        places.get(&own_id).is_some_and(|(on, _)| *on == b.page) && !b.base.has(&own_id),
        false
    );
    Some(if page.is_some() && (own || made) {
        Fate::OwnLine { id: own_id }
    } else {
        Fate::CopyWaits { left }
    })
}

/// The file of `page`, where the line lives, had it and lacks it now.
fn cut_there(b: &Between<'_>, id: &LineId, page: &PageId) -> bool {
    file_of(b, page).is_some_and(|h| {
        matches!(&h.now, HolderNow::Text(text) if !text.has(id)) && h.synced(id).is_some()
    })
}

/// The file has a line of its last sync that lives on `page` now. When the user
/// cut it there and pasted it nowhere, this file has the last one.
fn moved_away<'a>(b: &Between<'a>, id: &LineId, page: &PageId) -> Fate<'a> {
    let pasted = || {
        b.holders
            .iter()
            .any(|h| h.names_unread(id) || h.shows(id) && h.synced(id).is_none())
    };
    let last_one = cut_there(b, id, page)
        && planted_faults::fault!(
            "holon-file-sync::a-line-goes-back-to-its-old-file-beside-a-paste",
            !pasted(),
            true
        );
    if planted_faults::fault!(
        "holon-file-sync::a-line-cut-from-its-new-file-stays-there-beside-the-old-file",
        last_one,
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

/// The fate of a line that the file does not show.
fn missing<'a>(b: &Between<'a>, id: &LineId, lives: &Lives<'a>) -> Option<Fate<'a>> {
    let Lives::On(page, in_store) = lives else {
        return None;
    };
    if *page == b.page {
        // The line left the other page, so the text here is its base now.
        let was = synced(&b.base, b.marks, id).or(planted_faults::fault!(
            "holon-file-sync::a-line-that-was-a-copy-once-cannot-be-deleted",
            b.base.by_id.get(id).copied(),
            None
        ))?;
        let on: BTreeSet<&FileKey> = b
            .holders
            .iter()
            .filter(|h| {
                h.shows(id)
                    || planted_faults::fault!(
                        "holon-file-sync::a-cut-line-goes-while-a-file-that-names-it-cannot-be-read",
                        h.names_unread(id),
                        false
                    )
            })
            .map(|h| h.file)
            .collect();
        let held = planted_faults::fault!(
            "holon-file-sync::a-cut-line-goes-while-another-file-has-it",
            !on.is_empty(),
            false
        );
        return Some(if held {
            Fate::NotDeleted {
                on,
                was: before_copy(b, was, in_store),
            }
        } else {
            Fate::OwnFile { base: Some(was) }
        });
    }
    if synced(&b.base, b.marks, id).is_none() {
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
    let known = b.holders.iter().any(|h| {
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
fn before_copy(b: &Between<'_>, was: &StoredBlock, held: &StoredBlock) -> StoredBlock {
    let id = &was.block.id;
    let in_store = |text: &StoredBlock| fields(&text.block) == fields(&held.block);
    if in_store(was)
        || planted_faults::fault!(
            "holon-file-sync::the-new-text-of-a-copy-that-waited-counts-as-known-to-the-store",
            synced(&b.base, b.marks, id).is_some(),
            true
        )
    {
        return was.clone();
    }
    let mut known = b.holders.iter().filter_map(|h| h.synced(id));
    let text = (known.clone().find(|text| in_store(text)))
        .or_else(|| known.next())
        .unwrap_or(held);
    at_copy(text, was)
}

/// The text at the place of the copy.
fn at_copy(text: &StoredBlock, copy: &StoredBlock) -> StoredBlock {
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
        .filter(|(id, (page, _))| *page == b.page && !b.text.has(id))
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
                    let was = before_copy(b, was, places[id].1);
                    ((*id).clone(), Fate::NotDeleted { on, was })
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
    /// knows if the text is older than the one of the line.
    waited: BTreeMap<&'a LineId, &'a StoredBlock>,
    others: Vec<BTreeMap<&'a LineId, &'a StoredBlock>>,
    /// The lines that the user cut from the file of their page while an older
    /// file shows them unchanged: that text must not go with an edit.
    still_shown: BTreeSet<&'a LineId>,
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
        (old.lines().map(|l| (&l.block.id, l)))
            .filter(|(id, _)| !own_copy(old, id))
            .collect()
    });
    let record = |base: &Side<'a>, marks: &'a Marks| {
        (base.lines().map(|l| &l.block.id))
            .chain(marks.keys())
            .filter_map(|id| Some((id, synced(base, marks, id)?)))
            .collect()
    };
    let records = b.holders.iter().map(|h| record(&h.base, h.marks));
    let places = places(b.view);
    let waited = (b.marks.keys())
        .filter(|id| {
            waits(id)
                && (places.get(id).is_some_and(|(page, _)| *page == b.page)
                    || (b.slots.iter()).any(|old| old.has(id) && own_copy(old, id)))
        })
        .filter_map(|id| Some((id, *b.base.by_id.get(id)?)))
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
                .is_some_and(|(page, _)| cut_there(b, id, page))
                && b.holders.iter().any(|h| unchanged(h, id))
        })
        .collect();
    Copied {
        still_shown,
        waited,
        own: planted_faults::fault!(
            "holon-file-sync::the-old-text-of-a-line-that-comes-back-is-an-edit",
            record(&b.base, b.marks),
            BTreeMap::new()
        ),
        others: planted_faults::fault!(
            "holon-file-sync::a-text-from-before-the-last-write-is-no-base-of-a-pasted-line",
            slots.chain(records).collect(),
            records.collect()
        ),
    }
}

/// How a pasted line and its line in the store came apart.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Pasted<'a> {
    /// The user changed nothing: the values of the store stand.
    Same(&'a StoredBlock),
    /// It is an older text of the line: those of the store stand, with
    /// [`Overruled::OldText`].
    Old(&'a StoredBlock),
    /// Only the user changed it, since this line: those of the file stand.
    Edited(&'a StoredBlock),
    /// Holon changed it too: those of the store stand with
    /// [`Overruled::OldText`], and those of the file go to a kept copy.
    BothChanged,
    /// No file showed it, or an older file still shows those of the store:
    /// those of the file stand, and those of the store go to a kept copy.
    NoBase,
}

pub(crate) fn pasted<'a>(
    line: &StoredBlock,
    store: Option<&StoredBlock>,
    copied: &Copied<'a>,
) -> Pasted<'a> {
    let mut texts = std::iter::once(&copied.own)
        .chain(&copied.others)
        .filter_map(|t| t.get(&line.block.id));
    let values = |b: &StoredBlock| fields(&b.block);
    let Some(newest) = texts.clone().next_back() else {
        return Pasted::NoBase;
    };
    if values(newest) == values(line) {
        return Pasted::Same(newest);
    }
    if let Some(old) = (texts.clone()).find(|old| values(old) == values(line)) {
        return planted_faults::fault!(
            "holon-file-sync::an-old-text-pasted-again-has-no-note",
            Pasted::Old(old),
            Pasted::Same(old)
        );
    }
    // The other text can be a later edit of the line in its old file.
    let untouched = (copied.waited.get(&line.block.id)).is_some_and(|w| values(w) == values(line));
    if planted_faults::fault!(
        "holon-file-sync::a-copy-that-nobody-changed-goes-over-an-edit-of-its-line",
        untouched,
        false
    ) {
        return Pasted::BothChanged;
    }
    let as_store = |text: &StoredBlock| store.is_none_or(|s| values(s) == values(text));
    if planted_faults::fault!(
        "holon-file-sync::an-undo-in-holon-goes-with-a-changed-copy",
        texts.all(|text| as_store(text)),
        texts.any(|text| as_store(text))
    ) {
        if planted_faults::fault!(
            "holon-file-sync::a-text-that-an-older-file-still-shows-goes-with-an-edited-paste",
            copied.still_shown.contains(&line.block.id),
            false
        ) {
            Pasted::NoBase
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
pub(crate) fn around_moves(b: &Between<'_>, fates: &BTreeMap<LineId, Fate<'_>>) -> Around {
    let mut out = Around::default();
    let copied = copied(b);
    for (blocks, pages) in loaded(b.view) {
        if blocks[0].block.id != *b.page {
            leave_page(b, fates, &copied, blocks, pages, &mut out);
        }
    }
    out.notes.extend(gone_back(b, fates));
    out
}

/// The file of the page of a line lost it, and this older file has it still:
/// the move of Holon or the cut of the user is undone. One note for a section.
fn gone_back(b: &Between<'_>, fates: &BTreeMap<LineId, Fate<'_>>) -> Vec<LineNote> {
    let places = places(b.view);
    let was_here = |id: &LineId| {
        let was = synced(&b.base, b.marks, id)?;
        let (page, held) = places.get(id)?;
        let back = fates.get(id) == Some(&Fate::MovedHere) && cut_there(b, id, page);
        back.then_some((was, *held))
    };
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

fn leave_page(
    b: &Between<'_>,
    fates: &BTreeMap<LineId, Fate<'_>>,
    copied: &Copied<'_>,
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
    // The nearest line that moves, the line itself or one above it.
    let mut moved: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    for line in &blocks[1..] {
        let id = &line.block.id;
        let up = &line.place.parent;
        let held = || {
            b.holders.iter().any(|h| {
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
                held(),
                false
            ) {
                Below::GetsOff
            } else if planted_faults::fault!(
                "holon-file-sync::a-line-that-the-file-shows-goes-with-the-cut",
                !b.text.has(id),
                true
            ) && was_cut(line, top, copied)
            {
                Below::Deleted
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
            let deleted = !b.text.has(id) && b.holders.iter().any(|h| h.synced(id).is_some());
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
    let mut last: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    let mut out: Vec<StoredBlock> = page.order.iter().take(1).copied().cloned().collect();
    for line in page.lines().filter(|l| !left_out.contains(&l.block.id)) {
        let mut parent = &line.place.parent;
        while left_out.contains(parent) {
            parent = &page.by_id[parent].place.parent;
        }
        let mut line_out = line.clone();
        line_out.block.parent_id = parent.clone();
        line_out.place = Place {
            parent: parent.clone(),
            after: last.insert(parent, &line.block.id).cloned(),
        };
        out.push(line_out);
    }
    out
}

fn old_id<'a>(old: &BTreeMap<&'a LineId, &'a StoredBlock>, id: &LineId) -> &'a LineId {
    &old[id].block.id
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
        text.get(&line.block.id).is_some_and(|was| {
            was.place.parent == line.place.parent && fields(&was.block) == fields(&line.block)
        })
    };
    texts.peek().is_some()
        && planted_faults::fault!(
            "holon-file-sync::a-line-that-one-copied-text-lacks-goes-with-the-cut",
            texts.all(as_store),
            texts.any(as_store)
        )
}

/// `top` and every line below it, in document order.
fn section(blocks: &[StoredBlock], top: &LineId) -> Vec<StoredBlock> {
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
            let Some((_, held)) = places.get(up) else {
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
    StoreChange {
        doc: StoreDoc::Global,
        expects: expects
            .into_iter()
            .map(|expect| (StoreDoc::Global, expect))
            .collect(),
        writes,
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
        .filter(|(_, mark)| matches!(mark, LineMark::Waits { .. }))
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

/// What the records of the other files must know of this take-in, saved
/// together with the record of its file. `along`: [`Around::along`].
pub(crate) fn told_others<'a>(
    b: &Between<'a>,
    fates: &BTreeMap<LineId, Fate<'_>>,
    along: &BTreeSet<LineId>,
) -> BTreeMap<&'a FileKey, Marks> {
    let mut out: BTreeMap<&FileKey, Marks> = BTreeMap::new();
    // Also a line that Holon moved here too, or that is made again.
    let arrived = |id: &LineId| {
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
    };
    for h in b.holders {
        let named = (h.base.lines().chain(h.open.lines())).map(|l| &l.block.id);
        for id in named.chain(h.marks.keys()) {
            let cut = !h.shows(id) && (h.synced(id).is_some() || h.open.has(id));
            if arrived(id)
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
    for h in b.holders {
        for (id, mark) in h.marks {
            let LineMark::Waits {
                was: Some(was),
                left,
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
                };
                (out.entry(h.file).or_default()).insert(id.clone(), mark);
            }
        }
    }
    for (id, fate) in fates {
        if *fate != Fate::HolonMoved || b.text.has(id) {
            continue;
        }
        let was = synced(&b.base, b.marks, id).expect("the file had the line");
        let h = file_of(b, places[id].0);
        if let Some(h) = h
            && let Some(LineMark::Waits { was: None, left }) = h.marks.get(id)
            && planted_faults::fault!(
                "holon-file-sync::a-waiting-copy-forgets-the-text-that-it-was-copied-from",
                true,
                false
            )
        {
            let mark = LineMark::Waits {
                was: Some(Box::new(at_copy(was, h.base.by_id[id]))),
                left: *left,
            };
            out.entry(h.file).or_default().insert(id.clone(), mark);
        }
    }
    out
}

/// The files whose last sync or open write names a line that this take-in
/// deletes. Each gets [`LineMark::Copy`] for it, saved before the store change:
/// its text says nothing about the line any more. When the store refuses the
/// change, the old marks come back.
pub(crate) fn forgotten<'a>(
    deleted: &BTreeSet<LineId>,
    holders: &[Holder<'a>],
) -> BTreeMap<&'a FileKey, BTreeSet<LineId>> {
    let mut out: BTreeMap<&FileKey, BTreeSet<LineId>> = BTreeMap::new();
    for h in holders {
        for id in deleted {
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
            if h.synced(id).is_some() || open {
                out.entry(h.file).or_default().insert(id.clone());
            }
        }
    }
    out
}
