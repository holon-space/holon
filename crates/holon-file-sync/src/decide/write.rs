//! A page of the store goes into its file.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::LossKind;
use holon_api::RenderLoss;

use super::Act;
use super::ActEnd;
use super::After;
use super::Asked;
use super::Facts;
use super::Job;
use super::Plan;
use super::StorePage;
use super::TookOff;
use super::absent_page;
use super::as_shipped;
use super::at_first_look;
use super::base_and_text;
use super::base_ids;
use super::file_of_page;
use super::homes::stays_known;
use super::moved::OtherFile;
use super::moved::gone_to_pastes;
use super::moved::other_files;
use super::moved::waits_on;
use super::name::NameCase;
use super::name::moved;
use super::name::name_case;
use super::name::name_refusal;
use super::nothing;
use super::old_blocks;
use super::page_hash;
use super::path_of_page;
use super::saved_after_the_record;
use super::shown;
use super::shown_page;
use super::store_page;
use super::take::answer_case;
use super::take::cannot_write;
use super::take::chosen_later;
use super::take::is_blank;
use super::take::known_text;
use super::take::last_text;
use super::take::new_text;
use super::take::read_back;
use super::take::saved_at;
use super::take::saved_by_person;
use crate::file_port::DiskSeen;
use crate::file_port::Failure;
use crate::file_port::FileChange;
use crate::file_port::FileEnd;
use crate::file_port::KeptCopy;
use crate::file_port::SlotName;
use crate::format::Format;
use crate::lines;
use crate::moves;
use crate::net::whereis::WhereIs;
use crate::notice::Answer;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Holds;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NewId;
use crate::record::OpenWrite;
use crate::record::Owed;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::Row;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::store_port::LineNow;
use crate::store_port::PageView;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::TextHash;
use crate::types::WallTime;

/// A program that writes a text in parts completes a letter in this time.
const CUT_STANDS_MS: i64 = 5_000;

pub(super) enum WriteCase<'a> {
    Wait,
    Refuse(Cause),
    /// The file at the path of a page without a file holds a text that is no
    /// page. The user can put the page over it.
    NoPageAt(FileKey, Cause),
    /// The file is taken in before the next write: the store is older than the
    /// record, or it lacks a line of the base without a proof.
    TakeFirst,
    /// The user cut a line, which Holon had moved away from here, from its new
    /// file: the take-in of this text, the last one with the line, brings it
    /// back. Or the user moved it away and back again.
    TakeBack(TextHash),
    /// The file already shows the store.
    Settle(&'a Shown, Rest),
    /// The file of an absent page has lines that no other file has yet.
    Stays(Vec<Wait>),
    /// The page and its file are both gone.
    Ended,
    /// As `Ended`, but another file can have the page. When the page comes
    /// back, only the open removal tells that Holon had deleted it.
    OweRemoval,
    Write {
        change: FileChange,
        lines: BTreeSet<LineId>,
        copies: Vec<KeptCopy>,
        rest: Rest,
    },
}

/// What the new record says about the lines that are not plain.
#[derive(Default)]
pub(super) struct Rest {
    marks: BTreeMap<LineId, LineMark>,
    /// The ids that the written text does not show.
    new_ids: Vec<NewId>,
    waits: Vec<Wait>,
    /// See [`WriteCase::TakeBack`]: the text that is written has such a line.
    take_back: bool,
    /// The lines of the last sync that the written text lacks.
    out: BTreeSet<LineId>,
    /// See [`After::not_held`].
    not_held: Vec<RenderLoss>,
}

/// The lines of the last sync that live on other pages.
struct Away<'a> {
    facts: Facts<'a>,
    /// For each of these pages the lines that its file shows and had at its
    /// last sync, without those that wait there.
    arrived: BTreeMap<&'a PageId, BTreeSet<LineId>>,
    waits: BTreeMap<&'a PageId, Wait>,
}

impl<'a> Away<'a> {
    fn new(facts: &Facts<'a>) -> Self {
        Self {
            facts: *facts,
            arrived: BTreeMap::new(),
            waits: BTreeMap::new(),
        }
    }

    /// The line can leave this file. Else the file waits for the one of `page`.
    fn leaves(&mut self, line: &LineId, page: &'a PageId) -> bool {
        let facts = &self.facts;
        let arrived = (self.arrived.entry(page)).or_insert_with(|| lines_in_file(page, facts));
        let leaves = planted_faults::fault!(
            "holon-file-sync::a-line-leaves-its-file-before-the-other-file-has-it",
            arrived.contains(line),
            true
        ) && planted_faults::fault!(
            "holon-file-sync::a-pasted-line-that-waits-leaves-its-file",
            !waits_here(facts, line),
            true
        );
        if !leaves {
            let home = file_of_page(page, facts).filter(|home| {
                planted_faults::fault!(
                    "holon-file-sync::a-write-waits-for-the-old-text-of-a-file-that-is-gone",
                    !matches!(facts.others[&home.file].now, DiskSeen::Gone(_)),
                    true
                )
            });
            self.waits.entry(page).or_insert_with(|| Wait {
                row: Row::Page(page.clone()),
                held: home.and_then(FileRecord::synced).into(),
            });
        }
        leaves
    }

    /// The other waits of the record are those of its marks.
    fn waits(self, third: Vec<Wait>) -> Vec<Wait> {
        let before = self.facts.record.map_or(&[][..], |r| &r.waits);
        (before.iter())
            .filter(|w| {
                planted_faults::fault!(
                    "holon-file-sync::a-file-waits-for-another-file-when-none-of-its-lines-does",
                    !matches!(w.row, Row::Page(_)),
                    true
                )
            })
            .filter(|w| third.iter().all(|t| t.row != w.row))
            .cloned()
            .chain(self.waits.into_values())
            .chain(third.iter().cloned())
            .collect()
    }
}

fn waits_here(facts: &Facts<'_>, line: &LineId) -> bool {
    let mark = facts.record.and_then(|r| r.lines.get(line));
    matches!(mark, Some(LineMark::Copy | LineMark::Waits { .. }))
}

fn lines_in_file(page: &PageId, facts: &Facts<'_>) -> BTreeSet<LineId> {
    let Some(record) = file_of_page(page, facts) else {
        return BTreeSet::new();
    };
    let other = facts.others.get(&record.file);
    let DiskSeen::Text(shown) = &other.expect("decide asked for this file").now else {
        return BTreeSet::new();
    };
    // A text that is no page has no line for sure.
    let Some((base, text)) = base_and_text(record, &shown.text, facts) else {
        return BTreeSet::new();
    };
    let shows: BTreeSet<&LineId> = text.iter().map(|b| &b.block.id).collect();
    (base.iter().map(|b| &b.block.id))
        .filter(|id| {
            planted_faults::fault!(
                "holon-file-sync::a-line-leaves-its-file-though-the-other-file-does-not-show-it",
                shows.contains(id),
                true
            )
        })
        .filter(|id| {
            !matches!(
                record.lines.get(id),
                Some(LineMark::Copy | LineMark::CutCopy | LineMark::Waits { .. })
            )
        })
        .cloned()
        .collect()
}

/// The files that a write must see before a line leaves this one.
pub(super) fn files_of_lines(facts: &Facts<'_>) -> BTreeSet<FileKey> {
    (homes_of_lines(facts).into_iter())
        .chain(files_beside(facts))
        .filter(|file| !facts.others.contains_key(file))
        .collect()
}

/// The files of the pages that have a line of the job.
pub(super) fn homes_of_lines(facts: &Facts<'_>) -> BTreeSet<FileKey> {
    (facts.view.lines.values())
        .filter_map(|line| match line {
            LineNow::Elsewhere { page, .. } => planted_faults::fault!(
                "holon-file-sync::a-write-does-not-read-the-file-of-the-page-that-has-the-line",
                file_of_page(page, facts),
                None
            ),
            _ => None,
        })
        .map(|r| r.file.clone())
        .collect()
}

/// The lines that wait in the file of their page for a file that shows them.
fn cut_there<'a>(facts: &Facts<'a>) -> Vec<(&'a LineId, &'a PageId)> {
    (facts.view.lines.iter())
        .filter_map(|(id, line)| match line {
            LineNow::Elsewhere { page, .. } => Some((id, page)),
            _ => None,
        })
        .filter(|(id, page)| {
            let mark = file_of_page(page, facts).and_then(|r| r.lines.get(*id));
            matches!(mark, Some(LineMark::Waits { was: Some(_), .. }))
        })
        .collect()
}

/// The other files that name one of these lines.
fn files_beside<'a>(facts: &Facts<'a>) -> impl Iterator<Item = FileKey> + 'a {
    let own = facts.record.map(|r| &r.file);
    let holders = facts.holders;
    (cut_there(facts).into_iter())
        .filter_map(|(id, _)| holders.get(id))
        .flatten()
        .filter_map(|row| match row {
            Row::OnDisk(file) | Row::Record(file) => Some(file),
            Row::Page(_) | Row::Slot(_) | Row::FreePath(_) | Row::NoFile(_) => None,
        })
        .filter(move |file| Some(*file) != own)
        .cloned()
}

/// The user moved a line away, and moved it back before this write: the text is
/// the one of the last sync again. Only the mark tells, and the write drops it.
fn moved_back(shown: &str, facts: &Facts<'_>) -> bool {
    let left =
        |id: &LineId| (facts.record).is_some_and(|r| r.lines.get(id) == Some(&LineMark::Copy));
    let away: Vec<_> = (facts.view.lines.iter())
        .filter_map(|(id, line)| match line {
            LineNow::Elsewhere { page, .. } if left(id) => Some((id, page)),
            _ => None,
        })
        .collect();
    if away.is_empty() {
        return false;
    }
    let others = other_files(facts.record.map(|r| &r.page), facts);
    let holders: Vec<_> = others.iter().map(OtherFile::holder).collect();
    let named = facts.format.ids_in(shown);
    (away.into_iter()).any(|(id, page)| named.contains(id) && moves::cut_there(&holders, id, page))
}

/// `None`: a line waits in its new file for this one alone. Else the waits for
/// the third files that have such a line too.
fn waits_for_third_files(shown: &str, facts: &Facts<'_>) -> Option<Vec<Wait>> {
    let cut = cut_there(facts);
    if cut.is_empty() {
        return Some(Vec::new());
    }
    let others = other_files(facts.record.map(|r| &r.page), facts);
    let holders: Vec<_> = others.iter().map(OtherFile::holder).collect();
    let named = facts.format.ids_in(shown);
    let mut files = BTreeSet::new();
    let cut_here =
        |id: &LineId| (facts.record).is_some_and(|r| r.lines.get(id) == Some(&LineMark::CutCopy));
    let shown = |id: &LineId| named.contains(id) && !cut_here(id);
    for (id, page) in cut.into_iter().filter(|(id, _)| shown(id)) {
        let Some(third) = moves::cut_line_is_also_in(&holders, id, page) else {
            continue;
        };
        let alone = planted_faults::fault!(
            "holon-file-sync::a-write-asks-for-a-take-in-beside-a-third-file-with-the-line",
            third.is_empty(),
            true
        ) && planted_faults::fault!(
            "holon-file-sync::the-old-and-the-new-file-of-a-moved-line-wait-for-each-other",
            true,
            false
        );
        if alone {
            return None;
        }
        files.extend(third);
    }
    Some(
        (files.into_iter())
            .flat_map(|f| waits_on(f, facts))
            .collect(),
    )
}

/// The file shows a pasted line, or one that waits for another file, and no
/// take-in has decided yet whether it is a line of this page.
fn undecided(base: &[StoredBlock], facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-write-takes-a-pasted-line-away-that-no-take-in-decided",
        (base.iter().skip(1).map(|b| &b.block.id)).any(|id| {
            waits_here(facts, id)
                && !matches!(facts.view.lines.get(id), Some(LineNow::Elsewhere { .. }))
        }),
        false
    )
}

pub(super) fn write_case<'a>(facts: &Facts<'a>) -> WriteCase<'a> {
    match write_case_with(facts, false) {
        // The refusal would hold back an edit of the user that no take-in saw.
        WriteCase::Refuse(_) if shown(facts.disk).is_some_and(|s| !shows_base(facts, s)) => {
            WriteCase::Wait
        }
        case => case,
    }
}

/// A free path with an open write: Holon took the old file off, or a person
/// renamed the file with the text of the write in it. A second file beside the
/// renamed one is made only when no other file has the page. The old file in
/// the slot proves nothing here: it is there after a whole exchange too.
pub(super) fn unless_renamed<'a>(case: WriteCase<'a>, facts: &Facts<'_>) -> WriteCase<'a> {
    let new = matches!(
        case,
        WriteCase::Write {
            change: FileChange::New { .. },
            ..
        }
    );
    // The slot shows that Holon took the file off, so nobody renamed it.
    let owed = facts.record.is_some_and(|r| r.open_write.is_some())
        && (facts.took_off == TookOff::No || removed_too_much(facts).is_none());
    let renamed = planted_faults::fault!(
        "holon-file-sync::a-write-makes-a-second-file-beside-a-renamed-one",
        new && owed
            && planted_faults::fault!(
                "holon-file-sync::a-taken-off-file-is-made-again-beside-a-renamed-one",
                true,
                facts.took_off != TookOff::Yes
            )
            && !facts.alone,
        false
    );
    if renamed { WriteCase::Wait } else { case }
}

/// A file that came to a path where Holon saw none is new information, also
/// with the text of the last sync: its deleted page lives again.
pub(super) fn is_news(facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::an-old-text-that-comes-to-a-free-path-goes-with-its-deleted-page",
        facts.came_back,
        false
    )
}

pub(super) fn shows_base(facts: &Facts<'_>, shown: &Shown) -> bool {
    facts
        .record
        .and_then(|r| known_text(&r.base))
        .is_some_and(|base| base == shown.text)
}

/// The answer of the user puts the store over the text of the file.
pub(super) fn rewrite_case<'a>(answer: &Answer, facts: &Facts<'a>) -> WriteCase<'a> {
    match answer_case(answer, facts) {
        Some(()) => write_case_with(facts, true),
        None => WriteCase::Wait,
    }
}

fn write_case_with<'a>(facts: &Facts<'a>, rewrite: bool) -> WriteCase<'a> {
    let (above, blocks) = match store_page(facts.view) {
        StorePage::Here { above, blocks, .. } => (above, blocks),
        StorePage::Absent => return page_gone(facts, rewrite),
        StorePage::NotNow => return WriteCase::Wait,
    };
    let open = facts.record.and_then(|r| r.open_write.as_ref());
    // The page went away while a write of it was open: this write makes the
    // file again. There is no text to take in first.
    let comes_back = matches!(facts.disk, DiskSeen::Gone(_))
        && planted_faults::fault!(
            "holon-file-sync::f55-an-absent-page-counts-as-gone-while-a-write-is-open",
            planted_faults::fault!(
                "holon-file-sync::a-page-that-comes-back-after-its-file-went-stays-without-a-file",
                open.is_some(),
                open.is_some_and(|w| !matches!(w.change, FileChange::Remove { .. }))
            ),
            false
        );
    let older = facts.record.is_some_and(|r| !matches!(r.base, Base::None))
        && planted_faults::fault!(
            "holon-file-sync::f30-a-write-does-not-compare-the-version-of-the-store",
            facts.view.older_than_known,
            false
        );
    let lacking_is_deleted = planted_faults::fault!(
        "holon-file-sync::f19-a-line-that-an-older-store-lacks-counts-as-deleted",
        false,
        true
    );
    if older && !comes_back && !rewrite && !lacking_is_deleted {
        return WriteCase::TakeFirst;
    }
    let file = match facts.record {
        Some(r) => r.file.clone(),
        None => match path_of_page(facts.format, facts.folder, above, blocks) {
            Ok(file) => file,
            Err(reason) => return WriteCase::Refuse(Cause::NoPath(reason)),
        },
    };
    if facts.record.is_none()
        && !rewrite
        && planted_faults::fault!(
            "holon-file-sync::a-page-that-holon-ships-gets-a-file",
            as_shipped(facts.format, &file, blocks),
            false
        )
        || facts.record.is_none()
            && !rewrite
            && planted_faults::fault!(
                "holon-file-sync::the-page-of-a-folder-gets-a-file-at-once",
                facts.only_a_folder,
                false
            )
    {
        return WriteCase::Wait;
    }
    if !facts.format.writes(&file) {
        let first = planted_faults::fault!(
            "holon-file-sync::a-page-whose-file-holon-cannot-write-waits-without-a-notice",
            facts.record.is_none(),
            false
        );
        return if first {
            WriteCase::Refuse(Cause::NoPath(Reason(format!(
                "the page belongs in {}, and Holon can only read files of this kind",
                file.as_str()
            ))))
        } else {
            WriteCase::Wait
        };
    }
    if let Some(record) = facts.record.filter(|_| !rewrite && open.is_none()) {
        let shows = shown(facts.disk).filter(|s| shows_base(facts, s));
        if planted_faults::fault!(
            "holon-file-sync::a-write-comes-before-the-new-name-of-its-file-is-read",
            record.base_file.is_some() && shows.is_some(),
            false
        ) {
            return WriteCase::TakeFirst;
        }
        if let (NameCase::Move(to), Some(shown)) = (name_case(facts), shows) {
            return WriteCase::Write {
                change: FileChange::Move {
                    path: file,
                    expect: shown.clone(),
                    to,
                },
                lines: BTreeSet::new(),
                copies: Vec::new(),
                rest: Rest::default(),
            };
        }
    }
    let page = &blocks[0].block.id;
    let store = || shown_page(facts, &file, page);
    let Some(base_blocks) = lines_of_base(facts, &file, page, store, rewrite) else {
        return WriteCase::TakeFirst;
    };
    if !rewrite && !matches!(facts.disk, DiskSeen::Gone(_)) && undecided(&base_blocks, facts) {
        return WriteCase::Wait;
    }
    let third = match facts.disk {
        DiskSeen::Text(shown) if !rewrite && shows_base(facts, shown) => {
            if planted_faults::fault!(
                "holon-file-sync::a-write-forgets-that-the-user-moved-a-line-back",
                moved_back(&shown.text, facts),
                false
            ) {
                return WriteCase::TakeBack(TextHash::of(&shown.text));
            }
            let Some(waits) = waits_for_third_files(&shown.text, facts) else {
                return WriteCase::TakeBack(TextHash::of(&shown.text));
            };
            waits
        }
        _ => Vec::new(),
    };
    // A line of the base leaves the file only with a proof.
    let on_page: BTreeSet<&LineId> = blocks.iter().map(|b| &b.block.id).collect();
    let mut kept: Vec<StoredBlock> = Vec::new();
    let mut away = Away::new(facts);
    let base_side = lines::Side::new(&base_blocks);
    let (marks, for_pastes) = match facts.record {
        Some(r) => (r.lines.clone(), Vec::new()),
        None => gone_to_pastes(&file, page, blocks, facts),
    };
    let written = planted_faults::fault!(
        "holon-file-sync::a-line-that-waits-for-another-file-is-written-again",
        moves::without_waiting(blocks, &base_side, &marks),
        blocks.to_vec()
    );
    let written = planted_faults::fault!(
        "holon-file-sync::a-write-puts-a-list-in-the-order-of-the-store",
        lines::sets_as_in(written, &base_side),
        written
    );
    let is_copy = |id: &LineId| {
        matches!(
            marks.get(id),
            Some(LineMark::Waits {
                was: None,
                left: Some(_),
                ..
            })
        )
    };
    let mut lacks = facts.view.older_than_known;
    let mut left = false;
    for b in base_blocks
        .iter()
        .skip(1)
        .filter(|b| !on_page.contains(&b.block.id))
    {
        match facts
            .view
            .lines
            .get(&b.block.id)
            .expect("decide asked for each line of the base")
        {
            LineNow::Deleted => {}
            LineNow::NotReachable(now)
                if planted_faults::fault!(
                    "holon-file-sync::a-line-that-went-into-holons-own-storage-stays-in-its-file",
                    now.place.parent == EntityUri::no_parent(),
                    false
                ) && planted_faults::fault!(
                    "holon-file-sync::a-line-goes-from-its-file-with-a-word-that-holons-own-storage-lacks",
                    !lines::goes_after(std::slice::from_ref(b), |_| Some((**now).clone()), &[]),
                    true
                ) => {}
            LineNow::NotReachable(_) | LineNow::NotLoaded => kept.push(b.clone()),
            LineNow::NotHeld if comes_back || rewrite || lacking_is_deleted => lacks = true,
            LineNow::NotHeld => return WriteCase::TakeFirst,
            LineNow::Elsewhere { page, .. } => {
                if away.leaves(&b.block.id, page) {
                    left = true;
                    continue;
                }
                let mut line = b.clone();
                while planted_faults::fault!(
                    "holon-file-sync::a-line-that-stays-names-a-parent-that-left-the-file",
                    !on_page.contains(&line.place.parent)
                        && !kept.iter().any(|k| k.block.id == line.place.parent),
                    false
                ) {
                    line.place.parent = base_side.by_id[&line.place.parent].place.parent.clone();
                }
                let stays_beside = |id: &LineId| {
                    (written.iter().chain(&kept))
                        .any(|n| n.block.id == *id && n.place.parent == line.place.parent)
                };
                // [`lines::below_waiting`] takes such a line away from there.
                let goes_below_copy = |o: &StoredBlock| {
                    o.place.parent != line.place.parent
                        && is_copy(&o.place.parent)
                        && kept.iter().any(|k| k.block.id == o.place.parent)
                };
                let before = (base_blocks.iter().skip(1))
                    .take_while(|o| o.block.id != b.block.id)
                    .filter(|o| stays_beside(&o.block.id) && !goes_below_copy(o))
                    .last();
                line.place.after = planted_faults::fault!(
                    "holon-file-sync::a-line-that-stays-goes-above-the-lines-before-it",
                    before.map(|o| o.block.id.clone()),
                    b.place.after.clone()
                );
                kept.push(line);
            }
            LineNow::Here(_) => panic!(
                "the store view says {} is on the page, and the page does not hold it",
                b.block.id
            ),
        }
    }
    // The last sync does not know the lines of the write that is lost.
    if comes_back
        && let Some(text) = open.and_then(new_text)
        && let Ok(parsed) = facts.format.parse(&file, text)
    {
        let only_there = old_blocks(&file, page, &parsed, &base_blocks)
            .into_iter()
            .skip(1)
            .filter(|b| !on_page.contains(&b.block.id))
            .filter(|b| !base_side.by_id.contains_key(&b.block.id))
            .filter(|b| {
                matches!(
                    facts.view.lines.get(&b.block.id),
                    Some(LineNow::NotReachable(_) | LineNow::NotLoaded)
                )
            });
        planted_faults::fault!(
            "holon-file-sync::a-line-below-no-page-that-only-an-open-write-has-goes-with-the-file",
            kept.extend(only_there),
            ()
        );
    }
    let waits = |id: &LineId| is_copy(id) && kept.iter().any(|b| b.block.id == *id);
    let page_blocks = lines::with_kept(&written, &kept);
    let mut page_blocks = planted_faults::fault!(
        "holon-file-sync::a-write-takes-a-line-off-the-copy-that-waits-above-it",
        lines::below_waiting(page_blocks, &base_side, &waits),
        page_blocks
    );
    page_blocks.truncate(planted_faults::fault!(
        "holon-file-sync::a-write-leaves-out-the-lines-after-the-first-200",
        usize::MAX,
        200
    ));
    let refuse =
        |reason| WriteCase::Refuse(cannot_write(facts.format, &file, &page_blocks, reason));
    let (text, losses): (Arc<str>, _) = match facts.format.render(&file, &page_blocks) {
        Ok(rendered) => (rendered.text.into(), rendered.losses),
        Err(reason) => return refuse(reason),
    };
    let lines::WithIds {
        blocks: new_blocks,
        new_ids,
        ..
    } = match facts.format.parse(&file, &text) {
        Ok(p) => read_back(&file, page, &p, &page_blocks),
        Err(reason) => return refuse(reason),
    };
    let shown_ids: BTreeSet<&LineId> = new_blocks.iter().map(|b| &b.block.id).collect();
    if let Some(lost) = page_blocks
        .iter()
        .map(|b| &b.block.id)
        .find(|id| !shown_ids.contains(id))
    {
        return WriteCase::Refuse(Cause::WouldLose { line: lost.clone() });
    }
    // The refused text is no text to take in, but the new one is.
    let (third, take_back) = if rewrite {
        waits_for_third_files(&text, facts).map_or((Vec::new(), true), |waits| (waits, false))
    } else {
        (third, false)
    };
    let rest = Rest {
        marks: (marks.into_iter())
            .filter(|(id, mark)| {
                planted_faults::fault!(
                    "holon-file-sync::a-line-that-was-moved-away-once-stays-marked",
                    *mark != LineMark::Copy,
                    true
                ) && planted_faults::fault!(
                    "holon-file-sync::a-good-write-leaves-the-mark-of-a-line-that-was-not-out",
                    *mark != LineMark::NotOut,
                    true
                ) && (shown_ids.contains(id) || on_page.contains(id))
                    && !(*mark == LineMark::CutCopy && on_page.contains(id))
            })
            .collect(),
        new_ids: planted_faults::fault!(
            "holon-file-sync::a-write-forgets-the-ids-that-its-text-does-not-show",
            new_ids,
            Vec::new()
        ),
        waits: away.waits([third, for_pastes].concat()),
        take_back: planted_faults::fault!(
            "holon-file-sync::a-line-that-a-rewrite-keeps-is-not-taken-back",
            take_back,
            false
        ),
        out: (base_blocks.iter().skip(1))
            .map(|b| &b.block.id)
            .filter(|id| !shown_ids.contains(id))
            .cloned()
            .collect(),
        not_held: (losses.into_iter())
            .filter(|loss| {
                // The file holds an added id: it lacks nothing.
                let held = planted_faults::fault!(
                    "holon-file-sync::a-write-tells-an-id-that-the-file-holds",
                    loss.kind == LossKind::IdAdded,
                    false
                );
                !held
                    && planted_faults::fault!(
                        "holon-file-sync::a-write-tells-a-loss-of-a-silent-kind",
                        loss.kind.told_by_a_write(),
                        true
                    )
            })
            .collect(),
    };
    let base_fields: BTreeMap<&LineId, BTreeMap<String, holon_api::Value>> = base_blocks
        .iter()
        .map(|b| (&b.block.id, lines::fields(&b.block)))
        .collect();
    let changed: BTreeSet<LineId> = blocks
        .iter()
        .skip(1)
        .filter(|b| shown_ids.contains(&b.block.id))
        .filter(|b| base_fields.get(&b.block.id) != Some(&lines::fields(&b.block)))
        .map(|b| b.block.id.clone())
        .collect();
    let has_other_words_elsewhere = |id: &LineId| match facts.view.lines.get(id) {
        Some(LineNow::Elsewhere { block, .. }) => {
            !shown_ids.contains(id) && base_fields.get(id) != Some(&lines::fields(&block.block))
        }
        _ => false,
    };
    let cut = matches!(facts.disk, DiskSeen::CutInLetter(_));
    let copy_of = |text| KeptCopy {
        why: None,
        beside: Some(file.clone()),
        page: page.clone(),
        text,
        lost: Vec::new(),
    };
    let blocks_of = |text: &str| {
        // ALLOW(ok): a text without a parse holds no value that can be found
        // again
        let parsed = facts.format.parse(&file, text).ok()?;
        Some(old_blocks(&file, page, &parsed, &base_blocks))
    };
    let has_other_value = |text: &str, kept: &[&[StoredBlock]]| {
        planted_faults::fault!(
            "holon-file-sync::a-value-of-another-line-counts-as-the-one-of-this-line",
            blocks_of(text).is_none_or(|text| lines::has_other_value(&text, kept)),
            blocks_of(text).is_none_or(|text| {
                let values = |b: &StoredBlock| lines::fields(&b.block);
                let held: Vec<_> = kept.iter().copied().flatten().map(values).collect();
                (text.iter().flat_map(values))
                    .any(|(k, v)| held.iter().all(|h| h.get(&k) != Some(&v)))
            })
        )
    };
    match facts.disk {
        // A file that no record knows is taken in, also with the text of the
        // page.
        DiskSeen::Text(shown) if facts.record.is_none() => {
            match facts.format.parse(&file, &shown.text) {
                Ok(_) => WriteCase::Wait,
                Err(reason) => WriteCase::NoPageAt(file, Cause::NoPage(reason)),
            }
        }
        // No program completes the letter any more.
        DiskSeen::CutInLetter(shown)
            if facts.record.is_none()
                && planted_faults::fault!(
                    "holon-file-sync::a-cut-text-at-the-path-of-a-page-without-a-file-is-never-asked-about",
                    facts.now.0 - saved_at(&shown.stamp).0 >= CUT_STANDS_MS,
                    false
                ) =>
        {
            WriteCase::NoPageAt(file, Cause::CutInLetter)
        }
        // A text that Holon did not write to its end is written again.
        DiskSeen::CutInLetter(shown) if !rewrite && !shows_base(facts, shown) => WriteCase::Wait,
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => {
            let shows_base = shows_base(facts, shown);
            if !cut && *shown.text == *text {
                // A person took a line out that the store moved away. Only a
                // take-in gives the notice.
                let taken_out = left && !rewrite && !shows_base && open.is_none();
                return if planted_faults::fault!(
                    "holon-file-sync::a-write-settles-a-deletion-of-a-line-that-holon-moved",
                    taken_out,
                    false
                ) {
                    WriteCase::Wait
                } else {
                    WriteCase::Settle(shown, rest)
                };
            }
            if !rewrite && !shows_base {
                return WriteCase::Wait;
            }
            let mut copies = Vec::new();
            // The same text again starts no take-in.
            let chosen = planted_faults::fault!(
                "holon-file-sync::a-write-goes-over-a-word-that-a-later-save-chose-without-a-copy",
                chosen_later(facts, shown),
                BTreeSet::new()
            );
            let goes = |id: &LineId| {
                changed.contains(id)
                    || planted_faults::fault!(
                        "holon-file-sync::a-word-that-a-later-save-chose-goes-with-its-moved-line-without-a-copy",
                        has_other_words_elsewhere(id),
                        false
                    )
            };
            if !rewrite && chosen.iter().any(goes) {
                copies.push(copy_of(shown.text.clone()));
            }
            if rewrite {
                let last = match open {
                    Some(write) => Some(last_text(write).clone()),
                    None => facts.record.and_then(|r| known_text(&r.base)),
                };
                // Nothing goes with a text that Holon would write in the same
                // way and that has no value of its own.
                let only_ours = blocks_of(&shown.text)
                    // ALLOW(ok): a text that Holon cannot write again gets a kept copy
                    .and_then(|blocks| facts.format.render(&file, &blocks).ok())
                    .is_some_and(|again| *again.text == *shown.text)
                    && !has_other_value(&shown.text, &[&new_blocks]);
                if !planted_faults::fault!(
                    "holon-file-sync::a-rewrite-keeps-a-copy-of-a-text-that-says-nothing-of-its-own",
                    only_ours,
                    false
                ) {
                    copies.push(copy_of(shown.text.clone()));
                }
                copies.extend(
                    last.filter(|last| {
                        planted_faults::fault!(
                            "holon-file-sync::a-line-that-only-the-last-sync-has-goes-without-a-copy",
                            lacks
                                && has_other_value(
                                    last,
                                    &[&new_blocks, &blocks_of(&shown.text).unwrap_or_default()],
                                ),
                            false
                        )
                    })
                    .map(copy_of),
                );
            }
            let written_again = planted_faults::fault!(
                "holon-file-sync::an-older-text-that-is-back-at-a-start-goes-without-a-copy",
                saved_after_the_record(facts, shown),
                false
            );
            if !rewrite && written_again && has_other_value(&shown.text, &[&new_blocks]) {
                copies.push(copy_of(shown.text.clone()));
            }
            WriteCase::Write {
                change: FileChange::Exchange {
                    path: file.clone(),
                    expect: shown.clone(),
                    text,
                },
                lines: changed,
                copies,
                rest,
            }
        }
        DiskSeen::Gone(_)
            if comes_back || facts.record.is_none_or(|r| matches!(r.base, Base::None)) =>
        {
            let went_back = planted_faults::fault!(
                "holon-file-sync::the-text-of-an-open-write-is-kept-though-holon-changed-it",
                lacks,
                true
            );
            let copies = open
                .map(last_text)
                .filter(|open_text| went_back && has_other_value(open_text, &[&new_blocks]))
                .map(|text| copy_of(text.clone()))
                .into_iter()
                .collect();
            WriteCase::Write {
                copies,
                change: FileChange::New {
                    path: file.clone(),
                    text,
                },
                lines: changed,
                rest,
            }
        }
        _ => WriteCase::Wait,
    }
}

/// The lines of the last sync; none when its text is no page. `None`: the file
/// is taken in first.
fn lines_of_base(
    facts: &Facts<'_>,
    file: &FileKey,
    page: &PageId,
    store: impl FnOnce() -> Vec<StoredBlock>,
    rewrite: bool,
) -> Option<Vec<StoredBlock>> {
    match base_ids(file, page, facts.record, store, None, facts.format) {
        Ok(base) => Some(base.blocks),
        Err(_) if rewrite => Some(Vec::new()),
        // Each text that is taken in or written whole is a page of this version
        // of the format, so this one is the first part of a write.
        Err(_)
            if planted_faults::fault!(
                "holon-file-sync::a-page-that-is-cut-in-its-head-is-taken-in-before-the-next-write",
                facts
                    .record
                    .is_some_and(|r| r.format == Some(facts.format.version())),
                false
            ) =>
        {
            Some(Vec::new())
        }
        Err(_) => None,
    }
}

/// A file shows the page as a line, and one that is read soon can be its own.
fn line_can_have_file(facts: &Facts<'_>) -> bool {
    matches!(facts.where_is, Some(WhereIs::LineIn(_))) && !facts.alone
}

/// The store knows the page as a line, so nobody forgets it. Its refused copy
/// waits for the end of this record.
fn is_line_beside_a_copy(page: &LineNow, facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-copy-is-refused-for-ever-beside-a-page-that-is-a-line",
        matches!(page, LineNow::Elsewhere { .. })
            && matches!(facts.where_is, Some(WhereIs::At(_)))
            && facts.alone,
        false
    )
}

/// A stop came after the removal of the old file of a line. The text goes back
/// to its path when somebody saved the file once more before the removal, or
/// when the file of the line does not show the line any more.
fn removed_too_much<'a>(facts: &Facts<'a>) -> Option<&'a Arc<str>> {
    let record = facts.record?;
    let open = record.open_write.as_ref()?;
    let LineNow::Elsewhere { page: on, .. } = absent_page(facts)? else {
        return None;
    };
    if !matches!(facts.disk, DiskSeen::Gone(_)) {
        return None;
    }
    let expect = match &open.change {
        FileChange::Remove { expect, .. } => expect,
        // It goes back now, or a stop came before it was back.
        FileChange::New { text, .. } => {
            return planted_faults::fault!(
                "holon-file-sync::a-stop-before-an-old-file-was-back-loses-it",
                Some(text),
                (facts.took_off != TookOff::No).then_some(text)
            );
        }
        FileChange::Exchange { .. } | FileChange::Move { .. } => return None,
    };
    let line_went = || {
        let others = other_files(Some(&record.page), facts);
        let holders: Vec<_> = others.iter().map(OtherFile::holder).collect();
        holders.iter().any(|h| h.page == on)
            && !holders
                .iter()
                .any(|h| h.shows(&record.page) || h.names_unread(&record.page))
    };
    let owed = match facts.took_off {
        TookOff::No => false,
        TookOff::NotKnown => planted_faults::fault!(
            "holon-file-sync::a-stop-after-the-removal-of-a-file-that-was-saved-again-loses-it",
            true,
            false
        ),
        TookOff::Yes => planted_faults::fault!(
            "holon-file-sync::a-stop-after-the-removal-of-an-old-file-loses-it-with-the-cut-of-its-line",
            line_went(),
            false
        ),
    };
    owed.then_some(&expect.text)
}

fn old_file_again<'a>(record: &FileRecord, text: Arc<str>) -> WriteCase<'a> {
    let open = record.open_write.as_ref();
    WriteCase::Write {
        change: FileChange::New {
            path: record.file.clone(),
            text,
        },
        lines: open.map_or_else(BTreeSet::new, |w| w.lines.clone()),
        copies: Vec::new(),
        rest: Rest {
            marks: record.lines.clone(),
            new_ids: Vec::new(),
            waits: record.waits.clone(),
            take_back: false,
            out: BTreeSet::new(),
            not_held: Vec::new(),
        },
    }
}

/// The file goes only when the store proves that its page and each line of the
/// last sync were deleted.
pub(super) fn page_gone<'a>(facts: &Facts<'a>, rewrite: bool) -> WriteCase<'a> {
    // No sync had a text of this file, so none is left to wait for.
    if matches!(facts.disk, DiskSeen::Gone(_))
        && planted_faults::fault!(
            "holon-file-sync::a-refused-first-write-keeps-its-record-without-a-page",
            facts.record.is_some_and(FileRecord::only_refused),
            false
        )
    {
        return WriteCase::Ended;
    }
    let (Some(record), Some(page)) = (facts.record, absent_page(facts)) else {
        return WriteCase::Wait;
    };
    if let Some(text) = removed_too_much(facts) {
        return old_file_again(record, text.clone());
    }
    let removing = matches!(
        record.open_write,
        Some(OpenWrite {
            change: FileChange::Remove { .. },
            ..
        })
    );
    // The file can have another name, and only this record says that its page
    // was deleted.
    let proven = planted_faults::fault!(
        "holon-file-sync::the-record-of-a-deleted-page-ends-before-the-proof",
        (!stays_known(facts) || is_line_beside_a_copy(page, facts)) && !line_can_have_file(facts),
        true
    );
    match page {
        LineNow::Deleted => {}
        LineNow::NotHeld
            if planted_faults::fault!(
                "holon-file-sync::an-older-store-removes-files",
                false,
                true
            ) => {}
        // An older store says where the line was once.
        LineNow::Elsewhere { .. }
            if planted_faults::fault!(
                "holon-file-sync::a-file-goes-when-an-older-store-says-its-page-is-a-line",
                !facts.view.older_than_known,
                true
            ) => {}
        LineNow::NotHeld | LineNow::Elsewhere { .. } => {
            return match facts.disk {
                DiskSeen::Text(_) if known_text(&record.base).is_some() => WriteCase::TakeFirst,
                DiskSeen::Gone(_)
                    if planted_faults::fault!(
                        "holon-file-sync::a-stop-after-a-removal-keeps-the-record-of-a-file-that-is-gone",
                        removing && proven,
                        false
                    ) =>
                {
                    WriteCase::Ended
                }
                // The text of an open write can be the only one of the page:
                // the write itself takes the old file off its path. Without
                // one, a person did.
                DiskSeen::Gone(_) if facts.view.older_than_known => {
                    let open = planted_faults::fault!(
                        "holon-file-sync::a-page-that-no-store-has-waits-beside-a-free-path",
                        record.open_write.as_ref(),
                        None
                    );
                    let text = planted_faults::fault!(
                        "holon-file-sync::a-page-without-an-open-write-comes-back",
                        open.and_then(new_text).cloned(),
                        open.and_then(new_text)
                            .cloned()
                            .or(known_text(&record.base))
                    );
                    text.map_or(WriteCase::Wait, |text| old_file_again(record, text))
                }
                _ => WriteCase::Wait,
            };
        }
        LineNow::NotReachable(_) | LineNow::NotLoaded
            if planted_faults::fault!(
                "holon-file-sync::a-page-of-a-document-that-is-not-loaded-loses-its-file",
                false,
                true
            ) => {}
        LineNow::NotReachable(_) | LineNow::NotLoaded => return WriteCase::Wait,
        LineNow::Here(_) => unreachable!("absent_page refuses it"),
    }
    let shown = match facts.disk {
        DiskSeen::Gone(_)
            if proven
                && planted_faults::fault!(
                    "holon-file-sync::a-page-and-a-file-that-are-both-gone-keep-their-record",
                    true,
                    false
                ) =>
        {
            return WriteCase::Ended;
        }
        DiskSeen::Gone(_)
            if record.open_write.is_none()
                && synced_file(&record.base).is_some()
                && planted_faults::fault!(
                    "holon-file-sync::a-deleted-page-whose-file-went-comes-back-without-a-file",
                    !proven,
                    false
                ) =>
        {
            return WriteCase::OweRemoval;
        }
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown)
            if rewrite
                || planted_faults::fault!(
                    "holon-file-sync::a-file-with-an-edit-goes-with-its-page",
                    shows_base(facts, shown)
                        && !(is_news(facts)
                            && planted_faults::fault!(
                                "holon-file-sync::a-file-at-a-new-name-brings-a-page-back-that-is-a-line",
                                !matches!(page, LineNow::Elsewhere { .. }),
                                true
                            )),
                    true
                ) =>
        {
            shown
        }
        // The take-in of this text began before the file came back.
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown)
            if planted_faults::fault!(
                "holon-file-sync::a-file-that-came-back-beside-its-take-in-is-not-taken-in-again",
                record.open_write.is_none() && shows_base(facts, shown) && is_news(facts),
                false
            ) && planted_faults::fault!(
                "holon-file-sync::a-file-that-came-before-the-deletion-of-its-page-brings-the-page-back",
                facts.came_after_it,
                true
            ) =>
        {
            return WriteCase::TakeFirst;
        }
        _ => return WriteCase::Wait,
    };
    let Some(base) = lines_of_base(facts, &record.file, &record.page, Vec::new, rewrite) else {
        return WriteCase::TakeFirst;
    };
    if !rewrite && undecided(&base, facts) {
        return WriteCase::Wait;
    }
    let mut away = Away::new(facts);
    let mut stays = matches!(page, LineNow::Elsewhere { page, .. }
        if !away.leaves(&record.page, page));
    let both_delete = planted_faults::fault!(
        "holon-file-sync::the-file-of-a-deleted-page-and-a-cut-line-wait-for-each-other",
        matches!(page, LineNow::Deleted),
        false
    );
    let others = other_files(Some(&record.page), facts);
    let holders: Vec<_> = others.iter().map(OtherFile::holder).collect();
    // The line is a page again in the only file that still shows it.
    if let LineNow::Elsewhere { page: on, .. } = page
        && !rewrite
        && moves::cut_line_is_also_in(&holders, &record.page, on)
            .is_some_and(|files| files.is_empty())
    {
        return WriteCase::TakeBack(TextHash::of(&shown.text));
    }
    let mut third = BTreeSet::new();
    for b in base.iter().skip(1) {
        let line = facts.view.lines.get(&b.block.id);
        match line.expect("decide asked for each line of the base") {
            LineNow::Deleted => {}
            LineNow::NotHeld | LineNow::NotReachable(_) | LineNow::NotLoaded
                if planted_faults::fault!(
                    "holon-file-sync::a-page-with-a-line-that-is-not-loaded-loses-its-file",
                    true,
                    false
                ) =>
            {
                return WriteCase::Wait;
            }
            LineNow::NotHeld | LineNow::NotReachable(_) | LineNow::NotLoaded => {}
            LineNow::Elsewhere { page, .. } => {
                let id = &b.block.id;
                match moves::cut_line_is_also_in(&holders, id, page).filter(|_| both_delete) {
                    Some(files) => {
                        stays |= !files.is_empty();
                        third.extend(files);
                    }
                    None => stays |= !away.leaves(id, page),
                }
            }
            LineNow::Here(_) => panic!(
                "the store view says {} is on the page, and the page is absent",
                b.block.id
            ),
        }
    }
    if stays && let Some((_, over)) = over_its_line(facts, &base) {
        return over;
    }
    if stays {
        // An answer without an effect is told to the user.
        let told = planted_faults::fault!(
            "holon-file-sync::an-answer-about-a-file-that-must-stay-ends-without-a-word",
            rewrite,
            false
        );
        return if told {
            WriteCase::Wait
        } else {
            let third = third.into_iter().flat_map(|f| waits_on(f, facts));
            WriteCase::Stays(away.waits(third.collect()))
        };
    }
    if !facts.format.writes(&record.file) {
        return planted_faults::fault!(
            "holon-file-sync::a-file-that-holon-cannot-remove-stays-without-a-notice",
            WriteCase::Refuse(Cause::NoPath(Reason(format!(
                "the page was deleted, but its file {} stays: Holon can only read files of this kind",
                record.file.as_str()
            )))),
            WriteCase::Wait
        );
    }
    let discarded = planted_faults::fault!(
        "holon-file-sync::a-discarded-edit-of-a-deleted-page-has-no-copy",
        rewrite,
        false
    );
    let copy = KeptCopy {
        why: None,
        beside: Some(record.file.clone()),
        page: record.page.clone(),
        text: shown.text.clone(),
        lost: Vec::new(),
    };
    WriteCase::Write {
        change: FileChange::Remove {
            path: record.file.clone(),
            expect: shown.clone(),
        },
        lines: BTreeSet::new(),
        copies: Vec::from_iter(if discarded {
            Some(copy)
        } else {
            at_first_look(facts).then_some(copy)
        }),
        rest: Rest::default(),
    }
}

/// The page that has the page of this old file as a line, when a person put the
/// old file over the file of that page: each of the two waits for the other.
pub(super) fn page_under_its_line(facts: &Facts<'_>) -> Option<PageId> {
    let record = facts.record?;
    let LineNow::Elsewhere { page, .. } = facts.view.lines.get(&record.page)? else {
        return None;
    };
    let row = facts.without_file.get(page)?;
    let under = matches!(&row.why, WhyNoFile::Replaced { by, at }
        if *by == record.page && *at == record.file);
    planted_faults::fault!(
        "holon-file-sync::a-page-and-the-old-file-of-its-line-wait-for-each-other",
        under,
        false
    )
    .then(|| page.clone())
}

/// One exchange brings the lines of the old file into the file of their page
/// and takes the old file off. Also the first record of that page.
fn over_its_line<'a>(
    facts: &Facts<'a>,
    base: &[StoredBlock],
) -> Option<(FileRecord, WriteCase<'a>)> {
    let on = page_under_its_line(facts)?;
    let file = &facts.record?.file;
    let known = shown(facts.disk).is_some_and(|s| shows_base(facts, s));
    if !known || facts.view.older_than_known {
        return None;
    }
    let mut view = facts.view.clone();
    view.pages
        .retain(|page| matches!(page, PageView::Loaded { blocks, .. } if blocks[0].block.id == on));
    let PageView::Loaded { blocks, .. } = view.pages.first()? else {
        unreachable!("only a loaded page stays")
    };
    let of_page = Facts {
        view: &view,
        no_file: facts.without_file.get(&on),
        record: None,
        ..*facts
    };
    let (lines, waits) = gone_to_pastes(file, &on, blocks, &of_page);
    let first = FileRecord {
        lines,
        waits,
        ..new_record(file, on.clone())
    };
    let of_page = Facts {
        record: Some(&first),
        ..of_page
    };
    let WriteCase::Write {
        change: FileChange::Exchange { path, expect, text },
        lines,
        rest,
        ..
    } = write_case_with(&of_page, true)
    else {
        return None;
    };
    let ids = facts.format.ids_in(&text);
    let mut away = Away::new(facts);
    let holds_all = base.iter().all(|b| {
        let id = &b.block.id;
        ids.contains(id)
            || match facts.view.lines.get(id) {
                Some(LineNow::Deleted) => true,
                Some(LineNow::Elsewhere { page, .. }) => planted_faults::fault!(
                    "holon-file-sync::the-old-file-of-a-line-stays-though-another-file-shows-its-line",
                    away.leaves(id, page),
                    false
                ),
                _ => false,
            }
    });
    let holds_all = planted_faults::fault!(
        "holon-file-sync::a-page-goes-over-the-old-file-of-its-line-with-a-line-that-it-lacks",
        holds_all,
        true
    );
    let case = WriteCase::Write {
        change: FileChange::Exchange { path, expect, text },
        lines,
        // The text is the last sync, and the store has it.
        copies: Vec::new(),
        rest,
    };
    holds_all.then_some((first, case))
}

/// The file has the page of its old line now.
fn went_over_its_line(
    text: &Arc<str>,
    now: Option<&DiskSeen>,
    rest: &Rest,
    facts: &Facts<'_>,
) -> After {
    let stamp = match now {
        Some(DiskSeen::Text(s)) if s.text == *text => Some(s.stamp),
        None => None,
        // The open write stays until a look says whose text this is.
        Some(_) => return After::default(),
    };
    let r = facts.record.expect("the open write is in the record");
    let page = page_under_its_line(facts).expect("the write had this page");
    let first = new_record(&r.file, page);
    let mut after = ended(facts);
    after
        .changes
        .push(RecordChange::Record(Arc::new(FileRecord {
            base: Base::Known {
                text: text.clone(),
                stamp,
            },
            base_young: now.and_then(shown).is_some_and(|s| s.young),
            store: Some(facts.view.version.clone()),
            format: Some(facts.format.version()),
            being_taken_in: (rest.take_back).then(|| TakenText::Known(TextHash::of(text))),
            new_ids: rest.new_ids.clone(),
            lines: rest.marks.clone(),
            waits: rest.waits.clone(),
            owes: owes_of_base(&first, facts.format, text),
            ..first
        })));
    after.not_held = Some(rest.not_held.clone());
    after
}

fn synced_file(base: &Base) -> Option<Shown> {
    match base {
        Base::Known {
            text,
            stamp: Some(stamp),
        } => Some(Shown {
            text: text.clone(),
            stamp: *stamp,
            young: true,
        }),
        _ => None,
    }
}

/// The state that a removal by Holon leaves.
pub(super) fn owe_removal(slot: SlotName, facts: &Facts<'_>) -> After {
    let r = facts.record.expect("the deleted page had a file");
    let expect = synced_file(&r.base).expect("the file had a sync");
    let record = FileRecord {
        open_write: Some(OpenWrite {
            change: FileChange::Remove {
                path: r.file.clone(),
                expect,
            },
            lines: BTreeSet::new(),
            slot,
        }),
        store: Some(facts.view.version.clone()),
        // The text that it is about is gone.
        refusal: None,
        ..r.clone()
    };
    After {
        changes: vec![RecordChange::Record(Arc::new(record))],
        ..After::default()
    }
}

/// Each case but `Wait`, `TakeFirst` and `TakeBack` leaves its own mark in the
/// plan, so [`conclude_write`] can see that it decides the same case.
pub(super) fn write_plan(case: &WriteCase<'_>, facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    match case {
        WriteCase::Write {
            change,
            copies,
            rest,
            ..
        } => {
            plan.copies = copies.clone();
            plan.marks.lines = rest.marks.clone();
            plan.marks.new_ids = rest.new_ids.clone();
            plan.marks.waits = rest.waits.clone();
            plan.marks.ends = matches!(change, FileChange::Remove { .. });
            plan.act = Act::File(change.clone());
        }
        WriteCase::Stays(waits) => plan.marks.waits = waits.clone(),
        WriteCase::Settle(shown, rest) => {
            plan.marks.lines = rest.marks.clone();
            plan.marks.new_ids = rest.new_ids.clone();
            plan.marks.waits = rest.waits.clone();
            plan.marks.base = Some(Base::Known {
                text: shown.text.clone(),
                stamp: Some(shown.stamp),
            });
            let last = facts.record.and_then(|r| known_text(&r.base));
            if let StorePage::Here { blocks, .. } = store_page(facts.view)
                && last.as_ref() != Some(&shown.text)
            {
                plan.met.insert(blocks[0].block.id.clone());
            }
        }
        WriteCase::Ended => plan.marks.ends = true,
        WriteCase::OweRemoval => plan.act = Act::OweRemoval,
        WriteCase::Refuse(cause) => {
            plan.marks.refusal = Some(Refusal {
                cause: cause.clone(),
                saw: shown(facts.disk).map(|s| TextHash::of(&s.text)),
                names: BTreeSet::new(),
                page: facts.record.and_then(|r| page_hash(facts, &r.file)),
            });
        }
        WriteCase::NoPageAt(file, cause) => {
            plan.marks.refusal = Some(Refusal {
                cause: cause.clone(),
                saw: shown(facts.disk).map(|s| TextHash::of(&s.text)),
                names: BTreeSet::new(),
                page: page_hash(facts, file),
            });
        }
        WriteCase::Wait | WriteCase::TakeFirst | WriteCase::TakeBack(_) => {}
    }
    plan
}

/// The note for a page whose file a person deleted while a write of it was
/// open: this write makes the file again, or the file shows its text. None when
/// Holon itself took the old file off the path.
/// shortcut: a deletion after a whole exchange, before its end is saved, is not
/// told: a disk without an exchange looks the same after a stop in the middle
/// of a write. It can be told when the file port says which disk it has.
pub(super) fn made_again(plan: &Plan, facts: &Facts<'_>) -> Option<LineNote> {
    let record = facts.record?;
    let open = record.open_write.as_ref()?;
    let Base::Known { stamp, .. } = &record.base else {
        return None;
    };
    let makes = matches!(plan.act, Act::File(FileChange::New { .. }));
    let deleted = match &open.change {
        FileChange::New { text, .. } => {
            let inode = stamp.map(|s| s.inode);
            let came_off = |slot: &SlotRow| match &slot.old {
                Base::Known { stamp, .. } => inode.is_some() && stamp.map(|s| s.inode) == inode,
                Base::None | Base::NotKnown(_) => false,
            };
            let landed = shown(facts.disk).is_some_and(|s| s.text == *text);
            (makes || landed) && !facts.slots.iter().any(came_off)
        }
        FileChange::Exchange { .. } => makes && facts.took_off == TookOff::No,
        // Holon wanted the file gone too, so nothing of the person is undone.
        FileChange::Remove { .. } => planted_faults::fault!(
            "holon-file-sync::a-file-that-a-person-deleted-beside-its-removal-is-told-as-made-again",
            false,
            makes && facts.took_off == TookOff::No
        ),
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    };
    let told = |n: &LineNote| matches!(n, LineNote::PutBack { line, .. } if *line == record.page);
    let page = shown_page(facts, &record.file, &record.page)
        .into_iter()
        .next()?;
    planted_faults::fault!(
        "holon-file-sync::a-deleted-file-that-an-open-write-makes-again-is-not-told",
        deleted && !plan.notes.iter().any(told),
        false
    )
    .then(|| LineNote::PutBack {
        line: record.page.clone(),
        seen: TextHash::of(&page.block.content),
    })
}

/// The record that is saved before the first step on the disk. The row of
/// [`slot_row`] goes into the same save (`OneSave`).
pub(crate) fn opened(plan: &Plan, facts: &Facts<'_>, slot: SlotName) -> FileRecord {
    let view = super::moved::with_unmarked_pages(facts.view, facts.records);
    let view = super::moved::seen_from_own_page(&view);
    let facts = &Facts {
        view: &view,
        ..*facts
    };
    let WriteCase::Write { change, lines, .. } = write_case_with(facts, true) else {
        unreachable!("only a write opens a write")
    };
    let Act::File(planned) = &plan.act else {
        unreachable!("only a plan with a file change opens a write")
    };
    assert_eq!(&change, planned, "the plan and the facts disagree");
    let open = OpenWrite {
        change: change.clone(),
        lines,
        slot,
    };
    let version_before = facts.record.and_then(|r| r.store.clone());
    let record = record_of_write(change.path(), facts);
    // With the version of now the store would seem to lack the marked text.
    let being_taken_in = record.being_taken_in.map(|mark| {
        if version_before.as_ref() == Some(&facts.view.version) {
            mark
        } else {
            TakenText::NotKnown
        }
    });
    let saved = match &change {
        FileChange::Exchange { expect, .. } | FileChange::Remove { expect, .. } => {
            saved_by_person(facts.record, expect)
        }
        FileChange::New { .. } => facts.record.and_then(|r| r.saved),
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    };
    let folder = record.folder.or(facts.folder.map(str::to_string));
    FileRecord {
        open_write: Some(open),
        folder,
        being_taken_in,
        saved,
        store: match store_page(facts.view) {
            // This version lacks the page, which would then count as deleted.
            StorePage::Absent if !matches!(change, FileChange::Remove { .. }) => version_before,
            // The store saved this version before: an older one at a start
            // lacks words of the open write.
            _ => planted_faults::fault!(
                "holon-file-sync::f31-the-open-write-has-no-version-of-the-store",
                Some(facts.view.version.clone()),
                version_before
            ),
        },
        ..record
    }
}

pub(super) fn new_record(file: &FileKey, page: PageId) -> FileRecord {
    FileRecord {
        file: file.clone(),
        page,
        base: Base::None,
        base_file: None,
        folder: None,
        store: None,
        stored: None,
        paired: true,
        format: None,
        saved: None,
        base_young: false,
        over: BTreeMap::new(),
        being_taken_in: None,
        old_title: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        home_unread: false,
        waits: Vec::new(),
        owes: BTreeSet::new(),
    }
}

/// `owes`, and the work that follows from this text.
pub(super) fn with_follows(
    mut owes: BTreeSet<Owed>,
    format: &dyn Format,
    file: &FileKey,
    text: &str,
) -> BTreeSet<Owed> {
    let follows = format.follows(file, text);
    if follows.rows {
        owes.insert(Owed::Rows);
    }
    if follows.images {
        owes.insert(Owed::Images);
    }
    owes
}

/// What the file owes when `text` becomes its base without a take-in. Nobody
/// took the rows and images of a first text yet, nor those of a text whose
/// take-in stopped after the store had it.
fn owes_of_base(r: &FileRecord, format: &dyn Format, text: &str) -> BTreeSet<Owed> {
    let owes = r.owes.clone();
    let stopped = planted_faults::fault!(
        "holon-file-sync::a-write-after-a-stopped-take-in-owes-nothing",
        r.being_taken_in.is_some(),
        false
    );
    if r.base != Base::None && !stopped {
        return owes;
    }
    planted_faults::fault!(
        "holon-file-sync::a-first-write-owes-nothing",
        with_follows(owes, format, &r.file, text),
        owes
    )
}

/// The record of the file that a write changes; a new one for a page without
/// a file.
fn record_of_write(file: &FileKey, facts: &Facts<'_>) -> FileRecord {
    if let Some(r) = facts.record {
        return r.clone();
    }
    let StorePage::Here { blocks, .. } = store_page(facts.view) else {
        unreachable!("a write has its page")
    };
    let page = &blocks[0].block.id;
    // The row of the page ends in the save of this record.
    let (lines, waits) = planted_faults::fault!(
        "holon-file-sync::a-stop-in-the-first-write-forgets-the-lines-that-a-paste-waits-for",
        gone_to_pastes(file, page, blocks, facts),
        Default::default()
    );
    FileRecord {
        lines,
        waits,
        store: planted_faults::fault!(
            "holon-file-sync::a-first-write-that-gets-no-slot-names-a-version-of-the-store",
            None,
            Some(facts.view.version.clone())
        ),
        format: Some(facts.format.version()),
        ..new_record(file, page.clone())
    }
}

/// The record after a write that did not take its lines out of the file.
fn with_not_out(mut record: FileRecord, rest: &Rest) -> FileRecord {
    // The file can lack a line that is back on the page: its mark stays until
    // the page and the file agree on it.
    planted_faults::fault!(
        "holon-file-sync::a-write-that-did-not-start-ends-the-mark-of-a-line-that-is-back",
        (),
        record.lines.retain(|_, mark| *mark != LineMark::NotOut)
    );
    let out = planted_faults::fault!(
        "holon-file-sync::a-write-that-did-not-start-marks-no-line-that-is-not-out",
        rest.out.clone(),
        BTreeSet::new()
    );
    for id in out {
        record.lines.entry(id).or_insert(LineMark::NotOut);
    }
    record
}

/// The end of a write that the disk refused before the open write was saved.
/// `None`: the next try starts from the same record.
pub(crate) fn not_opened(
    job: &Job,
    plan: &Plan,
    facts: &Facts<'_>,
    failure: &Failure,
) -> Option<After> {
    let Act::File(change) = &plan.act else {
        unreachable!("only a plan with a file change opens a write")
    };
    let case = match job {
        Job::Answer(Asked::File(_), answer) => planted_faults::fault!(
            "holon-file-sync::a-rewrite-without-a-slot-marks-no-line-that-is-not-out",
            Some(rewrite_case(answer, facts)),
            None
        ),
        Job::WriteOut(_) => Some(write_case(facts)),
        _ => None,
    };
    let marked = |record| match &case {
        Some(WriteCase::Write { rest, .. }) => with_not_out(record, rest),
        _ => record,
    };
    let record = match failure {
        Failure::Now(_) => {
            let before = facts.record?;
            let record = planted_faults::fault!(
                "holon-file-sync::a-write-without-a-slot-for-now-marks-no-line-that-is-not-out",
                marked(before.clone()),
                before.clone()
            );
            if record == *before {
                return None;
            }
            record
        }
        Failure::Never(reason) => {
            let record = marked(record_of_write(change.path(), facts));
            FileRecord {
                refusal: Some(disk_refuses(reason.clone(), facts, &record.file)),
                ..record
            }
        }
    };
    Some(After {
        changes: vec![RecordChange::Record(Arc::new(record))],
        ..After::default()
    })
}

fn disk_refuses(reason: Reason, facts: &Facts<'_>, file: &FileKey) -> Refusal {
    Refusal {
        cause: Cause::DiskRefuses(reason),
        saw: None,
        names: BTreeSet::new(),
        page: page_hash(facts, file),
    }
}

/// The row of the slot that the open write of the record fills: its old and
/// decided text is the expected one. `None` for a new file: nothing comes off.
pub(crate) fn slot_row(
    opened: &FileRecord,
    came_off: WallTime,
    was_page_for: Duration,
    format: &dyn Format,
) -> Option<SlotRow> {
    let open = opened.open_write.as_ref()?;
    let expect = match &open.change {
        FileChange::Exchange { expect, .. } | FileChange::Remove { expect, .. } => expect,
        FileChange::New { .. } => return None,
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    };
    Some(row_of_slot(
        open.slot.clone(),
        opened,
        expect,
        came_off,
        was_page_for,
        format,
    ))
}

/// The row of a slot that holds `shown`, which was the file of `record`.
pub(crate) fn row_of_slot(
    name: SlotName,
    record: &FileRecord,
    shown: &Shown,
    came_off: WallTime,
    was_page_for: Duration,
    format: &dyn Format,
) -> SlotRow {
    let is_base = known_text(&record.base).as_ref() == Some(&shown.text);
    let holds = if is_base {
        Holds::Own
    } else {
        page_in_slot(&record.page, &record.file, &shown.text, format)
    };
    SlotRow {
        name,
        page: record.page.clone(),
        file: record.file.clone(),
        old: Base::Known {
            text: shown.text.clone(),
            stamp: Some(shown.stamp),
        },
        new_ids: if is_base {
            record.new_ids.clone()
        } else {
            Vec::new()
        },
        decided: (shown.stamp, TextHash::of(&shown.text)),
        came_off,
        changed: None,
        back: BTreeSet::new(),
        pasted: BTreeSet::new(),
        copies: planted_faults::fault!(
            "holon-file-sync::a-slot-does-not-say-which-copies-waited-in-its-text",
            moves::waiting_copies(&record.lines),
            BTreeSet::new()
        ),
        store: None,
        was_page_for,
        holds,
        read: None,
    }
}

/// The row of a slot in which `came_off` was found. Its `decided` stays: a job
/// still has to take this text in.
pub(crate) fn slot_was_read(row: SlotRow, came_off: &Shown, format: &dyn Format) -> SlotRow {
    let read = (came_off.stamp, TextHash::of(&came_off.text));
    let holds = match read == row.decided {
        true => row.holds.clone(),
        false => slot_holds(&row, &DiskSeen::Text(came_off.clone()), format),
    };
    SlotRow {
        holds: planted_faults::fault!(
            "holon-file-sync::a-slot-row-keeps-the-page-that-holon-expected-to-take-off",
            holds,
            row.holds.clone()
        ),
        read: Some(read),
        ..row
    }
}

/// The page of a whole text that came off `file`, the file of `page`.
fn page_in_slot(page: &PageId, file: &FileKey, text: &str, format: &dyn Format) -> Holds {
    match format.parse(file, text).map(|parsed| parsed.page) {
        Ok(Some(other)) if other != *page => Holds::Other(other),
        Ok(_) => Holds::Own,
        Err(_) => Holds::NotKnown,
    }
}

/// The page of the text that is in the slot now. A program that still has the
/// file open can cut it or take the page id away.
pub(crate) fn slot_holds(slot: &SlotRow, seen: &DiskSeen, format: &dyn Format) -> Holds {
    let now = match seen {
        DiskSeen::Text(shown) => page_in_slot(&slot.page, &slot.file, &shown.text, format),
        _ => Holds::NotKnown,
    };
    match (&slot.holds, now) {
        (Holds::Other(page), Holds::Own | Holds::NotKnown) => planted_faults::fault!(
            "holon-file-sync::a-slot-forgets-its-page-when-a-program-takes-the-id-out-of-its-text",
            Holds::Other(page.clone()),
            Holds::Own
        ),
        (_, now) => now,
    }
}

/// The text that came off lacks a copy that waited in the file: the person cut
/// it there, so what the write put back goes out again.
fn without_cut_copies(
    mut marks: moves::Marks,
    before: &FileRecord,
    came_off: Option<&Shown>,
    format: &dyn Format,
) -> moves::Marks {
    // ALLOW(ok): such a text cuts nothing; the job of its slot tells it
    let Some(parsed) = came_off.and_then(|off| format.parse(&before.file, &off.text).ok()) else {
        return marks;
    };
    if parsed
        .page
        .as_ref()
        .is_some_and(|page| *page != before.page)
    {
        return marks;
    }
    let known = lines::Known::default();
    let off = lines::with_ids(&before.file, &before.page, &parsed, &known, false, None).blocks;
    // An empty file is no cut of each line.
    if off.len() < 2 {
        return marks;
    }
    // A line that the file did not show at the last sync was not cut there.
    let shown_before = known_text(&before.base).map(|text| format.ids_in(&text));
    for id in moves::waiting_copies(&before.lines) {
        let was_shown = planted_faults::fault!(
            "holon-file-sync::a-line-that-a-file-did-not-show-counts-as-cut-there",
            shown_before.as_ref().is_some_and(|ids| ids.contains(&id)),
            true
        );
        let cut = planted_faults::fault!(
            "holon-file-sync::a-copy-that-was-cut-beside-a-write-waits-again",
            !off.iter().any(|line| line.block.id == id),
            false
        ) && was_shown;
        if cut && marks.contains_key(&id) {
            marks.insert(id, LineMark::CutCopy);
        }
    }
    marks
}

/// `facts.record` is the record with the open write; the view is the one of
/// [`decide`].
pub(super) fn conclude_write(
    case: &WriteCase<'_>,
    plan: Plan,
    end: ActEnd,
    facts: &Facts<'_>,
) -> After {
    // The copies are saved, and the record holds the open write of this plan
    // now, so the text of an earlier one is not in the facts any more.
    let again = Plan {
        copies: plan.copies.clone(),
        notes: plan.notes.clone(),
        ..write_plan(case, facts)
    };
    assert_eq!(
        again, plan,
        "conclude of a write must have the facts of its decide"
    );
    let record = |r: FileRecord| After {
        changes: vec![RecordChange::Record(Arc::new(r))],
        store: Vec::new(),
        ..After::default()
    };
    match (case, end) {
        (WriteCase::Wait, _) => After::default(),
        (WriteCase::TakeFirst | WriteCase::TakeBack(_), _) => {
            let r = facts
                .record
                .expect("only a file with a record is taken in first");
            record(FileRecord {
                being_taken_in: Some(match case {
                    // The store has this text already, so nothing is in doubt.
                    WriteCase::TakeBack(text) => TakenText::Known(*text),
                    _ => TakenText::NotKnown,
                }),
                // The refused state of the page would hold back the take-in.
                refusal: None,
                ..r.clone()
            })
        }
        (WriteCase::Ended, _) => ended(facts),
        (WriteCase::OweRemoval, _) => unreachable!("it ends with a slot"),
        (WriteCase::Refuse(_), _) => facts.record.map_or_else(After::default, |r| {
            record(FileRecord {
                refusal: plan.marks.refusal,
                ..r.clone()
            })
        }),
        (WriteCase::NoPageAt(file, _), _) => record(FileRecord {
            refusal: plan.marks.refusal,
            // No text of the file was compared with this store.
            store: None,
            format: None,
            ..record_of_write(file, facts)
        }),
        (WriteCase::Stays(_), _) => {
            let r = facts.record.expect("only a file with a record has lines");
            if r.waits == plan.marks.waits {
                return After::default();
            }
            record(FileRecord {
                waits: plan.marks.waits,
                ..r.clone()
            })
        }
        (WriteCase::Settle(shown, rest), _) => {
            let r = facts.record.expect("only a file with a record is settled");
            let (refusal, waits) = name_refusal(facts, &shown.text, plan.marks.waits);
            let settled = record(FileRecord {
                base: plan.marks.base.expect("a settled plan has its base"),
                base_file: None,
                store: Some(facts.view.version.clone()),
                format: Some(facts.format.version()),
                being_taken_in: (rest.take_back)
                    .then(|| TakenText::Known(TextHash::of(&shown.text))),
                old_title: None,
                new_ids: plan.marks.new_ids,
                refusal,
                lines: plan.marks.lines,
                waits,
                saved: saved_by_person(Some(r), shown),
                over: over_of_moved(r, &shown.text, facts),
                owes: owes_of_base(r, facts.format, &shown.text),
                ..r.clone()
            });
            After {
                not_held: Some(rest.not_held.clone()),
                ..settled
            }
        }
        (
            WriteCase::Write {
                change: FileChange::Remove { .. },
                ..
            },
            ActEnd::File(end),
        ) => removed(end, facts),
        (
            WriteCase::Write {
                change: FileChange::Move { to, .. },
                ..
            },
            ActEnd::File(FileEnd::Changed { now, .. }),
        ) => {
            let r = facts.record.expect("only a file with a record moves");
            let moved = moved(r, to, now.as_ref(), facts.format);
            After {
                changes: vec![
                    RecordChange::Record(Arc::new(moved)),
                    RecordChange::End {
                        file: r.file.clone(),
                        page: r.page.clone(),
                    },
                ],
                ..After::default()
            }
        }
        (
            WriteCase::Write {
                change: FileChange::Exchange { text, .. },
                rest,
                ..
            },
            ActEnd::File(FileEnd::Changed { now, .. }),
        ) if matches!(store_page(facts.view), StorePage::Absent) => {
            went_over_its_line(text, now.as_ref(), rest, facts)
        }
        (WriteCase::Write { rest, .. }, ActEnd::File(end)) => {
            let r = facts.record.expect("the open write is in the record");
            assert!(r.open_write.is_some(), "the record holds the open write");
            let Act::File(change) = &plan.act else {
                unreachable!("a write plan changes a file")
            };
            let new = match change {
                FileChange::New { text, .. } | FileChange::Exchange { text, .. } => text,
                FileChange::Remove { .. } | FileChange::Move { .. } => {
                    unreachable!("a removal and a move have their own arms")
                }
            };
            let closed = || FileRecord {
                open_write: None,
                ..r.clone()
            };
            let absent = matches!(store_page(facts.view), StorePage::Absent);
            // A file that was absent before this write stays owed: without the
            // open write its absence would delete the page.
            let not_done = || match (change, &r.base) {
                (FileChange::New { .. }, Base::Known { .. }) => r.clone(),
                (FileChange::New { .. }, _) if absent => r.clone(),
                _ => with_not_out(closed(), rest),
            };
            match end {
                FileEnd::Changed { now, came_off } => {
                    let done = match &now {
                        Some(DiskSeen::Text(s)) => planted_faults::fault!(
                            "holon-file-sync::f5-holons-text-becomes-the-base-without-a-read-back",
                            (*s.text == **new).then_some(s),
                            Some(s)
                        ),
                        _ => None,
                    };
                    let unseen = planted_faults::fault!(
                        "holon-file-sync::f60-the-write-is-done-although-now-is-open",
                        false,
                        now.is_none()
                    );
                    let mut after = match done.map(|s| s.stamp) {
                        stamp if stamp.is_some() || unseen => {
                            // The write saw the file at its last base.
                            let (refusal, waits) =
                                name_refusal(facts, new, plan.marks.waits.clone());
                            let done = FileRecord {
                                base: Base::Known {
                                    text: new.clone(),
                                    stamp,
                                },
                                base_young: done.is_some_and(|s| s.young),
                                base_file: None,
                                new_ids: plan.marks.new_ids.clone(),
                                refusal,
                                lines: without_cut_copies(
                                    plan.marks.lines.clone(),
                                    r,
                                    came_off.as_ref(),
                                    facts.format,
                                ),
                                waits,
                                over: over_of_moved(r, new, facts),
                                owes: owes_of_base(r, facts.format, new),
                                ..closed()
                            };
                            let mut after = record(if absent {
                                // The store gets the page from the file next.
                                FileRecord {
                                    being_taken_in: Some(TakenText::NotKnown),
                                    ..done
                                }
                            } else {
                                FileRecord {
                                    store: Some(facts.view.version.clone()),
                                    format: Some(facts.format.version()),
                                    being_taken_in: (rest.take_back)
                                        .then(|| TakenText::Known(TextHash::of(new))),
                                    old_title: None,
                                    ..done
                                }
                            });
                            after.not_held = (!absent).then(|| rest.not_held.clone());
                            let notes = without_deleted_lines(&plan.notes, facts);
                            if notes != facts.notes {
                                after.changes.push(RecordChange::Notes(notes));
                            }
                            after
                        }
                        _ => After::default(),
                    };
                    let notes = came_off.map(|off| deleted_as_holon_moved(change, &off, r, facts));
                    if let Some(notes) = notes.filter(|notes| !notes.is_empty()) {
                        let of = |n: &LineNote| match n {
                            LineNote::PutBack { line, .. } => Some(line.clone()),
                            _ => None,
                        };
                        let new: BTreeSet<_> = notes.iter().filter_map(of).collect();
                        let old = without_deleted_lines(facts.notes, facts).into_iter();
                        let old = old.filter(|n| of(n).is_none_or(|line| !new.contains(&line)));
                        let all = old.chain(notes).collect();
                        after.changes.push(RecordChange::Notes(all));
                    }
                    after
                }
                FileEnd::NotNew => record(not_done()),
                FileEnd::NotStarted(Failure::Now(_)) => record(planted_faults::fault!(
                    "holon-file-sync::f8-a-write-that-failed-is-not-owed-any-more",
                    not_done(),
                    FileRecord {
                        base: Base::Known {
                            text: new.clone(),
                            stamp: None,
                        },
                        ..closed()
                    }
                )),
                FileEnd::NotStarted(Failure::Never(reason)) => record(FileRecord {
                    refusal: Some(disk_refuses(reason, facts, &r.file)),
                    ..not_done()
                }),
                FileEnd::NotKnown(_) => After::default(),
            }
        }
        (WriteCase::Write { .. }, end) => unreachable!("a write ended as {end:?}"),
    }
}

/// A line that Holon deleted later stays nowhere, so no note says that it does.
fn without_deleted_lines(notes: &[LineNote], facts: &Facts<'_>) -> Vec<LineNote> {
    let deleted = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-stays-is-told-after-holon-deleted-it",
            matches!(facts.view.lines.get(id), Some(LineNow::Deleted)),
            false
        )
    };
    let mut notes = notes.to_vec();
    notes.retain_mut(|note| match note {
        LineNote::Lacking { lines, .. } => {
            lines.retain(|id| !deleted(id));
            !lines.is_empty()
        }
        _ => true,
    });
    notes
}

/// The part of [`FileRecord::over`] that a write leaves: a line that Holon
/// moved away, and that the file shows until the other file has it.
fn over_of_moved(record: &FileRecord, text: &str, facts: &Facts<'_>) -> BTreeMap<LineId, i128> {
    let shown = facts.format.ids_in(text);
    let is_moved = |id: &LineId| {
        shown.contains(id) && matches!(facts.view.lines.get(id), Some(LineNow::Elsewhere { .. }))
    };
    (record.over.iter())
        .filter(|(id, _)| {
            planted_faults::fault!(
                "holon-file-sync::a-write-forgets-which-word-of-a-moved-line-a-slot-replaced",
                is_moved(id),
                false
            )
        })
        .map(|(id, slot)| (id.clone(), *slot))
        .collect()
}

/// The lines that a person deleted between the last read and this write, which
/// takes them out too because Holon moved them to another page. The slot and
/// the file agree then, so no take-in tells it.
// shortcut: a stop between the write and this save loses the note; a row of the
// slot that names the moved lines would keep it.
fn deleted_as_holon_moved(
    change: &FileChange,
    off: &Shown,
    opened: &FileRecord,
    facts: &Facts<'_>,
) -> Vec<LineNote> {
    let FileChange::Exchange { expect, .. } = change else {
        return Vec::new();
    };
    let holds = page_in_slot(&opened.page, &opened.file, &off.text, facts.format);
    if holds != Holds::Own || is_blank(&off.text) {
        return Vec::new();
    }
    let shown = facts.format.ids_in(&off.text);
    let missing = facts.format.ids_in(&expect.text).into_iter();
    missing
        .filter(|id| !shown.contains(id))
        // A mark says that the user moved it, or that it waits for a paste.
        .filter(|id| !opened.lines.contains_key(id))
        .filter_map(|id| match facts.view.lines.get(&id) {
            Some(LineNow::Elsewhere { block, .. }) => Some(LineNote::PutBack {
                seen: TextHash::of(&block.block.content),
                line: id,
            }),
            _ => None,
        })
        .filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::a-line-deleted-during-the-write-that-moves-it-off-has-no-note",
                true,
                false
            )
        })
        .collect()
}

/// The record of the file ends.
pub(super) fn ended(facts: &Facts<'_>) -> After {
    let record = facts.record.expect("only a file with a record ends");
    let notes = matches!(store_page(facts.view), StorePage::Absent)
        .then(|| notes_of_page_end(&record.page, facts))
        .flatten();
    let mut after = After {
        changes: vec![RecordChange::End {
            file: record.file.clone(),
            page: planted_faults::fault!(
                "holon-file-sync::the-end-of-a-removed-file-names-another-page",
                record.page.clone(),
                lines::page_of_file(&record.file)
            ),
        }],
        ..After::default()
    };
    after.changes.extend(notes);
    after
}

/// The page went, so no note says that it lives or that lines stay on it, or
/// that it is back. As a
/// line of another page it still has its lines.
pub(super) fn notes_of_page_end(page: &PageId, facts: &Facts<'_>) -> Option<RecordChange> {
    let lives = super::take::page_lives(page);
    let is_line = matches!(facts.view.lines.get(page), Some(LineNow::Elsewhere { .. }));
    let ends = |note: &LineNote| match note {
        LineNote::Lacking { page: of, .. } => planted_faults::fault!(
            "holon-file-sync::the-note-that-lines-stay-stands-after-their-page-went",
            of == page && !is_line,
            false
        ),
        LineNote::PutBack { line, .. } => planted_faults::fault!(
            "holon-file-sync::the-note-that-a-page-was-put-back-stands-after-it-went",
            line == page && !is_line,
            false
        ),
        _ => planted_faults::fault!(
            "holon-file-sync::the-note-that-a-page-lives-stands-after-it-went-again",
            *note == lives,
            false
        ),
    };
    (facts.notes.iter().any(ends)).then(|| {
        RecordChange::Notes(
            facts
                .notes
                .iter()
                .filter(|note| !ends(note))
                .cloned()
                .collect(),
        )
    })
}

/// The end of a removal. The write stays open until a listing proves that no
/// other file has the page: a copy, or the file with another name.
fn removed(end: FileEnd, facts: &Facts<'_>) -> After {
    let r = facts.record.expect("the open write is in the record");
    let closed = |refusal| After {
        changes: vec![RecordChange::Record(Arc::new(FileRecord {
            open_write: None,
            refusal,
            ..r.clone()
        }))],
        ..After::default()
    };
    match end {
        FileEnd::Changed { .. } | FileEnd::NotKnown(_) => planted_faults::fault!(
            "holon-file-sync::a-removal-with-an-open-end-ends-the-record",
            After::default(),
            ended(facts)
        ),
        FileEnd::NotStarted(Failure::Now(_)) => planted_faults::fault!(
            "holon-file-sync::a-removal-that-failed-is-not-owed-any-more",
            closed(r.refusal.clone()),
            ended(facts)
        ),
        FileEnd::NotStarted(Failure::Never(reason)) => {
            closed(Some(disk_refuses(reason, facts, &r.file)))
        }
        FileEnd::NotNew => unreachable!("a removal needs no file at its path"),
    }
}
