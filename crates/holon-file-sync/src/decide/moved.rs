//! The lines of a take-in that other files name, or that live on other pages.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::Asked;
use super::Facts;
use super::Job;
use super::base_ids;
use super::known_text;
use super::page_for;
use super::parse_shown;
use super::take::new_text;
use super::takes_in;
use super::write::new_record;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::lines;
use crate::lines::Side;
use crate::moves;
use crate::moves::Between;
use crate::moves::Copied;
use crate::moves::Fate;
use crate::moves::Holder;
use crate::moves::HolderNow;
use crate::moves::Marks;
use crate::moves::Pasted;
use crate::moves::cut_line_is_also_in;
use crate::moves::original_stands;
use crate::moves::own_id;
use crate::moves::pasted;
use crate::moves::without;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Held;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NewId;
use crate::record::NoFile;
use crate::record::OtherMarks;
use crate::record::OpenWrite;
use crate::record::Overruled;
use crate::record::Row;
use crate::record::SlotRow;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::PageView;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::store_port::Wants;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Shown;
use crate::types::TextHash;

/// The files that name a line of the text or of the record, as far as the job
/// did not read them, or a line below one that can move here.
pub(super) fn files_to_read(job: &Job, wants: &Wants, facts: &Facts<'_>) -> BTreeSet<FileKey> {
    if let Job::TakeSlot(_) = job {
        let slot = facts.slot.expect("a slot job has its slot");
        let ids = |text: Option<&str>| text.map(|text| facts.format.ids_in(text));
        let now = ids(super::shown(facts.disk).map(|s| &*s.text)).unwrap_or_default();
        let old = ids(known_text(&slot.old).as_deref()).unwrap_or_else(|| now.clone());
        let news = now.difference(&old).chain(&slot.pasted);
        let rows = news.filter_map(|id| facts.holders.get(id)).flatten();
        return files_of(rows)
            .filter(|file| !facts.others.contains_key(*file))
            .cloned()
            .collect();
    }
    let (Job::TakeIn(own) | Job::Answer(Asked::File(own), _)) = job else {
        return BTreeSet::new();
    };
    if !takes_in(job) {
        return BTreeSet::new();
    }
    let page = &wants.pages[0];
    let mut lines: BTreeSet<&LineId> = wants.lines.iter().map(|l| &l.line).collect();
    if planted_faults::fault!(
        "holon-file-sync::a-line-goes-with-its-parent-without-a-look-at-the-file-that-names-it",
        true,
        false
    ) {
        for block in (facts.view.pages.iter().skip(1).filter_map(loaded)).flatten() {
            if lines.contains(&block.place.parent) {
                lines.insert(&block.block.id);
            }
        }
    }
    // A new file of such a page can lack the lines below one that moves.
    let new_files = facts.view.pages.iter().skip(1).filter_map(loaded);
    let new_files = new_files
        .map(|blocks| &blocks[0].block.id)
        .filter(|page| facts.without_file.contains_key(*page));
    lines.extend(
        planted_faults::fault!(
            "holon-file-sync::a-line-goes-along-without-a-look-at-the-new-file-of-its-page",
            Some(new_files),
            None
        )
        .into_iter()
        .flatten(),
    );
    let rows = (lines.into_iter())
        .chain(
            planted_faults::fault!(
                "holon-file-sync::a-line-that-waits-is-not-looked-up-in-the-other-files",
                facts.record,
                None
            )
            .into_iter()
            .flat_map(|r| r.lines.keys()),
        )
        .filter(|id| *id != page)
        .filter_map(|id| facts.holders.get(id))
        .flatten();
    files_of(rows)
        .filter(|file| *file != own && !facts.others.contains_key(*file))
        .cloned()
        .collect()
}

fn files_of<'a>(rows: impl Iterator<Item = &'a Row>) -> impl Iterator<Item = &'a FileKey> {
    rows.filter_map(|row| match row {
        Row::OnDisk(file) | Row::Record(file) => Some(file),
        Row::Page(_) | Row::Slot(_) | Row::FreePath(_) | Row::NoFile(_) => None,
    })
}

pub(super) fn loaded(page: &PageView) -> Option<&[StoredBlock]> {
    match page {
        PageView::Loaded { blocks, .. } => Some(blocks),
        PageView::NotLoaded
        | PageView::OrderNotKnown
        | PageView::Damaged { .. }
        | PageView::Absent => None,
    }
}

/// The pages behind the own one: each page that has a line of the job, except
/// the lines of `where_only`, of which the page is not needed.
pub(crate) fn other_pages(view: &StoreView, where_only: &BTreeSet<LineId>) -> BTreeSet<PageId> {
    let of_lines = view.lines.iter().filter_map(|(id, line)| match line {
        LineNow::Elsewhere { page, .. }
            if planted_faults::fault!(
                "holon-file-sync::a-line-that-the-text-of-a-slot-lacks-asks-for-its-page",
                !where_only.contains(id),
                true
            ) =>
        {
            Some(page)
        }
        _ => None,
    });
    let seen = (view.pages[1..].iter().filter_map(loaded)).map(|blocks| &blocks[0].block.id);
    of_lines.chain(seen).cloned().collect()
}

pub(super) fn a_page_cannot_be_read(view: &StoreView) -> bool {
    view.pages[1..].iter().any(|page| loaded(page).is_none())
}

/// Nobody can say which page of the view cannot be read, so it is not asked for
/// again.
pub(super) fn lacks_a_page(view: &StoreView, where_only: &BTreeSet<LineId>) -> bool {
    !a_page_cannot_be_read(view)
        && planted_faults::fault!(
            "holon-file-sync::a-job-decides-without-the-page-that-a-line-came-from",
            other_pages(view, where_only).len() + 1 > view.pages.len(),
            false
        )
}

/// The view as the rules of one page read it: a line on another page of the
/// view is [`LineNow::Elsewhere`].
pub(super) fn seen_from_own_page(view: &StoreView) -> Cow<'_, StoreView> {
    let others = view.pages.iter().skip(1).filter_map(loaded);
    let there: BTreeMap<&LineId, &PageId> = others
        .flat_map(|blocks| {
            let lines = planted_faults::fault!(
                "holon-file-sync::a-line-that-is-a-page-now-counts-as-a-line-of-its-old-file",
                &blocks[..],
                &blocks[1..]
            );
            lines.iter().map(|b| (&b.block.id, &blocks[0].block.id))
        })
        .collect();
    if planted_faults::fault!(
        "holon-file-sync::a-line-of-another-page-counts-as-one-of-the-page-of-the-file",
        there.is_empty(),
        true
    ) {
        return Cow::Borrowed(view);
    }
    let mut seen = view.clone();
    for (id, line) in &mut seen.lines {
        if let LineNow::Here(block) = line
            && let Some(page) = there.get(id)
        {
            *line = LineNow::Elsewhere {
                page: (*page).clone(),
                block: block.clone(),
            };
        }
    }
    Cow::Owned(seen)
}

/// Another file with its texts, as the job read it.
pub(super) struct OtherFile<'a> {
    file: &'a FileKey,
    page: PageId,
    /// `None`: it cannot be read, or its text is refused.
    pub(super) text: Option<Vec<StoredBlock>>,
    /// The lines that its text or its record names.
    names: BTreeSet<LineId>,
    base: Vec<StoredBlock>,
    open: Vec<StoredBlock>,
    taken_out: BTreeSet<LineId>,
    silent: bool,
    marks: Marks,
    names_other_page: bool,
    in_doubt: bool,
    by_user: bool,
}

/// The last sync is a save of the user, and no write of Holon came after it.
pub(super) fn saved_by_user(record: &FileRecord) -> bool {
    let stamp = match &record.base {
        Base::Known { stamp, .. } => *stamp,
        Base::None | Base::NotKnown(_) => None,
    };
    stamp.is_some() && stamp == record.saved && record.open_write.is_none()
}

/// The page that the text names, when it is not the one of the record: the text
/// says nothing about the page of the record, whose file is at another path or
/// gone. A job of the new path or a listing ends the record.
pub(super) fn other_page_now<'p>(
    record: &FileRecord,
    parsed: Option<&'p crate::format::Parsed>,
) -> Option<&'p PageId> {
    let named = parsed?.page.as_ref()?;
    planted_faults::fault!(
        "holon-file-sync::a-text-of-another-page-at-the-path-of-the-last-sync-counts-as-the-file-of-the-page",
        *named != record.page,
        false
    )
    .then_some(named)
}

impl<'a> OtherFile<'a> {
    fn new(
        file: &'a FileKey,
        own: Option<&PageId>,
        record: Option<&FileRecord>,
        now: &DiskSeen,
        facts: &Facts<'_>,
    ) -> Self {
        let parse = |text: &str| parse_shown(file, text, record, facts.format).ok();
        let (shown, whole) = match now {
            DiskSeen::Text(shown) => (Some(shown), true),
            DiskSeen::CutInLetter(shown) => (Some(shown), false),
            DiskSeen::Gone(_) | DiskSeen::FolderNotPresent | DiskSeen::Unreadable(_) => {
                (None, false)
            }
        };
        let refusal = record.and_then(|r| r.refusal.as_ref()).filter(|refusal| {
            refusal.cause != Cause::Emptied
                && shown.is_some_and(|s| refusal.saw == Some(TextHash::of(&s.text)))
        });
        let parsed = shown
            .filter(|_| {
                planted_faults::fault!(
                    "holon-file-sync::a-refused-text-of-another-file-counts-as-read",
                    whole && refusal.is_none(),
                    true
                )
            })
            .and_then(|s| parse(&s.text));
        let page = page_for(file, None, record, parsed.as_ref());
        let synced = record.filter(|r| !r.only_refused());
        let names_other_page = synced
            .and_then(|r| other_page_now(r, parsed.as_ref()))
            .is_some();
        let base = base_ids(file, &page, record, Vec::new, None, facts.format).unwrap_or_default();
        let with_ids = |parsed: &crate::format::Parsed| {
            let known = lines::Known {
                text: &base.blocks,
                text_without_id: &base.new_ids,
                ..Default::default()
            };
            lines::with_ids(file, &page, parsed, &known, true, None).blocks
        };
        let text = match (now, &parsed) {
            // It can have a new name that no look found yet. A job of its page
            // or a listing ends the record.
            (DiskSeen::Gone(_), _) => {
                let can_be_elsewhere =
                    Some(&page) != own && record.is_some_and(|r| r.synced().is_some());
                planted_faults::fault!(
                    "holon-file-sync::a-file-that-went-counts-as-an-emptied-one",
                    !can_be_elsewhere,
                    true
                )
                .then(Vec::new)
            }
            (_, Some(_)) if names_other_page && Some(&page) != own => None,
            (_, Some(parsed)) => Some(with_ids(parsed)),
            (DiskSeen::Text(Shown { text, .. }), None) if text.trim().is_empty() => {
                Some(Vec::new())
            }
            _ => None,
        };
        let write = (record.and_then(|r| r.open_write.as_ref())).and_then(new_text);
        let open =
            (write.and_then(|text| parse(text))).map_or_else(Vec::new, |parsed| with_ids(&parsed));
        // The file shows the write as Holon made it: that text is the last
        // sync.
        let done = planted_faults::fault!(
            "holon-file-sync::a-line-that-a-write-took-out-of-another-file-counts-as-cut",
            parsed.is_some() && write.is_some_and(|new| shown.is_some_and(|s| s.text == *new)),
            false
        );
        let before = match record.and_then(|r| r.open_write.as_ref()) {
            Some(OpenWrite {
                change: FileChange::Exchange { expect, .. },
                ..
            }) if done => parse(&expect.text),
            _ => None,
        };
        let taken_out = (before.iter().flat_map(&with_ids).map(|b| b.block.id))
            .filter(|id| open.iter().all(|b| b.block.id != *id))
            .collect();
        let mut names: BTreeSet<LineId> = (base.blocks.iter().chain(&open))
            .map(|b| b.block.id.clone())
            .collect();
        names.extend(
            planted_faults::fault!(
                "holon-file-sync::a-file-that-cannot-be-read-names-no-line",
                shown,
                None
            )
            .into_iter()
            .flat_map(|s| facts.format.ids_in(&s.text)),
        );
        names.extend(refusal.iter().flat_map(|r| r.names.iter().cloned()));
        let marks = record.map(|r| r.lines.clone()).unwrap_or_default();
        Self {
            file,
            page,
            text,
            names,
            base: crate::moves::last_sync(if done { &open } else { &base.blocks }, &marks),
            open,
            taken_out,
            silent: facts.silent.contains(file),
            marks,
            names_other_page: record.is_some_and(|r| other_page_now(r, parsed.as_ref()).is_some()),
            in_doubt: super::take::in_doubt(record, now, facts.view),
            by_user: record.is_some_and(|r| saved_by_user(r) && r.being_taken_in.is_none()),
        }
    }

    pub fn holder(&self) -> Holder<'_> {
        Holder {
            file: self.file,
            page: &self.page,
            now: match &self.text {
                Some(text) => HolderNow::Text(Side::new(text)),
                None => HolderNow::Unread(&self.names),
            },
            base: Side::new(&self.base),
            open: Side::new(&self.open),
            taken_out: &self.taken_out,
            silent: self.silent,
            marks: &self.marks,
            in_doubt: self.in_doubt,
            by_user: self.by_user,
        }
    }
}

/// Without the second files of a page, also the copies that Holon keeps: they
/// name each line of the page, and no text of them is taken in.
pub(super) fn other_files<'a>(own: Option<&PageId>, facts: &Facts<'a>) -> Vec<OtherFile<'a>> {
    let mut files: Vec<_> = (facts.others.iter())
        .filter_map(|(file, other)| {
            let record = other.record.as_deref();
            let read = OtherFile::new(file, own, record, &other.now, facts);
            let second = record.is_none_or(FileRecord::only_refused)
                && (Some(&read.page) == own
                    || (record.and_then(|r| r.refusal.as_ref()))
                        .is_some_and(|r| matches!(r.cause, Cause::SecondFile { .. }))
                        && planted_faults::fault!(
                            "holon-file-sync::a-second-file-stays-one-with-the-text-of-another-page",
                            !read.names_other_page,
                            true
                        ));
            planted_faults::fault!(
                "holon-file-sync::a-cut-line-waits-for-an-old-copy-of-its-page",
                !second,
                true
            )
            .then_some(read)
        })
        .collect();
    // A file that shows such a page at its new path has the news of it.
    let not_read: Vec<_> = replaced_files(own, facts)
        .filter(|lost| (files.iter()).all(|f| f.page != lost.page || f.text.is_none()))
        .collect();
    files.extend(not_read);
    files
}

/// The files of the pages that lost their path to another page: until a listing
/// proved that none is left, the last sync names their lines, and nobody read
/// the text at the new path.
fn replaced_files<'a>(
    own: Option<&PageId>,
    facts: &Facts<'a>,
) -> impl Iterator<Item = OtherFile<'a>> {
    planted_faults::fault!(
        "holon-file-sync::a-replaced-page-has-no-file-before-a-listing-proves-it",
        Some(unread_pages(facts)),
        None
    )
    .into_iter()
    .flatten()
    .filter(move |row| Some(&row.page) != own)
    .map(|row| OtherFile {
        file: path_before(row),
        page: row.page.clone(),
        text: None,
        names: (known_text(&row.base).iter())
            .flat_map(|text| facts.format.ids_in(text))
            .collect(),
        base: Vec::new(),
        open: Vec::new(),
        taken_out: BTreeSet::new(),
        silent: false,
        marks: Marks::new(),
        names_other_page: false,
        in_doubt: false,
        by_user: false,
    })
}

fn replaced_pages<'a>(facts: &Facts<'a>) -> impl Iterator<Item = &'a NoFile> {
    (facts.without_file.values()).filter(|row| matches!(row.why, WhyNoFile::Replaced { .. }))
}

fn unread_pages<'a>(facts: &Facts<'a>) -> impl Iterator<Item = &'a NoFile> {
    let (unread, now) = (facts.unread_pages, facts.replaces);
    replaced_pages(facts)
        .filter(move |row| unread.contains(&row.page) || now.is_some_and(|n| n.page == row.page))
}

fn path_before(row: &NoFile) -> &FileKey {
    match &row.why {
        WhyNoFile::Replaced { at, .. } => at,
        why => unreachable!("{why:?} is no replaced page"),
    }
}

/// The files with a pasted copy that waits, of the lines that the job names.
pub(super) fn files_with_pastes(facts: &Facts<'_>) -> BTreeSet<FileKey> {
    let waits = |file: &FileKey, id: &LineId| {
        (facts.records.get(file))
            .is_some_and(|r| matches!(r.lines.get(id), Some(LineMark::Waits { was: None, .. })))
    };
    (facts.holders.iter())
        .flat_map(|(id, rows)| rows.iter().map(move |row| (id, row)))
        .filter_map(|(id, row)| match row {
            Row::OnDisk(file) | Row::Record(file) => waits(file, id).then(|| file.clone()),
            Row::Page(_) | Row::Slot(_) | Row::FreePath(_) | Row::NoFile(_) => None,
        })
        .collect()
}

/// [`moves::gone_to_pastes`] for the first record of a page that lost its
/// file, with the waits for the files that have the pastes.
pub(super) fn gone_to_pastes(
    file: &FileKey,
    page: &PageId,
    blocks: &[StoredBlock],
    facts: &Facts<'_>,
) -> (Marks, Vec<Wait>) {
    let Some(row) = facts.no_file.filter(|row| row.page == *page) else {
        return Default::default();
    };
    let ended = FileRecord {
        base: row.base.clone(),
        ..new_record(file, page.clone())
    };
    let base = base_ids(file, page, Some(&ended), Vec::new, None, facts.format)
        // A base that is no page shows no line.
        .unwrap_or_default()
        .blocks;
    let base = moves::last_sync(&base, &row.lines);
    let pastes = files_with_pastes(facts);
    let others: Vec<_> = (other_files(Some(page), facts).into_iter())
        .filter(|other| pastes.contains(other.file))
        .collect();
    let holders: Vec<Holder<'_>> = others.iter().map(OtherFile::holder).collect();
    let marks = moves::gone_to_pastes(blocks, &Side::new(&base), &row.lines, &holders);
    let waits = (holders.iter())
        .filter(|h| marks.keys().any(|id| h.waits_for(id)))
        .flat_map(|h| waits_on(h.file, facts))
        .collect();
    (marks, waits)
}

/// The old texts of the slots that name a line, the first one that came off at
/// the front, each with its row.
pub(super) fn slot_texts<'a>(facts: &Facts<'a>) -> Vec<(Vec<StoredBlock>, &'a SlotRow)> {
    let mut rows: Vec<_> = facts.holder_slots.iter().collect();
    rows.sort_by_key(|row| row.came_off);
    (rows.into_iter())
        .filter_map(|row| Some((slot_text(row, facts)?, row)))
        .collect()
}

pub(super) fn slot_text(row: &SlotRow, facts: &Facts<'_>) -> Option<Vec<StoredBlock>> {
    let text = known_text(&row.old)?;
    let parsed = facts.format.parse(&row.file, &text).ok()?;
    let known = lines::Known {
        given: &row.new_ids,
        ..Default::default()
    };
    Some(lines::with_ids(&row.file, &row.page, &parsed, &known, false, None).blocks)
}

/// The text that came off the page had the line, so the text in its slot is an
/// edit of that program.
pub(super) fn slot_had(line: &LineId, facts: &Facts<'_>) -> bool {
    facts.slot.is_some_and(|row| {
        let text = slot_text(row, facts).unwrap_or_default();
        !row.pasted.contains(line) && text.iter().any(|b| b.block.id == *line)
    })
}

/// Each line as the slots that the job knows have it, without the lines that
/// somebody pasted there.
pub(super) fn old_lines(facts: &Facts<'_>) -> Vec<StoredBlock> {
    (facts.holder_slots.iter().chain(facts.slots))
        .flat_map(|row| {
            let mut text = slot_text(row, facts).unwrap_or_default();
            text.retain(|line| !row.pasted.contains(&line.block.id));
            text
        })
        .collect()
}

/// The lines of [`SlotRow::pasted`] in each slot that names a line, as the slot
/// has them.
pub(super) fn pasted_in_slots(facts: &Facts<'_>) -> Vec<StoredBlock> {
    (facts.holder_slots.iter())
        .filter(|row| !row.pasted.is_empty())
        .filter_map(|row| facts.format.parse(&row.file, &known_text(&row.old)?).ok())
        .flat_map(|parsed| parsed.blocks)
        .filter(|b| {
            let mut rows = facts.holder_slots.iter();
            rows.any(|row| row.pasted.contains(&b.block.id))
        })
        .collect()
}

/// The page stood in a file, and the job found none of its files.
fn lost_its_file(page: &PageId, others: &[OtherFile<'_>], facts: &Facts<'_>) -> bool {
    let mut files = others.iter().filter(|other| other.page == *page).peekable();
    let gone = |file: &FileKey| {
        (facts.others.get(file)).is_some_and(|other| matches!(other.now, DiskSeen::Gone(_)))
    };
    (files.peek().is_some() || facts.without_file.contains_key(page))
        && planted_faults::fault!(
            "holon-file-sync::a-slot-takes-the-lines-of-a-page-whose-file-stands",
            files.all(|other| gone(other.file)),
            true
        )
}

/// The text of a slot is an old one: it takes no line from another page, except
/// from one that lost its file and that somebody pasted into it as a line, and
/// one that a person cut there and pasted here as it was. `old`: the text that
/// the slot is compared with. `copies`: the lines that somebody pasted
/// into it. `held`: the line as the file of its page would show it.
pub(super) fn fates_in_slot<'a>(
    file: &FileKey,
    text: &Side<'_>,
    old: Option<&Side<'_>>,
    copies: &BTreeSet<LineId>,
    facts: &Facts<'_>,
    held: &dyn Fn(&LineId) -> Option<StoredBlock>,
) -> BTreeMap<LineId, Fate<'a>> {
    let slot = facts.slot.expect("a slot job has its slot");
    let others = other_files(Some(&slot.page), facts);
    let holders: Vec<Holder<'_>> = others.iter().map(OtherFile::holder).collect();
    let mut out: BTreeMap<LineId, Fate<'a>> = (facts.view.lines.iter())
        .filter(|(id, line)| text.has(id) && matches!(line, LineNow::Elsewhere { .. }))
        .map(|(id, _)| (id.clone(), Fate::HolonMoved))
        .collect();
    let above = moves::above_page(facts.view, &slot.page);
    let is_line = |page: &PageId| {
        old.is_some()
            && copies.contains(page)
            && text.has(page)
            && above.iter().all(|up| up.id != *page)
            && lost_its_file(page, &others, facts)
    };
    for (id, fate) in &mut out {
        if let Some(LineNow::Elsewhere { page, .. }) = facts.view.lines.get(id)
            && copies.contains(id)
            && planted_faults::fault!(
                "holon-file-sync::a-page-without-its-file-stays-one-beside-a-slot-that-shows-it-as-a-line",
                is_line(page),
                false
            )
        {
            *fate = Fate::MovedHere;
        }
    }
    let saved_later = |shown: &Shown| {
        let saved = facts.record.and_then(|r| r.saved);
        saved.is_some_and(|page| page.modified_ns > shown.stamp.modified_ns)
    };
    let newest = old.is_some()
        && !facts.view.older_than_known
        && super::shown(facts.disk).is_some_and(|shown| !saved_later(shown));
    let cut_and_pasted: Vec<LineId> = (out.iter())
        .filter(|(id, _)| newest && copies.contains(*id) && above.iter().all(|up| up.id != **id))
        .filter(|(id, _)| {
            let Some(LineNow::Elsewhere { page, .. }) = facts.view.lines.get(*id) else {
                return false;
            };
            let as_it_was = |h: &Holder<'_>| {
                let was = h.synced(id).filter(|_| cut_from(h, id) && h.page == page);
                was.is_some_and(|was| same_text(was, text.by_id[*id]))
            };
            holders.iter().any(as_it_was) && !holders.iter().any(|h| h.has_new(id))
        })
        .map(|(id, _)| id.clone())
        .collect();
    // The take-in of the old file deletes a line that Holon did not change, and
    // the slot makes it here again. A changed one stays there: so it moves now.
    let changed = |id: &LineId| held(id).is_some_and(|held| !same_text(&held, text.by_id[id]));
    if planted_faults::fault!(
        "holon-file-sync::a-line-pasted-under-a-write-of-holon-stays-on-its-old-page",
        cut_and_pasted.iter().any(changed),
        false
    ) {
        out.extend(cut_and_pasted.into_iter().map(|id| (id, Fate::MovedHere)));
    }
    let here = |id: &LineId| matches!(facts.view.lines.get(id), Some(LineNow::Here(_)));
    let was = |id: &LineId| old?.by_id.get(id).copied();
    // Without an old text nobody knows what was pasted.
    for id in copies.iter().filter(|_| old.is_some()) {
        if out.get(id) == Some(&Fate::MovedHere) {
            continue;
        }
        let (Some(line), Some(held)) = (text.by_id.get(id), held(id)) else {
            continue;
        };
        let page = match facts.view.lines.get(id) {
            Some(LineNow::Elsewhere { page, .. }) => Some(page),
            _ => None,
        };
        let is = |other: &StoredBlock| lines::fields(&line.block) == lines::fields(&other.block);
        if planted_faults::fault!(
            "holon-file-sync::an-edited-copy-in-a-slot-goes-over-its-line",
            !is(&held)
                && !was(id).is_some_and(is)
                && planted_faults::fault!(
                    "holon-file-sync::an-edited-copy-in-a-slot-of-a-cut-line-stands-beside-it",
                    original_stands(&holders, id, page),
                    true
                ),
            false
        ) {
            let id = own_id(file, text, line);
            out.insert(line.block.id.clone(), Fate::OwnLine { id });
        }
    }
    // What nobody changed below such a copy stays with the original.
    let below: Vec<LineId> = (text.lines())
        .filter(|line| {
            let id = &line.block.id;
            !out.contains_key(id)
                && here(id)
                && was(id).is_some_and(|was| {
                    was.place.parent == line.place.parent
                        && lines::fields(&was.block) == lines::fields(&line.block)
                })
                && below_a_copy(text, &out, id)
        })
        .map(|line| line.block.id.clone())
        .collect();
    out.extend(below.into_iter().map(|id| (id, Fate::CopyIsLine)));
    out
}

fn same_text(one: &StoredBlock, other: &StoredBlock) -> bool {
    lines::fields(&one.block) == lines::fields(&other.block)
}

/// The file stands, and it lacks a line of its last sync.
fn cut_from(h: &Holder<'_>, id: &LineId) -> bool {
    matches!(&h.now, HolderNow::Text(text) if !text.order.is_empty() && !text.has(id))
        && h.synced(id).is_some()
}

/// The lines that the slot took from other files, which must not count as moved
/// by Holon there.
pub(super) fn told_by_slot<'a>(
    others: &[OtherFile<'a>],
    fates: &BTreeMap<LineId, Fate<'_>>,
) -> BTreeMap<&'a FileKey, Marks> {
    let mut told: BTreeMap<&FileKey, Marks> = BTreeMap::new();
    for other in others {
        let holder = other.holder();
        for (id, fate) in fates {
            if *fate == Fate::MovedHere && cut_from(&holder, id) {
                (told.entry(other.file).or_default()).insert(id.clone(), LineMark::Copy);
            }
        }
    }
    told
}

fn below_a_copy(text: &Side<'_>, fates: &BTreeMap<LineId, Fate<'_>>, id: &LineId) -> bool {
    std::iter::successors(text.parent(id), |up| text.parent(up))
        .any(|up| matches!(fates.get(up), Some(Fate::OwnLine { .. })))
}

/// A line of the file that the store has on another page before the change.
pub(super) struct Away {
    pub line: StoredBlock,
    pub base: Option<StoredBlock>,
    pub old: Option<StoredBlock>,
    /// See [`moves::never_had_all_of`].
    pub never_had_all: bool,
}

/// The texts for [`lines::meaning`], where each line stands that this page has
/// after the change, and no other one.
pub(super) struct Input {
    pub file: Vec<StoredBlock>,
    left_out: BTreeSet<LineId>,
    put_in: Vec<StoredBlock>,
    pub away: Vec<Away>,
    /// A copy that takes the place of its line, which the store lacks.
    pub made_again: BTreeSet<LineId>,
    pub new_ids: Vec<NewId>,
    pub notes: Vec<LineNote>,
    pub file_loses: bool,
    /// The text of the last sync goes to a kept copy.
    pub base_loses: bool,
}

impl Input {
    /// `base` and `old`: the texts that the file is compared with. `held`: the
    /// line as the file of its page would show it. `deleted_in_holon`: a saved
    /// row says so; a line can also be gone because its own file lost it.
    pub fn new(
        b: &Between<'_>,
        fates: &BTreeMap<LineId, Fate<'_>>,
        copied: &Copied<'_>,
        base: Option<&Side<'_>>,
        old: Option<&Side<'_>>,
        held: &dyn Fn(&LineId) -> Option<StoredBlock>,
        deleted_in_holon: &dyn Fn(&LineId) -> bool,
    ) -> Self {
        let mut stays_out = BTreeSet::new();
        let mut names = BTreeMap::new();
        let mut put_in = Vec::new();
        let mut out = Self {
            file: Vec::new(),
            left_out: (b.marks.iter())
                .filter(|(_, mark)| {
                    planted_faults::fault!(
                        "holon-file-sync::a-job-takes-a-line-below-a-copy-that-waited-as-moved-by-holon",
                        matches!(
                            mark,
                            LineMark::Copy | LineMark::CutCopy | LineMark::Waits { .. }
                        ),
                        !matches!(mark, LineMark::Waits { was: None, .. })
                    )
                })
                .map(|(id, _)| id.clone())
                .collect(),
            put_in: Vec::new(),
            away: Vec::new(),
            made_again: BTreeSet::new(),
            new_ids: Vec::new(),
            notes: Vec::new(),
            file_loses: false,
            base_loses: false,
        };
        for (id, fate) in fates {
            let line = b.text.by_id.get(id).copied();
            let in_store = held(id);
            let of = |side: Option<&Side<'_>>| side?.by_id.get(id).copied().cloned();
            if !matches!(fate, Fate::OwnFile { .. }) {
                out.left_out.insert(id.clone());
            }
            let overruled = |what| LineNote::Overruled {
                line: id.clone(),
                what,
            };
            match (fate, line) {
                (Fate::OwnFile { base }, _) => {
                    if out.left_out.contains(id) {
                        put_in.extend(base.cloned());
                    }
                }
                (Fate::HolonMoved, Some(line)) => {
                    stays_out.insert(id);
                    if let Some(held) = &in_store
                        && moves::from_before_a_write(b, line, held)
                    {
                        out.notes.push(overruled(Overruled::OldText));
                        out.file_loses |= !moves::has_all_of(held, line, b.is_layout);
                        out.away.push(Away {
                            line: line.clone(),
                            base: Some(line.clone()),
                            old: None,
                            never_had_all: false,
                        });
                        continue;
                    }
                    // A line of an open write is in no older text.
                    // The base has the paste, and its mark the line before it.
                    let marked = match b.marks.get(id) {
                        Some(LineMark::Waits { was: Some(was), .. }) => planted_faults::fault!(
                            "holon-file-sync::an-edit-of-a-paste-that-heard-of-the-cut-goes",
                            Some(&**was),
                            None
                        ),
                        _ => None,
                    };
                    let known = |side: Option<&Side<'_>>| {
                        (side.and(marked).cloned())
                            .or_else(|| of(side))
                            .or_else(|| of(Some(&b.open)))
                    };
                    out.away.push(Away {
                        line: line.clone(),
                        base: planted_faults::fault!(
                            "holon-file-sync::a-line-that-holon-moved-has-no-old-values",
                            known(base),
                            None
                        ),
                        old: known(old),
                        never_had_all: (in_store.as_ref())
                            .is_some_and(|held| moves::never_had_all_of(b, line, held)),
                    });
                }
                (Fate::CopyWaits { .. } | Fate::WaitsForUnread { .. }, Some(_)) => {
                    stays_out.insert(id);
                }
                (Fate::OwnLine { id: new }, Some(line)) => {
                    names.insert(id.clone(), new.clone());
                    out.new_ids.push(NewId {
                        place: id.clone(),
                        id: new.clone(),
                        text: TextHash::of(&line.block.content),
                    });
                }
                (Fate::MovedHere | Fate::PageBelowIt | Fate::CopyIsLine, Some(line)) => {
                    let Some(in_store) = in_store else {
                        out.made_again.insert(id.clone());
                        if planted_faults::fault!(
                            "holon-file-sync::a-line-that-was-cut-from-its-file-comes-in-with-the-note-of-a-deletion",
                            deleted_in_holon(id),
                            true
                        ) {
                            out.notes.push(overruled(Overruled::Life));
                        }
                        continue;
                    };
                    // That a page is a line now is no edit of its values.
                    let was_page = || {
                        let mut held = in_store.block.clone();
                        held.set_page(false);
                        in_store.block.is_page()
                            && planted_faults::fault!(
                                "holon-file-sync::a-word-typed-into-a-line-that-was-a-page-is-no-edit",
                                moves::values_of(&held, b.is_layout)
                                    == moves::values_of(&line.block, b.is_layout),
                                true
                            )
                    };
                    let same = lines::fields(&line.block) == lines::fields(&in_store.block)
                        || planted_faults::fault!(
                            "holon-file-sync::a-page-that-is-a-line-again-has-another-text-than-its-line",
                            was_page(),
                            false
                        );
                    // Its place in the file is one of the copy, and the one of
                    // the store stands.
                    let unedited = same
                        || matches!(
                            pasted(line, Some(&in_store), copied),
                            Pasted::Same(_) | Pasted::Old(_)
                        );
                    if *fate == Fate::CopyIsLine && unedited && below_a_copy(&b.text, fates, id) {
                        stays_out.insert(id);
                        continue;
                    }
                    let base = match pasted(line, Some(&in_store), copied) {
                        _ if same => Some(line),
                        Pasted::Same(_) => Some(line),
                        Pasted::Old(_) => {
                            let old = match moves::old_text(b, fates, line, &in_store) {
                                // CARRIEDOLDTEXT1987: Holon replaced the word
                                // that the user carried.
                                moves::OldText::Kept if b.view.lines.get(id).is_some_and(|now| {
                                    planted_faults::fault!(
                                        "holon-file-sync::a-word-that-holon-replaced-goes-to-a-kept-copy-with-the-cut-line",
                                        matches!(now, LineNow::Elsewhere { page, .. } if b.cut_as(line, page)),
                                        false
                                    )
                                }) => moves::OldText::Joined,
                                old => old,
                            };
                            if matches!(old, moves::OldText::Noted | moves::OldText::Kept)
                                && planted_faults::fault!(
                                    "holon-file-sync::an-old-text-of-a-carried-line-has-no-note",
                                    true,
                                    false
                                )
                            {
                                out.notes.push(overruled(Overruled::OldText));
                            }
                            out.file_loses |= old == moves::OldText::Kept;
                            Some(line)
                        }
                        Pasted::Edited(text) => {
                            if planted_faults::fault!(
                                "holon-file-sync::words-that-come-back-after-a-stopped-take-in-have-no-note",
                                copied.words_in_doubt(line, &in_store),
                                false
                            ) {
                                out.notes.push(LineNote::PutBack {
                                    line: id.clone(),
                                    seen: TextHash::of(&in_store.block.content),
                                });
                            }
                            Some(text)
                        }
                        Pasted::BothChanged => {
                            out.notes.push(overruled(Overruled::OldText));
                            out.file_loses = true;
                            Some(line)
                        }
                        Pasted::NoBase => None,
                    };
                    if *fate == Fate::PageBelowIt {
                        stays_out.insert(id);
                        out.notes.push(overruled(Overruled::Place));
                    }
                    if *fate != Fate::CopyIsLine {
                        out.away.push(Away {
                            line: line.clone(),
                            base: base.cloned(),
                            old: None,
                            never_had_all: false,
                        });
                    } else {
                        // At the place of the file, so the one of the store
                        // stands.
                        put_in.extend(base.map(|base| StoredBlock {
                            block: base.block.clone(),
                            place: line.place.clone(),
                        }));
                    }
                }
                (Fate::PutBack, None) => out.notes.push(LineNote::PutBack {
                    line: id.clone(),
                    seen: TextHash::of(&in_store.expect("it lives on another page").block.content),
                }),
                (Fate::NotDeleted { in_doubt, .. }, None) => {
                    out.base_loses |= planted_faults::fault!(
                        "holon-file-sync::the-text-of-a-copy-in-doubt-is-not-kept",
                        *in_doubt,
                        false
                    );
                }
                (Fate::HolonMoved, None) => {}
                (fate, line) => unreachable!("{fate:?} of {id}, in the file: {}", line.is_some()),
            }
        }
        out.put_in = in_order(put_in);
        out.file = without(&b.text, &stays_out);
        lines::rename(&mut out.file, &names);
        out
    }

    /// A text that the file is compared with, without the lines about which it
    /// says nothing.
    pub fn base(&self, text: &Side<'_>) -> Vec<StoredBlock> {
        let left_out = self.left_out.iter().collect();
        lines::with_kept(&without(text, &left_out), &self.put_in)
    }
}

/// Each line behind its parent and behind the line before it.
fn in_order(mut lines: Vec<StoredBlock>) -> Vec<StoredBlock> {
    let mut out = Vec::new();
    while !lines.is_empty() {
        let ids: BTreeSet<LineId> = lines.iter().map(|b| b.block.id.clone()).collect();
        let (free, left): (Vec<_>, Vec<_>) = lines.into_iter().partition(|b| {
            !ids.contains(&b.place.parent) && b.place.after.iter().all(|id| !ids.contains(id))
        });
        // Places of two texts can form a ring; the first line then opens it.
        lines = left;
        if free.is_empty() {
            out.push(lines.remove(0));
        }
        out.extend(free);
    }
    out
}

/// The rules saw the page without the lines that wait. The store has them.
pub(crate) fn on_the_whole_page(
    page: &[StoredBlock],
    below: &[PageBelow],
    writes: &mut [BlockWrite],
    expects: &mut [Expect],
) {
    let held: BTreeMap<&LineId, &StoredBlock> = page.iter().map(|b| (&b.block.id, b)).collect();
    for expect in expects.iter_mut() {
        match expect {
            Expect::Place { block, place } => {
                if let Some(held) = planted_faults::fault!(
                    "holon-file-sync::a-place-is-expected-as-if-no-line-waited",
                    held.get(block),
                    None
                ) {
                    *place = held.place.clone();
                }
            }
            Expect::Subtree { blocks, .. } => {
                for block in blocks {
                    *block = held[&block.block.id].clone();
                }
            }
            _ => {}
        }
    }
    let sections: BTreeSet<&LineId> = (expects.iter())
        .filter_map(|expect| match expect {
            Expect::Subtree { blocks, .. } => Some(blocks.iter().map(|b| &b.block.id)),
            _ => None,
        })
        .flatten()
        .collect();
    for line in page {
        let (id, up) = (&line.block.id, &line.place.parent);
        assert!(
            !sections.contains(up) || sections.contains(id),
            "{id} waits below a line that goes"
        );
    }
    let mut parents: BTreeMap<LineId, LineId> = (page.iter())
        .map(|b| (b.block.id.clone(), b.place.parent.clone()))
        .collect();
    let off = lines::pages_off(page, below, writes);
    for (at, write) in writes.iter_mut().enumerate() {
        let (id, place) = match write {
            BlockWrite::Move { .. } if off.contains_key(&at) => continue,
            BlockWrite::Create { block, .. } => (block.block.id.clone(), &mut block.place),
            BlockWrite::Move { block, place } => (block.clone(), place),
            BlockWrite::SetField { .. } | BlockWrite::Delete(_) => continue,
        };
        // What stands below a line that waits comes up when that one goes.
        while let Some(after) = &place.after
            && planted_faults::fault!(
                "holon-file-sync::a-line-goes-behind-one-that-stands-below-a-line-that-waits",
                parents[after] != place.parent,
                false
            )
        {
            place.after = Some(parents[after].clone());
        }
        parents.insert(id, place.parent.clone());
    }
    planted_faults::fault!(
        "holon-file-sync::a-page-goes-to-its-place-as-if-no-line-waited",
        lines::place_pages(page, below, &off, writes),
        ()
    );
}

/// The lines that the store lacks after these writes.
pub(super) fn deleted(view: &StoreView, writes: &[BlockWrite]) -> BTreeSet<LineId> {
    let blocks = || view.pages.iter().filter_map(loaded).flatten();
    let mut parents: BTreeMap<&LineId, &LineId> =
        blocks().map(|b| (&b.block.id, &b.place.parent)).collect();
    let mut gone = BTreeSet::new();
    for write in writes {
        match write {
            BlockWrite::Move { block, place } => {
                planted_faults::fault!(
                    "holon-file-sync::a-line-that-leaves-a-deleted-one-counts-as-deleted",
                    parents.insert(block, &place.parent),
                    None
                );
            }
            BlockWrite::Delete(id) => {
                gone.insert(id);
            }
            BlockWrite::Create { .. } | BlockWrite::SetField { .. } => {}
        }
    }
    blocks()
        .map(|b| &b.block.id)
        .filter(|id| {
            std::iter::successors(Some(*id), |id| parents.get(id).copied())
                .any(|id| gone.contains(id))
        })
        .cloned()
        .collect()
}

/// The lines of the file that these writes make or edit.
pub(super) fn written(file: &[StoredBlock], writes: &[BlockWrite]) -> Vec<StoredBlock> {
    let ids: BTreeSet<&LineId> = (writes.iter())
        .filter_map(|write| match write {
            BlockWrite::Create { block, .. } => Some(&block.block.id),
            BlockWrite::SetField { block, .. } => Some(block),
            BlockWrite::Move { .. } | BlockWrite::Delete(_) => None,
        })
        .collect();
    (file.iter())
        .filter(|b| ids.contains(&b.block.id))
        .map(|b| *moves::in_mark(b))
        .collect()
}

/// The lines that the user put below a line that goes along with them: they
/// stand above it.
pub(super) fn below_themselves(
    b: &Between<'_>,
    fates: &BTreeMap<LineId, Fate<'_>>,
    along: &BTreeSet<LineId>,
) -> Vec<LineNote> {
    let parents: BTreeMap<&LineId, &LineId> = (b.view.pages[1..].iter().filter_map(loaded))
        .flatten()
        .map(|b| (&b.block.id, &b.place.parent))
        .collect();
    let within = |line: &LineId, top: &LineId| {
        std::iter::successors(Some(line), |id| parents.get(id).copied()).any(|id| id == top)
    };
    let below_itself = |id: &LineId| {
        std::iter::successors(b.text.parent(id), |up| b.text.parent(up))
            .any(|up| along.contains(up) && within(up, id))
    };
    (fates.iter())
        .filter(|(id, fate)| **fate == Fate::MovedHere && below_itself(id))
        .map(|(id, _)| LineNote::Overruled {
            line: id.clone(),
            what: Overruled::Place,
        })
        .filter(|_| {
            planted_faults::fault!(
                "holon-file-sync::a-line-pasted-below-its-own-child-has-no-note",
                true,
                false
            )
        })
        .collect()
}

/// What a wait for this file holds, as the net compares it.
pub(super) fn held_on_disk(file: &FileKey, facts: &Facts<'_>) -> Held {
    if planted_faults::fault!(
        "holon-file-sync::a-wait-for-a-file-that-no-listing-brings-holds-what-the-read-saw",
        facts.silent.contains(file),
        false
    ) {
        return Held::Silent;
    }
    (facts.others.get(file)).map_or(Held::Nothing, |other| Held::on_disk(&other.now))
}

/// What makes the decision about the lines that wait another one.
pub(super) fn waits(
    fates: &BTreeMap<LineId, Fate<'_>>,
    holders: &[Holder<'_>],
    facts: &Facts<'_>,
) -> Vec<Wait> {
    let mut files: BTreeSet<&FileKey> = BTreeSet::new();
    for (id, fate) in fates {
        match fate {
            Fate::WaitsForUnread { on } | Fate::NotDeleted { on, .. } => files.extend(on),
            Fate::CopyWaits { .. } => files.extend(
                (holders.iter())
                    .filter(|h| matches!(&h.now, HolderNow::Text(text) if text.has(id)))
                    .map(|h| h.file),
            ),
            Fate::HolonMoved => {
                if let Some(LineNow::Elsewhere { page, .. }) = facts.view.lines.get(id) {
                    files.extend(cut_line_is_also_in(holders, id, page).into_iter().flatten());
                }
            }
            _ => {}
        }
    }
    (files.into_iter())
        .flat_map(|file| waits_on(file, facts))
        .filter(|wait| match wait.row {
            Row::OnDisk(_) => planted_faults::fault!(
                "holon-file-sync::a-take-in-does-not-wait-for-the-text-of-another-file",
                true,
                false
            ),
            _ => planted_faults::fault!(
                "holon-file-sync::a-take-in-does-not-wait-for-the-record-of-another-file",
                true,
                false
            ),
        })
        .collect()
}

/// The text and the record of another file, as the job read them, and the page
/// that lost this path.
pub(super) fn waits_on(file: &FileKey, facts: &Facts<'_>) -> Vec<Wait> {
    let read = facts.others.get(file).map(|other| {
        [
            Wait {
                row: Row::OnDisk(file.clone()),
                held: held_on_disk(file, facts),
            },
            Wait {
                row: Row::Record(file.clone()),
                held: other.record.as_ref().and_then(|r| r.synced()).into(),
            },
        ]
    });
    let pages = unread_pages(facts)
        .filter(|row| path_before(row) == file)
        .map(|row| Wait {
            row: Row::NoFile(row.page.clone()),
            held: Held::Unreadable,
        });
    let waits: Vec<Wait> = read.into_iter().flatten().chain(pages).collect();
    assert!(!waits.is_empty(), "no job read {}", file.as_str());
    waits
}

/// The last sync of each other page without a file.
pub(super) fn rows<'a>(
    file: &FileKey,
    page: &PageId,
    facts: &Facts<'a>,
) -> Vec<(&'a NoFile, Vec<StoredBlock>)> {
    (facts.without_file.values())
        .filter(|row| row.page != *page)
        .map(|row| {
            let ended = FileRecord {
                base: row.base.clone(),
                ..new_record(file, row.page.clone())
            };
            let base = base_ids(file, &row.page, Some(&ended), Vec::new, None, facts.format)
                // A base that is no page shows no line.
                .unwrap_or_default()
                .blocks;
            (row, moves::last_sync(&base, &row.lines))
        })
        .collect()
}

/// What `marks` gives for each page without a file, as for a record.
pub(super) fn rows_learn(
    b: &moves::Between<'_>,
    marks: impl Fn(&Holder<'_>) -> Marks,
) -> BTreeMap<PageId, Marks> {
    (b.rows.iter())
        .map(|row| (row.page.clone(), marks(row)))
        .filter(|(_, marks)| !marks.is_empty())
        .collect()
}

/// [`moves::forgotten`] as marks.
pub(super) fn forgotten<'a>(
    deleted: &BTreeSet<LineId>,
    holders: &[Holder<'a>],
) -> BTreeMap<&'a FileKey, Marks> {
    (moves::forgotten(deleted, holders).into_iter())
        .map(|(file, ids)| {
            let marks = ids.into_iter().map(|id| (id, LineMark::Copy));
            (file, marks.collect())
        })
        .collect()
}

/// [`moves::forgotten`] for the records whose saves did not end.
pub(super) fn forgotten_unsaved(deleted: &BTreeSet<LineId>, facts: &Facts<'_>) -> Vec<OtherMarks> {
    let marks = facts.unsaved.iter().map(|(file, page)| {
        let row = Row::Record(file.clone());
        let named = |id: &&LineId| facts.holders.get(*id).is_some_and(|rows| rows.contains(&row));
        let named = deleted.iter().filter(named).cloned();
        OtherMarks {
            file: file.clone(),
            page: page.clone(),
            marks: named.map(|id| (id, LineMark::Copy)).collect(),
            first_at: None,
        }
    });
    planted_faults::fault!(
        "holon-file-sync::a-record-that-waits-for-its-save-keeps-its-word-about-a-deleted-line",
        marks.filter(|other| !other.marks.is_empty()).collect(),
        Vec::new()
    )
}

/// These marks, for the records of other files.
pub(super) fn marked<'a>(
    marks: impl IntoIterator<Item = (&'a FileKey, Marks)>,
    facts: &Facts<'_>,
) -> Vec<OtherMarks> {
    (marks.into_iter())
        .flat_map(|(file, marks)| {
            let record = facts.others[file].record.as_ref();
            let record = record.expect("only a record has a last sync");
            let (first, known): (Marks, Marks) = (marks.into_iter())
                .partition(|(id, mark)| *mark != LineMark::Copy && !record.lines.contains_key(id));
            let of = |marks, first_at| OtherMarks {
                file: record.file.clone(),
                page: record.page.clone(),
                marks,
                first_at,
            };
            [of(known, None), of(first, known_text(&record.base))]
        })
        .filter(|other| !other.marks.is_empty())
        .collect()
}
